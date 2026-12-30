use crate::amir::{
    AmirFunc, AmirOperand, AmirProjection, AmirRvalue, AmirStmt, AmirTerminator, BlockId, TempId,
    for_each_rvalue_operand, for_each_rvalue_place, for_each_terminator_operand,
};
use crate::layout::DenseRange;
use crate::{DiagCode, Diagnostic, Span};
use smallvec::SmallVec;
use std::collections::VecDeque;

/// Mark-Sweep Dead Code Elimination (Cooper & Torczon, Engineering a Compiler, ch. 10).
///
/// Phase 1 — Mark: seeds are side-effecting instructions (Call, Store, Free, Destroy,
/// StorageLive/Dead, Alloc). A store or storage marker of a local nothing ever
/// observes (see [`observed_locals`]) is not a seed: the slot is write-only.  Transitively marks the defining instruction of every
/// temp operand used by a live instruction.  **All** terminator operand uses are
/// seeds (conditions **and** block-param jump args via [`for_each_terminator_operand`]).
///
/// Phase 2 — Sweep: removes every unmarked statement by rebuilding the stmt table.
///
/// Returns `true` if any instruction was removed.
#[cfg(test)]
pub fn mark_sweep_dce(func: &mut AmirFunc) -> Result<bool, Diagnostic> {
    mark_sweep_dce_with_removable_calls(func, &rustc_hash::FxHashSet::default())
}

/// [`mark_sweep_dce`] that may also drop a call to one of `removable_callees`
/// whose result is unused (see `IntrinsicKind::is_removable_when_unused`).
pub fn mark_sweep_dce_with_removable_calls(
    func: &mut AmirFunc,
    removable_callees: &rustc_hash::FxHashSet<crate::SymbolId>,
) -> Result<bool, Diagnostic> {
    let pruned_params = prune_dead_block_params(func);
    let n_stmts = func.stmts.len();
    let n_temps = func.temps.len();
    if n_stmts == 0 || n_temps == 0 {
        return Ok(pruned_params);
    }

    // --- def map: TempId → all defining instructions ----------------------
    // AMIR temps are usually SSA, but branch results (including `_0`) may
    // currently have one definition per incoming path before phi materializes
    // them as block parameters. A single last-def map can select a definition
    // on an unreachable arm and delete the one that reaches a live use.
    let mut defs_of = vec![SmallVec::<[crate::amir::InstrId; 2]>::new(); n_temps];
    for bi in 0..func.blocks.len() {
        let bid = BlockId::from_usize(bi);
        for stmt_id in func.block_stmt_ids(bid) {
            match func.stmt(stmt_id) {
                AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } => {
                    defs_of[lhs.as_usize()].push(stmt_id)
                }
                _ => {}
            }
        }
    }

    // --- Mark phase ---------------------------------------------------------
    //
    // Principle: the roots of a DCE mark-phase are everything observable from
    // outside the function:
    //   - Return value (`_0` in AMIR convention) — **every** path's def
    //   - Side effects (Call, Store, Free, Destroy, Alloc, StorageLive/Dead)
    //   - Terminator operand uses (conditions + jump args → block params)
    //
    // Future roots to add when the language grows:
    //   - Mutable reference parameters (writes visible to caller)
    //   - Closure captures by reference
    //
    let mut live = vec![false; n_stmts];
    let mut queue: VecDeque<usize> = VecDeque::new();

    // Seed: return register `_0` is live on every defining path.
    for bi in 0..func.blocks.len() {
        let bid = BlockId::from_usize(bi);
        for stmt_id in func.block_stmt_ids(bid) {
            if matches!(func.stmt(stmt_id), AmirStmt::Store {
                lhs: crate::amir::AmirPlace { local, projections },
                ..
            } if local.as_usize() == 0 && projections.is_empty())
            {
                let idx = stmt_id.as_usize();
                if !live[idx] {
                    live[idx] = true;
                    queue.push_back(idx);
                }
            }
        }
    }
    for &definition in &defs_of[0] {
        let idx = definition.as_usize();
        if !live[idx] {
            live[idx] = true;
            queue.push_back(idx);
        }
    }

    // Seeds: side-effecting stmts + terminator operand defs
    let observed = observed_locals(func);
    for bi in 0..func.blocks.len() {
        let bid = BlockId::from_usize(bi);

        for temp in collect_terminator_temps(&func.block(bid).terminator) {
            for &def in &defs_of[temp.as_usize()] {
                let idx = def.as_usize();
                if !live[idx] {
                    live[idx] = true;
                    queue.push_back(idx);
                }
            }
        }

        for stmt_id in func.block_stmt_ids(bid) {
            let stmt = func.stmt(stmt_id);
            if has_side_effect(stmt)
                && !writes_unobserved_local(stmt, &observed)
                && !is_removable_call(stmt, removable_callees)
            {
                let idx = stmt_id.as_usize();
                if !live[idx] {
                    live[idx] = true;
                    queue.push_back(idx);
                }
            }
        }
    }

    // Propagate: for each live instruction, its operand defs become live
    while let Some(idx) = queue.pop_front() {
        let stmt = func.stmt(crate::amir::InstrId::from_usize(idx));
        for temp in collect_stmt_temps(stmt) {
            for &def in &defs_of[temp.as_usize()] {
                let didx = def.as_usize();
                if !live[didx] {
                    live[didx] = true;
                    queue.push_back(didx);
                }
            }
        }
    }

    // --- Sweep phase: rebuild stmt table, moving live stmts (no clone) -----
    let any_removed = live.iter().any(|&l| !l);
    if !any_removed {
        return Ok(pruned_params);
    }

    let old = std::mem::replace(&mut func.stmts, crate::amir::AmirStmtTable::new());
    let ice_span = optimization_span(func);
    let mut slots: Vec<Option<AmirStmt>> = old.payloads.raw.into_iter().map(Some).collect();
    let mut new_stmts = crate::amir::AmirStmtTable::new();
    let mut new_ranges: Vec<DenseRange> = Vec::with_capacity(func.blocks.len());

    // Blocks already retain their statement ranges while the old payload
    // table is moved. Iterate those ranges instead of copying every ID.
    for block in &func.blocks {
        let start = new_stmts.len();
        let mut kept = 0usize;
        for idx in block.statements.as_range() {
            if live[idx] {
                let stmt = slots.get_mut(idx).and_then(Option::take).ok_or_else(|| {
                    Diagnostic::ice(
                        DiagCode::ICEO001,
                        format!("DCE encountered duplicate or out-of-range statement id {idx}"),
                        ice_span,
                    )
                })?;
                new_stmts.push(stmt);
                kept += 1;
            }
        }
        new_ranges.push(DenseRange::new(start, kept));
    }

    func.stmts = new_stmts;
    for (block, range) in func.blocks.iter_mut().zip(new_ranges) {
        block.statements = range;
    }

    Ok(true)
}

