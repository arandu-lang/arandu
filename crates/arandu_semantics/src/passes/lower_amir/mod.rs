//! AMIR lowering pass.
//!
//! Transforms a [`HirProgram`] (High-level IR) into an [`AmirProgram`]
//! (Arandu Mid-level IR). Each HIR function is independently lowered into
//! SSA-like AMIR basic blocks. Aborts early if type-checking already failed.

use crate::amir::{
    AmirBasicBlock, AmirDebugBinding, AmirDebugBlock, AmirFunc, AmirLocal, AmirOperand,
    AmirProgram, AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp, BlockId, LocalId, TempId,
};
use crate::diagnostics::{DiagCode, Diagnostic, Severity};
use crate::hir::{HirBlock, HirDecl, HirFunc, HirProgram};
use crate::literal_pool::AmirLiteralPool;
use crate::passes::type_checker::types::{ArType, Primitive};
use crate::{SymbolId, TypeCheckResult};
use arandu_middle::DataLayout;
use arandu_middle::Span;
use rustc_hash::{FxHashMap, FxHashSet};

mod arg_modes;
mod builder;
mod compose;
mod contract_purity_hir;
mod ctx;
mod equality;
pub mod export_status;
mod expr;
mod flow;
mod func;
mod match_lower;
mod ops;
mod pattern;
mod place;
mod ssa;
mod static_for;
mod stmt;
mod unit;
pub use compose::{ComposedUnits, ContextualFunctionUnit, UnitPlacement, compose_function_units};
pub use contract_purity_hir::{
    check_program_contract_purity, check_units_contract_purity, collect_contract_callees,
};

pub use unit::{
    FunctionUnit, append_function_unit, finalize_function_unit, lower_block_unit,
    lower_expression_unit, lower_function_unit, lower_function_unit_with_contracts,
};

pub(crate) use arg_modes::CalleeArgModes;
pub(crate) use func::lower_func;

/// Lowers a [`HirProgram`] into an [`AmirProgram`].
///
/// Returns `Err` immediately if `tc` already contains any [`Severity::Error`]
/// diagnostics. Each function is lowered independently; partial errors are
/// collected and returned together so the caller sees all failures at once.
///
/// `pointer_width` (in bytes) comes from the target
/// [`arandu_middle::layout::DataLayout`]; it drives `mem.sizeOf`/`alignOf`
/// constant folding (no host `usize` in the hot path).
#[tracing::instrument(
    level = "trace",
    target = "arandu_semantics::passes::lower_amir",
    skip(tc, hir)
)]
pub fn lower_to_amir(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    pointer_width: u64,
) -> Result<AmirProgram, Vec<Diagnostic>> {
    let mut owned = tc.clone();
    match lower_to_amir_with_interfaces(&mut owned, hir, pointer_width) {
        Ok((program, _)) => Ok(program),
        Err(diags) => Err(diags),
    }
}

/// Lower AMIR and publish flow-derived borrow interfaces back into `tc`.
///
/// Query orchestration uses this entry point so the returned type-check bundle
/// and the AMIR consumed by codegen share exactly the same public contracts.
///
/// `pointer_width` (in bytes) comes from the target
/// [`arandu_middle::layout::DataLayout`]; it drives `mem.sizeOf`/`alignOf`
/// constant folding (no host `usize` in the hot path).
#[tracing::instrument(
    level = "trace",
    target = "arandu_semantics::passes::lower_amir",
    skip(tc, hir)
)]
pub fn lower_to_amir_with_interfaces(
    tc: &mut TypeCheckResult,
    hir: &HirProgram,
    pointer_width: u64,
) -> Result<(AmirProgram, Vec<Diagnostic>), Vec<Diagnostic>> {
    let layout = natural_layout(pointer_width, hir)?;
    lower_to_amir_with_layout(tc, hir, layout)
}

/// Lower against the complete target layout, preserving ABI alignments that
/// cannot be reconstructed from pointer width (for example i686 SysV).
pub fn lower_to_amir_with_layout(
    tc: &mut TypeCheckResult,
    hir: &HirProgram,
    layout: DataLayout,
) -> Result<(AmirProgram, Vec<Diagnostic>), Vec<Diagnostic>> {
    lower_to_amir_with_layout_and_contracts(
        tc,
        hir,
        layout,
        arandu_base::lang::ContractMode::Enforce,
    )
}

