//! Strict SSA and control-flow edge verification for AMIR functions.

use crate::amir::{
    AmirFunc, AmirOperand, AmirStmt, AmirTerminator, reachable_blocks_dense,
    visit::{for_each_stmt_operand, for_each_terminator_operand},
};

/// Verifies SSA invariants on `func`:
/// 1. Every `TempId != TempId(0)` has at most one definition across function
///    parameters, block parameters, assignments, and call destinations.
/// 2. No `BlockParam` temp also appears as a statement LHS assignment/call dest.
/// 3. Every outgoing branch/goto edge supplies the exact number of arguments
///    expected by its target block's parameter list.
/// 4. Every temp operand read in a reachable block has at least one definition.
pub fn verify_ssa(func: &AmirFunc) -> Result<(), String> {
    let n_temps = func.temps.len();
    let mut def_count = vec![0usize; n_temps];
    let mut is_block_param = vec![false; n_temps];
    let mut assigned_lhs = vec![false; n_temps];

    for &p in &func.params {
        if p.as_usize() >= n_temps {
            return Err(format!(
                "param %t{} out of bounds ({n_temps})",
                p.as_usize()
            ));
        }
        def_count[p.as_usize()] += 1;
    }

    for (b_idx, block) in func.blocks.iter().enumerate() {
        let start = block.params.start_usize();
        let len = block.params.len_usize();
        if start > func.block_params.len() || len > func.block_params.len() - start {
            return Err(format!(
                "bb{b_idx} parameter range ({start}..+{len}) out of pool bounds ({})",
                func.block_params.len()
            ));
        }
        for bp in func.block_params(block.params) {
            let idx = bp.id.as_usize();
            if idx >= n_temps {
                return Err(format!("bb{b_idx} block param %t{idx} out of bounds"));
            }
            def_count[idx] += 1;
            is_block_param[idx] = true;
        }
    }

    for (b_idx, block) in func.blocks.iter().enumerate() {
        for stmt in func.block_stmts(block.id) {
            let lhs = match stmt {
                AmirStmt::Assign { lhs, .. } => Some(*lhs),
                AmirStmt::Call { lhs, .. } => *lhs,
                _ => None,
            };
            if let Some(temp) = lhs {
                let idx = temp.as_usize();
                if idx >= n_temps {
                    return Err(format!("bb{b_idx} LHS %t{idx} out of bounds"));
                }
                def_count[idx] += 1;
                assigned_lhs[idx] = true;
            }
        }
    }

    for (idx, &count) in def_count.iter().enumerate() {
        if is_block_param[idx] && assigned_lhs[idx] {
            return Err(format!(
                "SSA violation: block param %t{idx} is also assigned as a statement LHS"
            ));
        }
        if idx != 0 && count > 1 {
            return Err(format!(
                "SSA violation: non-return temp %t{idx} has {count} definitions"
            ));
        }
    }

    let check_edge = |from_bb: usize,
                      target: crate::amir::BlockId,
                      args: &[AmirOperand]|
     -> Result<(), String> {
        let Some(target_block) = func.blocks.get(target.as_usize()) else {
            return Err(format!(
                "bb{from_bb}: edge targets missing block bb{}",
                target.as_usize()
            ));
        };
        let expected = target_block.params.len_usize();
        if args.len() != expected {
            return Err(format!(
                "bb{from_bb} -> bb{}: passed {} edge args, target expects {expected}",
                target.as_usize(),
                args.len()
            ));
        }
        Ok(())
    };

    for (b_idx, block) in func.blocks.iter().enumerate() {
        match &block.terminator {
            AmirTerminator::Goto { target, args } => check_edge(b_idx, *target, args)?,
            AmirTerminator::Branch {
                if_true,
                true_args,
                if_false,
                false_args,
                ..
            } => {
                check_edge(b_idx, *if_true, true_args)?;
                check_edge(b_idx, *if_false, false_args)?;
            }
            AmirTerminator::SwitchInt {
                targets, otherwise, ..
            } => {
                for &(_, target, ref args) in targets {
                    check_edge(b_idx, target, args)?;
                }
                check_edge(b_idx, otherwise.0, &otherwise.1)?;
            }
            AmirTerminator::Suspend { resume, args, .. } => {
                check_edge(b_idx, *resume, args)?;
            }
            AmirTerminator::Return | AmirTerminator::Trap(_) | AmirTerminator::Unreachable => {}
        }
    }

    verify_defined_temps(func)
}

