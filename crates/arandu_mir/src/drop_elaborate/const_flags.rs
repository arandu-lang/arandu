//! Eliminates runtime boolean drop flags whose values are statically constant
//! across every reachable control-flow path.
//!
//! Runs after `SCCP` / `SimplifyCFG` on elaborated AMIR. Only touches
//! compiler-synthesized boolean locals (`symbol.is_none()`) that are never
//! address-taken, never projected, never destroyed, never bound by a block
//! parameter, and only ever assigned constant `bool` values.

use crate::alias_analysis::PlaceAliasAnalysis;
use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirRvalue, AmirStmt, AmirTerminator, BlockId, LocalId,
    TempId, reachable_blocks_dense, reverse_post_order,
};
use crate::types::{ArType, Primitive, TypeInterner};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlagVal {
    Unset,
    Const(bool),
    Varying,
}

impl FlagVal {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unset, x) | (x, Self::Unset) => x,
            (Self::Const(a), Self::Const(b)) if a == b => Self::Const(a),
            _ => Self::Varying,
        }
    }
}

fn join_state(dst: &mut [FlagVal], src: &[FlagVal]) -> bool {
    let mut changed = false;
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        let merged = d.join(s);
        if merged != *d {
            *d = merged;
            changed = true;
        }
    }
    changed
}

fn is_candidate_store(stmt: &AmirStmt, local: LocalId) -> Option<bool> {
    match stmt {
        AmirStmt::Store {
            lhs,
            rhs: AmirOperand::Constant(AmirConstant::Bool(b)),
        } if lhs.local == local && lhs.projections.is_empty() => Some(*b),
        _ => None,
    }
}

fn find_candidate_flags(func: &AmirFunc, interner: &TypeInterner) -> Vec<LocalId> {
    let n_locals = func.locals.len();
    if n_locals == 0 {
        return Vec::new();
    }
    let aa = PlaceAliasAnalysis::analyze(func);
    let mut eligible = vec![false; n_locals];
    for (idx, local) in func.locals.iter().enumerate() {
        let id = LocalId::from_usize(idx);
        if local.symbol.is_none()
            && interner.resolve(local.ty) == ArType::Primitive(Primitive::Bool)
            && !aa.is_address_taken(id)
        {
            eligible[idx] = true;
        }
    }
    if !eligible.iter().any(|&e| e) {
        return Vec::new();
    }

    for bp in &func.block_params {
        if let Some(slot) = eligible.get_mut(bp.local.as_usize()) {
            *slot = false;
        }
    }

    for stmt in func.stmts.payloads.iter() {
        match stmt {
            AmirStmt::Store { lhs, rhs } => {
                let idx = lhs.local.as_usize();
                if idx < n_locals
                    && eligible[idx]
                    && (!lhs.projections.is_empty()
                        || !matches!(rhs, AmirOperand::Constant(AmirConstant::Bool(_))))
                {
                    eligible[idx] = false;
                }
            }
            AmirStmt::Assign { rhs, .. } => match rhs {
                AmirRvalue::Load(place) => {
                    let idx = place.local.as_usize();
                    if idx < n_locals && eligible[idx] && !place.projections.is_empty() {
                        eligible[idx] = false;
                    }
                }
                AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place) => {
                    if let Some(slot) = eligible.get_mut(place.local.as_usize()) {
                        *slot = false;
                    }
                }
                AmirRvalue::RelativeBorrow { local, .. } => {
                    if let Some(slot) = eligible.get_mut(local.as_usize()) {
                        *slot = false;
                    }
                }
                _ => {}
            },
            AmirStmt::Destroy(place) => {
                if let Some(slot) = eligible.get_mut(place.local.as_usize()) {
                    *slot = false;
                }
            }
            _ => {}
        }
    }

    eligible
        .into_iter()
        .enumerate()
        .filter_map(|(idx, ok)| ok.then_some(LocalId::from_usize(idx)))
        .collect()
}