fn optimization_span(func: &AmirFunc) -> Span {
    func.temps
        .first()
        .map(|temp| temp.span)
        .or_else(|| func.locals.first().map(|local| local.span))
        .unwrap_or_else(|| Span::new(func.symbol.file_id, 0, 0))
}

/// Removes unused SSA block parameters (and their matching incoming edge arguments).
///
/// Liveness is computed via a backward fixpoint: a `BlockParam` is live if any
/// non-Nop statement or control terminator condition/discriminant reads it, or
/// if it feeds a live `BlockParam` on an outgoing edge. Coroutine `Suspend` resume
/// targets keep their parameters conservatively.
pub(crate) fn prune_dead_block_params(func: &mut AmirFunc) -> bool {
    if func.block_params.is_empty() || func.blocks.is_empty() {
        return false;
    }

    let total_params = func.block_params.len();
    let mut covered = 0usize;
    let mut temp_to_flat: Vec<Option<usize>> = vec![None; func.temps.len()];
    for block in &func.blocks {
        let start = block.params.start as usize;
        let len = block.params.len as usize;
        if start.saturating_add(len) > total_params {
            return false;
        }
        covered = covered.saturating_add(len);
        for offset in 0..len {
            let flat = start + offset;
            let tidx = func.block_params[flat].id.as_usize();
            if tidx >= func.temps.len() {
                return false;
            }
            temp_to_flat[tidx] = Some(flat);
        }
    }
    if covered != total_params {
        return false;
    }

    // Verify all edges match target block param arities before pruning.
    let edge_arity_ok = |target: BlockId, args: &[AmirOperand]| -> bool {
        func.blocks
            .get(target.as_usize())
            .is_some_and(|b| b.params.len as usize == args.len())
    };
    for block in &func.blocks {
        let valid = match &block.terminator {
            AmirTerminator::Goto { target, args } => edge_arity_ok(*target, args),
            AmirTerminator::Branch {
                if_true,
                true_args,
                if_false,
                false_args,
                ..
            } => edge_arity_ok(*if_true, true_args) && edge_arity_ok(*if_false, false_args),
            AmirTerminator::SwitchInt {
                targets, otherwise, ..
            } => {
                targets
                    .iter()
                    .all(|(_, target, args)| edge_arity_ok(*target, args))
                    && edge_arity_ok(otherwise.0, &otherwise.1)
            }
            AmirTerminator::Suspend { resume, args, .. } => edge_arity_ok(*resume, args),
            AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => true,
        };
        if !valid {
            return false;
        }
    }

    let mut live_flat = vec![false; total_params];

    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            if matches!(stmt, AmirStmt::Nop) {
                continue;
            }
            for temp in collect_stmt_temps(stmt) {
                if let Some(Some(flat)) = temp_to_flat.get(temp.as_usize()) {
                    live_flat[*flat] = true;
                }
            }
        }
        match &block.terminator {
            AmirTerminator::Branch { condition, .. } => {
                for temp in collect_operand_temps(condition) {
                    if let Some(Some(flat)) = temp_to_flat.get(temp.as_usize()) {
                        live_flat[*flat] = true;
                    }
                }
            }
            AmirTerminator::SwitchInt { discriminant, .. } => {
                for temp in collect_operand_temps(discriminant) {
                    if let Some(Some(flat)) = temp_to_flat.get(temp.as_usize()) {
                        live_flat[*flat] = true;
                    }
                }
            }
            AmirTerminator::Suspend { future, resume, .. } => {
                for temp in collect_operand_temps(future) {
                    if let Some(Some(flat)) = temp_to_flat.get(temp.as_usize()) {
                        live_flat[*flat] = true;
                    }
                }
                let r_range = func.blocks[resume.as_usize()].params;
                for flat in r_range.as_range() {
                    live_flat[flat] = true;
                }
            }
            AmirTerminator::Goto { .. }
            | AmirTerminator::Return
            | AmirTerminator::Unreachable
            | AmirTerminator::Trap(_) => {}
        }
    }

    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            let mut propagate = |target: BlockId, args: &[AmirOperand]| {
                let target_start = func.blocks[target.as_usize()].params.start as usize;
                for (offset, arg) in args.iter().enumerate() {
                    if !live_flat[target_start + offset] {
                        continue;
                    }
                    if let AmirOperand::Copy(t) | AmirOperand::Move(t) = arg
                        && let Some(Some(src_flat)) = temp_to_flat.get(t.as_usize())
                        && !live_flat[*src_flat]
                    {
                        live_flat[*src_flat] = true;
                        changed = true;
                    }
                }
            };
            match &block.terminator {
                AmirTerminator::Goto { target, args } => propagate(*target, args),
                AmirTerminator::Branch {
                    if_true,
                    true_args,
                    if_false,
                    false_args,
                    ..
                } => {
                    propagate(*if_true, true_args);
                    propagate(*if_false, false_args);
                }
                AmirTerminator::SwitchInt {
                    targets, otherwise, ..
                } => {
                    for (_, target, args) in targets {
                        propagate(*target, args);
                    }
                    propagate(otherwise.0, &otherwise.1);
                }
                AmirTerminator::Suspend { resume, args, .. } => propagate(*resume, args),
                AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
            }
        }
    }

    if live_flat.iter().all(|&live| live) {
        return false;
    }

    let mut kept_masks: Vec<Vec<bool>> = Vec::with_capacity(func.blocks.len());
    let mut new_block_params = Vec::with_capacity(total_params);
    let mut new_ranges = Vec::with_capacity(func.blocks.len());
    for block in &func.blocks {
        let start = new_block_params.len();
        let mut mask = Vec::with_capacity(block.params.len as usize);
        for flat in block.params.as_range() {
            let keep = live_flat[flat];
            mask.push(keep);
            if keep {
                new_block_params.push(func.block_params[flat].clone());
            }
        }
        kept_masks.push(mask);
        new_ranges.push(DenseRange::new(start, new_block_params.len() - start));
    }

    let filter_args = |target: BlockId, args: &mut Vec<AmirOperand>| {
        let mask = &kept_masks[target.as_usize()];
        let mut idx = 0usize;
        args.retain(|_| {
            let keep = mask[idx];
            idx += 1;
            keep
        });
    };

    for (bi, block) in func.blocks.iter_mut().enumerate() {
        block.params = new_ranges[bi];
        match &mut block.terminator {
            AmirTerminator::Goto { target, args } => filter_args(*target, args),
            AmirTerminator::Branch {
                if_true,
                true_args,
                if_false,
                false_args,
                ..
            } => {
                filter_args(*if_true, true_args);
                filter_args(*if_false, false_args);
            }
            AmirTerminator::SwitchInt {
                targets, otherwise, ..
            } => {
                for (_, target, args) in targets {
                    filter_args(*target, args);
                }
                filter_args(otherwise.0, &mut otherwise.1);
            }
            AmirTerminator::Suspend { resume, args, .. } => filter_args(*resume, args),
            AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
        }
    }
    func.block_params = new_block_params;
    true
}