/// Lower against the complete target layout and an explicit [`arandu_base::lang::ContractMode`].
pub fn lower_to_amir_with_layout_and_contracts(
    tc: &mut TypeCheckResult,
    hir: &HirProgram,
    layout: DataLayout,
    contract_mode: arandu_base::lang::ContractMode,
) -> Result<(AmirProgram, Vec<Diagnostic>), Vec<Diagnostic>> {
    let (mut program, mut diagnostics, no_fallback) =
        lower_program(tc, hir, layout, LoweringPurpose::Runtime, contract_mode)?;
    let solution = arandu_mir::borrow_interface::solve_borrow_interfaces_with_layout(
        &mut program,
        &*tc.type_info,
        layout,
    );
    tc.type_info_mut().return_borrow_summaries = solution.summaries.clone();

    validate_borrowed_program(
        tc,
        &mut program,
        layout,
        &solution,
        &no_fallback,
        &mut diagnostics,
    );
    // Export-only ABI adaptation runs after semantic validation: the Arandu
    // program is checked in its source shape, then the C boundary signature is
    // derived from it.
    export_status::lower_export_status_returns(&mut program, tc, &mut diagnostics);
    if diagnostics.iter().any(|d| d.severity == Severity::Error) {
        Err(diagnostics)
    } else {
        Ok((program, diagnostics))
    }
}

/// Project flow contracts from typed, monomorphized HIR before final borrow
/// validation/promotion. Only functions with borrow-bearing returns contribute
/// to this fixpoint; other bodies cannot introduce a return dependency.
///
/// This is not a certificate that the program is safe to execute. Runtime
/// lowering still validates every function with the converged call contracts.
pub fn lower_borrow_interfaces(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    pointer_width: u64,
) -> Result<arandu_mir::borrow_interface::BorrowInterfaceSolution, Vec<Diagnostic>> {
    let layout = natural_layout(pointer_width, hir)?;
    let (mut program, _, _) = lower_program(
        tc,
        hir,
        layout,
        LoweringPurpose::ReturnInterfaces,
        arandu_base::lang::ContractMode::Ignore,
    )?;
    Ok(
        arandu_mir::borrow_interface::solve_borrow_interfaces_with_layout(
            &mut program,
            &*tc.type_info,
            layout,
        ),
    )
}

fn natural_layout(pointer_width: u64, hir: &HirProgram) -> Result<DataLayout, Vec<Diagnostic>> {
    if !matches!(pointer_width, 4 | 8) {
        return Err(vec![Diagnostic::ice(
            DiagCode::ICEL001,
            "AMIR lowering requires a pointer width of 4 or 8 bytes",
            hir.span,
        )]);
    }
    Ok(DataLayout::ptr_width(pointer_width))
}

