//! Strict contract purity checking on AMIR (RFC 0044, `V006`).
//!
//! Deliberately separate from `ctfe::vm::admission`: the CTFE VM runs inside an
//! isolated virtual arena and allows local mutation plus `ArenaAlloc`/
//! `ArenaRewind`. Contract expressions (`requires`, `ensures`, `invariant`,
//! `@Spec`) must additionally forbid Dual-Locus `TaskArena` promotion, heap
//! allocation, mutation of parameters or external pointers/globals, generational
//! references, and coroutine suspension.

use crate::SymbolTable;
use crate::amir::{
    AmirFunc, AmirOperand, AmirPlace, AmirProjection, AmirRvalue, AmirStmt, AmirTerminator,
    BlockId, LocalId, TempId,
};
use crate::ops::UnaryOp;
use crate::types::TypeInterner;
use rustc_hash::FxHashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PurityViolationKind {
    TaskArenaAllocation,
    HeapAllocation,
    ParamMutation,
    GlobalStateAccess,
    ForeignOrOpaqueCall,
    GenerationalRefOp,
    CoroutineSuspend,
    UnsupportedStatement,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurityViolation {
    pub block: BlockId,
    pub kind: PurityViolationKind,
    pub detail: &'static str,
}

impl PurityViolation {
    /// Hint describing how to satisfy `ContractPurity` for this violation.
    #[must_use]
    pub const fn hint(self_kind: PurityViolationKind) -> &'static str {
        match self_kind {
            PurityViolationKind::TaskArenaAllocation => {
                "keep contract expressions free of TaskArena-promoted aggregates"
            }
            PurityViolationKind::HeapAllocation => {
                "avoid heap allocation and deallocation inside contract expressions"
            }
            PurityViolationKind::ParamMutation => {
                "read parameters without mutating them or dereferenced external storage"
            }
            PurityViolationKind::GlobalStateAccess => {
                "avoid reading or writing mutable global state in contracts"
            }
            PurityViolationKind::ForeignOrOpaqueCall => {
                "call only pure, compiler-verified functions inside contracts"
            }
            PurityViolationKind::GenerationalRefOp => {
                "avoid generational reference storage operations inside contracts"
            }
            PurityViolationKind::CoroutineSuspend => {
                "contract expressions must evaluate synchronously without awaiting or suspending"
            }
            PurityViolationKind::UnsupportedStatement => {
                "simplify the contract expression to pure scalar or read-only operations"
            }
        }
    }

    /// Converts this purity violation into a structured `V006` diagnostic.
    #[must_use]
    pub fn into_diagnostic(&self, span: crate::Span) -> crate::Diagnostic {
        crate::Diagnostic::error(
            crate::DiagCode::V006ImpureContractExpression,
            self.detail,
            span,
        )
        .with_primary_label("disallowed operation inside contract expression")
        .with_hint(Self::hint(self.kind))
    }
}

/// Checks `func` for `ContractPurity` and converts violations into `V006` diagnostics.
#[must_use]
pub fn check_contract_purity_diagnostics(
    func: &AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
    callee_is_pure: &dyn Fn(crate::SymbolId) -> bool,
    span: crate::Span,
) -> Vec<crate::Diagnostic> {
    check_contract_purity(func, symbols, interner, callee_is_pure)
        .into_iter()
        .map(|violation| violation.into_diagnostic(span))
        .collect()
}