// ---------------------------------------------------------------------------
// Side-effect / temp helpers
// ---------------------------------------------------------------------------

/// Locals whose slot may be read: the return slot `0`, any place loaded or
/// borrowed (so its address may escape), any destroyed place, and any local
/// whose pointer or indexed view a store writes through (an indexed store may
/// write into external slice/pointer/Vec storage or trap out of bounds).
/// Everything else is write-only.
fn observed_locals(func: &AmirFunc) -> Vec<bool> {
    let mut observed = vec![false; func.locals.len()];
    let mut observe = |local: crate::amir::LocalId| {
        if let Some(slot) = observed.get_mut(local.as_usize()) {
            *slot = true;
        }
    };
    observe(crate::amir::LocalId::from_usize(0));
    for stmt in func.stmts.payloads.iter() {
        match stmt {
            AmirStmt::Assign { rhs, .. } => {
                for_each_rvalue_place(rhs, |place| observe(place.local));
                if let AmirRvalue::RelativeBorrow { local, .. } = rhs {
                    observe(*local);
                }
            }
            AmirStmt::Store { lhs, .. }
                if lhs.projections.iter().any(|projection| {
                    matches!(
                        projection,
                        AmirProjection::Deref
                            | AmirProjection::Index { .. }
                            | AmirProjection::IndexConstant(_)
                    )
                }) =>
            {
                observe(lhs.local);
            }
            AmirStmt::Destroy(place) => observe(place.local),
            _ => {}
        }
    }
    observed
}