fn simulate_block_temps(
    func: &AmirFunc,
    bid: BlockId,
    flag_slot_of: &[Option<usize>],
    cur: &mut [FlagVal],
    temp_from_flag: &mut [Option<usize>],
) {
    temp_from_flag.fill(None);
    for stmt in func.block_stmts(bid) {
        match stmt {
            AmirStmt::Store { lhs, rhs } => {
                if let Some(fidx) = flag_slot_of.get(lhs.local.as_usize()).copied().flatten() {
                    if let AmirOperand::Constant(AmirConstant::Bool(b)) = rhs {
                        cur[fidx] = FlagVal::Const(*b);
                    } else {
                        cur[fidx] = FlagVal::Varying;
                    }
                    // Any temp previously loaded from this flag is now stale.
                    for slot in temp_from_flag.iter_mut() {
                        if *slot == Some(fidx) {
                            *slot = None;
                        }
                    }
                }
            }
            AmirStmt::Assign { lhs, rhs } => {
                temp_from_flag[lhs.as_usize()] = None;
                if let AmirRvalue::Load(place) = rhs
                    && place.projections.is_empty()
                    && let Some(fidx) = flag_slot_of.get(place.local.as_usize()).copied().flatten()
                {
                    temp_from_flag[lhs.as_usize()] = Some(fidx);
                } else if let AmirRvalue::Use(AmirOperand::Copy(src) | AmirOperand::Move(src)) = rhs
                {
                    temp_from_flag[lhs.as_usize()] = temp_from_flag[src.as_usize()];
                }
            }
            AmirStmt::Call { lhs: Some(lhs), .. } => {
                temp_from_flag[lhs.as_usize()] = None;
            }
            _ => {}
        }
    }
}