/// Checks a lowered contract slice inside a larger function without flagging
/// writes to compiler-generated temporaries introduced for the contract.
///
/// Locals with `id.as_usize() < local_watermark` and any `AmirProjection::Deref`
/// are treated as external state so mutations to outer function locals/params
/// are reported as [`PurityViolationKind::ParamMutation`].
#[must_use]
pub fn check_contract_slice_purity(
    func: &AmirFunc,
    symbols: &SymbolTable,
    _interner: &TypeInterner,
    callee_is_pure: &dyn Fn(crate::SymbolId) -> bool,
    stmt_ranges: &[(BlockId, usize, usize)],
    local_watermark: usize,
    temp_watermark: usize,
) -> Vec<PurityViolation> {
    let mut violations = Vec::new();
    let mut external_locals: FxHashSet<LocalId> = FxHashSet::default();
    let mut external_temps: FxHashSet<TempId> = FxHashSet::default();
    let mut initialized_params: FxHashSet<LocalId> = FxHashSet::default();
    for idx in 0..local_watermark {
        external_locals.insert(LocalId::from_usize(idx));
        initialized_params.insert(LocalId::from_usize(idx));
    }
    for idx in 0..temp_watermark {
        external_temps.insert(TempId::from_usize(idx));
    }
    for &p in &func.params {
        external_temps.insert(p);
    }

    for &(block_id, start, end) in stmt_ranges {
        let Some(block) = func.blocks.get(block_id.as_usize()) else {
            continue;
        };
        let block_start = block.statements.start as usize;
        let block_end = block_start + block.statements.len as usize;
        let clamped_start = start.max(block_start).min(block_end);
        let clamped_end = end.max(clamped_start).min(block_end);
        for idx in clamped_start..clamped_end {
            let Some(stmt) = func.stmts.get(crate::amir::InstrId::from_usize(idx)) else {
                continue;
            };
            check_stmt_purity(
                block_id,
                stmt,
                &func.params,
                symbols,
                callee_is_pure,
                &mut external_locals,
                &mut external_temps,
                &mut initialized_params,
                &mut violations,
            );
        }
        if matches!(block.terminator, AmirTerminator::Suspend { .. }) {
            violations.push(PurityViolation {
                block: block_id,
                kind: PurityViolationKind::CoroutineSuspend,
                detail: "contract expression must not suspend",
            });
        }
    }

    violations
}

/// Checks whether `func` is pure enough to serve as a contract expression.
///
/// The scan is deterministic, bounded, and non-recursive. `callee_is_pure` is
/// supplied by the caller so this module remains decoupled from Salsa and
/// cross-module queries.
#[must_use]
pub fn check_contract_purity(
    func: &AmirFunc,
    symbols: &SymbolTable,
    _interner: &TypeInterner,
    callee_is_pure: &dyn Fn(crate::SymbolId) -> bool,
) -> Vec<PurityViolation> {
    let mut violations = Vec::new();
    let param_count = func.params.len();

    // Track locals/temps that may alias an external parameter or dereferenced
    // address so mutations through them are flagged even after a local copy.
    let mut external_locals: FxHashSet<LocalId> = FxHashSet::default();
    let mut external_temps: FxHashSet<TempId> = FxHashSet::default();
    let mut initialized_params: FxHashSet<LocalId> = FxHashSet::default();
    for idx in 0..param_count {
        external_locals.insert(LocalId::from_usize(idx));
    }
    for &p in &func.params {
        external_temps.insert(p);
    }

    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            check_stmt_purity(
                block.id,
                stmt,
                &func.params,
                symbols,
                callee_is_pure,
                &mut external_locals,
                &mut external_temps,
                &mut initialized_params,
                &mut violations,
            );
        }
        if matches!(block.terminator, AmirTerminator::Suspend { .. }) {
            violations.push(PurityViolation {
                block: block.id,
                kind: PurityViolationKind::CoroutineSuspend,
                detail: "contract expression must not suspend",
            });
        }
    }

    violations
}

