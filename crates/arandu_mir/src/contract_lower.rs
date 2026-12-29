//! Layer 0 runtime contract lowering pass (RFC 0044 / Wave 3 Slice B2).
//!
//! Lowers [`AmirStmt::Assert`] and [`AmirStmt::Assume`] according to the
//! explicit [`ContractMode`]. Unproven contracts are **never** lowered to
//! `Assume` / `Unreachable` (UB): `Ignore` neutrally replaces them with `Nop`.

use arandu_middle::ContractMode;
use arandu_middle::Span;
use arandu_middle::amir::{AmirBasicBlock, AmirFunc, AmirStmt, AmirTerminator, BlockId, TrapKind};
use arandu_middle::layout::DenseRange;

/// Lower all `Assert` and `Assume` statements in `func` according to `mode`.
/// Returns `true` if any block or statement was modified.
pub fn lower_contracts(func: &mut AmirFunc, mode: ContractMode) -> bool {
    let mut dummy_spans = Vec::new();
    lower_contracts_inner(func, None, &mut dummy_spans, mode)
}

/// Same as [`lower_contracts`], keeping `block_spans` aligned 1:1 with
/// `func.blocks` so debug block metadata remains accurate after splits.
pub fn lower_contracts_with_spans(
    func: &mut AmirFunc,
    block_spans: &mut Vec<Span>,
    mode: ContractMode,
) -> bool {
    lower_contracts_inner(func, Some(block_spans), &mut Vec::new(), mode)
}

