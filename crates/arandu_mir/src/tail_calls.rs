//! Self-tail recursion elimination for destructor-free, suspend-free functions.
//!
//! Supports scalar and non-scalar aggregate/enum/option types when no pending
//! `Destroy`/`Free`/`ArenaRewind` or escaping borrow threatens cross-iteration
//! aliasing. The ABI entry remains separate from the loop header; incoming
//! arguments become block parameters with simultaneous backedge assignment.

use crate::amir::{
    AmirBasicBlock, AmirFunc, AmirLocal, AmirOperand, AmirRvalue, AmirStmt, AmirTerminator,
    BlockId, BlockParam, LocalId, TempId,
};
use crate::borrow_facts::type_may_carry_borrow;
use crate::layout::DenseRange;
use crate::types::{ArType, TypeInterner};

/// Result of attempting self-tail-recursion elimination on a single function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailCallOutcome {
    /// Rewrote `count` tail-recursive call site(s) into loop backedges.
    Transformed(usize),
    /// No eligible self-recursive tail calls exist in `func`.
    NotApplicable,
    /// A self-recursive call in a `Return` block was present, but TCO was skipped safely.
    Missed(&'static str),
}

fn tco_supported_type(ty: crate::types::TypeId, interner: &TypeInterner) -> bool {
    !matches!(
        interner.resolve(ty),
        ArType::Coroutine(_) | ArType::Poll(_) | ArType::Err | ArType::Error | ArType::Infer(_)
    )
}

pub(crate) fn eliminate_self_tail_calls_with_reason(
    func: &mut AmirFunc,
    interner: &TypeInterner,
) -> TailCallOutcome {
    if func.blocks.is_empty() || func.receiver.is_some() || !func.blocks[0].params.is_empty() {
        return TailCallOutcome::NotApplicable;
    }

    let mut sites = Vec::new();
    for block in &func.blocks {
        if !matches!(block.terminator, AmirTerminator::Return) {
            continue;
        }
        let ids: Vec<_> = func
            .block_stmt_ids(block.id)
            .filter(|&id| !matches!(func.stmt(id), AmirStmt::Nop | AmirStmt::StorageDead(_)))
            .collect();
        let Some(&last) = ids.last() else {
            continue;
        };
        let (call, result, copy) = match func.stmt(last) {
            AmirStmt::Call { lhs, .. } => (last, *lhs, None),
            AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::Use(AmirOperand::Copy(result) | AmirOperand::Move(result)),
            } if ids.len() >= 2 => (ids[ids.len() - 2], Some(*result), Some(last)),
            _ => continue,
        };
        if let AmirStmt::Call {
            lhs,
            callee: AmirOperand::FunctionRef(symbol),
            args,
            ..
        } = func.stmt(call)
            && *symbol == func.symbol
            && *lhs == result
            && (copy.is_some()
                || result == Some(TempId(0))
                || (result.is_none() && matches!(interner.resolve(func.return_type), ArType::Void)))
            && args.len() == func.params.len()
        {
            sites.push((block.id, call, copy, args.to_vec()));
        }
    }
    if sites.is_empty() {
        return TailCallOutcome::NotApplicable;
    }

    if !tco_supported_type(func.return_type, interner)
        || !func
            .temps
            .iter()
            .all(|temp| tco_supported_type(temp.ty, interner))
        || !func
            .locals
            .iter()
            .all(|local| tco_supported_type(local.ty, interner))
    {
        return TailCallOutcome::Missed(
            "unsupported coroutine or error type in self-recursive function",
        );
    }

    let params_cyclic_safe = func.params.iter().all(|param| {
        func.temps.get(param.as_usize()).is_some_and(|temp| {
            crate::aggregate_storage::block_param_safe(temp.ty, interner, true, 0)
        })
    });
    if !params_cyclic_safe {
        return TailCallOutcome::Missed(
            "non-scalar or view parameter would create cyclic block param unsafe for scratch promotion",
        );
    }

    let mut has_borrow = false;
    let mut stores_borrow_carrier = false;
    for block in &func.blocks {
        if matches!(block.terminator, AmirTerminator::Suspend { .. }) {
            return TailCallOutcome::Missed("function contains coroutine suspend point");
        }
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Destroy(_) | AmirStmt::Free(_) | AmirStmt::ArenaRewind(_) => {
                    return TailCallOutcome::Missed(
                        "function has explicit drop, free, or arena rewind before tail return",
                    );
                }
                AmirStmt::Assign { lhs, rhs } => {
                    if func.params.contains(lhs) {
                        return TailCallOutcome::Missed(
                            "function parameter temporary is reassigned",
                        );
                    }
                    if matches!(
                        rhs,
                        AmirRvalue::Borrow(_)
                            | AmirRvalue::BorrowMut(_)
                            | AmirRvalue::RelativeBorrow { .. }
                    ) {
                        has_borrow = true;
                    }
                }
                AmirStmt::Store { rhs, .. } => {
                    if operand_may_carry_borrow(rhs, func, interner) {
                        stores_borrow_carrier = true;
                    }
                }
                AmirStmt::Call { lhs: Some(lhs), .. } if func.params.contains(lhs) => {
                    return TailCallOutcome::Missed(
                        "function parameter temporary is overwritten by call",
                    );
                }
                _ => {}
            }
        }
    }

    if has_borrow {
        let param_carries_borrow = func
            .params
            .iter()
            .any(|p| operand_may_carry_borrow(&AmirOperand::Copy(*p), func, interner));
        let arg_carries_borrow = sites
            .iter()
            .flat_map(|(_, _, _, args)| args.iter())
            .any(|arg| operand_may_carry_borrow(arg, func, interner));
        if param_carries_borrow || arg_carries_borrow || stores_borrow_carrier {
            return TailCallOutcome::Missed(
                "borrow-carrying parameters, arguments, or stored borrows prevent safe TCO",
            );
        }
    }

    let header = BlockId::from_usize(func.blocks.len());
    let param_start = func.block_params.len();
    let mut replacements = Vec::new();
    for &param in &func.params {
        let mut temp = func.temps[param.as_usize()].clone();
        temp.id = TempId::from_usize(func.temps.len());
        let local = LocalId::from_usize(func.locals.len());
        func.locals.push(AmirLocal {
            id: local,
            ty: temp.ty,
            is_memory: false,
            symbol: None,
            span: temp.span,
            use_span: None,
        });
        func.block_params.push(BlockParam {
            id: temp.id,
            local,
            ty: temp.ty,
            from: None,
            moved: false,
        });
        replacements.push((param, temp.id));
        func.temps.push(temp);
    }

    let site_count = sites.len();
    for (_, call, copy, _) in &sites {
        if let Some(stmt) = func.stmts.get_mut(*call) {
            *stmt = AmirStmt::Nop;
            func.stmts.kinds[*call] = crate::amir::AmirStmtKind::Nop;
        }
        if let Some(copy) = copy
            && let Some(stmt) = func.stmts.get_mut(*copy)
        {
            *stmt = AmirStmt::Nop;
            func.stmts.kinds[*copy] = crate::amir::AmirStmtKind::Nop;
        }
    }
    for (block, _, _, args) in sites {
        func.blocks[block.as_usize()].terminator = AmirTerminator::Goto {
            target: header,
            args,
        };
    }
    for block in &mut func.blocks {
        remap_entry(&mut block.terminator, header);
    }
    for stmt in func.stmts.payloads.iter_mut() {
        crate::amir::visit::for_each_stmt_operand_mut(stmt, |operand| {
            remap_operand(operand, &replacements)
        });
    }
    for block in &mut func.blocks {
        crate::amir::visit::for_each_terminator_operand_mut(&mut block.terminator, |operand| {
            remap_operand(operand, &replacements)
        });
    }
    let mut body = func.blocks[0].clone();
    body.id = header;
    body.params = DenseRange::new(param_start, replacements.len());
    func.blocks[0] = AmirBasicBlock {
        id: BlockId(0),
        params: DenseRange::empty(),
        statements: DenseRange::empty(),
        terminator: AmirTerminator::Goto {
            target: header,
            args: func
                .params
                .iter()
                .map(|&temp| {
                    if func.temps.get(temp.as_usize()).is_some_and(|t| t.is_copy) {
                        AmirOperand::Copy(temp)
                    } else {
                        AmirOperand::Move(temp)
                    }
                })
                .collect(),
        },
    };
    func.blocks.push(body);
    func.cfg = crate::cfg::compute_cfg_edges(&func.blocks);
    TailCallOutcome::Transformed(site_count)
}

