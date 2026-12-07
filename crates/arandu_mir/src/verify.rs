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
