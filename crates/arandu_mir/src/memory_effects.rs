//! Memory effect summaries for AMIR calls and statements (`OPT.3`).
//!
//! Classifies intrinsics, calls, generational arena accesses, and stores using
//! arbitrary-length argument masks (no 32-argument cap) and conservative
//! `Unknown` defaults when interprocedural contracts are absent.

use smallvec::SmallVec;

use crate::SymbolTable;
use crate::alias_analysis::{AliasResult, PlaceAliasAnalysis};
use crate::amir::{AmirOperand, AmirPlace, AmirProjection, AmirRvalue, AmirStmt};
use arandu_middle::intrinsics::{AtomicOp, IntrinsicKind};

/// Abstract read/write access kind to memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModRef {
    None,
    Ref,
    Mod,
    ModRef,
}

impl ModRef {
    #[must_use]
    pub const fn reads(self) -> bool {
        matches!(self, Self::Ref | Self::ModRef)
    }

    #[must_use]
    pub const fn writes(self) -> bool {
        matches!(self, Self::Mod | Self::ModRef)
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, x) | (x, Self::None) => x,
            (Self::Ref, Self::Ref) => Self::Ref,
            (Self::Mod, Self::Mod) => Self::Mod,
            _ => Self::ModRef,
        }
    }
}

/// Memory and observable side-effect summary for a statement or call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEffects {
    /// Effect on non-local / global / heap / escaped memory.
    pub global: ModRef,
    /// Per-argument effect summary sized dynamically to the call's arity.
    pub arg_effects: SmallVec<[ModRef; 4]>,
    pub may_trap: bool,
    pub may_diverge: bool,
    pub allocates: bool,
    pub frees: bool,
    pub touches_gen_arena: bool,
}

impl MemoryEffects {
    /// Completely pure effect (reads/writes nothing, cannot trap or diverge).
    #[must_use]
    pub fn pure(argc: usize) -> Self {
        Self {
            global: ModRef::None,
            arg_effects: smallvec::smallvec![ModRef::None; argc],
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        }
    }

    /// Conservative summary for opaque external, indirect, or unanalyzed calls.
    #[must_use]
    pub fn unknown(argc: usize) -> Self {
        Self {
            global: ModRef::ModRef,
            arg_effects: smallvec::smallvec![ModRef::ModRef; argc],
            may_trap: true,
            may_diverge: true,
            allocates: true,
            frees: true,
            touches_gen_arena: true,
        }
    }
}

/// Classifies the memory effects of a call target with `argc` arguments.
#[must_use]
pub fn classify_call(
    callee: &AmirOperand,
    argc: usize,
    symbols: Option<&SymbolTable>,
) -> MemoryEffects {
    classify_call_with_summaries(callee, argc, symbols, None)
}