fn is_removable_call(
    stmt: &AmirStmt,
    removable_callees: &rustc_hash::FxHashSet<crate::SymbolId>,
) -> bool {
    matches!(
        stmt,
        AmirStmt::Call { callee: AmirOperand::FunctionRef(symbol), .. }
            if removable_callees.contains(symbol)
    )
}

/// A store or storage marker whose local is never observed. Locals outside the
/// table are treated as observed.
fn writes_unobserved_local(stmt: &AmirStmt, observed: &[bool]) -> bool {
    let local = match stmt {
        AmirStmt::Store { lhs, .. } => lhs.local,
        AmirStmt::StorageLive(local) | AmirStmt::StorageDead(local) => *local,
        _ => return false,
    };
    observed.get(local.as_usize()) == Some(&false)
}

fn has_side_effect(stmt: &AmirStmt) -> bool {
    match stmt {
        AmirStmt::Call { .. }
        | AmirStmt::Store { .. }
        | AmirStmt::Free(_)
        | AmirStmt::ArenaRewind(_)
        | AmirStmt::VectorStoreUnaligned { .. }
        | AmirStmt::Assert { .. }
        | AmirStmt::ObserveContractViolation
        | AmirStmt::Destroy(_)
        | AmirStmt::StorageLive(_)
        | AmirStmt::StorageDead(_) => true,
        // A dynamic index may trap, and that trap is observable whether or
        // not the value is used; only `bounds_check_elim` proves it cannot.
        AmirStmt::Assign {
            rhs: AmirRvalue::IndexAccess { in_bounds, .. },
            ..
        } => !in_bounds,
        // Integer division and remainder trap on a zero divisor and division
        // on `MIN / -1`, so an unused quotient still runs.
        AmirStmt::Assign {
            rhs:
                AmirRvalue::Binary {
                    op: crate::ops::BinaryOp::Div | crate::ops::BinaryOp::Mod,
                    ..
                },
            ..
        } => true,
        AmirStmt::Assign {
            rhs: AmirRvalue::Load(place) | AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place),
            ..
        } => place
            .projections
            .iter()
            .any(|projection| matches!(projection, AmirProjection::Index { .. })),
        AmirStmt::Assign { rhs, .. } => matches!(
            rhs,
            AmirRvalue::Alloc(_)
                | AmirRvalue::GenInsert { .. }
                | AmirRvalue::GenGet { .. }
                | AmirRvalue::GenSet { .. }
                | AmirRvalue::GenUpsert { .. }
                | AmirRvalue::GenRemove { .. }
                | AmirRvalue::BlackBox { .. }
        ),
        AmirStmt::Assume(_) | AmirStmt::Nop => false,
    }
}

fn collect_terminator_temps(term: &AmirTerminator) -> SmallVec<[TempId; 4]> {
    // Single source of truth: middle::amir::visit::for_each_terminator_operand.
    // Must include Goto/Suspend/Branch jump args (SSA block-param edges).
    let mut t = SmallVec::new();
    for_each_terminator_operand(term, |op| {
        t.extend(collect_operand_temps(op));
    });
    t
}

fn collect_stmt_temps(stmt: &AmirStmt) -> SmallVec<[TempId; 4]> {
    match stmt {
        AmirStmt::Assign { rhs, .. } => collect_rvalue_temps(rhs),
        AmirStmt::Store { lhs, rhs } => {
            let mut temps = collect_operand_temps(rhs);
            for proj in &lhs.projections {
                if let AmirProjection::Index { index: op, .. } = proj {
                    temps.extend(collect_operand_temps(op));
                }
            }
            temps
        }
        AmirStmt::Call { callee, args, .. } => {
            let mut temps = collect_operand_temps(callee);
            for arg in args {
                temps.extend(collect_operand_temps(arg));
            }
            temps
        }
        AmirStmt::Free(op) | AmirStmt::ArenaRewind(op) => collect_operand_temps(op),
        AmirStmt::VectorStoreUnaligned { dest, value } => {
            let mut temps = collect_operand_temps(dest);
            temps.extend(collect_operand_temps(value));
            temps
        }
        AmirStmt::Assert { condition, .. } | AmirStmt::Assume(condition) => {
            collect_operand_temps(condition)
        }
        AmirStmt::ObserveContractViolation => SmallVec::new(),
        AmirStmt::Destroy(place) => {
            let mut temps = SmallVec::new();
            for proj in &place.projections {
                if let AmirProjection::Index { index: op, .. } = proj {
                    temps.extend(collect_operand_temps(op));
                }
            }
            temps
        }
        AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) | AmirStmt::Nop => SmallVec::new(),
    }
}

