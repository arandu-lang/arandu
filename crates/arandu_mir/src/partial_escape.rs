//! Flow-sensitive Partial Escape Analysis (PEA) and stack promotion (`OPT.7`).
//!
//! Prior art: Stadler, Würthinger & Mössenböck (*Partial Escape Analysis and
//! Scalar Replacement*, CGO '14 — Graal) and Swift OSSA stack promotion.
//!
//! - **Part 1A (`GenInsert` scalarization + lazy materialization)**:
//!   Tracks `GenInsert` allocation handles and their direct aliases across the
//!   CFG. If a generational handle never escapes, its `GenInsert`/`GenGet`/
//!   `GenSet`/`GenRemove` graph is scalarized onto a private stack local
//!   (respecting use-after-`GenRemove` trap ordering). When it escapes only along
//!   cold branches while at least one return path stays heap-free, stack storage
//!   serves the hot path and `GenInsert` materialization is inserted lazily at
//!   the earliest dominated escape points.
//! - **Part 1B (Non-escaping `ArenaAlloc` / small `Alloc` promotion)**:
//!   Promotes bounded (`1..=256` bytes), loop-free, non-escaping linear
//!   `ArenaAlloc` or `Alloc` slots whose single pointer local is only accessed
//!   via `[*ptr ...]` projections onto direct stack `AmirLocal` storage.

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::smallvec;

use crate::Span;
use crate::alias_analysis::PlaceAliasAnalysis;
use crate::amir::visit::{
    for_each_rvalue_operand, for_each_stmt_operand, for_each_stmt_operand_mut,
    for_each_terminator_operand, for_each_terminator_operand_mut,
};
use crate::amir::{
    AmirBasicBlock, AmirConstant, AmirFunc, AmirLocal, AmirOperand, AmirPlace, AmirProjection,
    AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp, AmirTerminator, BlockId, Dominators,
    GenArenaDomain, InstrId, LocalId, TempId,
};
use crate::layout::DenseRange;
use crate::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use crate::loop_info::LoopForest;
use crate::types::{ArType, Primitive, TypeId, TypeInterner};

const MAX_STACK_PROMOTED_ALLOC_BYTES: u32 = 256;

/// Summary counters produced by one [`run_partial_escape`] invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartialEscapeStats {
    pub gen_eliminated: usize,
    pub gen_lazy_materialized: usize,
    pub alloc_stack_promoted: usize,
}

impl PartialEscapeStats {
    #[must_use]
    pub const fn total_changes(self) -> usize {
        self.gen_eliminated + self.gen_lazy_materialized + self.alloc_stack_promoted
    }
}

/// Runs Partial Escape Analysis (`GenInsert` elimination/lazy materialization)
/// and small non-escaping `ArenaAlloc`/`Alloc` stack promotion on `func`.
pub(crate) fn run_partial_escape(
    func: &mut AmirFunc,
    doms: &Dominators,
    loops: &LoopForest,
    alias: &PlaceAliasAnalysis,
    interner: Option<&TypeInterner>,
    literal_pool: &AmirLiteralPool,
) -> PartialEscapeStats {
    let mut stats = PartialEscapeStats::default();
    if func.blocks.is_empty()
        || func.stmts.is_empty()
        || func
            .blocks
            .iter()
            .any(|b| matches!(b.terminator, AmirTerminator::Suspend { .. }))
    {
        return stats;
    }

    promote_non_escaping_gen_allocs(func, doms, loops, interner, &mut stats);
    promote_non_escaping_heap_allocs(func, loops, alias, interner, literal_pool, &mut stats);
    stats
}

#[derive(Clone)]
struct GenCandidate {
    root_block: BlockId,
    root_stmt: InstrId,
    root_temp: TempId,
    init_value: AmirOperand,
    payload_ty: TypeId,
    arena: GenArenaDomain,
    origin: Span,
}

fn replace_stmt(func: &mut AmirFunc, id: InstrId, stmt: AmirStmt) {
    let kind = stmt.kind();
    if let Some(slot) = func.stmts.get_mut(id) {
        *slot = stmt;
        func.stmts.kinds[id] = kind;
    }
}

fn operand_temp(op: &AmirOperand) -> Option<TempId> {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => Some(*t),
        AmirOperand::Constant(_) | AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => None,
    }
}

fn operand_mentions_any(op: &AmirOperand, set: &FxHashSet<TempId>) -> bool {
    operand_temp(op).is_some_and(|t| set.contains(&t))
}

fn temp_is_copy_safe(op: &AmirOperand, func: &AmirFunc, interner: Option<&TypeInterner>) -> bool {
    match op {
        AmirOperand::Constant(_) => true,
        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
            func.temps.get(t.as_usize()).is_some_and(|m| m.is_copy)
        }
        AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => {
            let _ = interner;
            true
        }
    }
}

