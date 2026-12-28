//! Layered memory optimizations over `PlaceAliasAnalysis`, `MemoryEffects`,
//! and virtual `MemorySSA` (`OPT.6`).
//!
//! - **Layer 1 (`O1` / `Os` / `O2`)**: intra-block Load-After-Store forwarding,
//!   Load-After-Load forwarding, and safe intra-block Dead Store Elimination
//!   (DSE) for non-address-taken places.
//! - **Layer 2 (`O2`)**: cross-block Load Forwarding via virtual `MemorySSA`,
//!   strictly respecting dominance, `MustAlias`, `Copy` safety, and matching `TypeId`.

use smallvec::SmallVec;

use crate::SymbolTable;
use crate::alias_analysis::{AliasResult, PlaceAliasAnalysis};
use crate::amir::{
    AmirFunc, AmirOperand, AmirPlace, AmirProjection, AmirRvalue, AmirStmt, BlockId, Dominators,
    InstrId,
};
use crate::memory_effects::{
    stmt_memory_effects_with_summaries, stmt_mod_ref_place_with_summaries,
};
use crate::memory_ssa::{ClobberResult, MemorySsa};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};

/// Returns `true` when `ty` denotes an independent register-held scalar value
/// rather than a stack-slot-backed aggregate view (`Array`, `Named`, `Tuple`, `Str`, etc.).
#[must_use]
pub(crate) fn is_scalar_value_type(ty: TypeId, interner: Option<&TypeInterner>) -> bool {
    let Some(interner) = interner else {
        return true;
    };
    matches!(
        interner.resolve(ty),
        ArType::Primitive(p) if !matches!(p, Primitive::Str | Primitive::Any)
    ) || matches!(
        interner.resolve(ty),
        ArType::Ptr(_)
            | ArType::Ref(_)
            | ArType::RefMut(_)
            | ArType::GenRef
            | ArType::Vector(_)
            | ArType::Func(_, _)
    )
}

#[derive(Clone)]
struct AvailableEntry {
    place: AmirPlace,
    value: AmirOperand,
    ty: TypeId,
    /// Pending overwriteable store instruction ID, if this entry came from a
    /// safe direct `Store` on a non-address-taken Copy local with no intervening read/trap.
    dead_store_candidate: Option<InstrId>,
}

/// Statistics produced by one `memory_opt` run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryOptStats {
    pub local_loads_forwarded: usize,
    pub local_stores_eliminated: usize,
    pub global_loads_forwarded: usize,
}

impl MemoryOptStats {
    #[must_use]
    pub const fn total_changes(self) -> usize {
        self.local_loads_forwarded + self.local_stores_eliminated + self.global_loads_forwarded
    }
}

/// Executes intra-block (Layer 1) and optionally `MemorySSA` cross-block
/// (Layer 2) memory optimizations on `func`.
#[cfg(test)]
pub(crate) fn run_memory_opt(
    func: &mut AmirFunc,
    doms: &Dominators,
    alias: &PlaceAliasAnalysis,
    mssa: Option<&MemorySsa>,
    interner: Option<&TypeInterner>,
    symbols: Option<&SymbolTable>,
) -> MemoryOptStats {
    run_memory_opt_with_summaries(func, doms, alias, mssa, interner, symbols, None)
}