fn operand_may_carry_borrow(op: &AmirOperand, func: &AmirFunc, interner: &TypeInterner) -> bool {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => func
            .temps
            .get(t.as_usize())
            .is_some_and(|m| type_may_carry_borrow(m.ty, interner)),
        AmirOperand::Constant(_) | AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => false,
    }
}

fn remap_operand(operand: &mut AmirOperand, replacements: &[(TempId, TempId)]) {
    if let AmirOperand::Copy(temp) | AmirOperand::Move(temp) = operand
        && let Some((_, target)) = replacements.iter().find(|(source, _)| source == temp)
    {
        *temp = *target;
    }
}

fn remap_entry(terminator: &mut AmirTerminator, header: BlockId) {
    let replace = |target: &mut BlockId| {
        if *target == BlockId(0) {
            *target = header;
        }
    };
    match terminator {
        AmirTerminator::Goto { target, .. } => replace(target),
        AmirTerminator::Branch {
            if_true, if_false, ..
        } => {
            replace(if_true);
            replace(if_false);
        }
        AmirTerminator::SwitchInt {
            targets, otherwise, ..
        } => {
            for (_, target, _) in targets {
                replace(target);
            }
            replace(&mut otherwise.0);
        }
        AmirTerminator::Suspend { resume, .. } => replace(resume),
        AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amir::{AmirConstant, AmirPlace, AmirStmtTable, AmirTemp};
    use crate::amir_validate::validate_amir_func;
    use crate::cfg::compute_cfg_edges;
    use crate::types::Primitive;
    use crate::{Span, SymbolId, SymbolKind, SymbolTable};
    use smallvec::smallvec;

    fn symbol_table_for_func() -> (SymbolTable, SymbolId) {
        let mut symbols = SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(scope, "recur", SymbolKind::Func, Span::new(0, 0, 0))
            .expect("define recur");
        (symbols, sym)
    }

    #[test]
    fn self_tco_transforms_aggregate_return_and_locals_and_passes_validation() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let tuple_ty = interner.intern(ArType::Tuple(interner.push_type_args(&[int_ty, int_ty])));
        let span = Span::new(0, 0, 0);
        let (symbols, sym) = symbol_table_for_func();

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
        });
        crate::amir::program::extend_block_range(&mut r0, s0);

        let mut r1 = DenseRange::empty();
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Tuple {
                items: vec![
                    AmirOperand::Copy(TempId::from_usize(1)),
                    AmirOperand::Copy(TempId::from_usize(1)),
                ],
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s1);

        let mut r2 = DenseRange::empty();
        let s2 = stmts.push(AmirStmt::Call {
            lhs: Some(TempId::from_usize(3)),
            callee: AmirOperand::FunctionRef(sym),
            args: smallvec![AmirOperand::Copy(TempId::from_usize(1))],
            return_borrow: None,
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Move(TempId::from_usize(3))),
        });
        crate::amir::program::extend_block_range(&mut r2, s2);
        crate::amir::program::extend_block_range(&mut r2, s3);

        let mk_t = |id, ty, is_copy| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy,
            is_nullable: false,
            span,
        };
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(2)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: tuple_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                ty: tuple_ty,
                is_memory: false,
                symbol: None,
                span,
                use_span: None,
            }],
            temps: vec![
                mk_t(0, tuple_ty, true),
                mk_t(1, int_ty, true),
                mk_t(2, bool_ty, true),
                mk_t(3, tuple_ty, false),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let outcome = eliminate_self_tail_calls_with_reason(&mut func, &interner);
        assert_eq!(outcome, TailCallOutcome::Transformed(1));
        assert!(matches!(
            func.blocks[0].terminator,
            AmirTerminator::Goto {
                args: ref a,
                ..
            } if matches!(a.as_slice(), [AmirOperand::Copy(t)] if *t == TempId::from_usize(1))
        ));
        let issues = validate_amir_func(&func, &symbols, &interner);
        assert!(
            issues.is_empty(),
            "unexpected validation issues: {issues:?}"
        );
    }

    #[test]
    fn self_tco_skips_aggregate_param_to_preserve_scratch_safety() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let tuple_ty = interner.intern(ArType::Tuple(interner.push_type_args(&[int_ty, int_ty])));
        let span = Span::new(0, 0, 0);
        let (_, sym) = symbol_table_for_func();

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
        });
        crate::amir::program::extend_block_range(&mut r0, s0);

        let mut r1 = DenseRange::empty();
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Copy(TempId::from_usize(1))),
        });
        crate::amir::program::extend_block_range(&mut r1, s1);

        let mut r2 = DenseRange::empty();
        let s2 = stmts.push(AmirStmt::Call {
            lhs: Some(TempId::from_usize(3)),
            callee: AmirOperand::FunctionRef(sym),
            args: smallvec![AmirOperand::Move(TempId::from_usize(1))],
            return_borrow: None,
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Move(TempId::from_usize(3))),
        });
        crate::amir::program::extend_block_range(&mut r2, s2);
        crate::amir::program::extend_block_range(&mut r2, s3);

        let mk_t = |id, ty, is_copy| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy,
            is_nullable: false,
            span,
        };
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(2)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: tuple_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                ty: tuple_ty,
                is_memory: false,
                symbol: None,
                span,
                use_span: None,
            }],
            temps: vec![
                mk_t(0, tuple_ty, true),
                mk_t(1, tuple_ty, false),
                mk_t(2, bool_ty, true),
                mk_t(3, tuple_ty, false),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        assert!(matches!(
            eliminate_self_tail_calls_with_reason(&mut func, &interner),
            TailCallOutcome::Missed(_)
        ));
    }

    #[test]
    fn self_tco_refuses_destroy_and_suspend_with_missed_reason() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let span = Span::new(0, 0, 0);
        let (_, sym) = symbol_table_for_func();

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Destroy(AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        }));
        let s1 = stmts.push(AmirStmt::Call {
            lhs: Some(TempId::from_usize(0)),
            callee: AmirOperand::FunctionRef(sym),
            args: smallvec![AmirOperand::Copy(TempId::from_usize(1))],
            return_borrow: None,
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s1);

        let mk_t = |id| AmirTemp {
            id: TempId::from_usize(id),
            ty: int_ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r0,
            terminator: AmirTerminator::Return,
        }];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                ty: int_ty,
                is_memory: false,
                symbol: None,
                span,
                use_span: None,
            }],
            temps: vec![mk_t(0), mk_t(1)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        assert!(matches!(
            eliminate_self_tail_calls_with_reason(&mut func, &interner),
            TailCallOutcome::Missed(_)
        ));
    }
}