fn collect_def_counts(func: &AmirFunc) -> Vec<u32> {
    let mut def_counts = vec![0u32; func.temps.len()];
    for &p in &func.params {
        if let Some(c) = def_counts.get_mut(p.as_usize()) {
            *c += 1;
        }
    }
    if let Some(r) = &func.receiver
        && let Some(c) = def_counts.get_mut(r.temp.as_usize())
    {
        *c += 1;
    }
    for bp in &func.block_params {
        if let Some(c) = def_counts.get_mut(bp.id.as_usize()) {
            *c += 1;
        }
    }
    for stmt in func.stmts.payloads.iter() {
        match stmt {
            AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } => {
                if let Some(c) = def_counts.get_mut(lhs.as_usize()) {
                    *c += 1;
                }
            }
            _ => {}
        }
    }
    def_counts
}

fn block_reachability(func: &AmirFunc, start: BlockId) -> Vec<bool> {
    let n = func.blocks.len();
    let mut visited = vec![false; n];
    if start.as_usize() >= n {
        return visited;
    }
    let mut stack = vec![start];
    while let Some(bid) = stack.pop() {
        let idx = bid.as_usize();
        if idx >= n || visited[idx] {
            continue;
        }
        visited[idx] = true;
        for &succ in func.successors(bid) {
            if succ.as_usize() < n && !visited[succ.as_usize()] {
                stack.push(succ);
            }
        }
    }
    visited
}

fn block_mentions_any(func: &AmirFunc, bid: BlockId, set: &FxHashSet<TempId>) -> bool {
    for sid in func.block_stmt_ids(bid) {
        let stmt = func.stmt(sid);
        let mut hit = match stmt {
            AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } => {
                set.contains(lhs)
            }
            _ => false,
        };
        if !hit {
            for_each_stmt_operand(stmt, |op| {
                if operand_mentions_any(op, set) {
                    hit = true;
                }
            });
        }
        if hit {
            return true;
        }
    }
    let mut term_hit = false;
    for_each_terminator_operand(&func.block(bid).terminator, |op| {
        if operand_mentions_any(op, set) {
            term_hit = true;
        }
    });
    term_hit
}