/// Classifies the memory effects of a call target, refining user calls when
/// verified interprocedural alias/memory summaries are available.
#[must_use]
pub fn classify_call_with_summaries(
    callee: &AmirOperand,
    argc: usize,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> MemoryEffects {
    if let (AmirOperand::FunctionRef(sym), Some(summaries)) = (callee, summaries)
        && let Some(meta) = summaries.for_func(*sym)
    {
        let attrs = &meta.memory_attrs;
        if attrs.read_none {
            return MemoryEffects::pure(argc);
        }
        if attrs.arg_mem_read_only {
            return MemoryEffects {
                global: ModRef::None,
                arg_effects: smallvec::smallvec![ModRef::Ref; argc],
                may_trap: false,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            };
        }
        if attrs.read_only {
            return MemoryEffects {
                global: ModRef::Ref,
                arg_effects: smallvec::smallvec![ModRef::Ref; argc],
                may_trap: false,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            };
        }
        if attrs.arg_mem_read_write {
            return MemoryEffects {
                global: ModRef::None,
                arg_effects: smallvec::smallvec![ModRef::ModRef; argc],
                may_trap: true,
                may_diverge: true,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            };
        }
    }
    let (AmirOperand::FunctionRef(sym), Some(symbols)) = (callee, symbols) else {
        return MemoryEffects::unknown(argc);
    };
    let Some(def) = symbols.try_get(*sym) else {
        return MemoryEffects::unknown(argc);
    };
    if def.kind != crate::SymbolKind::ExternFunc {
        // Without a verified interprocedural summary, user calls stay conservatively Unknown.
        return MemoryEffects::unknown(argc);
    }
    let Some(intrinsic) = IntrinsicKind::from_declared_name(&def.name, def.lang_item) else {
        return MemoryEffects::unknown(argc);
    };

    if intrinsic.is_removable_when_unused() {
        return MemoryEffects::pure(argc);
    }

    match intrinsic {
        IntrinsicKind::SpinLoopHint => MemoryEffects {
            global: ModRef::None,
            arg_effects: smallvec::smallvec![ModRef::None; argc],
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        IntrinsicKind::BlackBox => {
            // Prevents dead-code elimination without mutating external memory.
            MemoryEffects {
                global: ModRef::Ref,
                arg_effects: smallvec::smallvec![ModRef::Ref; argc],
                may_trap: false,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            }
        }
        IntrinsicKind::PtrRead => {
            let mut arg_effects = smallvec::smallvec![ModRef::None; argc];
            if let Some(first) = arg_effects.first_mut() {
                *first = ModRef::Ref;
            }
            MemoryEffects {
                global: ModRef::Ref,
                arg_effects,
                may_trap: true,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            }
        }
        IntrinsicKind::PtrWrite | IntrinsicKind::WriteBytes => {
            let mut arg_effects = smallvec::smallvec![ModRef::None; argc];
            if let Some(first) = arg_effects.first_mut() {
                *first = ModRef::Mod;
            }
            MemoryEffects {
                global: ModRef::Mod,
                arg_effects,
                may_trap: true,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            }
        }
        IntrinsicKind::CopyNonOverlapping => {
            let mut arg_effects = smallvec::smallvec![ModRef::None; argc];
            if let Some(dst) = arg_effects.first_mut() {
                *dst = ModRef::Mod;
            }
            if let Some(src) = arg_effects.get_mut(1) {
                *src = ModRef::Ref;
            }
            MemoryEffects {
                global: ModRef::ModRef,
                arg_effects,
                may_trap: true,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            }
        }
        IntrinsicKind::AddressOf | IntrinsicKind::Forget => MemoryEffects::pure(argc),
        IntrinsicKind::Atomic(op, _, _) => {
            let ptr_effect = match op {
                AtomicOp::Load => ModRef::Ref,
                AtomicOp::Store => ModRef::Mod,
                AtomicOp::Swap
                | AtomicOp::Add
                | AtomicOp::Sub
                | AtomicOp::And
                | AtomicOp::Or
                | AtomicOp::Xor
                | AtomicOp::CompareExchange => ModRef::ModRef,
            };
            let mut arg_effects = smallvec::smallvec![ModRef::None; argc];
            if let Some(first) = arg_effects.first_mut() {
                *first = ptr_effect;
            }
            MemoryEffects {
                global: ptr_effect,
                arg_effects,
                may_trap: false,
                may_diverge: false,
                allocates: false,
                frees: false,
                touches_gen_arena: false,
            }
        }
        IntrinsicKind::AtomicFence(_) | IntrinsicKind::AtomicCompilerFence(_) => MemoryEffects {
            global: ModRef::ModRef,
            arg_effects: smallvec::smallvec![ModRef::None; argc],
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        IntrinsicKind::Abort | IntrinsicKind::AbortWithMessage => MemoryEffects {
            global: ModRef::ModRef,
            arg_effects: smallvec::smallvec![ModRef::Ref; argc],
            may_trap: true,
            may_diverge: true,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        IntrinsicKind::SliceFromRaw
        | IntrinsicKind::SliceSubslice
        | IntrinsicKind::StrSubslice
        | IntrinsicKind::StrView => MemoryEffects {
            global: ModRef::Ref,
            arg_effects: smallvec::smallvec![ModRef::Ref; argc],
            may_trap: true,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        IntrinsicKind::DropInPlace => MemoryEffects::unknown(argc),
        // Remaining removable intrinsics already handled above; keep exhaustive check explicit.
        _ => MemoryEffects::unknown(argc),
    }
}

/// Summarizes the coarse memory effects of a single [`AmirStmt`].
#[must_use]
pub fn stmt_memory_effects(stmt: &AmirStmt, symbols: Option<&SymbolTable>) -> MemoryEffects {
    stmt_memory_effects_with_summaries(stmt, symbols, None)
}

/// Summarizes the coarse memory effects of a single [`AmirStmt`], using
/// interprocedural summaries for direct user calls when supplied.
#[must_use]
pub fn stmt_memory_effects_with_summaries(
    stmt: &AmirStmt,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> MemoryEffects {
    match stmt {
        AmirStmt::Nop
        | AmirStmt::Assume(_)
        | AmirStmt::StorageLive(_)
        | AmirStmt::StorageDead(_) => MemoryEffects::pure(0),
        AmirStmt::Assert { .. } | AmirStmt::ObserveContractViolation => MemoryEffects {
            global: ModRef::ModRef,
            arg_effects: SmallVec::new(),
            may_trap: true,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        AmirStmt::Store { .. } | AmirStmt::VectorStoreUnaligned { .. } => MemoryEffects {
            global: ModRef::Mod,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        AmirStmt::Free(_) => MemoryEffects {
            global: ModRef::ModRef,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: true,
            touches_gen_arena: false,
        },
        AmirStmt::ArenaRewind(_) => MemoryEffects {
            global: ModRef::Mod,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: true,
            touches_gen_arena: false,
        },
        AmirStmt::Destroy(_) => MemoryEffects::unknown(0),
        AmirStmt::Call { callee, args, .. } => {
            classify_call_with_summaries(callee, args.len(), symbols, summaries)
        }
        AmirStmt::Assign { rhs, .. } => rvalue_memory_effects(rhs),
    }
}

fn rvalue_memory_effects(rhs: &AmirRvalue) -> MemoryEffects {
    match rhs {
        AmirRvalue::Load(_) | AmirRvalue::VectorLoadUnaligned { .. } => MemoryEffects {
            global: ModRef::Ref,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        AmirRvalue::Alloc(_) => MemoryEffects {
            global: ModRef::ModRef,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: true,
            frees: false,
            touches_gen_arena: false,
        },
        AmirRvalue::ArenaAlloc { .. } => MemoryEffects {
            global: ModRef::Mod,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: true,
            frees: false,
            touches_gen_arena: true,
        },
        AmirRvalue::GenInsert { .. } => MemoryEffects {
            global: ModRef::Mod,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: true,
            frees: false,
            touches_gen_arena: true,
        },
        AmirRvalue::GenGet { .. } => MemoryEffects {
            global: ModRef::Ref,
            arg_effects: SmallVec::new(),
            may_trap: true,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: true,
        },
        AmirRvalue::GenSet { .. } | AmirRvalue::GenUpsert { .. } | AmirRvalue::GenRemove { .. } => {
            MemoryEffects {
                global: ModRef::ModRef,
                arg_effects: SmallVec::new(),
                may_trap: true,
                may_diverge: false,
                allocates: true,
                frees: matches!(rhs, AmirRvalue::GenRemove { .. }),
                touches_gen_arena: true,
            }
        }
        AmirRvalue::BlackBox { .. } => MemoryEffects {
            global: ModRef::Ref,
            arg_effects: SmallVec::new(),
            may_trap: false,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        AmirRvalue::IndexAccess { in_bounds, .. } => MemoryEffects {
            global: ModRef::Ref,
            arg_effects: SmallVec::new(),
            may_trap: !*in_bounds,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        AmirRvalue::Binary {
            op:
                crate::ops::BinaryOp::Div
                | crate::ops::BinaryOp::Mod
                | crate::ops::BinaryOp::ShiftLeft
                | crate::ops::BinaryOp::ShiftRight,
            ..
        } => MemoryEffects {
            global: ModRef::None,
            arg_effects: SmallVec::new(),
            may_trap: true,
            may_diverge: false,
            allocates: false,
            frees: false,
            touches_gen_arena: false,
        },
        _ => MemoryEffects::pure(0),
    }
}

/// Computes whether `stmt` may read (`Ref`), write (`Mod`), both (`ModRef`), or
/// leave `place` untouched (`None`), combining [`PlaceAliasAnalysis`] with
/// [`MemoryEffects`].
#[must_use]
pub fn stmt_mod_ref_place(
    stmt: &AmirStmt,
    place: &AmirPlace,
    alias: &PlaceAliasAnalysis,
    symbols: Option<&SymbolTable>,
) -> ModRef {
    stmt_mod_ref_place_with_summaries(stmt, place, alias, symbols, None)
}

/// Like [`stmt_mod_ref_place`], refining direct user calls via `summaries`.
#[must_use]
pub fn stmt_mod_ref_place_with_summaries(
    stmt: &AmirStmt,
    place: &AmirPlace,
    alias: &PlaceAliasAnalysis,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> ModRef {
    let place_is_non_escaped_local =
        !place_has_deref(place) && !alias.is_address_taken(place.local);

    match stmt {
        AmirStmt::Nop | AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) => ModRef::None,
        AmirStmt::Store { lhs, .. } => match alias.alias_places(lhs, place) {
            AliasResult::NoAlias => ModRef::None,
            AliasResult::MustAlias | AliasResult::MayAlias => ModRef::Mod,
        },
        AmirStmt::Assign { rhs, .. } => match rhs {
            AmirRvalue::Load(src) => match alias.alias_places(src, place) {
                AliasResult::NoAlias => ModRef::None,
                AliasResult::MustAlias | AliasResult::MayAlias => ModRef::Ref,
            },
            AmirRvalue::VectorLoadUnaligned { .. } => {
                if place_is_non_escaped_local {
                    ModRef::None
                } else {
                    ModRef::Ref
                }
            }
            AmirRvalue::GenInsert { .. } => ModRef::None,
            AmirRvalue::GenGet { .. } => {
                if place_is_non_escaped_local {
                    ModRef::None
                } else {
                    ModRef::Ref
                }
            }
            AmirRvalue::GenSet { .. }
            | AmirRvalue::GenUpsert { .. }
            | AmirRvalue::GenRemove { .. } => {
                if place_is_non_escaped_local {
                    ModRef::None
                } else {
                    ModRef::ModRef
                }
            }
            _ => ModRef::None,
        },
        AmirStmt::Destroy(target) => {
            let aliased = alias.alias_places(target, place) != AliasResult::NoAlias;
            if aliased {
                ModRef::ModRef
            } else if place_is_non_escaped_local {
                // Destructor of another object cannot observe a non-address-taken stack local.
                ModRef::None
            } else {
                // Destructor may execute arbitrary code touching escaped/heap places.
                ModRef::ModRef
            }
        }
        AmirStmt::Free(_) | AmirStmt::ArenaRewind(_) | AmirStmt::VectorStoreUnaligned { .. } => {
            if place_is_non_escaped_local {
                ModRef::None
            } else {
                ModRef::ModRef
            }
        }
        AmirStmt::Assert { .. } | AmirStmt::Assume(_) | AmirStmt::ObserveContractViolation => {
            ModRef::None
        }
        AmirStmt::Call { callee, args, .. } => {
            let effects = classify_call_with_summaries(callee, args.len(), symbols, summaries);
            let any_arg_effect = effects
                .arg_effects
                .iter()
                .fold(ModRef::None, |acc, &e| acc.union(e));
            let overall = effects.global.union(any_arg_effect);
            if overall == ModRef::None {
                return ModRef::None;
            }
            // A call cannot observe or mutate a stack local whose address never escaped
            // into any borrow or pointer.
            if place_is_non_escaped_local {
                ModRef::None
            } else {
                overall
            }
        }
    }
}

fn place_has_deref(place: &AmirPlace) -> bool {
    place
        .projections
        .iter()
        .any(|p| matches!(p, AmirProjection::Deref))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirLocal, AmirStmtTable, AmirTemp, BlockId,
        LocalId, TempId,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::{ArType, Primitive, TypeInterner};
    use crate::{Span, SymbolKind};
    use arandu_middle::symbol_table::LangItem;
    use smallvec::smallvec;

    fn place(local: usize) -> AmirPlace {
        AmirPlace {
            local: LocalId::from_usize(local),
            projections: smallvec![],
        }
    }

    fn deref_place(local: usize) -> AmirPlace {
        AmirPlace {
            local: LocalId::from_usize(local),
            projections: smallvec![AmirProjection::Deref],
        }
    }

    #[test]
    fn pure_and_atomic_intrinsics_and_wide_arg_masks() {
        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let span = Span::new(0, 0, 0);

        let sqrt_sym = symbols
            .define(root, "sqrt64", SymbolKind::ExternFunc, span)
            .unwrap();
        symbols.set_lang_item(sqrt_sym, LangItem::CompilerIntrinsic);

        let atomic_load = symbols
            .define(root, "atomicLoadSeqCst64", SymbolKind::ExternFunc, span)
            .unwrap();
        symbols.set_lang_item(atomic_load, LangItem::AtomicIntrinsic);

        let opaque = symbols
            .define(root, "user_opaque", SymbolKind::Func, span)
            .unwrap();

        // > 32 arguments: ensure arg_effects sizes dynamically with no silent 32-bit cap.
        let eff_pure = classify_call(&AmirOperand::FunctionRef(sqrt_sym), 40, Some(&symbols));
        assert_eq!(eff_pure.global, ModRef::None);
        assert_eq!(eff_pure.arg_effects.len(), 40);
        assert!(eff_pure.arg_effects.iter().all(|&m| m == ModRef::None));
        assert!(!eff_pure.may_trap);

        let eff_atomic = classify_call(&AmirOperand::FunctionRef(atomic_load), 1, Some(&symbols));
        assert_eq!(eff_atomic.global, ModRef::Ref);
        assert_eq!(eff_atomic.arg_effects.as_slice(), &[ModRef::Ref]);
        assert!(!eff_atomic.may_diverge);

        let eff_opaque = classify_call(&AmirOperand::FunctionRef(opaque), 40, Some(&symbols));
        assert_eq!(eff_opaque.global, ModRef::ModRef);
        assert_eq!(eff_opaque.arg_effects.len(), 40);
        assert!(eff_opaque.arg_effects.iter().all(|&m| m == ModRef::ModRef));
        assert!(eff_opaque.may_trap);
    }

    #[test]
    fn non_address_taken_local_is_immune_to_opaque_call_and_indirect_ops() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let mut symbols = SymbolTable::new(0);
        let opaque = symbols
            .define(
                symbols.global_scope(),
                "opaque_ext",
                SymbolKind::Func,
                Span::new(0, 0, 0),
            )
            .unwrap();

        let call = AmirStmt::Call {
            lhs: None,
            callee: AmirOperand::FunctionRef(opaque),
            args: smallvec![],
            return_borrow: None,
        };
        let free = AmirStmt::Free(AmirOperand::Constant(AmirConstant::Nil));

        // local 0 = non-escaped; local 1 = borrowed (&mut x); local 2 = pointer param
        let mut stmts = AmirStmtTable::new();
        let mut range = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::BorrowMut(place(1)),
        });
        crate::amir::program::extend_block_range(&mut range, s0);
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: range,
            params: DenseRange::empty(),
            terminator: crate::amir::AmirTerminator::Return,
        }];
        let func = AmirFunc {
            symbol: zero_symbol(),
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: (0..3)
                .map(|i| AmirLocal {
                    id: LocalId::from_usize(i),
                    symbol: None,
                    ty: int_ty,
                    is_memory: false,
                    span: Span::new(0, 0, 0),
                    use_span: None,
                })
                .collect(),
            temps: vec![AmirTemp {
                id: TempId::from_usize(0),
                ty: int_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            }],
            block_params: Vec::new(),
            stmts,
            cfg: compute_cfg_edges(&blocks),
            blocks,
        };
        let aa = PlaceAliasAnalysis::analyze(&func);

        // Non-escaped local 0 is untouched by calls and frees.
        assert_eq!(
            stmt_mod_ref_place(&call, &place(0), &aa, Some(&symbols)),
            ModRef::None
        );
        assert_eq!(
            stmt_mod_ref_place(&free, &place(0), &aa, Some(&symbols)),
            ModRef::None
        );

        // Borrowed local 1 and deref local 2 stay conservatively ModRef on opaque calls.
        assert_eq!(
            stmt_mod_ref_place(&call, &place(1), &aa, Some(&symbols)),
            ModRef::ModRef
        );
        assert_eq!(
            stmt_mod_ref_place(&call, &deref_place(2), &aa, Some(&symbols)),
            ModRef::ModRef
        );
    }

    #[test]
    fn classify_call_refines_user_calls_with_alias_summaries() {
        use arandu_middle::alias_metadata::{
            FuncAliasMetadata, FuncMemoryAttrs, ProgramAliasMetadata,
        };
        let s_pure = crate::SymbolId::new(1, 1);
        let s_arg_ro = crate::SymbolId::new(1, 2);
        let s_ro = crate::SymbolId::new(1, 3);
        let s_arg_rw = crate::SymbolId::new(1, 4);

        let mut summaries = ProgramAliasMetadata::default();
        summaries.funcs.insert(
            s_pure,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    read_none: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        summaries.funcs.insert(
            s_arg_ro,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    arg_mem_read_only: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        summaries.funcs.insert(
            s_ro,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    read_only: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        summaries.funcs.insert(
            s_arg_rw,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    arg_mem_read_write: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );

        let pure = classify_call_with_summaries(
            &AmirOperand::FunctionRef(s_pure),
            2,
            None,
            Some(&summaries),
        );
        assert_eq!(pure, MemoryEffects::pure(2));

        let arg_ro = classify_call_with_summaries(
            &AmirOperand::FunctionRef(s_arg_ro),
            2,
            None,
            Some(&summaries),
        );
        assert_eq!(arg_ro.global, ModRef::None);
        assert_eq!(arg_ro.arg_effects.as_slice(), &[ModRef::Ref, ModRef::Ref]);
        assert!(!arg_ro.may_trap && !arg_ro.may_diverge);

        let ro = classify_call_with_summaries(
            &AmirOperand::FunctionRef(s_ro),
            1,
            None,
            Some(&summaries),
        );
        assert_eq!(ro.global, ModRef::Ref);
        assert_eq!(ro.arg_effects.as_slice(), &[ModRef::Ref]);
        assert!(!ro.may_trap && !ro.may_diverge);

        let arg_rw = classify_call_with_summaries(
            &AmirOperand::FunctionRef(s_arg_rw),
            2,
            None,
            Some(&summaries),
        );
        assert_eq!(arg_rw.global, ModRef::None);
        assert_eq!(
            arg_rw.arg_effects.as_slice(),
            &[ModRef::ModRef, ModRef::ModRef]
        );
        assert!(arg_rw.may_trap && arg_rw.may_diverge);
    }

    fn zero_symbol() -> crate::SymbolId {
        crate::SymbolId::new(0, 0)
    }
}