fn collect_rvalue_temps(rvalue: &AmirRvalue) -> SmallVec<[TempId; 4]> {
    // Shared visitor keeps DCE in sync with new AmirRvalue variants (RC-ANALYSIS-LOAD).
    let mut t = SmallVec::new();
    for_each_rvalue_operand(rvalue, |op| {
        t.extend(collect_operand_temps(op));
    });
    t
}

fn collect_operand_temps(op: &AmirOperand) -> SmallVec<[TempId; 4]> {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
            let mut v = SmallVec::new();
            v.push(*t);
            v
        }
        _ => SmallVec::new(),
    }
}

#[cfg(test)]
mod tests {

    fn intern_ty(ty: crate::types::ArType) -> crate::types::TypeId {
        // Fresh interner per call is OK in unit tests (pre-interns primitives).
        crate::types::TypeInterner::new().intern(ty)
    }
    use super::*;
    use crate::amir::program::extend_block_range;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirPlace, AmirStmtTable, AmirTemp, BlockId, GenArenaDomain,
        LocalId, TempId,
    };
    use crate::layout::DenseRange;
    use crate::ops::BinaryOp;
    use crate::types::{ArType, Primitive};

    fn int_temp(id: usize) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty: intern_ty(ArType::Primitive(Primitive::Int)),
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    fn bool_temp(id: usize) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty: intern_ty(ArType::Primitive(Primitive::Bool)),
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    fn func(statements: Vec<AmirStmt>, temps: Vec<AmirTemp>) -> AmirFunc {
        let mut stmts = AmirStmtTable::new();
        let mut range = DenseRange::empty();
        for stmt in statements {
            let instr = stmts.push(stmt);
            extend_block_range(&mut range, instr);
        }
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: range,
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: crate::SymbolId::new(0, 0),
            return_type: intern_ty(ArType::Void),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps,
            blocks,

            block_params: Vec::new(),

            stmts,
            cfg,
        }
    }

    #[test]
    fn keeps_call_side_effect() {
        let mut f = func(
            vec![AmirStmt::Call {
                lhs: Some(TempId::from_usize(0)),
                callee: AmirOperand::FunctionRef(crate::SymbolId::new(0, 1)),
                args: smallvec::smallvec![],
                return_borrow: None,
            }],
            vec![bool_temp(0)],
        );
        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 1);
    }

    #[test]
    fn removes_unused_assign() {
        let mut f = func(
            vec![AmirStmt::Assign {
                lhs: TempId::from_usize(1),
                rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
            }],
            vec![bool_temp(0), bool_temp(1)],
        );
        assert!(mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 0);
    }

    #[test]
    fn keeps_gen_operation_when_result_is_unused() {
        let payload_ty = intern_ty(ArType::Primitive(Primitive::Int));
        let mut f = func(
            vec![AmirStmt::Assign {
                lhs: TempId::from_usize(1),
                rhs: AmirRvalue::GenInsert {
                    value: AmirOperand::Copy(TempId::from_usize(0)),
                    payload_ty,
                    arena: GenArenaDomain::CompilerManaged,
                    origin: crate::Span::new(0, 4, 8),
                },
            }],
            vec![int_temp(0), int_temp(1)],
        );

        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 1);
    }

    #[test]
    fn keeps_binary_when_result_is_used() {
        let mut f = func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Constant(AmirConstant::Pool(
                            crate::literal_pool::LiteralId(0),
                        )),
                        right: AmirOperand::Constant(AmirConstant::Pool(
                            crate::literal_pool::LiteralId(1),
                        )),
                    },
                },
                AmirStmt::Store {
                    lhs: AmirPlace {
                        local: LocalId::from_usize(0),
                        projections: smallvec::smallvec![],
                    },
                    rhs: AmirOperand::Copy(TempId::from_usize(1)),
                },
            ],
            vec![int_temp(0), int_temp(1)],
        );
        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 2);
    }

    #[test]
    fn removes_unreachable_chain() {
        // a = b + 1; b = c * 2; c = 5; (all unused) → all removed in one pass
        let mut f = func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(2),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: AmirOperand::Constant(AmirConstant::Bool(true)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Mul,
                        left: AmirOperand::Copy(TempId::from_usize(0)),
                        right: AmirOperand::Constant(AmirConstant::Bool(true)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(0),
                    rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
                },
            ],
            vec![bool_temp(0), bool_temp(1), bool_temp(2)],
        );
        assert!(mark_sweep_dce(&mut f).unwrap());
        // _0 is always live, so the t0 = Use(true) stmt survives.
        // t2 = t1 + true and t1 = t0 * true are correctly removed.
        assert_eq!(f.blocks[0].statements.len, 1);
    }

    #[test]
    fn noop_when_nothing_to_remove() {
        let mut f = func(
            vec![AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::smallvec![],
                },
                rhs: AmirOperand::Constant(AmirConstant::Bool(true)),
            }],
            vec![],
        );
        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 1);
    }

    #[test]
    fn black_box_is_an_observable_root_and_keeps_its_input_definition() {
        let int_ty = intern_ty(ArType::Primitive(Primitive::Int));
        let mut f = func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(2),
                    rhs: AmirRvalue::BlackBox {
                        value: AmirOperand::Copy(TempId::from_usize(1)),
                        value_ty: int_ty,
                    },
                },
            ],
            vec![int_temp(0), int_temp(1), int_temp(2)],
        );
        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 2);
    }

    /// Return slot `_0` is assigned on multiple paths (not SSA). All defs must
    /// stay live — otherwise `--opt` drops `_0 = 1` on one branch.
    #[test]
    fn keeps_all_return_slot_defs_on_branches() {
        let mut stmts = AmirStmtTable::new();
        // bb0: branch
        // bb1: t0 = true; return
        // bb2: t0 = false; return
        let a1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
        });
        let a2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
        });
        let mut r1 = DenseRange::empty();
        let mut r2 = DenseRange::empty();
        extend_block_range(&mut r1, a1);
        extend_block_range(&mut r2, a2);
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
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
                statements: r1,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                statements: r2,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut f = AmirFunc {
            symbol: crate::SymbolId::new(0, 0),
            return_type: intern_ty(ArType::Primitive(Primitive::Bool)),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![bool_temp(0)],
            blocks,

            block_params: Vec::new(),

            stmts,
            cfg,
        };
        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[1].statements.len, 1);
        assert_eq!(f.blocks[2].statements.len, 1);
    }

    /// A result temp can have one def per branch before it is consumed at the
    /// join. DCE must retain both reaching defs; keeping only the last textual
    /// def leaves the live join use undefined after SCCP removes one arm.
    #[test]
    fn keeps_all_branch_defs_for_a_live_join_use() {
        let mut stmts = AmirStmtTable::new();
        let then_def = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
        });
        let else_def = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
        });
        let join_store = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![],
            },
            rhs: AmirOperand::Move(TempId::from_usize(1)),
        });
        let mut then_range = DenseRange::empty();
        extend_block_range(&mut then_range, then_def);
        let mut else_range = DenseRange::empty();
        extend_block_range(&mut else_range, else_def);
        let mut join_range = DenseRange::empty();
        extend_block_range(&mut join_range, join_store);
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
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
                statements: then_range,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                statements: else_range,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                statements: join_range,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut f = AmirFunc {
            symbol: crate::SymbolId::new(0, 0),
            return_type: intern_ty(ArType::Void),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![bool_temp(0), bool_temp(1)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[1].statements.len, 1);
        assert_eq!(f.blocks[2].statements.len, 1);
        assert_eq!(f.blocks[3].statements.len, 1);
    }

    /// Regression: values only used as `Goto` jump args must stay live.
    /// Without this, `--opt` deletes the mul and leaves `goto header(undef)`.
    #[test]
    fn keeps_assign_only_used_as_goto_arg() {
        let mut stmts = AmirStmtTable::new();
        let mut range0 = DenseRange::empty();
        let mut range1 = DenseRange::empty();
        // bb0: t1 = use(true); goto bb1(t1)
        let a0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
        });
        extend_block_range(&mut range0, a0);
        // bb1: return (t0 always-live seed)
        let a1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
        });
        extend_block_range(&mut range1, a1);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: range0,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(TempId::from_usize(1))],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                statements: range1,
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut f = AmirFunc {
            symbol: crate::SymbolId::new(0, 0),
            return_type: intern_ty(ArType::Void),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![bool_temp(0), bool_temp(1)],
            blocks,

            block_params: Vec::new(),

            stmts,
            cfg,
        };
        // t1 is only referenced from Goto.args — must not be removed.
        assert!(!mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 1);
    }

    fn with_int_locals(mut f: AmirFunc, count: usize) -> AmirFunc {
        f.locals = (0..count)
            .map(|id| crate::amir::AmirLocal {
                id: LocalId::from_usize(id),
                ty: intern_ty(ArType::Primitive(Primitive::Int)),
                is_memory: false,
                symbol: None,
                span: crate::Span::new(0, 0, 0),
                use_span: None,
            })
            .collect();
        f
    }

    fn place(local: usize, projections: &[AmirProjection]) -> AmirPlace {
        AmirPlace {
            local: LocalId::from_usize(local),
            projections: projections.iter().cloned().collect(),
        }
    }

    fn store_one(local: usize, projections: &[AmirProjection]) -> Vec<AmirStmt> {
        vec![
            AmirStmt::Assign {
                lhs: TempId::from_usize(1),
                rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
            },
            AmirStmt::StorageLive(LocalId::from_usize(local)),
            AmirStmt::Store {
                lhs: place(local, projections),
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            },
        ]
    }

    #[test]
    fn removes_stores_to_a_local_nothing_reads() {
        let mut f = with_int_locals(func(store_one(1, &[]), vec![int_temp(0), int_temp(1)]), 2);
        assert!(mark_sweep_dce(&mut f).unwrap());
        assert_eq!(f.blocks[0].statements.len, 0);

        let mut field_only = with_int_locals(
            func(
                store_one(1, &[AmirProjection::Field(crate::SymbolId::new(0, 1))]),
                vec![int_temp(0), int_temp(1)],
            ),
            2,
        );
        assert!(mark_sweep_dce(&mut field_only).unwrap());
        assert_eq!(field_only.blocks[0].statements.len, 0);
    }

    #[test]
    fn keeps_stores_to_loaded_destroyed_or_dereferenced_locals() {
        let observers = [
            AmirStmt::Assign {
                lhs: TempId::from_usize(2),
                rhs: AmirRvalue::Load(place(1, &[])),
            },
            AmirStmt::Assign {
                lhs: TempId::from_usize(2),
                rhs: AmirRvalue::Borrow(place(1, &[])),
            },
            AmirStmt::Destroy(place(1, &[])),
        ];
        for observer in observers {
            let mut stmts = store_one(1, &[]);
            stmts.push(observer.clone());
            stmts.push(AmirStmt::Call {
                lhs: None,
                callee: AmirOperand::FunctionRef(crate::SymbolId::new(0, 1)),
                args: smallvec::smallvec![AmirOperand::Copy(TempId::from_usize(2))],
                return_borrow: None,
            });
            let mut f =
                with_int_locals(func(stmts, vec![int_temp(0), int_temp(1), int_temp(2)]), 2);
            mark_sweep_dce(&mut f).unwrap();
            let kept: Vec<_> = f.block_stmts(BlockId::from_usize(0)).collect();
            assert!(
                kept.iter()
                    .any(|stmt| matches!(stmt, AmirStmt::Store { .. })),
                "store must survive {observer:?}"
            );
        }

        let mut through_pointer = with_int_locals(
            func(
                store_one(1, &[AmirProjection::Deref]),
                vec![int_temp(0), int_temp(1)],
            ),
            2,
        );
        assert!(!mark_sweep_dce(&mut through_pointer).unwrap());
        assert_eq!(through_pointer.blocks[0].statements.len, 3);
    }

    #[test]
    fn keeps_slice_init_and_indexed_stores_when_slice_local_is_otherwise_unread() {
        let make_slice = AmirStmt::Call {
            lhs: Some(TempId::from_usize(2)),
            callee: AmirOperand::FunctionRef(crate::SymbolId::new(0, 9)),
            args: smallvec::smallvec![],
            return_borrow: None,
        };
        let init_slice_local = AmirStmt::Store {
            lhs: place(1, &[]),
            rhs: AmirOperand::Copy(TempId::from_usize(2)),
        };
        let idx_val = AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
        };
        let dynamic_indexed_store = AmirStmt::Store {
            lhs: place(
                1,
                &[AmirProjection::Index {
                    index: AmirOperand::Copy(TempId::from_usize(1)),
                    in_bounds: false,
                }],
            ),
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        };
        let mut with_dynamic = with_int_locals(
            func(
                vec![
                    make_slice.clone(),
                    AmirStmt::StorageLive(LocalId::from_usize(1)),
                    init_slice_local.clone(),
                    idx_val.clone(),
                    dynamic_indexed_store,
                ],
                vec![int_temp(0), int_temp(1), int_temp(2)],
            ),
            2,
        );
        assert!(!mark_sweep_dce(&mut with_dynamic).unwrap());
        assert_eq!(with_dynamic.blocks[0].statements.len, 5);

        let const_indexed_store = AmirStmt::Store {
            lhs: place(1, &[AmirProjection::IndexConstant(0)]),
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        };
        let mut with_const = with_int_locals(
            func(
                vec![
                    make_slice,
                    AmirStmt::StorageLive(LocalId::from_usize(1)),
                    init_slice_local,
                    idx_val,
                    const_indexed_store,
                ],
                vec![int_temp(0), int_temp(1), int_temp(2)],
            ),
            2,
        );
        assert!(!mark_sweep_dce(&mut with_const).unwrap());
        assert_eq!(with_const.blocks[0].statements.len, 5);
    }

    #[test]
    fn drops_an_unused_removable_call_but_keeps_used_or_effectful_ones() {
        let pure = crate::SymbolId::new(0, 7);
        let effectful = crate::SymbolId::new(0, 8);
        let call = |lhs: usize, callee| AmirStmt::Call {
            lhs: Some(TempId::from_usize(lhs)),
            callee: AmirOperand::FunctionRef(callee),
            args: smallvec::smallvec![AmirOperand::Copy(TempId::from_usize(1))],
            return_borrow: None,
        };
        let removable = [pure].into_iter().collect();
        let mut f = func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
                },
                call(2, pure),
                call(3, effectful),
            ],
            vec![int_temp(0), int_temp(1), int_temp(2), int_temp(3)],
        );
        assert!(mark_sweep_dce_with_removable_calls(&mut f, &removable).unwrap());
        let kept: Vec<_> = f.block_stmts(BlockId::from_usize(0)).cloned().collect();
        assert!(
            matches!(kept.as_slice(), [AmirStmt::Assign { .. }, AmirStmt::Call { callee: AmirOperand::FunctionRef(symbol), .. }] if *symbol == effectful)
        );

        let mut used = func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
                },
                call(2, pure),
                AmirStmt::Store {
                    lhs: AmirPlace {
                        local: LocalId::from_usize(0),
                        projections: smallvec::smallvec![],
                    },
                    rhs: AmirOperand::Copy(TempId::from_usize(2)),
                },
            ],
            vec![int_temp(0), int_temp(1), int_temp(2)],
        );
        assert!(!mark_sweep_dce_with_removable_calls(&mut used, &removable).unwrap());
        assert_eq!(used.blocks[0].statements.len, 3);
    }

    #[test]
    fn overlapping_statement_ranges_return_ice() {
        let mut stmts = AmirStmtTable::new();
        stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
        });
        let blocks = (0..2)
            .map(|id| AmirBasicBlock {
                id: BlockId::from_usize(id),
                statements: DenseRange::new(0, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            })
            .collect::<Vec<_>>();
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut f = AmirFunc {
            symbol: crate::SymbolId::new(0, 0),
            return_type: intern_ty(ArType::Primitive(Primitive::Int)),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![int_temp(0), int_temp(1)],
            blocks,

            block_params: Vec::new(),

            stmts,
            cfg,
        };

        let error = mark_sweep_dce(&mut f).unwrap_err();
        assert_eq!(error.code, DiagCode::ICEO001);
    }

    #[test]
    fn prunes_dead_cyclic_aggregate_block_param_and_unlocks_scratch_safety() {
        let interner = crate::types::TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let tuple_ty = interner.intern(ArType::Tuple(interner.push_type_args(&[int_ty, int_ty])));
        let span = Span::new(0, 0, 0);
        let mut symbols = crate::SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(scope, "probe", crate::SymbolKind::Func, span)
            .expect("define probe");

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Tuple {
                items: vec![
                    AmirOperand::Copy(TempId::from_usize(0)),
                    AmirOperand::Copy(TempId::from_usize(0)),
                ],
            },
        });
        let s0_c = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s0_c);

        // bb1(loop_i: int, dead_tup: (int, int)) -> reads loop_i, passes dead_tup back unchanged.
        let mut r2 = DenseRange::empty();
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Use(AmirOperand::Copy(TempId::from_usize(3))),
        });
        crate::amir::program::extend_block_range(&mut r2, s2);

        let mut r3 = DenseRange::empty();
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Copy(TempId::from_usize(3))),
        });
        crate::amir::program::extend_block_range(&mut r3, s3);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![
                        AmirOperand::Copy(TempId::from_usize(0)),
                        AmirOperand::Move(TempId::from_usize(1)),
                    ],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 2),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(2)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![
                        AmirOperand::Move(TempId::from_usize(5)),
                        AmirOperand::Move(TempId::from_usize(4)),
                    ],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: r3,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mut f = AmirFunc {
            symbol: sym,
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: vec![
                crate::amir::AmirLocal {
                    id: LocalId::from_usize(0),
                    ty: int_ty,
                    is_memory: false,
                    symbol: None,
                    span,
                    use_span: None,
                },
                crate::amir::AmirLocal {
                    id: LocalId::from_usize(1),
                    ty: int_ty,
                    is_memory: false,
                    symbol: None,
                    span,
                    use_span: None,
                },
                crate::amir::AmirLocal {
                    id: LocalId::from_usize(2),
                    ty: tuple_ty,
                    is_memory: false,
                    symbol: None,
                    span,
                    use_span: None,
                },
            ],
            temps: vec![
                mk_t(0, int_ty),
                mk_t(1, tuple_ty),
                mk_t(2, bool_ty),
                mk_t(3, int_ty),
                mk_t(4, tuple_ty),
                mk_t(5, int_ty),
            ],
            blocks,
            block_params: vec![
                crate::amir::BlockParam {
                    id: TempId::from_usize(3),
                    local: LocalId::from_usize(1),
                    ty: int_ty,
                    from: None,
                    moved: false,
                },
                crate::amir::BlockParam {
                    id: TempId::from_usize(4),
                    local: LocalId::from_usize(2),
                    ty: tuple_ty,
                    from: None,
                    moved: false,
                },
            ],
            stmts,
            cfg,
        };

        assert!(!crate::aggregate_storage::function_scratch_safe(
            &f,
            &symbols,
            &interner,
            crate::aggregate_storage::ScratchResultAbi::CallerOwnedAggregates,
            None,
        ));
        assert!(prune_dead_block_params(&mut f));
        assert_eq!(f.block_params.len(), 1);
        assert_eq!(f.block_params[0].id, TempId::from_usize(3));
        assert!(crate::aggregate_storage::function_scratch_safe(
            &f,
            &symbols,
            &interner,
            crate::aggregate_storage::ScratchResultAbi::CallerOwnedAggregates,
            None,
        ));
        let issues = crate::amir_validate::validate_amir_func(&f, &symbols, &interner);
        assert!(issues.is_empty(), "{issues:?}");
    }
}