fn promote_non_escaping_gen_allocs(
    func: &mut AmirFunc,
    doms: &Dominators,
    loops: &LoopForest,
    interner: Option<&TypeInterner>,
    stats: &mut PartialEscapeStats,
) {
    let mut candidates = Vec::new();
    let def_counts = collect_def_counts(func);

    for bi in 0..func.blocks.len() {
        let bid = BlockId::from_usize(bi);
        if doms.immediate_dominator(bid).is_none() {
            continue;
        }
        for sid in func.block_stmt_ids(bid) {
            if let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::GenInsert {
                        value,
                        payload_ty,
                        arena,
                        origin,
                    },
            } = func.stmt(sid)
                && def_counts.get(lhs.as_usize()).copied().unwrap_or(0) == 1
                && temp_is_copy_safe(value, func, interner)
            {
                candidates.push(GenCandidate {
                    root_block: bid,
                    root_stmt: sid,
                    root_temp: *lhs,
                    init_value: *value,
                    payload_ty: *payload_ty,
                    arena: *arena,
                    origin: *origin,
                });
            }
        }
    }

    for cand in candidates {
        let def_counts = collect_def_counts(func);
        if !matches!(
            func.stmt(cand.root_stmt),
            AmirStmt::Assign {
                rhs: AmirRvalue::GenInsert { .. },
                ..
            }
        ) {
            continue;
        }

        // Build transitive alias set from single-def copies and single-def GenSet handles.
        let mut alias_set = FxHashSet::default();
        let mut alias_defs: FxHashMap<TempId, BlockId> = FxHashMap::default();
        alias_set.insert(cand.root_temp);
        alias_defs.insert(cand.root_temp, cand.root_block);

        let mut alias_stmts: Vec<(BlockId, InstrId)> = Vec::new();
        let mut grew = true;
        while grew {
            grew = false;
            for bi in 0..func.blocks.len() {
                let bid = BlockId::from_usize(bi);
                for sid in func.block_stmt_ids(bid) {
                    if let AmirStmt::Assign { lhs, rhs } = func.stmt(sid) {
                        if def_counts.get(lhs.as_usize()).copied().unwrap_or(0) != 1
                            || alias_set.contains(lhs)
                        {
                            continue;
                        }
                        let is_alias = match rhs {
                            AmirRvalue::Use(op) => operand_mentions_any(op, &alias_set),
                            AmirRvalue::GenSet { gen_ref, value, .. } => {
                                operand_mentions_any(gen_ref, &alias_set)
                                    && !operand_mentions_any(value, &alias_set)
                            }
                            _ => false,
                        };
                        if is_alias && alias_set.insert(*lhs) {
                            alias_defs.insert(*lhs, bid);
                            if matches!(rhs, AmirRvalue::Use(_)) {
                                alias_stmts.push((bid, sid));
                            }
                            grew = true;
                        }
                    }
                }
            }
        }

        // Classify all uses across blocks.
        let mut payload_is_copy = temp_is_copy_safe(&cand.init_value, func, interner);
        let mut gen_gets: Vec<(BlockId, InstrId, TempId, TypeId)> = Vec::new();
        let mut gen_sets: Vec<(BlockId, InstrId, AmirOperand)> = Vec::new();
        let mut gen_removes: Vec<(BlockId, InstrId, usize)> = Vec::new();
        let mut escape_events: Vec<(BlockId, usize)> = Vec::new();
        let mut gen_op_blocks: Vec<(BlockId, usize, bool)> = Vec::new(); // (bid, stmt_pos, is_read_or_write)
        let mut malformed = false;

        for bi in 0..func.blocks.len() {
            let bid = BlockId::from_usize(bi);
            if doms.immediate_dominator(bid).is_none() {
                continue;
            }
            let stmt_ids: Vec<InstrId> = func.block_stmt_ids(bid).collect();
            for (pos, &sid) in stmt_ids.iter().enumerate() {
                if sid == cand.root_stmt {
                    continue;
                }
                let stmt = func.stmt(sid);
                match stmt {
                    AmirStmt::Assign { lhs, rhs } => {
                        if matches!(rhs, AmirRvalue::Use(op) if alias_set.contains(lhs) && operand_mentions_any(op, &alias_set))
                        {
                            continue;
                        }
                        match rhs {
                            AmirRvalue::GenGet {
                                gen_ref,
                                payload_ty,
                                ..
                            } if operand_mentions_any(gen_ref, &alias_set) => {
                                if *payload_ty != cand.payload_ty
                                    || func.temps.get(lhs.as_usize()).is_none_or(|m| !m.is_copy)
                                {
                                    malformed = true;
                                    break;
                                }
                                gen_gets.push((bid, sid, *lhs, *payload_ty));
                                gen_op_blocks.push((bid, pos, true));
                                continue;
                            }
                            AmirRvalue::GenSet {
                                gen_ref,
                                value,
                                payload_ty,
                                ..
                            } if operand_mentions_any(gen_ref, &alias_set) => {
                                if *payload_ty != cand.payload_ty
                                    || operand_mentions_any(value, &alias_set)
                                {
                                    malformed = true;
                                    break;
                                }
                                if !temp_is_copy_safe(value, func, interner) {
                                    payload_is_copy = false;
                                }
                                gen_sets.push((bid, sid, *value));
                                gen_op_blocks.push((bid, pos, true));
                                continue;
                            }
                            AmirRvalue::GenRemove { gen_ref, .. }
                                if operand_mentions_any(gen_ref, &alias_set) =>
                            {
                                gen_removes.push((bid, sid, pos));
                                gen_op_blocks.push((bid, pos, false));
                                continue;
                            }
                            _ => {}
                        }
                        let mut uses_alias = false;
                        for_each_rvalue_operand(rhs, |op| {
                            if operand_mentions_any(op, &alias_set) {
                                uses_alias = true;
                            }
                        });
                        if uses_alias {
                            escape_events.push((bid, pos));
                        }
                    }
                    _ => {
                        let mut uses_alias = false;
                        for_each_stmt_operand(stmt, |op| {
                            if operand_mentions_any(op, &alias_set) {
                                uses_alias = true;
                            }
                        });
                        if uses_alias {
                            escape_events.push((bid, pos));
                        }
                    }
                }
            }
            if malformed {
                break;
            }
            let mut term_uses_alias = false;
            for_each_terminator_operand(&func.block(bid).terminator, |op| {
                if operand_mentions_any(op, &alias_set) {
                    term_uses_alias = true;
                }
            });
            if term_uses_alias {
                escape_events.push((bid, stmt_ids.len()));
            }
        }

        if malformed || !payload_is_copy {
            continue;
        }

        if escape_events.is_empty() {
            // Subcase 1A-i: Full scalarization (check no GenGet/GenSet reachable after any GenRemove).
            let mut remove_breaks_trap = false;
            for &(rem_bid, _, rem_pos) in &gen_removes {
                let reachable = block_reachability(func, rem_bid);
                for &(op_bid, op_pos, is_rw) in &gen_op_blocks {
                    if !is_rw {
                        continue;
                    }
                    if op_bid == rem_bid && op_pos > rem_pos {
                        remove_breaks_trap = true;
                        break;
                    }
                    if op_bid != rem_bid && reachable[op_bid.as_usize()] {
                        remove_breaks_trap = true;
                        break;
                    }
                }
                if remove_breaks_trap {
                    break;
                }
            }
            if remove_breaks_trap {
                continue;
            }

            let slot = alloc_stack_local(func, cand.payload_ty, cand.origin, false);
            let place = AmirPlace {
                local: slot,
                projections: smallvec![],
            };
            replace_stmt(
                func,
                cand.root_stmt,
                AmirStmt::Store {
                    lhs: place.clone(),
                    rhs: cand.init_value,
                },
            );
            for &(_, sid, lhs, _) in &gen_gets {
                replace_stmt(
                    func,
                    sid,
                    AmirStmt::Assign {
                        lhs,
                        rhs: AmirRvalue::Load(place.clone()),
                    },
                );
            }
            for &(_, sid, val) in &gen_sets {
                replace_stmt(
                    func,
                    sid,
                    AmirStmt::Store {
                        lhs: place.clone(),
                        rhs: val,
                    },
                );
            }
            for &(_, sid, _) in &gen_removes {
                replace_stmt(func, sid, AmirStmt::Nop);
            }
            for &(_, sid) in &alias_stmts {
                replace_stmt(func, sid, AmirStmt::Nop);
            }
            stats.gen_eliminated += 1;
            continue;
        }

        // Subcase 1A-ii: Partial Escape + Lazy Materialization on cold branches.
        if loops.loop_for(cand.root_block).is_some()
            || !gen_removes.is_empty()
            || escape_events
                .iter()
                .any(|&(eb, _)| eb == cand.root_block || loops.loop_for(eb).is_some())
            || !escape_events
                .iter()
                .all(|&(eb, _)| doms.dominates(cand.root_block, eb))
        {
            continue;
        }

        // Compute minimal escape roots (no root reachable from another escape root) and
        // track the earliest position within each root block.
        let mut earliest_pos_by_block: FxHashMap<BlockId, usize> = FxHashMap::default();
        for &(eb, pos) in &escape_events {
            earliest_pos_by_block
                .entry(eb)
                .and_modify(|cur| *cur = (*cur).min(pos))
                .or_insert(pos);
        }
        let escape_blocks: Vec<BlockId> = {
            let mut v: Vec<_> = earliest_pos_by_block.keys().copied().collect();
            v.sort_by_key(|b| b.as_usize());
            v
        };

        let mut roots: Vec<(BlockId, usize)> = Vec::new();
        for &eb in &escape_blocks {
            let dominated_by_other = escape_blocks
                .iter()
                .any(|&other| other != eb && doms.dominates(other, eb));
            if !dominated_by_other {
                roots.push((eb, earliest_pos_by_block[&eb]));
            }
        }
        if roots.is_empty() {
            continue;
        }

        // Must have at least one reachable return block NOT dominated by any escape root (hot path).
        let has_hot_return = func.blocks.iter().any(|b| {
            doms.immediate_dominator(b.id).is_some()
                && matches!(b.terminator, AmirTerminator::Return)
                && !roots.iter().any(|&(rb, _)| doms.dominates(rb, b.id))
        });
        if !has_hot_return {
            continue;
        }

        // Verify strict DomTree cut: every block reachable from a root (other than through the
        // root itself cleanly dominated by that root) must NOT merge back and use `alias_set`.
        let mut cut_ok = true;
        for &(rb, _) in &roots {
            let reach = block_reachability(func, rb);
            for (bi, &is_reach) in reach.iter().enumerate() {
                let bid = BlockId::from_usize(bi);
                if is_reach && !doms.dominates(rb, bid) && block_mentions_any(func, bid, &alias_set)
                {
                    cut_ok = false;
                    break;
                }
            }
            if !cut_ok {
                break;
            }
        }
        if !cut_ok {
            continue;
        }

        // Ensure no statement in an unescaped block reads/writes `GenSet`/`GenGet` results defined
        // inside an escape subtree, and adjust root insertion point if an alias def or Gen op inside
        // the root block precedes the escape position.
        let is_escaped_block = |bid: BlockId| roots.iter().any(|&(rb, _)| doms.dominates(rb, bid));
        let mut root_insert_pos: Vec<(BlockId, usize)> = Vec::with_capacity(roots.len());
        for &(rb, esc_pos) in &roots {
            let mut pos = esc_pos;
            for &(bid, sid, _, _) in &gen_gets {
                if bid == rb
                    && let Some(idx) = func.block_stmt_ids(rb).position(|id| id == sid)
                {
                    pos = pos.min(idx);
                }
            }
            for &(bid, sid, _) in &gen_sets {
                if bid == rb
                    && let Some(idx) = func.block_stmt_ids(rb).position(|id| id == sid)
                {
                    pos = pos.min(idx);
                }
            }
            root_insert_pos.push((rb, pos));
        }

        // Verify no alias temp defined inside one escape root escapes across to another block outside its subtree.
        let mut cross_root_leak = false;
        for (&temp, &def_bid) in &alias_defs {
            if is_escaped_block(def_bid) {
                let Some((owner_root, _)) = root_insert_pos
                    .iter()
                    .find(|&&(rb, _)| doms.dominates(rb, def_bid))
                else {
                    cross_root_leak = true;
                    break;
                };
                for bi in 0..func.blocks.len() {
                    let bid = BlockId::from_usize(bi);
                    if !doms.dominates(*owner_root, bid)
                        && block_mentions_any(func, bid, &FxHashSet::from_iter([temp]))
                    {
                        cross_root_leak = true;
                        break;
                    }
                }
                if cross_root_leak {
                    break;
                }
            }
        }
        if cross_root_leak {
            continue;
        }

        // Commit lazy materialization:
        let slot = alloc_stack_local(func, cand.payload_ty, cand.origin, false);
        let place = AmirPlace {
            local: slot,
            projections: smallvec![],
        };

        // 1. Replace root GenInsert -> Store(slot, init_value).
        replace_stmt(
            func,
            cand.root_stmt,
            AmirStmt::Store {
                lhs: place.clone(),
                rhs: cand.init_value,
            },
        );

        // 2. On all non-escaped blocks, scalarize GenGet/GenSet/alias copies.
        for &(bid, sid, lhs, _) in &gen_gets {
            if !is_escaped_block(bid) {
                replace_stmt(
                    func,
                    sid,
                    AmirStmt::Assign {
                        lhs,
                        rhs: AmirRvalue::Load(place.clone()),
                    },
                );
            }
        }
        for &(bid, sid, val) in &gen_sets {
            if !is_escaped_block(bid) {
                replace_stmt(
                    func,
                    sid,
                    AmirStmt::Store {
                        lhs: place.clone(),
                        rhs: val,
                    },
                );
            }
        }
        for &(bid, sid) in &alias_stmts {
            if !is_escaped_block(bid) {
                replace_stmt(func, sid, AmirStmt::Nop);
            }
        }

        // Temps killed by scalarization on the non-escaped path must be remapped to each
        // escape root's freshly materialized handle inside that escape subtree.
        let killed_temps: FxHashSet<TempId> = alias_defs
            .iter()
            .filter(|(_, def_bid)| !is_escaped_block(**def_bid))
            .map(|(t, _)| *t)
            .collect();

        // 3. Allocate materialized handles per escape root and remap uses inside escaped subtrees.
        let mut insertions: FxHashMap<BlockId, (usize, AmirStmt, AmirStmt)> = FxHashMap::default();
        let mut mat_by_root: Vec<(BlockId, usize, TempId)> =
            Vec::with_capacity(root_insert_pos.len());
        for (idx, &(rb, pos)) in root_insert_pos.iter().enumerate() {
            let load_tmp = alloc_temp(func, cand.payload_ty, true, cand.origin);
            let mat_handle = if idx == 0 && root_insert_pos.len() == 1 {
                // Can reuse original root_temp safely when there is only one escape root.
                cand.root_temp
            } else {
                let gen_ty = func
                    .temps
                    .get(cand.root_temp.as_usize())
                    .map_or(cand.payload_ty, |t| t.ty);
                alloc_temp(func, gen_ty, true, cand.origin)
            };
            let load_stmt = AmirStmt::Assign {
                lhs: load_tmp,
                rhs: AmirRvalue::Load(place.clone()),
            };
            let gen_stmt = AmirStmt::Assign {
                lhs: mat_handle,
                rhs: AmirRvalue::GenInsert {
                    value: AmirOperand::Copy(load_tmp),
                    payload_ty: cand.payload_ty,
                    arena: cand.arena,
                    origin: cand.origin,
                },
            };
            insertions.insert(rb, (pos, load_stmt, gen_stmt));
            mat_by_root.push((rb, pos, mat_handle));
        }

        for &(rb, ins_pos, mat_handle) in &mat_by_root {
            for bi in 0..func.blocks.len() {
                let bid = BlockId::from_usize(bi);
                if !doms.dominates(rb, bid) {
                    continue;
                }
                let sids: Vec<InstrId> = func.block_stmt_ids(bid).collect();
                for (stmt_pos, sid) in sids.into_iter().enumerate() {
                    if bid == rb && stmt_pos < ins_pos {
                        continue;
                    }
                    if let Some(stmt) = func.stmts.get_mut(sid) {
                        for_each_stmt_operand_mut(stmt, |op| {
                            remap_killed_operand(op, &killed_temps, mat_handle);
                        });
                    }
                }
                for_each_terminator_operand_mut(&mut func.blocks[bi].terminator, |op| {
                    remap_killed_operand(op, &killed_temps, mat_handle);
                });
            }
        }

        rebuild_stmts_with_insertions(func, insertions);
        stats.gen_lazy_materialized += 1;
    }
}