#[allow(clippy::too_many_arguments)]
fn check_stmt_purity(
    block_id: BlockId,
    stmt: &AmirStmt,
    func_params: &[TempId],
    symbols: &SymbolTable,
    callee_is_pure: &dyn Fn(crate::SymbolId) -> bool,
    external_locals: &mut FxHashSet<LocalId>,
    external_temps: &mut FxHashSet<TempId>,
    initialized_params: &mut FxHashSet<LocalId>,
    violations: &mut Vec<PurityViolation>,
) {
    let is_external_place = |place: &AmirPlace, ext_locals: &FxHashSet<LocalId>| -> bool {
        ext_locals.contains(&place.local)
            || place
                .projections
                .iter()
                .any(|proj| matches!(proj, AmirProjection::Deref))
    };

    match stmt {
        AmirStmt::ArenaRewind(_) => {
            violations.push(PurityViolation {
                block: block_id,
                kind: PurityViolationKind::TaskArenaAllocation,
                detail: "contract expression must not rewind TaskArena",
            });
        }
        AmirStmt::Free(_) => {
            violations.push(PurityViolation {
                block: block_id,
                kind: PurityViolationKind::HeapAllocation,
                detail: "contract expression must not free heap memory",
            });
        }
        AmirStmt::VectorStoreUnaligned { .. } => {
            violations.push(PurityViolation {
                block: block_id,
                kind: PurityViolationKind::UnsupportedStatement,
                detail: "contract expression must not perform raw vector stores",
            });
        }
        AmirStmt::Assert { .. } | AmirStmt::Assume(_) | AmirStmt::ObserveContractViolation => {}
        AmirStmt::Destroy(_) => {
            violations.push(PurityViolation {
                block: block_id,
                kind: PurityViolationKind::UnsupportedStatement,
                detail: "contract expression must not invoke destructors",
            });
        }
        AmirStmt::Store { lhs, rhs } => {
            // Allow the compiler's own entry-block parameter slot binding
            // (`local[i] = param[i]`), while rejecting any reassignment or
            // projected/deref write to parameter/external storage.
            let is_entry_param_init = block_id == BlockId(0)
                && lhs.projections.is_empty()
                && func_params.get(lhs.local.as_usize()).is_some_and(
                    |&p| matches!(rhs, AmirOperand::Copy(t) | AmirOperand::Move(t) if *t == p),
                )
                && initialized_params.insert(lhs.local);
            if is_entry_param_init {
                return;
            }
            if is_external_place(lhs, external_locals) {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::ParamMutation,
                    detail: "contract expression must not mutate parameters or external memory",
                });
            } else if let AmirOperand::Copy(t) | AmirOperand::Move(t) = rhs
                && external_temps.contains(t)
            {
                external_locals.insert(lhs.local);
            }
        }
        AmirStmt::Call { callee, .. } => match callee {
            AmirOperand::FunctionRef(sym) => {
                let is_foreign = symbols
                    .try_get(*sym)
                    .is_some_and(|def| def.kind == crate::SymbolKind::ExternFunc);
                if is_foreign || !callee_is_pure(*sym) {
                    violations.push(PurityViolation {
                        block: block_id,
                        kind: PurityViolationKind::ForeignOrOpaqueCall,
                        detail: "contract expression calls a foreign or impure function",
                    });
                }
            }
            _ => {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::ForeignOrOpaqueCall,
                    detail: "contract expression must not perform indirect calls",
                });
            }
        },
        AmirStmt::Assign { lhs, rhs } => match rhs {
            AmirRvalue::ArenaAlloc { .. } | AmirRvalue::ArenaCheckpoint => {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::TaskArenaAllocation,
                    detail: "contract expression must not allocate or checkpoint TaskArena",
                });
            }
            AmirRvalue::Alloc(_) => {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::HeapAllocation,
                    detail: "contract expression must not allocate heap memory",
                });
            }
            AmirRvalue::GenInsert { .. }
            | AmirRvalue::GenGet { .. }
            | AmirRvalue::GenSet { .. }
            | AmirRvalue::GenUpsert { .. }
            | AmirRvalue::GenRemove { .. } => {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::GenerationalRefOp,
                    detail: "contract expression must not access opaque GenRef storage",
                });
            }
            AmirRvalue::StaticAddr(_) => {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::GlobalStateAccess,
                    detail: "contract expression must not access mutable global storage",
                });
            }
            AmirRvalue::CoroutineReady { .. }
            | AmirRvalue::Unary {
                op: UnaryOp::Await, ..
            } => {
                violations.push(PurityViolation {
                    block: block_id,
                    kind: PurityViolationKind::CoroutineSuspend,
                    detail: "contract expression must not await or poll coroutines",
                });
            }
            AmirRvalue::BorrowMut(place) => {
                if is_external_place(place, external_locals) {
                    violations.push(PurityViolation {
                        block: block_id,
                        kind: PurityViolationKind::ParamMutation,
                        detail: "contract expression must not take mutable borrow of parameter or external memory",
                    });
                }
                external_temps.insert(*lhs);
            }
            AmirRvalue::Borrow(place) | AmirRvalue::Load(place) => {
                if is_external_place(place, external_locals) {
                    external_temps.insert(*lhs);
                }
            }
            AmirRvalue::Use(AmirOperand::Copy(src) | AmirOperand::Move(src))
                if external_temps.contains(src) =>
            {
                external_temps.insert(*lhs);
            }
            _ => {}
        },
        AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) | AmirStmt::Nop => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirLocal, AmirStmtTable, AmirTemp, GenArenaDomain,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::ops::BinaryOp;
    use crate::types::{ArType, Primitive};

    fn mk_func(
        stmts_list: Vec<AmirStmt>,
        term: AmirTerminator,
        params: Vec<TempId>,
        locals: Vec<AmirLocal>,
        temps: Vec<AmirTemp>,
    ) -> AmirFunc {
        let mut stmts = AmirStmtTable::default();
        let count = stmts_list.len();
        for s in stmts_list {
            stmts.push(s);
        }
        let blocks = vec![AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(0, count),
            terminator: term,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: TypeInterner::new().intern(ArType::Primitive(Primitive::Int)),
            receiver: None,
            params,
            locals,
            temps,
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        }
    }

    fn mk_temp(id: u32, ty: crate::types::TypeId) -> AmirTemp {
        AmirTemp {
            id: TempId(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    #[test]
    fn accepts_pure_arithmetic() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let func = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId(1)),
                    right: AmirOperand::Constant(AmirConstant::Bool(false)),
                },
            }],
            AmirTerminator::Return,
            vec![TempId(1)],
            vec![],
            vec![mk_temp(0, int_ty), mk_temp(1, int_ty)],
        );
        let symbols = SymbolTable::new(0);
        assert!(check_contract_purity(&func, &symbols, &interner, &|_| true).is_empty());
    }

    #[test]
    fn rejects_task_arena_allocation() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let func = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::ArenaAlloc {
                    size: 16,
                    align: 8,
                    payload_ty: int_ty,
                },
            }],
            AmirTerminator::Return,
            vec![],
            vec![],
            vec![mk_temp(0, int_ty)],
        );
        let symbols = SymbolTable::new(0);
        let violations = check_contract_purity(&func, &symbols, &interner, &|_| true);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].kind, PurityViolationKind::TaskArenaAllocation);
    }

    #[test]
    fn rejects_param_mutation() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let mut_ref_ty = interner.intern(ArType::RefMut(int_ty));
        let func = mk_func(
            vec![AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId(0),
                    projections: smallvec::smallvec![AmirProjection::Deref],
                },
                rhs: AmirOperand::Constant(AmirConstant::Nil),
            }],
            AmirTerminator::Return,
            vec![TempId(1)],
            vec![AmirLocal {
                id: LocalId(0),
                ty: mut_ref_ty,
                is_memory: true,
                symbol: None,
                span: crate::Span::new(0, 0, 0),
                use_span: None,
            }],
            vec![mk_temp(0, int_ty), mk_temp(1, mut_ref_ty)],
        );
        let symbols = SymbolTable::new(0);
        let violations = check_contract_purity(&func, &symbols, &interner, &|_| true);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].kind, PurityViolationKind::ParamMutation);
    }

    #[test]
    fn rejects_genref_op() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let gen_ty = interner.intern(ArType::GenRef);
        let func = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::GenGet {
                    gen_ref: AmirOperand::Copy(TempId(1)),
                    payload_ty: int_ty,
                    arena: GenArenaDomain::CompilerManaged,
                    origin: crate::Span::new(0, 0, 0),
                },
            }],
            AmirTerminator::Return,
            vec![TempId(1)],
            vec![],
            vec![mk_temp(0, int_ty), mk_temp(1, gen_ty)],
        );
        let symbols = SymbolTable::new(0);
        let violations = check_contract_purity(&func, &symbols, &interner, &|_| true);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].kind, PurityViolationKind::GenerationalRefOp);
    }

    #[test]
    fn rejects_suspend_terminator() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let func = mk_func(
            vec![],
            AmirTerminator::Suspend {
                future: AmirOperand::Constant(AmirConstant::Nil),
                resume: BlockId(0),
                args: vec![],
            },
            vec![],
            vec![],
            vec![mk_temp(0, int_ty)],
        );
        let symbols = SymbolTable::new(0);
        let violations = check_contract_purity(&func, &symbols, &interner, &|_| true);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].kind, PurityViolationKind::CoroutineSuspend);
    }

    #[test]
    fn purity_violation_converts_to_v006_diagnostic() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let func = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::ArenaAlloc {
                    size: 16,
                    align: 8,
                    payload_ty: int_ty,
                },
            }],
            AmirTerminator::Return,
            vec![],
            vec![],
            vec![mk_temp(0, int_ty)],
        );
        let symbols = SymbolTable::new(0);
        let span = crate::Span::new(0, 4, 12);
        let diags = check_contract_purity_diagnostics(&func, &symbols, &interner, &|_| true, span);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code, crate::DiagCode::V006ImpureContractExpression);
        assert_eq!(diags[0].span, span);
        assert!(diags[0].message.contains("TaskArena"));
        assert!(!diags[0].hints.is_empty());
    }
}