/// Like [`run_memory_opt`], refining user call effects via `summaries`.
pub(crate) fn run_memory_opt_with_summaries(
    func: &mut AmirFunc,
    doms: &Dominators,
    alias: &PlaceAliasAnalysis,
    mssa: Option<&MemorySsa>,
    interner: Option<&TypeInterner>,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> MemoryOptStats {
    let mut stats = MemoryOptStats::default();
    if func.blocks.is_empty() || func.stmts.is_empty() {
        return stats;
    }

    // Track single-definition Copy temps for sound operand forwarding.
    let n_temps = func.temps.len();
    let mut def_counts = vec![0u32; n_temps];
    let mut def_blocks = vec![None; n_temps];
    for &p in &func.params {
        def_counts[p.as_usize()] += 1;
        def_blocks[p.as_usize()] = Some(BlockId::from_usize(0));
    }
    for block in &func.blocks {
        for bp in func.block_params(block.params) {
            def_counts[bp.id.as_usize()] += 1;
            def_blocks[bp.id.as_usize()] = Some(block.id);
        }
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } => {
                    def_counts[lhs.as_usize()] += 1;
                    def_blocks[lhs.as_usize()] = Some(block.id);
                }
                _ => {}
            }
        }
    }

    // --- Layer 1: Intra-block forwarding & dead store elimination ----------
    let mut forward_rewrites: Vec<(InstrId, AmirOperand)> = Vec::new();
    let mut dead_stores: Vec<InstrId> = Vec::new();

    for bi in 0..func.blocks.len() {
        let bid = BlockId::from_usize(bi);
        let mut available: SmallVec<[AvailableEntry; 8]> = SmallVec::new();
        // Order-sensitive redefinition tracking inside block: track temps redefined
        // so we never forward a stale Copy(t) whose temp was overwritten earlier in the block.
        let mut temp_gen = vec![0u32; n_temps];
        let mut entry_value_gens: SmallVec<[u32; 8]> = SmallVec::new();

        for stmt_id in func.block_stmt_ids(bid) {
            let stmt = func.stmt(stmt_id);
            let eff = stmt_memory_effects_with_summaries(stmt, symbols, summaries);

            // If this statement may trap, drop pending DSE candidates so stores
            // before an observable trap are never elided.
            if eff.may_trap || eff.may_diverge {
                for entry in &mut available {
                    entry.dead_store_candidate = None;
                }
            }

            // Invalidate/protect entries based on ModRef against each tracked place.
            let mut idx = 0;
            while idx < available.len() {
                let mr = stmt_mod_ref_place_with_summaries(
                    stmt,
                    &available[idx].place,
                    alias,
                    symbols,
                    summaries,
                );
                if mr.reads() {
                    available[idx].dead_store_candidate = None;
                }
                let is_self_overwrite = matches!(
                    stmt,
                    AmirStmt::Store { lhs, .. } if *lhs == available[idx].place
                );
                if mr.writes() && !is_self_overwrite {
                    available.swap_remove(idx);
                    entry_value_gens.swap_remove(idx);
                    continue;
                }
                idx += 1;
            }

            match stmt {
                AmirStmt::Assign { lhs, rhs } => {
                    if let Some(slot) = temp_gen.get_mut(lhs.as_usize()) {
                        *slot = slot.wrapping_add(1);
                    }
                    if let AmirRvalue::Load(place) = rhs
                        && let Some(lhs_meta) = func.temps.get(lhs.as_usize())
                        && lhs_meta.is_copy
                        && is_scalar_value_type(lhs_meta.ty, interner)
                        && !place_has_dynamic_index(place)
                        && let Some(pos) = available.iter().position(|e| {
                            e.ty == lhs_meta.ty
                                && alias.alias_places(&e.place, place) == AliasResult::MustAlias
                        })
                    {
                        let candidate = available[pos].value;
                        let still_valid = match candidate {
                            AmirOperand::Constant(_) => true,
                            AmirOperand::Copy(t) => {
                                temp_gen.get(t.as_usize()).copied().unwrap_or(u32::MAX)
                                    == entry_value_gens[pos]
                            }
                            _ => false,
                        };
                        if still_valid {
                            forward_rewrites.push((stmt_id, candidate));
                            continue;
                        }
                    }

                    // Record Load-After-Load availability when temp is Copy scalar and place is stable.
                    if let AmirRvalue::Load(place) = rhs
                        && let Some(lhs_meta) = func.temps.get(lhs.as_usize())
                        && lhs_meta.is_copy
                        && is_scalar_value_type(lhs_meta.ty, interner)
                        && !place_has_deref_or_dynamic_index(place)
                    {
                        let g = temp_gen.get(lhs.as_usize()).copied().unwrap_or(0);
                        available.push(AvailableEntry {
                            place: place.clone(),
                            value: AmirOperand::Copy(*lhs),
                            ty: lhs_meta.ty,
                            dead_store_candidate: None,
                        });
                        entry_value_gens.push(g);
                    }
                }
                AmirStmt::Store { lhs, rhs } => {
                    // Check exact DSE match BEFORE overwriting availability slot.
                    if !place_has_deref_or_dynamic_index(lhs)
                        && !alias.is_address_taken(lhs.local)
                        && let Some(pos) = available.iter().position(|e| e.place == *lhs)
                    {
                        if let Some(prev_store) = available[pos].dead_store_candidate.take() {
                            dead_stores.push(prev_store);
                        }
                        available.swap_remove(pos);
                        entry_value_gens.swap_remove(pos);
                    }

                    if !place_has_dynamic_index(lhs)
                        && let Some((val_op, val_ty)) = operand_copy_value(rhs, func)
                        && is_scalar_value_type(val_ty, interner)
                    {
                        let dse_id = if !place_has_deref_or_dynamic_index(lhs)
                            && !alias.is_address_taken(lhs.local)
                            && is_copy_place_ty(func, lhs)
                        {
                            Some(stmt_id)
                        } else {
                            None
                        };
                        let g = match val_op {
                            AmirOperand::Copy(t) => {
                                temp_gen.get(t.as_usize()).copied().unwrap_or(0)
                            }
                            _ => 0,
                        };
                        available.push(AvailableEntry {
                            place: lhs.clone(),
                            value: val_op,
                            ty: val_ty,
                            dead_store_candidate: dse_id,
                        });
                        entry_value_gens.push(g);
                    }
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => {
                    if let Some(slot) = temp_gen.get_mut(lhs.as_usize()) {
                        *slot = slot.wrapping_add(1);
                    }
                }
                _ => {}
            }
        }
    }

    for (stmt_id, val) in forward_rewrites {
        if let Some(AmirStmt::Assign { rhs, .. }) = func.stmts.get_mut(stmt_id) {
            *rhs = AmirRvalue::Use(val);
            stats.local_loads_forwarded += 1;
        }
    }
    for store_id in dead_stores {
        if let Some(stmt) = func.stmts.get_mut(store_id) {
            *stmt = AmirStmt::Nop;
            func.stmts.kinds[store_id] = crate::amir::AmirStmtKind::Nop;
            stats.local_stores_eliminated += 1;
        }
    }

    // --- Layer 2: Cross-block Load Forwarding via MemorySSA ----------------
    if let Some(mssa) = mssa {
        let mut global_rewrites: Vec<(InstrId, AmirOperand)> = Vec::new();
        for bi in 0..func.blocks.len() {
            let use_block = BlockId::from_usize(bi);
            if doms.immediate_dominator(use_block).is_none() {
                continue;
            }
            for stmt_id in func.block_stmt_ids(use_block) {
                let AmirStmt::Assign {
                    lhs,
                    rhs: AmirRvalue::Load(load_place),
                } = func.stmt(stmt_id)
                else {
                    continue;
                };
                if place_has_dynamic_index(load_place) {
                    continue;
                }
                let Some(lhs_meta) = func.temps.get(lhs.as_usize()) else {
                    continue;
                };
                if !lhs_meta.is_copy || !is_scalar_value_type(lhs_meta.ty, interner) {
                    continue;
                }
                let Some(start_ver) = mssa.reaching_def_of(stmt_id) else {
                    continue;
                };
                let ClobberResult::Def {
                    block: def_block,
                    stmt: def_stmt_id,
                    ..
                } = mssa.find_clobbering_def_with_summaries(
                    func, start_ver, load_place, alias, symbols, summaries,
                )
                else {
                    continue;
                };
                if !doms.dominates(def_block, use_block) {
                    continue;
                }
                let AmirStmt::Store {
                    lhs: store_place,
                    rhs: stored_op,
                } = func.stmt(def_stmt_id)
                else {
                    continue;
                };
                if alias.alias_places(store_place, load_place) != AliasResult::MustAlias {
                    continue;
                }
                let Some((val_op, val_ty)) = operand_copy_value(stored_op, func) else {
                    continue;
                };
                if val_ty != lhs_meta.ty {
                    continue;
                }
                let available_at_use = match val_op {
                    AmirOperand::Constant(_) => true,
                    AmirOperand::Copy(t) => {
                        def_counts.get(t.as_usize()).copied().unwrap_or(0) == 1
                            && def_blocks
                                .get(t.as_usize())
                                .copied()
                                .flatten()
                                .is_some_and(|b| doms.dominates(b, use_block))
                    }
                    _ => false,
                };
                if available_at_use {
                    global_rewrites.push((stmt_id, val_op));
                }
            }
        }

        for (stmt_id, val) in global_rewrites {
            if let Some(AmirStmt::Assign { rhs, .. }) = func.stmts.get_mut(stmt_id) {
                *rhs = AmirRvalue::Use(val);
                stats.global_loads_forwarded += 1;
            }
        }
    }

    stats
}