fn remap_killed_operand(op: &mut AmirOperand, killed: &FxHashSet<TempId>, mat_handle: TempId) {
    match op {
        AmirOperand::Copy(t) if killed.contains(t) => *t = mat_handle,
        AmirOperand::Move(t) if killed.contains(t) => *t = mat_handle,
        _ => {}
    }
}

fn rebuild_stmts_with_insertions(
    func: &mut AmirFunc,
    mut insertions: FxHashMap<BlockId, (usize, AmirStmt, AmirStmt)>,
) {
    if insertions.is_empty() {
        return;
    }
    let mut table = AmirStmtTable::new();
    let mut new_blocks = Vec::with_capacity(func.blocks.len());
    for bi in 0..func.blocks.len() {
        let block = &func.blocks[bi];
        let ins = insertions.remove(&block.id);
        let start = table.len();
        let sids: Vec<InstrId> = block.statements.iter_ids::<InstrId>().collect();
        for (pos, sid) in sids.iter().enumerate() {
            if let Some((ins_pos, ref s_load, ref s_gen)) = ins
                && pos == ins_pos
            {
                let _ = table.push(s_load.clone());
                let _ = table.push(s_gen.clone());
            }
            let _ = table.push(func.stmt(*sid).clone());
        }
        if let Some((ins_pos, s_load, s_gen)) = ins
            && ins_pos >= sids.len()
        {
            let _ = table.push(s_load);
            let _ = table.push(s_gen);
        }
        let len = table.len() - start;
        new_blocks.push(AmirBasicBlock {
            id: block.id,
            params: block.params,
            statements: DenseRange::new(start, len),
            terminator: block.terminator.clone(),
        });
    }
    func.stmts = table;
    func.blocks = new_blocks;
}