type LoweredProgram = (AmirProgram, Vec<Diagnostic>, FxHashMap<SymbolId, bool>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoweringPurpose {
    Runtime,
    ReturnInterfaces,
}

fn lower_program(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    layout: DataLayout,
    purpose: LoweringPurpose,
    contract_mode: arandu_base::lang::ContractMode,
) -> Result<LoweredProgram, Vec<Diagnostic>> {
    if tc.diagnostics.iter().any(|d| d.severity == Severity::Error) {
        return Err(tc.diagnostics.clone());
    }

    let mut diagnostics = Vec::new();
    let mut program = AmirProgram {
        funcs: Vec::new(),
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: FxHashMap::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let mut no_fallback = FxHashMap::default();
    let const_values: FxHashMap<SymbolId, crate::hir::HirExprId> = hir
        .decls
        .iter()
        .filter_map(|&decl_id| match hir.pool.decl(decl_id) {
            HirDecl::Const(decl) => Some((decl.symbol, decl.value)),
            _ => None,
        })
        .collect();
    // Single post-mono table: receiver Shared/Mut/Own → Copy vs Move at call sites.
    let arg_modes = CalleeArgModes::from_hir(hir, &tc.type_info.type_interner);

    for &decl_id in &hir.decls {
        if let HirDecl::Func(f @ HirFunc { body: Some(_), .. }) = hir.pool.decl(decl_id) {
            no_fallback.insert(f.symbol, f.no_fallback);
            // Skip generic templates — only monomorphized specializations (and
            // non-generic functions) are lowered to AMIR.
            if tc.type_info.generic_params.contains_key(&f.symbol) {
                continue;
            }
            if purpose == LoweringPurpose::ReturnInterfaces
                && tc
                    .type_info
                    .may_borrow_paths(f.return_type)
                    .is_ok_and(|paths| paths.is_empty())
            {
                continue;
            }
            match unit::lower_function_unit_with_context(
                tc,
                hir,
                f,
                &const_values,
                &arg_modes,
                layout,
                contract_mode,
            ) {
                Ok(unit) => match append_function_unit(&mut program, unit) {
                    Ok(unit_diagnostics) => diagnostics.extend(unit_diagnostics),
                    Err(diagnostic) => diagnostics.push(diagnostic),
                },
                Err(unit_diagnostics) => diagnostics.extend(unit_diagnostics),
            }
        }
    }

    if purpose == LoweringPurpose::Runtime {
        contract_purity_hir::check_program_contract_purity(tc, hir, &mut diagnostics);
    }

    let has_errors = diagnostics.iter().any(|d| d.severity == Severity::Error);
    if !has_errors {
        let mut extern_funcs = rustc_hash::FxHashMap::default();
        for sym in tc.symbols.iter() {
            if sym.kind == arandu_middle::SymbolKind::ExternFunc
                && let Some(&ty_id) = tc.type_info.decl_types.get(&sym.id)
            {
                let ty = tc.type_info.type_interner.resolve(ty_id);
                if let arandu_middle::types::ArType::Func(params, ret) = ty {
                    let param_types: Vec<_> = tc
                        .type_info
                        .type_interner
                        .type_args(params)
                        .iter()
                        .map(|&p| tc.type_info.type_interner.resolve(p))
                        .collect();
                    let ret_type = tc.type_info.type_interner.resolve(ret);
                    extern_funcs.insert(sym.id, (param_types, ret_type));
                }
            }
        }
        program.extern_funcs = extern_funcs;

        Ok((program, diagnostics, no_fallback))
    } else {
        Err(diagnostics)
    }
}

fn validate_borrowed_program(
    tc: &TypeCheckResult,
    program: &mut AmirProgram,
    layout: DataLayout,
    solution: &arandu_mir::borrow_interface::BorrowInterfaceSolution,
    no_fallback: &FxHashMap<SymbolId, bool>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for function in &mut program.funcs {
        validate_borrowed_function(
            tc,
            function,
            layout,
            solution.summaries.get(&function.symbol).cloned(),
            solution
                .unproven
                .iter()
                .any(|failure| failure.function == function.symbol),
            no_fallback.get(&function.symbol).copied().unwrap_or(false),
            diagnostics,
        );
    }
}

fn validate_borrowed_function(
    tc: &TypeCheckResult,
    function: &mut AmirFunc,
    layout: DataLayout,
    return_borrow: Option<arandu_middle::types::ReturnBorrowSummary>,
    unproven: bool,
    no_fallback: bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    // M2 and escape validation intentionally run only after calls carry
    // the converged interprocedural interface.
    diagnostics.extend(arandu_mir::copy_elision::check_large_implicit_copies(
        function,
        &tc.symbols,
        &tc.type_info.type_interner,
        &*tc.type_info,
        layout,
        arandu_mir::copy_elision::DEFAULT_LARGE_COPY_THRESHOLD_BYTES,
    ));
    diagnostics.extend(arandu_mir::borrow_check::check_borrows_with_types(
        function,
        &tc.symbols,
        &tc.type_info.type_interner,
    ));
    let options = arandu_mir::escape_analysis::EscapeCheckOptions {
        no_fallback,
        return_borrow,
        data_layout: layout,
    };
    let escape_diagnostics = arandu_mir::escape_analysis::check_escapes_with_type_info(
        function,
        &tc.symbols,
        &*tc.type_info,
        options.clone(),
    );
    let already_reports_return = escape_diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code == DiagCode::O010EscapeOfBorrowedValue);
    diagnostics.extend(escape_diagnostics);
    if !already_reports_return && unproven {
        let span = function
            .temps
            .first()
            .map_or(Span::new(0, 0, 0), |temp| temp.span);
        diagnostics.push(
                    Diagnostic::error(
                        DiagCode::O010EscapeOfBorrowedValue,
                        "borrowed return has no demonstrable formal origin".to_string(),
                        span,
                    )
                    .with_label(span, "this returned borrow cannot be tied to a caller-owned input")
                    .with_note(
                        "borrow interfaces are inferred from AMIR flow; compatible parameter types alone are not proof",
                    )
                    .with_hint("return owned data or forward a borrow derived from a formal `ref` input"),
                );
    }
    if !diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
    {
        arandu_mir::dual_locus::apply_dual_locus_promotion(
            function,
            &*tc.type_info,
            layout,
            &options,
        );
        if arandu_mir::dual_locus::func_uses_task_arena(function) {
            let declared = tc
                .type_info
                .function_effects
                .get(&function.symbol)
                .copied()
                .unwrap_or(arandu_middle::EffectFlags::NONE);
            let conflicting = if declared.contains(arandu_middle::EffectFlags::NO_ALLOC) {
                Some("NoAlloc")
            } else if declared.contains(arandu_middle::EffectFlags::PURE) {
                Some("Pure")
            } else {
                None
            };
            if let Some(constraint) = conflicting {
                let span = tc
                    .symbols
                    .try_get(function.symbol)
                    .map_or(Span::new(0, 0, 0), |s| s.span);
                diagnostics.push(
                    Diagnostic::error(
                        DiagCode::T039UnsatisfiedEffect,
                        format!(
                            "declared '@Effects({constraint})' contradicts implicit 'TaskArena' promotion"
                        ),
                        span,
                    )
                    .with_label(
                        span,
                        "implicit Dual-Locus promotion allocates in TaskArena",
                    )
                    .with_hint("keep the borrow local or annotate with @NoFallback"),
                );
            }
        }
    }
}

pub(crate) fn is_memory_type(ty: &ArType) -> bool {
    match ty {
        ArType::Primitive(p) => matches!(p, Primitive::Str | Primitive::Any),
        ArType::Vector(_)
        | ArType::IntLiteral
        | ArType::FloatLiteral
        | ArType::FrozenConst(_)
        | ArType::Const(_)
        | ArType::ConstParam(_)
        | ArType::Void
        | ArType::Never
        | ArType::Err
        | ArType::Error
        | ArType::Infer(_) => false,
        // Pointers and safe refs are scalar values (fat/thin pointers), not memory objects.
        ArType::Ptr(_)
        | ArType::Ref(_)
        | ArType::RefMut(_)
        | ArType::GenRef
        | ArType::Func(_, _)
        | ArType::Slice(_)
        | ArType::MutSlice(_) => false,
        ArType::Array(_, _)
        | ArType::ConstArray(_, _)
        | ArType::Named(_, _)
        | ArType::Tuple(_)
        | ArType::Option(_)
        | ArType::Result(_, _)
        | ArType::Coroutine(_)
        | ArType::Poll(_)
        | ArType::Range(_) => true,
    }
}

pub fn prune_dummy_loads_stores(func: &mut AmirFunc) {
    // Any local referenced via Borrow/BorrowMut or a projected Load/Store
    // requires stack memory so its initializing store cannot be pruned.
    for stmt in func.stmts.payloads.iter() {
        match stmt {
            AmirStmt::Assign {
                rhs: AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place),
                ..
            } => {
                if let Some(local) = func.locals.get_mut(place.local.as_usize()) {
                    local.is_memory = true;
                }
            }
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(place),
                ..
            } if !place.projections.is_empty() => {
                if let Some(local) = func.locals.get_mut(place.local.as_usize()) {
                    local.is_memory = true;
                }
            }
            AmirStmt::Store { lhs, .. } if !lhs.projections.is_empty() => {
                if let Some(local) = func.locals.get_mut(lhs.local.as_usize()) {
                    local.is_memory = true;
                }
            }
            _ => {}
        }
    }

    let mut new_stmts = AmirStmtTable::new();
    let mut new_blocks = Vec::with_capacity(func.blocks.len());

    for block in &func.blocks {
        let new_range_start = new_stmts.len();
        let mut new_range_len = 0;

        for stmt_id in func.block_stmt_ids(block.id) {
            // stmt_id comes from block ranges; missing id is a corrupt AMIR table — skip.
            let Some(stmt) = func.stmts.get(stmt_id) else {
                continue;
            };
            let keep = match stmt {
                AmirStmt::Store { lhs, .. } if lhs.projections.is_empty() => {
                    func.locals[lhs.local.as_usize()].is_memory
                }
                AmirStmt::Assign {
                    rhs: AmirRvalue::Load(place),
                    ..
                } if place.projections.is_empty() => func.locals[place.local.as_usize()].is_memory,
                _ => true,
            };

            if keep {
                new_stmts.push(stmt.clone());
                new_range_len += 1;
            }
        }

        new_blocks.push(AmirBasicBlock {
            id: block.id,
            params: block.params,
            statements: crate::layout::DenseRange::new(new_range_start, new_range_len),
            terminator: block.terminator.clone(),
        });
    }

    func.stmts = new_stmts;
    func.blocks = new_blocks;
    func.cfg = crate::cfg::compute_cfg_edges(&func.blocks);
}