/// Verifies that every temp operand read in a reachable block has at least one definition.
pub fn verify_defined_temps(func: &AmirFunc) -> Result<(), String> {
    if func.blocks.is_empty() {
        return Ok(());
    }
    let n_temps = func.temps.len();
    let mut def_count = vec![0usize; n_temps];
    for &p in &func.params {
        if let Some(slot) = def_count.get_mut(p.as_usize()) {
            *slot += 1;
        }
    }
    for block in &func.blocks {
        let start = block.params.start_usize();
        let len = block.params.len_usize();
        if start <= func.block_params.len() && len <= func.block_params.len() - start {
            for bp in func.block_params(block.params) {
                if let Some(slot) = def_count.get_mut(bp.id.as_usize()) {
                    *slot += 1;
                }
            }
        }
        for stmt in func.block_stmts(block.id) {
            let lhs = match stmt {
                AmirStmt::Assign { lhs, .. } => Some(*lhs),
                AmirStmt::Call { lhs, .. } => *lhs,
                _ => None,
            };
            if let Some(temp) = lhs
                && let Some(slot) = def_count.get_mut(temp.as_usize())
            {
                *slot += 1;
            }
        }
    }
    let reachable = reachable_blocks_dense(func);
    let check_op = |op: &AmirOperand, bb: usize| -> Result<(), String> {
        match op {
            AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                let idx = t.as_usize();
                if idx >= n_temps {
                    return Err(format!("bb{bb} uses out-of-bounds %t{idx}"));
                }
                if def_count[idx] == 0 {
                    return Err(format!("bb{bb} uses undefined temp %t{idx}"));
                }
            }
            _ => {}
        }
        Ok(())
    };

    for (b_idx, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(block.id) {
            continue;
        }
        for stmt in func.block_stmts(block.id) {
            let mut err: Option<String> = None;
            for_each_stmt_operand(stmt, |op| {
                if err.is_none()
                    && let Err(e) = check_op(op, b_idx)
                {
                    err = Some(e);
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
        }
        let mut err: Option<String> = None;
        for_each_terminator_operand(&block.terminator, |op| {
            if err.is_none()
                && let Err(e) = check_op(op, b_idx)
            {
                err = Some(e);
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
    }

    Ok(())
}

/// RFC 0045 Phase 3 (`OSSA-CONSERVE`):
/// Verifies via forward MUST-destroyed dataflow (intersection across reachable
/// predecessors) that no root local is unconditionally destroyed twice along
/// a reachable CFG path without an intervening root `Store` or `BorrowMut`.
pub fn verify_no_double_destroy(func: &AmirFunc) -> Result<(), String> {
    use crate::amir::{AmirRvalue, LocalId};
    use arandu_middle::bitset::BitSet;
    use std::collections::VecDeque;

    let n_blocks = func.blocks.len();
    let n_locals = func.locals.len();
    if n_blocks == 0 || n_locals == 0 {
        return Ok(());
    }

    let reachable = reachable_blocks_dense(func);
    let transfer_stmt = |stmt: &AmirStmt, state: &mut BitSet<LocalId>| match stmt {
        AmirStmt::Store { lhs, .. } if lhs.projections.is_empty() => {
            state.remove(lhs.local);
        }
        AmirStmt::Assign {
            rhs: AmirRvalue::BorrowMut(place),
            ..
        } if place.projections.is_empty() => {
            state.remove(place.local);
        }
        AmirStmt::Destroy(place) if place.projections.is_empty() => {
            state.insert(place.local);
        }
        _ => {}
    };

    let mut in_destroyed: Vec<Option<BitSet<LocalId>>> = vec![None; n_blocks];
    in_destroyed[0] = Some(BitSet::with_capacity(n_locals));

    let mut queue = VecDeque::new();
    let mut in_queue = vec![false; n_blocks];
    queue.push_back(0usize);
    in_queue[0] = true;

    let max_steps = n_blocks.saturating_mul(16).max(64);
    let mut steps = 0usize;
    while let Some(bi) = queue.pop_front() {
        in_queue[bi] = false;
        if steps >= max_steps {
            break;
        }
        steps += 1;
        let Some(entry) = in_destroyed[bi].clone() else {
            continue;
        };
        let block = &func.blocks[bi];
        if block.statements.end_usize() > func.stmts.len() {
            continue;
        }
        let mut out = entry;
        for stmt in func.block_stmts(block.id) {
            transfer_stmt(stmt, &mut out);
        }

        let mut propagate = |target: crate::amir::BlockId| {
            let ti = target.as_usize();
            if ti >= n_blocks || !reachable.contains(target) {
                return;
            }
            let changed = match &mut in_destroyed[ti] {
                None => {
                    in_destroyed[ti] = Some(out.clone());
                    true
                }
                Some(existing) => existing.intersect_with(&out),
            };
            if changed && !in_queue[ti] {
                queue.push_back(ti);
                in_queue[ti] = true;
            }
        };

        match &block.terminator {
            AmirTerminator::Goto { target, .. } => propagate(*target),
            AmirTerminator::Branch {
                if_true, if_false, ..
            } => {
                propagate(*if_true);
                propagate(*if_false);
            }
            AmirTerminator::SwitchInt {
                targets, otherwise, ..
            } => {
                for (_, target, _) in targets {
                    propagate(*target);
                }
                propagate(otherwise.0);
            }
            AmirTerminator::Suspend { resume, .. } => propagate(*resume),
            AmirTerminator::Return | AmirTerminator::Trap(_) | AmirTerminator::Unreachable => {}
        }
    }

    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(block.id) || block.statements.end_usize() > func.stmts.len() {
            continue;
        }
        let Some(mut state) = in_destroyed[bi].clone() else {
            continue;
        };
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Store { lhs, .. } if lhs.projections.is_empty() => {
                    state.remove(lhs.local);
                }
                AmirStmt::Assign {
                    rhs: AmirRvalue::BorrowMut(place),
                    ..
                } if place.projections.is_empty() => {
                    state.remove(place.local);
                }
                AmirStmt::Destroy(place) if place.projections.is_empty() => {
                    if state.contains(place.local) {
                        return Err(format!(
                            "RFC 0045: local s{} destroyed more than once along CFG path in bb{bi} (OSSA-CONSERVE)",
                            place.local.as_usize()
                        ));
                    }
                    state.insert(place.local);
                }
                _ => {}
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify_no_double_destroy;
    use crate::Span;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirLocal, AmirOperand, AmirPlace, AmirStmt,
        AmirStmtTable, AmirTemp, AmirTerminator, BlockId, LocalId, TempId,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::TypeId;
    use arandu_middle::symbol_table::SymbolId;
    use smallvec::SmallVec;

    fn root_place(idx: usize) -> AmirPlace {
        AmirPlace {
            local: LocalId::from_usize(idx),
            projections: SmallVec::new(),
        }
    }

    fn make_func(blocks: Vec<AmirBasicBlock>, stmts: AmirStmtTable) -> AmirFunc {
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: TypeId(0),
            receiver: None,
            params: Vec::new(),
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                symbol: Some(SymbolId::new(0, 10)),
                ty: TypeId(1),
                is_memory: true,
                span: Span::new(0, 0, 0),
                use_span: None,
            }],
            temps: vec![AmirTemp {
                id: TempId::from_usize(0),
                ty: TypeId(1),
                is_copy: false,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            }],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        }
    }

    #[test]
    fn double_destroy_across_blocks_is_rejected() {
        let mut stmts = AmirStmtTable::new();
        stmts.push(AmirStmt::Destroy(root_place(0)));
        stmts.push(AmirStmt::Destroy(root_place(0)));
        let func = make_func(
            vec![
                AmirBasicBlock {
                    id: BlockId::from_usize(0),
                    params: DenseRange::empty(),
                    statements: DenseRange::new(0, 1),
                    terminator: AmirTerminator::Goto {
                        target: BlockId::from_usize(1),
                        args: Vec::new(),
                    },
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(1),
                    params: DenseRange::empty(),
                    statements: DenseRange::new(1, 1),
                    terminator: AmirTerminator::Return,
                },
            ],
            stmts,
        );
        let err = verify_no_double_destroy(&func).expect_err("double destroy must fail");
        assert!(err.contains("OSSA-CONSERVE"), "unexpected error: {err}");
    }

    #[test]
    fn destroy_then_reinit_store_then_destroy_is_allowed() {
        let mut stmts = AmirStmtTable::new();
        stmts.push(AmirStmt::Destroy(root_place(0)));
        stmts.push(AmirStmt::Store {
            lhs: root_place(0),
            rhs: AmirOperand::Move(TempId::from_usize(0)),
        });
        stmts.push(AmirStmt::Destroy(root_place(0)));
        let func = make_func(
            vec![AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::new(0, 3),
                terminator: AmirTerminator::Return,
            }],
            stmts,
        );
        assert!(verify_no_double_destroy(&func).is_ok());
    }

    #[test]
    fn drop_flag_diamond_does_not_false_positive() {
        let mut stmts = AmirStmtTable::new();
        stmts.push(AmirStmt::Destroy(root_place(0)));
        stmts.push(AmirStmt::Destroy(root_place(0)));
        let func = make_func(
            vec![
                AmirBasicBlock {
                    id: BlockId::from_usize(0),
                    params: DenseRange::empty(),
                    statements: DenseRange::empty(),
                    terminator: AmirTerminator::Branch {
                        condition: AmirOperand::Constant(AmirConstant::Bool(true)),
                        if_true: BlockId::from_usize(1),
                        true_args: Vec::new(),
                        if_false: BlockId::from_usize(2),
                        false_args: Vec::new(),
                    },
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(1),
                    params: DenseRange::empty(),
                    statements: DenseRange::new(0, 1),
                    terminator: AmirTerminator::Goto {
                        target: BlockId::from_usize(3),
                        args: Vec::new(),
                    },
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(2),
                    params: DenseRange::empty(),
                    statements: DenseRange::empty(),
                    terminator: AmirTerminator::Goto {
                        target: BlockId::from_usize(3),
                        args: Vec::new(),
                    },
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(3),
                    params: DenseRange::empty(),
                    statements: DenseRange::new(1, 1),
                    terminator: AmirTerminator::Return,
                },
            ],
            stmts,
        );
        assert!(verify_no_double_destroy(&func).is_ok());
    }
}