fn alloc_stack_local(func: &mut AmirFunc, ty: TypeId, span: Span, is_memory: bool) -> LocalId {
    let id = LocalId::from_usize(func.locals.len());
    func.locals.push(AmirLocal {
        id,
        ty,
        is_memory,
        symbol: None,
        span,
        use_span: None,
    });
    id
}

fn alloc_temp(func: &mut AmirFunc, ty: TypeId, is_copy: bool, span: Span) -> TempId {
    let id = TempId::from_usize(func.temps.len());
    func.temps.push(AmirTemp {
        id,
        ty,
        is_copy,
        is_nullable: false,
        span,
    });
    id
}

fn is_scalar_copy_type(ty: TypeId, interner: Option<&TypeInterner>) -> bool {
    let Some(interner) = interner else {
        return false;
    };
    matches!(
        interner.resolve(ty),
        ArType::Primitive(Primitive::Bool | Primitive::Char)
    ) || matches!(interner.resolve(ty), ArType::Primitive(p) if p.is_numeric())
}

fn resolve_const_alloc_size(op: &AmirOperand, literal_pool: &AmirLiteralPool) -> Option<u32> {
    let AmirOperand::Constant(AmirConstant::Pool(lit_id)) = op else {
        return None;
    };
    let AmirLiteralEntry::Int(text) = literal_pool.get(*lit_id) else {
        return None;
    };
    let n = parse_int_literal(text)?;
    if n > 0 && n <= i128::from(MAX_STACK_PROMOTED_ALLOC_BYTES) {
        u32::try_from(n).ok()
    } else {
        None
    }
}