pub(crate) fn amir_unsupported(span: Span, feature: &str, hint: &str) -> Diagnostic {
    Diagnostic::error(
        DiagCode::U001FeatureNotSupported,
        format!("{feature} is not supported yet"),
        span,
    )
    .with_hint(hint)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeferKind {
    Defer,
    ErrDefer,
}

#[derive(Clone)]
pub(crate) struct DeferFrame {
    entries: Vec<(HirBlock, DeferKind)>,
}

#[derive(Clone, Debug)]
pub(super) struct LoopFrame {
    pub label: Option<smol_str::SmolStr>,
    pub cont_block: BlockId,
    pub exit_block: BlockId,
    pub defer_depth: usize,
    pub scope_depth: usize,
}

pub(crate) struct LowerCtx<'a> {
    tc: &'a TypeCheckResult,
    hir: &'a HirProgram,
    const_values: &'a FxHashMap<SymbolId, crate::hir::HirExprId>,
    /// Shared/mut/own modes for every callable (incl. mono specializations).
    arg_modes: &'a CalleeArgModes,
    func_return_type: crate::types::TypeId,
    /// A3: function was declared `async` — returns wrap bare `T` as `Coroutine[T]`.
    func_is_async: bool,
    /// A3: nesting depth of `async { … }` bodies being lowered (enables Suspend split
    /// inside blocks even when the enclosing function is sync).
    coroutine_depth: u32,
    locals: Vec<AmirLocal>,
    temps: Vec<AmirTemp>,
    /// Structural construction state (blocks, stmts, cursor, predecessors).
    builder: builder::AmirBuilder,
    symbol_map: FxHashMap<SymbolId, LocalId>,
    /// Pattern bindings exposed as shared references only while evaluating a
    /// match guard. Owned bindings are committed after the guard succeeds.
    guard_borrows: FxHashMap<SymbolId, (LocalId, crate::types::TypeId)>,
    /// Loop stack tracking label, continue, exit, defer depth, and local scope depth.
    loop_stack: Vec<LoopFrame>,
    /// Destination/exit and cleanup boundaries of isolated value blocks.
    value_returns: Vec<(TempId, BlockId, usize, usize)>,
    /// Shared ceilings for residual generation; nested loops cannot reset them.
    static_expansion_remaining: usize,
    static_expansion_product: usize,
    static_expansion_depth: usize,
    /// Lexical local scopes used to emit StorageDead on block exits and loop
    /// control-flow edges. Drop elaboration turns these markers into cleanup.
    local_scopes: Vec<Vec<LocalId>>,
    /// Locals whose address a `ref`/`mut ref` took. Their scope end is marked
    /// even without a destructor, so a borrow cannot outlive them.
    borrowed_locals: rustc_hash::FxHashSet<LocalId>,
    /// Pre-scanned symbols whose address is taken anywhere in the current
    /// function body (explicit `ref`/`mut ref` or auto-ref call argument).
    /// Marked `is_memory = true` up-front so earlier reads in loops do not
    /// capture stale SSA phis before the borrow site is lowered.
    address_taken_symbols: rustc_hash::FxHashSet<SymbolId>,
    literal_pool: &'a mut AmirLiteralPool,
    defer_frames: Vec<DeferFrame>,
    temp_states: Vec<MoveState>,
    temp_origins: Vec<Option<LocalId>>,
    /// Full source place for temps produced by `Load`; ownership moves and
    /// match commits must retain field/payload projections.
    temp_place_origins: Vec<Option<crate::amir::AmirPlace>>,
    /// Cold typed mapping consumed only by native debug-info emission.
    debug_bindings: Vec<(TempId, LocalId)>,
    local_states: Vec<MoveState>,

    // SSA builder fields (OSSA Braun et al.)
    sealed_blocks: FxHashSet<BlockId>,
    current_def: FxHashMap<(BlockId, LocalId), AmirOperand>,
    incomplete_phis: FxHashMap<BlockId, Vec<(LocalId, TempId)>>,
    redirected_temps: FxHashMap<TempId, AmirOperand>,
    /// Span of the HIR construct currently being lowered (for `use_span` / diags).
    current_span: Span,
    /// Complete target ABI layout for intrinsic folding, never the host layout.
    layout: DataLayout,
    /// Temporaries that hold freshly allocated heap string buffers (`ToStr` or `StringInterp`).
    owned_string_temps: FxHashSet<TempId>,
    /// Constants currently being lowered, to reject cyclic definitions without overflowing.
    active_consts: Vec<SymbolId>,
    /// Active runtime contract evaluation mode (RFC 0044 / Layer 0).
    contract_mode: arandu_base::lang::ContractMode,
    /// `ensures` clauses emitted before every function return path.
    func_ensures: Vec<crate::hir::HirContractClause>,
    /// Entry-state locals captured for `ContractOld(inner)` nodes in `ensures`.
    contract_old_locals: FxHashMap<crate::hir::HirExprId, LocalId>,
    /// Lowered contract statement slices for defense-in-depth AMIR purity checking.
    contract_slices: Vec<(BlockId, usize, usize, usize, usize, Span)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MoveState {
    Available,
    Moved,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{
        AmirBasicBlock, AmirFunc, AmirLocal, AmirOperand, AmirPlace, AmirRvalue, AmirStmt,
        AmirStmtTable, AmirTerminator, BlockId, InstrId, LocalId, TempId,
    };
    use crate::cfg::ControlFlowGraph;
    use crate::layout::DenseRange;
    use crate::types::TypeId;
    use arandu_middle::Span;
    use smallvec::SmallVec;

    #[test]
    fn test_prune_dummy_loads_stores() {
        let span = Span::new(0, 0, 0);

        let local_non_mem = AmirLocal {
            id: LocalId::from_usize(0),
            ty: TypeId::from_usize(0),
            is_memory: false,
            symbol: None,
            span,
            use_span: None,
        };

        let local_mem = AmirLocal {
            id: LocalId::from_usize(1),
            ty: TypeId::from_usize(1),
            is_memory: true,
            symbol: None,
            span,
            use_span: None,
        };

        let mut stmts = AmirStmtTable::new();
        // 0: Store to non-memory local with empty projections (redundant) -> PRUNE
        let _ = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(0)),
        });

        // 1: Store to memory local with empty projections (needed) -> KEEP
        let _ = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(1),
                projections: SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(0)),
        });

        // 2: Load from non-memory local with empty projections (redundant) -> PRUNE
        let _ = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(0),
                projections: SmallVec::new(),
            }),
        });

        // 3: Load from memory local with empty projections (needed) -> KEEP
        let _ = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(1),
                projections: SmallVec::new(),
            }),
        });

        let block = AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(0, 4),
            terminator: AmirTerminator::Return,
        };

        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: TypeId::from_usize(0),
            receiver: None,
            params: Vec::new(),
            locals: vec![local_non_mem, local_mem],
            temps: Vec::new(),
            blocks: vec![block],
            block_params: Vec::new(),
            stmts,
            cfg: ControlFlowGraph::default(),
        };

        prune_dummy_loads_stores(&mut func);

        let new_block = &func.blocks[0];
        assert_eq!(new_block.statements.len, 2);

        let new_stmt_0 = func
            .stmts
            .get(InstrId::from_usize(new_block.statements.start as usize))
            .unwrap();
        let new_stmt_1 = func
            .stmts
            .get(InstrId::from_usize(
                (new_block.statements.start + 1) as usize,
            ))
            .unwrap();

        if let AmirStmt::Store { lhs, .. } = new_stmt_0 {
            assert_eq!(lhs.local.as_usize(), 1);
        } else {
            panic!("Expected Store statement, got {:?}", new_stmt_0);
        }

        if let AmirStmt::Assign {
            rhs: AmirRvalue::Load(place),
            ..
        } = new_stmt_1
        {
            assert_eq!(place.local.as_usize(), 1);
        } else {
            panic!("Expected Assign/Load statement, got {:?}", new_stmt_1);
        }
    }
}