/// Propagates constant values of compiler-synthesized boolean drop flags across
/// reachable CFG paths, folds constant flag loads and branches, and removes dead
/// flag storage/stores. Returns the number of simplifications performed.
pub fn eliminate_constant_drop_flags(func: &mut AmirFunc, interner: &TypeInterner) -> usize {
    let n_blocks = func.blocks.len();
    if n_blocks == 0 || func.stmts.is_empty() {
        return 0;
    }
    let flags = find_candidate_flags(func, interner);
    if flags.is_empty() {
        return 0;
    }
    let n_flags = flags.len();
    let mut flag_slot_of = vec![None; func.locals.len()];
    for (slot, &local) in flags.iter().enumerate() {
        flag_slot_of[local.as_usize()] = Some(slot);
    }

    let n_temps = func.temps.len();
    let mut def_counts = vec![0usize; n_temps];
    for &p in func
        .params
        .iter()
        .chain(func.receiver.iter().map(|r| &r.temp))
    {
        def_counts[p.as_usize()] += 1;
    }
    for block in &func.blocks {
        for bp in func.block_params(block.params) {
            def_counts[bp.id.as_usize()] += 1;
        }
        for stmt in func.block_stmts(block.id) {
            if let AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } = stmt {
                def_counts[lhs.as_usize()] += 1;
            }
        }
    }

    let rpo = reverse_post_order(func);
    let mut reachable = vec![false; n_blocks];
    reachable[0] = true;
    let mut in_state = vec![vec![FlagVal::Unset; n_flags]; n_blocks];
    let mut temp_from_flag = vec![None; n_temps];
    let mut scratch = vec![FlagVal::Unset; n_flags];

    let max_iters = n_blocks
        .saturating_mul(n_flags)
        .saturating_mul(2)
        .saturating_add(crate::analysis_limits::DATAFLOW_FIXPOINT_HEADROOM);
    for _ in 0..max_iters {
        let mut changed = false;
        for &bid in &rpo {
            let bi = bid.as_usize();
            if !reachable[bi] {
                continue;
            }
            scratch.copy_from_slice(&in_state[bi]);
            simulate_block_temps(func, bid, &flag_slot_of, &mut scratch, &mut temp_from_flag);

            let mut propagate = |target: BlockId, state: &[FlagVal]| {
                let ti = target.as_usize();
                if ti >= n_blocks {
                    return;
                }
                if !reachable[ti] {
                    reachable[ti] = true;
                    in_state[ti].copy_from_slice(state);
                    changed = true;
                } else if join_state(&mut in_state[ti], state) {
                    changed = true;
                }
            };

            match &func.block(bid).terminator {
                AmirTerminator::Branch {
                    condition: AmirOperand::Constant(AmirConstant::Bool(b)),
                    if_true,
                    if_false,
                    ..
                } => {
                    propagate(if *b { *if_true } else { *if_false }, &scratch);
                }
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(t) | AmirOperand::Move(t),
                    if_true,
                    if_false,
                    ..
                } => {
                    if let Some(fidx) = temp_from_flag[t.as_usize()] {
                        match scratch[fidx] {
                            FlagVal::Const(true) => propagate(*if_true, &scratch),
                            FlagVal::Const(false) => propagate(*if_false, &scratch),
                            FlagVal::Varying => {
                                let mut true_state = scratch.clone();
                                true_state[fidx] = FlagVal::Const(true);
                                propagate(*if_true, &true_state);
                                let mut false_state = scratch.clone();
                                false_state[fidx] = FlagVal::Const(false);
                                propagate(*if_false, &false_state);
                            }
                            FlagVal::Unset => {
                                propagate(*if_true, &scratch);
                                propagate(*if_false, &scratch);
                            }
                        }
                    } else {
                        propagate(*if_true, &scratch);
                        propagate(*if_false, &scratch);
                    }
                }
                AmirTerminator::Branch {
                    if_true, if_false, ..
                } => {
                    propagate(*if_true, &scratch);
                    propagate(*if_false, &scratch);
                }
                AmirTerminator::Goto { target, .. } => propagate(*target, &scratch),
                AmirTerminator::SwitchInt {
                    targets, otherwise, ..
                } => {
                    for &(_, target, _) in targets {
                        propagate(target, &scratch);
                    }
                    propagate(otherwise.0, &scratch);
                }
                AmirTerminator::Suspend { resume, .. } => propagate(*resume, &scratch),
                AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
            }
        }
        if !changed {
            break;
        }
    }

    // Apply phase: rewrite constant flag loads and fold branches whose condition
    // is a rewritten single-def temp or constant bool.
    let mut changes = 0usize;
    let mut load_rewrites = Vec::new();
    let mut rewritten_bool_temps = vec![None; n_temps];

    for bi in 0..n_blocks {
        if !reachable[bi] {
            continue;
        }
        let bid = BlockId::from_usize(bi);
        scratch.copy_from_slice(&in_state[bi]);
        for stmt_id in func.block_stmt_ids(bid) {
            let stmt = func.stmt(stmt_id);
            if let AmirStmt::Store { lhs, rhs } = stmt
                && let Some(fidx) = flag_slot_of.get(lhs.local.as_usize()).copied().flatten()
            {
                scratch[fidx] = match rhs {
                    AmirOperand::Constant(AmirConstant::Bool(b)) => FlagVal::Const(*b),
                    _ => FlagVal::Varying,
                };
            } else if let AmirStmt::Assign {
                lhs,
                rhs: AmirRvalue::Load(place),
            } = stmt
                && place.projections.is_empty()
                && let Some(fidx) = flag_slot_of.get(place.local.as_usize()).copied().flatten()
                && let FlagVal::Const(b) = scratch[fidx]
            {
                load_rewrites.push((stmt_id, b));
                if *lhs != TempId(0) && def_counts[lhs.as_usize()] == 1 {
                    rewritten_bool_temps[lhs.as_usize()] = Some(b);
                }
            } else if let AmirStmt::Assign {
                lhs,
                rhs: AmirRvalue::Use(AmirOperand::Copy(src) | AmirOperand::Move(src)),
            } = stmt
                && *lhs != TempId(0)
                && def_counts[lhs.as_usize()] == 1
                && let Some(b) = rewritten_bool_temps[src.as_usize()]
            {
                rewritten_bool_temps[lhs.as_usize()] = Some(b);
            }
        }
    }

    for (stmt_id, b) in load_rewrites {
        if let Some(AmirStmt::Assign { rhs, .. }) = func.stmts.get_mut(stmt_id) {
            *rhs = AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(b)));
            changes += 1;
        }
    }

    let mut cfg_changed = false;
    for bi in 0..n_blocks {
        if !reachable[bi] {
            continue;
        }
        let fold_to = match &func.blocks[bi].terminator {
            AmirTerminator::Branch {
                condition,
                if_true,
                true_args,
                if_false,
                false_args,
            } => {
                let const_cond = match condition {
                    AmirOperand::Constant(AmirConstant::Bool(b)) => Some(*b),
                    AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                        rewritten_bool_temps[t.as_usize()]
                    }
                    _ => None,
                };
                const_cond.map(|b| {
                    if b {
                        (*if_true, true_args.clone())
                    } else {
                        (*if_false, false_args.clone())
                    }
                })
            }
            _ => None,
        };
        if let Some((target, args)) = fold_to {
            func.blocks[bi].terminator = AmirTerminator::Goto { target, args };
            cfg_changed = true;
            changes += 1;
        }
    }

    if cfg_changed {
        func.cfg = crate::cfg::compute_cfg_edges(&func.blocks);
    }

    // Remove dead flag stores and storage markers for flags with zero remaining
    // loads in reachable blocks.
    let live_blocks = reachable_blocks_dense(func);
    let mut flag_has_load = vec![false; n_flags];
    for bi in 0..n_blocks {
        if !live_blocks.contains(BlockId::from_usize(bi)) {
            continue;
        }
        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            if let AmirStmt::Assign {
                rhs: AmirRvalue::Load(place),
                ..
            } = stmt
                && let Some(fidx) = flag_slot_of.get(place.local.as_usize()).copied().flatten()
            {
                flag_has_load[fidx] = true;
            }
        }
    }

    let mut dead_flag_ids = vec![false; func.locals.len()];
    for (slot, &local) in flags.iter().enumerate() {
        if !flag_has_load[slot] {
            dead_flag_ids[local.as_usize()] = true;
        }
    }
    if dead_flag_ids.iter().any(|&d| d) {
        let mut dead_stmts = Vec::new();
        for block in &func.blocks {
            for stmt_id in func.block_stmt_ids(block.id) {
                let is_dead = match func.stmt(stmt_id) {
                    AmirStmt::Store { lhs, .. } => {
                        is_candidate_store(func.stmt(stmt_id), lhs.local).is_some()
                            && dead_flag_ids[lhs.local.as_usize()]
                    }
                    AmirStmt::StorageLive(l) | AmirStmt::StorageDead(l) => {
                        dead_flag_ids[l.as_usize()]
                    }
                    _ => false,
                };
                if is_dead {
                    dead_stmts.push(stmt_id);
                }
            }
        }
        for stmt_id in dead_stmts {
            if let Some(slot) = func.stmts.get_mut(stmt_id) {
                *slot = AmirStmt::Nop;
                changes += 1;
            }
        }
        for (idx, is_dead) in dead_flag_ids.into_iter().enumerate() {
            if is_dead && func.locals[idx].is_memory {
                func.locals[idx].is_memory = false;
                changes += 1;
            }
        }
    }

    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirLocal, AmirPlace, AmirStmtTable, AmirTemp};
    use crate::layout::DenseRange;
    use crate::types::TypeId;
    use smallvec::smallvec;

    fn root(local: usize) -> AmirPlace {
        AmirPlace {
            local: LocalId::from_usize(local),
            projections: smallvec![],
        }
    }

    fn mk_local(id: usize, ty: TypeId, symbol: Option<SymbolId>, is_memory: bool) -> AmirLocal {
        AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory,
            symbol,
            span: crate::Span::new(0, 0, 0),
            use_span: None,
        }
    }

    fn mk_temp(id: usize, ty: TypeId) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    fn push_block(
        stmts: &mut AmirStmtTable,
        id: usize,
        items: Vec<AmirStmt>,
        terminator: AmirTerminator,
    ) -> AmirBasicBlock {
        let mut range = DenseRange::empty();
        for item in items {
            let sid = stmts.push(item);
            crate::amir::program::extend_block_range(&mut range, sid);
        }
        AmirBasicBlock {
            id: BlockId::from_usize(id),
            params: DenseRange::empty(),
            statements: range,
            terminator,
        }
    }

    #[test]
    fn folds_diamond_when_both_arms_clear_drop_flag() {
        let interner = TypeInterner::new();
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let str_ty = interner.intern(ArType::Primitive(Primitive::Str));
        let mut stmts = AmirStmtTable::new();

        // bb0: StorageLive(flag), flag = false, flag = true, branch cond -> bb1 / bb2
        // bb1: flag = false, goto bb3
        // bb2: flag = false, goto bb3
        // bb3: t1 = load flag, branch t1 -> bb4 / bb5
        // bb4: destroy s0, flag = false, goto bb5
        // bb5: StorageDead(flag), return
        let blocks = vec![
            push_block(
                &mut stmts,
                0,
                vec![
                    AmirStmt::StorageLive(LocalId::from_usize(1)),
                    AmirStmt::Store {
                        lhs: root(1),
                        rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                    },
                    AmirStmt::Store {
                        lhs: root(1),
                        rhs: AmirOperand::Constant(AmirConstant::Bool(true)),
                    },
                ],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(0)),
                    if_true: BlockId::from_usize(1),
                    true_args: vec![],
                    if_false: BlockId::from_usize(2),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                1,
                vec![AmirStmt::Store {
                    lhs: root(1),
                    rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                }],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                2,
                vec![AmirStmt::Store {
                    lhs: root(1),
                    rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                }],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                3,
                vec![AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Load(root(1)),
                }],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(1)),
                    if_true: BlockId::from_usize(4),
                    true_args: vec![],
                    if_false: BlockId::from_usize(5),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                4,
                vec![
                    AmirStmt::Destroy(root(0)),
                    AmirStmt::Store {
                        lhs: root(1),
                        rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                    },
                ],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(5),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                5,
                vec![AmirStmt::StorageDead(LocalId::from_usize(1))],
                AmirTerminator::Return,
            ),
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: bool_ty,
            receiver: None,
            params: vec![TempId::from_usize(0)],
            locals: vec![
                mk_local(0, str_ty, Some(SymbolId::new(0, 10)), true),
                mk_local(1, bool_ty, None, true),
            ],
            temps: vec![mk_temp(0, bool_ty), mk_temp(1, bool_ty)],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        };

        let changes = eliminate_constant_drop_flags(&mut func, &interner);
        assert!(changes > 0);
        assert!(matches!(
            func.blocks[3].terminator,
            AmirTerminator::Goto {
                target: BlockId(5),
                ..
            }
        ));
        assert!(!func.locals[1].is_memory);
        assert!(crate::verify::verify_no_double_destroy(&func).is_ok());
    }

    #[test]
    fn preserves_varying_drop_flag_when_only_one_arm_clears() {
        let interner = TypeInterner::new();
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let str_ty = interner.intern(ArType::Primitive(Primitive::Str));
        let mut stmts = AmirStmtTable::new();

        let blocks = vec![
            push_block(
                &mut stmts,
                0,
                vec![
                    AmirStmt::StorageLive(LocalId::from_usize(1)),
                    AmirStmt::Store {
                        lhs: root(1),
                        rhs: AmirOperand::Constant(AmirConstant::Bool(true)),
                    },
                ],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(0)),
                    if_true: BlockId::from_usize(1),
                    true_args: vec![],
                    if_false: BlockId::from_usize(2),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                1,
                vec![AmirStmt::Store {
                    lhs: root(1),
                    rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                }],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(2),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                2,
                vec![AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Load(root(1)),
                }],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(1)),
                    if_true: BlockId::from_usize(3),
                    true_args: vec![],
                    if_false: BlockId::from_usize(4),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                3,
                vec![AmirStmt::Destroy(root(0))],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(4),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                4,
                vec![AmirStmt::StorageDead(LocalId::from_usize(1))],
                AmirTerminator::Return,
            ),
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 2),
            return_type: bool_ty,
            receiver: None,
            params: vec![TempId::from_usize(0)],
            locals: vec![
                mk_local(0, str_ty, Some(SymbolId::new(0, 10)), true),
                mk_local(1, bool_ty, None, true),
            ],
            temps: vec![mk_temp(0, bool_ty), mk_temp(1, bool_ty)],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        };

        let changes = eliminate_constant_drop_flags(&mut func, &interner);
        assert_eq!(changes, 0);
        assert!(func.locals[1].is_memory);
        assert!(matches!(
            func.blocks[2].terminator,
            AmirTerminator::Branch { .. }
        ));
    }

    #[test]
    fn sequential_drop_check_folds_second_check_to_false() {
        let interner = TypeInterner::new();
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let str_ty = interner.intern(ArType::Primitive(Primitive::Str));
        let mut stmts = AmirStmtTable::new();

        // bb0: flag = true (or varying via param diamond -> bb2)
        // bb2: t1 = load flag; branch t1 -> bb3 (destroy, flag=false) / bb4
        // bb4: t2 = load flag; branch t2 -> bb5 (destroy) / bb6
        let blocks = vec![
            push_block(
                &mut stmts,
                0,
                vec![
                    AmirStmt::StorageLive(LocalId::from_usize(1)),
                    AmirStmt::Store {
                        lhs: root(1),
                        rhs: AmirOperand::Constant(AmirConstant::Bool(true)),
                    },
                ],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(0)),
                    if_true: BlockId::from_usize(1),
                    true_args: vec![],
                    if_false: BlockId::from_usize(2),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                1,
                vec![AmirStmt::Store {
                    lhs: root(1),
                    rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                }],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(2),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                2,
                vec![AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Load(root(1)),
                }],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(1)),
                    if_true: BlockId::from_usize(3),
                    true_args: vec![],
                    if_false: BlockId::from_usize(4),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                3,
                vec![
                    AmirStmt::Destroy(root(0)),
                    AmirStmt::Store {
                        lhs: root(1),
                        rhs: AmirOperand::Constant(AmirConstant::Bool(false)),
                    },
                ],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(4),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                4,
                vec![AmirStmt::Assign {
                    lhs: TempId::from_usize(2),
                    rhs: AmirRvalue::Load(root(1)),
                }],
                AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(2)),
                    if_true: BlockId::from_usize(5),
                    true_args: vec![],
                    if_false: BlockId::from_usize(6),
                    false_args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                5,
                vec![AmirStmt::Destroy(root(0))],
                AmirTerminator::Goto {
                    target: BlockId::from_usize(6),
                    args: vec![],
                },
            ),
            push_block(
                &mut stmts,
                6,
                vec![AmirStmt::StorageDead(LocalId::from_usize(1))],
                AmirTerminator::Return,
            ),
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 3),
            return_type: bool_ty,
            receiver: None,
            params: vec![TempId::from_usize(0)],
            locals: vec![
                mk_local(0, str_ty, Some(SymbolId::new(0, 10)), true),
                mk_local(1, bool_ty, None, true),
            ],
            temps: vec![
                mk_temp(0, bool_ty),
                mk_temp(1, bool_ty),
                mk_temp(2, bool_ty),
            ],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        };

        let changes = eliminate_constant_drop_flags(&mut func, &interner);
        assert!(changes > 0);
        // First check stays live (Varying).
        assert!(matches!(
            func.blocks[2].terminator,
            AmirTerminator::Branch { .. }
        ));
        // Second check is proven false on both predecessors (bb3 stored false, bb4 entered via t1==false).
        assert!(matches!(
            func.blocks[4].terminator,
            AmirTerminator::Goto {
                target: BlockId(6),
                ..
            }
        ));
        assert!(crate::verify::verify_no_double_destroy(&func).is_ok());
    }
}