fn promote_non_escaping_heap_allocs(
    func: &mut AmirFunc,
    loops: &LoopForest,
    alias: &PlaceAliasAnalysis,
    interner: Option<&TypeInterner>,
    literal_pool: &AmirLiteralPool,
    stats: &mut PartialEscapeStats,
) {
    let def_counts = collect_def_counts(func);
    let mut allocs: Vec<(BlockId, InstrId, TempId, TypeId, Span)> = Vec::new();

    for bi in 0..func.blocks.len() {
        let bid = BlockId::from_usize(bi);
        if loops.loop_for(bid).is_some() {
            continue;
        }
        for sid in func.block_stmt_ids(bid) {
            let AmirStmt::Assign { lhs, rhs } = func.stmt(sid) else {
                continue;
            };
            if def_counts.get(lhs.as_usize()).copied().unwrap_or(0) != 1 {
                continue;
            }
            let span = func
                .temps
                .get(lhs.as_usize())
                .map_or_else(|| Span::new(func.symbol.file_id, 0, 0), |t| t.span);
            match rhs {
                AmirRvalue::ArenaAlloc {
                    size, payload_ty, ..
                } if *size > 0 && *size <= MAX_STACK_PROMOTED_ALLOC_BYTES => {
                    if let Some(interner) = interner {
                        if func.temps.get(lhs.as_usize()).is_some_and(|t| {
                            matches!(interner.resolve(t.ty), ArType::Ptr(inner) if inner == *payload_ty)
                        }) {
                            allocs.push((bid, sid, *lhs, *payload_ty, span));
                        }
                    } else {
                        allocs.push((bid, sid, *lhs, *payload_ty, span));
                    }
                }
                AmirRvalue::Alloc(size_op)
                    if resolve_const_alloc_size(size_op, literal_pool).is_some() =>
                {
                    if let Some(interner) = interner
                        && let Some(ptr_meta) = func.temps.get(lhs.as_usize())
                        && let ArType::Ptr(payload_ty) = interner.resolve(ptr_meta.ty)
                        && is_scalar_copy_type(payload_ty, Some(interner))
                    {
                        allocs.push((bid, sid, *lhs, payload_ty, span));
                    }
                }
                _ => {}
            }
        }
    }

    for (def_bid, alloc_stmt, ptr_temp, payload_ty, span) in allocs {
        // Must have a single Store(ptr_local, ptr_temp) in def_bid, optional Free(ptr_temp),
        // and no other uses of ptr_temp anywhere in the function.
        let mut init_store: Option<(InstrId, LocalId)> = None;
        let mut free_stmts: Vec<InstrId> = Vec::new();
        let mut invalid = false;

        for bi in 0..func.blocks.len() {
            let bid = BlockId::from_usize(bi);
            for sid in func.block_stmt_ids(bid) {
                if sid == alloc_stmt {
                    continue;
                }
                let stmt = func.stmt(sid);
                match stmt {
                    AmirStmt::Store { lhs, rhs }
                        if lhs.projections.is_empty() && operand_temp(rhs) == Some(ptr_temp) =>
                    {
                        if bid != def_bid || init_store.is_some() {
                            invalid = true;
                            break;
                        }
                        init_store = Some((sid, lhs.local));
                    }
                    AmirStmt::Free(op) if operand_temp(op) == Some(ptr_temp) => {
                        free_stmts.push(sid);
                    }
                    _ => {
                        let mut hit = false;
                        for_each_stmt_operand(stmt, |op| {
                            if operand_temp(op) == Some(ptr_temp) {
                                hit = true;
                            }
                        });
                        if hit {
                            invalid = true;
                            break;
                        }
                    }
                }
            }
            if invalid {
                break;
            }
            let mut term_hit = false;
            for_each_terminator_operand(&func.block(bid).terminator, |op| {
                if operand_temp(op) == Some(ptr_temp) {
                    term_hit = true;
                }
            });
            if term_hit {
                invalid = true;
                break;
            }
        }

        let Some((store_stmt, ptr_local)) = init_store else {
            continue;
        };
        if invalid || alias.is_address_taken(ptr_local) {
            continue;
        }

        // Every reference to `ptr_local` (except `store_stmt`) MUST be `[Deref, rest...]`
        // inside a Load or Store (never plain Load, Destroy, Borrow, etc.).
        let mut deref_stmts_ok = true;
        for sid in func.stmts.iter_ids().collect::<Vec<_>>() {
            if sid == store_stmt {
                continue;
            }
            let stmt = func.stmt(sid);
            match stmt {
                AmirStmt::Store { lhs, .. } if lhs.local == ptr_local => {
                    if lhs.projections.first() != Some(&AmirProjection::Deref) {
                        deref_stmts_ok = false;
                        break;
                    }
                }
                AmirStmt::Assign { rhs, .. } => match rhs {
                    AmirRvalue::Load(p) if p.local == ptr_local => {
                        if p.projections.first() != Some(&AmirProjection::Deref) {
                            deref_stmts_ok = false;
                            break;
                        }
                    }
                    AmirRvalue::Borrow(p) | AmirRvalue::BorrowMut(p) if p.local == ptr_local => {
                        deref_stmts_ok = false;
                        break;
                    }
                    AmirRvalue::RelativeBorrow { local, .. } if *local == ptr_local => {
                        deref_stmts_ok = false;
                        break;
                    }
                    _ => {}
                },
                AmirStmt::Destroy(p) if p.local == ptr_local => {
                    deref_stmts_ok = false;
                    break;
                }
                _ => {}
            }
        }
        if !deref_stmts_ok {
            continue;
        }

        // Promote to private stack slot and rewrite `[*ptr_local rest...]` -> `[slot rest...]`.
        let slot = alloc_stack_local(func, payload_ty, span, true);
        for sid in func.stmts.iter_ids().collect::<Vec<_>>() {
            let Some(stmt) = func.stmts.get_mut(sid) else {
                continue;
            };
            match stmt {
                AmirStmt::Store { lhs, .. } if sid != store_stmt && lhs.local == ptr_local => {
                    lhs.local = slot;
                    lhs.projections.remove(0);
                }
                AmirStmt::Assign {
                    rhs: AmirRvalue::Load(place),
                    ..
                } if place.local == ptr_local => {
                    place.local = slot;
                    place.projections.remove(0);
                }
                _ => {}
            }
        }
        replace_stmt(func, alloc_stmt, AmirStmt::Nop);
        replace_stmt(func, store_stmt, AmirStmt::Nop);
        for free_id in free_stmts {
            replace_stmt(func, free_id, AmirStmt::Nop);
        }
        stats.alloc_stack_promoted += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir_validate::validate_amir_func;
    use crate::cfg::compute_cfg_edges;
    use crate::types::TypeInterner;

    fn empty_symbols() -> crate::SymbolTable {
        let mut symbols = crate::SymbolTable::new(0);
        let scope = symbols.global_scope();
        let _ = symbols.define(scope, "probe", crate::SymbolKind::Func, Span::new(0, 0, 0));
        symbols
    }

    #[test]
    fn non_escaping_gen_insert_is_scalarized_to_stack_and_forwarded() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let gen_ty = interner.intern(ArType::GenRef);
        let span = Span::new(0, 0, 0);

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // t1 = GenInsert(42)
        // t2 = GenSet(t1, 99)
        // t0 = GenGet(t2)
        let pool = AmirLiteralPool::default();
        let mut pool_mut = pool;
        let c42 = AmirOperand::Constant(AmirConstant::Pool(pool_mut.intern_int("42")));
        let c99 = AmirOperand::Constant(AmirConstant::Pool(pool_mut.intern_int("99")));
        let s_ins = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::GenInsert {
                value: c42,
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        let s_set = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::GenSet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(1)),
                value: c99,
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        let s_get = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::GenGet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(2)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s_ins);
        crate::amir::program::extend_block_range(&mut r0, s_set);
        crate::amir::program::extend_block_range(&mut r0, s_get);

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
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
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![mk_t(0, int_ty), mk_t(1, gen_ty), mk_t(2, gen_ty)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let loops = LoopForest::compute(&func, &doms);
        let aa = PlaceAliasAnalysis::analyze(&func);
        let stats = run_partial_escape(&mut func, &doms, &loops, &aa, Some(&interner), &pool_mut);
        assert_eq!(stats.gen_eliminated, 1);
        assert!(!func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::GenInsert { .. }
                    | AmirRvalue::GenGet { .. }
                    | AmirRvalue::GenSet { .. },
                ..
            }
        )));
        let issues = validate_amir_func(&func, &empty_symbols(), &interner);
        assert!(
            issues.is_empty(),
            "unexpected validation issues: {issues:?}"
        );
    }

    #[test]
    fn partial_escape_lazily_materializes_gen_insert_only_on_cold_branch() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let gen_ty = interner.intern(ArType::GenRef);
        let span = Span::new(0, 0, 0);
        let mut pool = AmirLiteralPool::default();
        let c10 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("10")));

        // bb0: g1 = GenInsert(10); Branch(cond, hot_bb=1, cold_bb=2)
        // bb1 (hot): t0 = GenGet(g1); Return
        // bb2 (cold): store g1 into out_slot; Return
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::GenInsert {
                value: c10,
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s0);

        let mut r1 = DenseRange::empty();
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::GenGet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(2)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s1);

        let mut r2 = DenseRange::empty();
        let escape_slot = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };
        let s2 = stmts.push(AmirStmt::Store {
            lhs: escape_slot,
            rhs: AmirOperand::Copy(TempId::from_usize(2)),
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(c10),
        });
        crate::amir::program::extend_block_range(&mut r2, s2);
        crate::amir::program::extend_block_range(&mut r2, s3);

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(1)),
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
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                ty: gen_ty,
                is_memory: true,
                symbol: None,
                span,
                use_span: None,
            }],
            temps: vec![mk_t(0, int_ty), mk_t(1, bool_ty), mk_t(2, gen_ty)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let loops = LoopForest::compute(&func, &doms);
        let aa = PlaceAliasAnalysis::analyze(&func);
        let stats = run_partial_escape(&mut func, &doms, &loops, &aa, Some(&interner), &pool);
        assert_eq!(stats.gen_lazy_materialized, 1);

        // Hot path (bb0 + bb1) has zero GenInsert/GenGet!
        assert!(!func.block_stmts(BlockId::from_usize(0)).any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::GenInsert { .. },
                ..
            }
        )));
        assert!(!func.block_stmts(BlockId::from_usize(1)).any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::GenGet { .. },
                ..
            }
        )));
        // Cold path (bb2) now holds the lazy GenInsert materialization!
        assert!(func.block_stmts(BlockId::from_usize(2)).any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::GenInsert { .. },
                ..
            }
        )));

        let issues = validate_amir_func(&func, &empty_symbols(), &interner);
        assert!(
            issues.is_empty(),
            "unexpected validation issues: {issues:?}"
        );
    }

    #[test]
    fn gen_remove_before_gen_get_is_not_eliminated_to_preserve_trap() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let gen_ty = interner.intern(ArType::GenRef);
        let span = Span::new(0, 0, 0);
        let mut pool = AmirLiteralPool::default();
        let c5 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("5")));

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::GenInsert {
                value: c5,
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::GenRemove {
                gen_ref: AmirOperand::Copy(TempId::from_usize(1)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::GenGet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(1)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: span,
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s1);
        crate::amir::program::extend_block_range(&mut r0, s2);

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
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
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![mk_t(0, int_ty), mk_t(1, gen_ty), mk_t(2, int_ty)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let loops = LoopForest::compute(&func, &doms);
        let aa = PlaceAliasAnalysis::analyze(&func);
        let stats = run_partial_escape(&mut func, &doms, &loops, &aa, Some(&interner), &pool);
        assert_eq!(stats.gen_eliminated, 0);
        assert_eq!(stats.gen_lazy_materialized, 0);
    }

    #[test]
    fn non_escaping_arena_alloc_is_promoted_to_stack_local() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let ptr_int = interner.intern(ArType::Ptr(int_ty));
        let span = Span::new(0, 0, 0);
        let mut pool = AmirLiteralPool::default();
        let c7 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("7")));

        let ptr_local = LocalId::from_usize(0);
        let deref_place = AmirPlace {
            local: ptr_local,
            projections: smallvec![AmirProjection::Deref],
        };

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::ArenaAlloc {
                size: 8,
                align: 8,
                payload_ty: int_ty,
            },
        });
        let s1 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: ptr_local,
                projections: smallvec![],
            },
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let s2 = stmts.push(AmirStmt::Store {
            lhs: deref_place.clone(),
            rhs: c7,
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Load(deref_place),
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s1);
        crate::amir::program::extend_block_range(&mut r0, s2);
        crate::amir::program::extend_block_range(&mut r0, s3);

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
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
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: vec![AmirLocal {
                id: ptr_local,
                ty: ptr_int,
                is_memory: false,
                symbol: None,
                span,
                use_span: None,
            }],
            temps: vec![mk_t(0, int_ty), mk_t(1, ptr_int)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let loops = LoopForest::compute(&func, &doms);
        let aa = PlaceAliasAnalysis::analyze(&func);
        let stats = run_partial_escape(&mut func, &doms, &loops, &aa, Some(&interner), &pool);
        assert_eq!(stats.alloc_stack_promoted, 1);
        assert!(!func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::ArenaAlloc { .. },
                ..
            }
        )));
        let issues = validate_amir_func(&func, &empty_symbols(), &interner);
        assert!(
            issues.is_empty(),
            "unexpected validation issues: {issues:?}"
        );
    }
}