fn lower_contracts_inner(
    func: &mut AmirFunc,
    mut block_spans: Option<&mut Vec<Span>>,
    _unused: &mut Vec<Span>,
    mode: ContractMode,
) -> bool {
    let mut changed = false;
    let mut split_any = false;
    let mut idx = 0usize;

    while idx < func.blocks.len() {
        let range = func.blocks[idx].statements;
        let ids: Vec<_> = func.block_stmt_ids(BlockId::from_usize(idx)).collect();
        let mut split_pos = None;

        for (offset, &instr_id) in ids.iter().enumerate() {
            match func.stmts.get(instr_id) {
                Some(AmirStmt::Assume(_)) => {
                    if let Some(slot) = func.stmts.get_mut(instr_id) {
                        *slot = AmirStmt::Nop;
                        changed = true;
                    }
                }
                Some(AmirStmt::Assert { condition, trap }) => {
                    if mode == ContractMode::Ignore {
                        if let Some(slot) = func.stmts.get_mut(instr_id) {
                            *slot = AmirStmt::Nop;
                            changed = true;
                        }
                    } else {
                        split_pos = Some((offset, instr_id, *condition, *trap));
                        break;
                    }
                }
                _ => {}
            }
        }

        if let Some((offset, assert_id, condition, trap)) = split_pos {
            changed = true;
            split_any = true;

            let origin_span = block_spans
                .as_deref()
                .and_then(|spans| spans.get(idx).copied())
                .unwrap_or_else(|| Span::new(0, 0, 0));

            // Replace the Assert slot with Nop; it sits at the end of the prefix.
            if let Some(slot) = func.stmts.get_mut(assert_id) {
                *slot = AmirStmt::Nop;
            }

            let orig_start = range.start_usize();
            let orig_terminator = std::mem::replace(
                &mut func.blocks[idx].terminator,
                AmirTerminator::Unreachable,
            );

            // Prefix keeps statements strictly before `offset`.
            func.blocks[idx].statements = DenseRange::new(orig_start, offset);

            // Tail block receives statements strictly after `offset` and the original terminator.
            let tail_start = orig_start + offset + 1;
            let tail_len = range.len_usize().saturating_sub(offset + 1);
            let bb_cont = BlockId::from_usize(func.blocks.len());
            func.blocks.push(AmirBasicBlock {
                id: bb_cont,
                params: DenseRange::empty(),
                statements: DenseRange::new(tail_start, tail_len),
                terminator: orig_terminator,
            });
            if let Some(spans) = block_spans.as_deref_mut() {
                spans.push(origin_span);
            }

            // Failure block executes the mode-specific action.
            let bb_fail = BlockId::from_usize(func.blocks.len());
            let (fail_stmts, fail_term) = match mode {
                ContractMode::Enforce => (DenseRange::empty(), AmirTerminator::Trap(trap)),
                ContractMode::QuickEnforce => (
                    DenseRange::empty(),
                    AmirTerminator::Trap(TrapKind::ContractViolationQuick),
                ),
                ContractMode::Observe => {
                    let obs_id = func.stmts.push(AmirStmt::ObserveContractViolation);
                    (
                        DenseRange::new(obs_id.as_usize(), 1),
                        AmirTerminator::Goto {
                            target: bb_cont,
                            args: Vec::new(),
                        },
                    )
                }
                ContractMode::Ignore => unreachable!("Ignore mode never splits"),
            };
            func.blocks.push(AmirBasicBlock {
                id: bb_fail,
                params: DenseRange::empty(),
                statements: fail_stmts,
                terminator: fail_term,
            });
            if let Some(spans) = block_spans.as_deref_mut() {
                spans.push(origin_span);
            }

            func.blocks[idx].terminator = AmirTerminator::Branch {
                condition,
                if_true: bb_cont,
                true_args: Vec::new(),
                if_false: bb_fail,
                false_args: Vec::new(),
            };
        }

        idx += 1;
    }

    if split_any {
        func.cfg = arandu_middle::cfg::compute_cfg_edges(&func.blocks);
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use arandu_middle::amir::{AmirOperand, AmirStmtTable, AmirTemp, TempId};
    use arandu_middle::types::{ArType, Primitive, TypeInterner};
    use arandu_middle::{SymbolId, SymbolTable};

    fn make_func(stmts_in: Vec<AmirStmt>) -> (AmirFunc, SymbolTable, TypeInterner) {
        let interner = TypeInterner::new();
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let void_ty = interner.intern(ArType::Void);
        let mut symbols = SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(
                scope,
                "f",
                arandu_middle::SymbolKind::Func,
                Span::new(0, 0, 1),
            )
            .unwrap();

        let mut stmts = AmirStmtTable::new();
        for s in stmts_in {
            stmts.push(s);
        }
        let len = stmts.len();
        let temps = vec![
            AmirTemp {
                id: TempId(0),
                ty: void_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            },
            AmirTemp {
                id: TempId(1),
                ty: bool_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            },
        ];
        let func = AmirFunc {
            symbol: sym,
            return_type: void_ty,
            receiver: None,
            params: vec![TempId(1)],
            locals: Vec::new(),
            temps,
            blocks: vec![AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::new(0, len),
                terminator: AmirTerminator::Return,
            }],
            block_params: Vec::new(),
            stmts,
            cfg: arandu_middle::cfg::ControlFlowGraph::default(),
        };
        (func, symbols, interner)
    }

    #[test]
    fn enforce_splits_and_traps_with_contract_violation() {
        let (mut func, symbols, interner) = make_func(vec![
            AmirStmt::Assume(AmirOperand::Copy(TempId(1))),
            AmirStmt::Assert {
                condition: AmirOperand::Copy(TempId(1)),
                trap: TrapKind::ContractViolation,
            },
        ]);
        let mut spans = vec![Span::new(0, 1, 2)];
        assert!(lower_contracts_with_spans(
            &mut func,
            &mut spans,
            ContractMode::Enforce
        ));
        assert_eq!(func.blocks.len(), 3);
        assert_eq!(spans.len(), func.blocks.len());
        assert!(matches!(
            func.blocks[2].terminator,
            AmirTerminator::Trap(TrapKind::ContractViolation)
        ));
        assert!(crate::verify::verify_ssa(&func).is_ok());
        assert!(
            arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner).is_empty()
        );
    }

    #[test]
    fn quick_enforce_traps_without_message() {
        let (mut func, symbols, interner) = make_func(vec![AmirStmt::Assert {
            condition: AmirOperand::Copy(TempId(1)),
            trap: TrapKind::ContractViolation,
        }]);
        assert!(lower_contracts(&mut func, ContractMode::QuickEnforce));
        assert!(matches!(
            func.blocks[2].terminator,
            AmirTerminator::Trap(TrapKind::ContractViolationQuick)
        ));
        assert!(crate::verify::verify_ssa(&func).is_ok());
        assert!(
            arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner).is_empty()
        );
    }

    #[test]
    fn observe_emits_observation_and_continues() {
        let (mut func, symbols, interner) = make_func(vec![AmirStmt::Assert {
            condition: AmirOperand::Copy(TempId(1)),
            trap: TrapKind::ContractViolation,
        }]);
        assert!(lower_contracts(&mut func, ContractMode::Observe));
        assert_eq!(func.blocks.len(), 3);
        assert!(matches!(
            func.blocks[2].terminator,
            AmirTerminator::Goto { target, .. } if target == BlockId::from_usize(1)
        ));
        assert!(
            func.block_stmts(BlockId::from_usize(2))
                .any(|s| matches!(s, AmirStmt::ObserveContractViolation))
        );
        assert!(crate::verify::verify_ssa(&func).is_ok());
        assert!(
            arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner).is_empty()
        );
    }

    #[test]
    fn ignore_erases_assert_and_assume_to_nop_without_ub() {
        let (mut func, symbols, interner) = make_func(vec![
            AmirStmt::Assume(AmirOperand::Copy(TempId(1))),
            AmirStmt::Assert {
                condition: AmirOperand::Copy(TempId(1)),
                trap: TrapKind::ContractViolation,
            },
        ]);
        assert!(lower_contracts(&mut func, ContractMode::Ignore));
        assert_eq!(func.blocks.len(), 1);
        assert!(
            func.block_stmts(BlockId::from_usize(0))
                .all(|s| matches!(s, AmirStmt::Nop))
        );
        assert!(matches!(func.blocks[0].terminator, AmirTerminator::Return));
        assert!(crate::verify::verify_ssa(&func).is_ok());
        assert!(
            arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner).is_empty()
        );
    }

    #[test]
    fn multiple_asserts_in_single_block_split_sequentially() {
        let (mut func, symbols, interner) = make_func(vec![
            AmirStmt::Assert {
                condition: AmirOperand::Copy(TempId(1)),
                trap: TrapKind::ContractViolation,
            },
            AmirStmt::Assert {
                condition: AmirOperand::Copy(TempId(1)),
                trap: TrapKind::ContractViolation,
            },
        ]);
        assert!(lower_contracts(&mut func, ContractMode::Enforce));
        assert_eq!(func.blocks.len(), 5);
        assert!(
            func.stmts
                .payloads
                .iter()
                .all(|s| !matches!(s, AmirStmt::Assert { .. } | AmirStmt::Assume(_)))
        );
        assert!(crate::verify::verify_ssa(&func).is_ok());
        assert!(
            arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner).is_empty()
        );
        let _ = SymbolId::new(0, 0);
    }
}