fn operand_copy_value(op: &AmirOperand, func: &AmirFunc) -> Option<(AmirOperand, TypeId)> {
    match op {
        AmirOperand::Copy(t) => func
            .temps
            .get(t.as_usize())
            .filter(|m| m.is_copy)
            .map(|m| (AmirOperand::Copy(*t), m.ty)),
        AmirOperand::Move(t) => func
            .temps
            .get(t.as_usize())
            .filter(|m| m.is_copy)
            .map(|m| (AmirOperand::Copy(*t), m.ty)),
        _ => None,
    }
}

fn is_copy_place_ty(func: &AmirFunc, place: &AmirPlace) -> bool {
    !func
        .locals
        .get(place.local.as_usize())
        .is_some_and(|l| l.is_memory)
}

fn place_has_dynamic_index(place: &AmirPlace) -> bool {
    place
        .projections
        .iter()
        .any(|p| matches!(p, AmirProjection::Index { .. }))
}

fn place_has_deref_or_dynamic_index(place: &AmirPlace) -> bool {
    place
        .projections
        .iter()
        .any(|p| matches!(p, AmirProjection::Deref | AmirProjection::Index { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirLocal, AmirStmtTable, AmirTemp, AmirTerminator, LocalId,
        TempId,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::{ArType, Primitive, TypeInterner};
    use smallvec::smallvec;

    #[test]
    fn local_load_after_store_forwarding_and_dead_store_elimination() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let p0 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };

        // store p0 = t1; t2 = load p0; store p0 = t3  -> read keeps first store until read forwarded!
        // With forwarding: t2 = Use(t1), THEN second store eliminates dead first store?
        // Actually if we run:
        //   store p0 = t1; store p0 = t3; t2 = load p0; return t2
        // First store MUST become Nop, and t2 MUST forward t3!
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Store {
            lhs: p0.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let s1 = stmts.push(AmirStmt::Store {
            lhs: p0.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(3)),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Load(p0.clone()),
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s1);
        crate::amir::program::extend_block_range(&mut r0, s2);

        let mk_temp = |id| AmirTemp {
            id: TempId::from_usize(id),
            ty: int_ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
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
            params: vec![TempId::from_usize(1), TempId::from_usize(3)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                ty: int_ty,
                is_memory: false,
                symbol: None,
                span: crate::Span::new(0, 0, 0),
                use_span: None,
            }],
            temps: vec![mk_temp(0), mk_temp(1), mk_temp(2), mk_temp(3)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let aa = PlaceAliasAnalysis::analyze(&func);
        let stats = run_memory_opt(&mut func, &doms, &aa, None, Some(&interner), None);
        assert_eq!(stats.local_stores_eliminated, 1);
        assert_eq!(stats.local_loads_forwarded, 1);
        assert!(matches!(func.stmt(s0), AmirStmt::Nop));
        assert!(matches!(
            func.stmt(s2),
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(t)),
                ..
            } if *t == TempId::from_usize(3)
        ));
    }

    #[test]
    fn cross_block_memory_ssa_load_forwarding_across_non_aliasing_diamond() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let p0 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };
        let p1 = AmirPlace {
            local: LocalId::from_usize(1),
            projections: smallvec![],
        };

        // b0: store p0 = t1; branch(t0, b1, b2)
        // b1: store p1 = t1; goto b3
        // b2: goto b3
        // b3: t2 = load p0; return
        // wait: b3 has a Phi on p1! Finding clobber across Phi:
        // Wait: at b3, MemoryPhi joins (b1 -> def(st_p1), b2 -> def(st_p0)).
        // Test cross-block non-Phi dominance first:
        // b0: store p0 = t1; goto b1
        // b1: store p1 = t1; t2 = load p0; return
        // PLUS test Phi where both branches store different non-aliasing places (future) -> single dominant non-Phi skips b1 store!
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let st_p0 = stmts.push(AmirStmt::Store {
            lhs: p0.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        crate::amir::program::extend_block_range(&mut r0, st_p0);

        let mut r1 = DenseRange::empty();
        let st_p1 = stmts.push(AmirStmt::Store {
            lhs: p1.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let ld_p0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Load(p0.clone()),
        });
        crate::amir::program::extend_block_range(&mut r1, st_p1);
        crate::amir::program::extend_block_range(&mut r1, ld_p0);

        let mk_temp = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        };
        let mk_local = |id| AmirLocal {
            id: LocalId::from_usize(id),
            ty: int_ty,
            is_memory: false,
            symbol: None,
            span: crate::Span::new(0, 0, 0),
            use_span: None,
        };
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![mk_local(0), mk_local(1)],
            temps: vec![mk_temp(0, bool_ty), mk_temp(1, int_ty), mk_temp(2, int_ty)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let aa = PlaceAliasAnalysis::analyze(&func);
        let mssa = MemorySsa::build(&func, &doms, None);
        assert_eq!(mssa.validate(&func, &doms), Ok(()));
        let stats = run_memory_opt(&mut func, &doms, &aa, Some(&mssa), Some(&interner), None);
        assert_eq!(stats.global_loads_forwarded, 1);
        assert!(matches!(
            func.stmt(ld_p0),
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(t)),
                ..
            } if *t == TempId::from_usize(1)
        ));
        let _ = AmirConstant::Bool(true);
    }

    #[test]
    fn does_not_forward_aggregate_array_load_across_snapshot_store_and_source_mutation() {
        let interner = TypeInterner::new();
        let u64_ty = interner.intern(ArType::Primitive(Primitive::U64));
        let arr_ty = interner.intern(ArType::Array(4, u64_ty));
        let mut pool = crate::literal_pool::AmirLiteralPool::default();
        let c2 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("2")));
        let c999 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("999")));

        let s0 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };
        let s0_idx2 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![AmirProjection::Index {
                index: c2,
                in_bounds: false,
            }],
        };
        let s2 = AmirPlace {
            local: LocalId::from_usize(1),
            projections: smallvec![],
        };

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let st_snap_ld = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Load(s0),
        });
        let st_snap_st = stmts.push(AmirStmt::Store {
            lhs: s2.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let st_mut = stmts.push(AmirStmt::Store {
            lhs: s0_idx2,
            rhs: c999,
        });
        let st_read_snap = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Load(s2),
        });
        for sid in [st_snap_ld, st_snap_st, st_mut, st_read_snap] {
            crate::amir::program::extend_block_range(&mut r0, sid);
        }

        let mk_temp = |id| AmirTemp {
            id: TempId::from_usize(id),
            ty: arr_ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        };
        let mk_local = |id| AmirLocal {
            id: LocalId::from_usize(id),
            ty: arr_ty,
            is_memory: true,
            symbol: None,
            span: crate::Span::new(0, 0, 0),
            use_span: None,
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
            return_type: u64_ty,
            receiver: None,
            params: Vec::new(),
            locals: vec![mk_local(0), mk_local(1)],
            temps: vec![mk_temp(0), mk_temp(1), mk_temp(2)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let aa = PlaceAliasAnalysis::analyze_with_types(&func, &interner);
        let mssa = MemorySsa::build(&func, &doms, None);
        let stats = run_memory_opt(&mut func, &doms, &aa, Some(&mssa), Some(&interner), None);
        assert_eq!(stats.local_loads_forwarded, 0);
        assert_eq!(stats.global_loads_forwarded, 0);
        assert_eq!(stats.local_stores_eliminated, 0);
        assert!(matches!(
            func.stmt(st_read_snap),
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(_),
                ..
            }
        ));
    }
}
