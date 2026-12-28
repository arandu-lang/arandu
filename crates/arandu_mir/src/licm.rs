//! Loop-Invariant Code Motion (LICM) pass for AMIR (`OPT.2` + `OPT.6`).
//!
//! Hoists pure loop-invariant computations out of natural loops, and — when a
//! dedicated preheader and `PlaceAliasAnalysis` prove memory/trap invariance —
//! hoists non-aliasing initialized local loads and header-entry `GenGet` checks.

use crate::SymbolTable;
use crate::alias_analysis::PlaceAliasAnalysis;
use crate::amir::{
    AmirBasicBlock, AmirFunc, AmirOperand, AmirPlace, AmirProjection, AmirRvalue, AmirStmt,
    AmirStmtTable, AmirTerminator, BlockId, Dominators, InstrId, TempId,
};
use crate::literal_pool::AmirLiteralPool;
use crate::loop_info::{NaturalLoop, rvalue_can_speculate};
use crate::memory_effects::{
    stmt_memory_effects_with_summaries, stmt_mod_ref_place_with_summaries,
};
use crate::pass_manager::{AnalysisManager, func_remark_name, func_remark_span};
use crate::remarks::{MetricValue, RemarkCollector, RemarkKind};
use crate::types::TypeInterner;
use rustc_hash::FxHashSet;
use smallvec::smallvec;

/// Applies Loop-Invariant Code Motion to `func`.
///
/// Returns `true` if any instruction was hoisted.
pub fn licm(func: &mut AmirFunc) -> bool {
    let mut analyses = AnalysisManager::new();
    licm_with_analyses(func, &mut analyses, None, None, None, None) > 0
}

/// Applies Loop-Invariant Code Motion using shared [`AnalysisManager`] caches,
/// returning how many statements were hoisted.
pub(crate) fn licm_with_analyses(
    func: &mut AmirFunc,
    analyses: &mut AnalysisManager,
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
    symbols: Option<&SymbolTable>,
    remarks: Option<&mut RemarkCollector>,
) -> usize {
    licm_with_analyses_and_summaries(
        func,
        analyses,
        interner,
        literal_pool,
        symbols,
        None,
        remarks,
    )
}

/// Applies Loop-Invariant Code Motion using shared [`AnalysisManager`] caches
/// and interprocedural user-call summaries, returning how many statements were hoisted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn licm_with_analyses_and_summaries(
    func: &mut AmirFunc,
    analyses: &mut AnalysisManager,
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
    mut remarks: Option<&mut RemarkCollector>,
) -> usize {
    if func.blocks.is_empty() || func.stmts.is_empty() {
        return 0;
    }

    let (doms, order, forest, alias) = analyses.licm_analyses(func, interner);
    let has_irreducible = forest.has_irreducible;
    let worklist = forest.innermost_first();
    if worklist.is_empty() {
        if has_irreducible && let Some(collector) = remarks {
            let fn_name = func_remark_name(symbols, func.symbol);
            let msg = "irreducible CFG prevented loop hoisting";
            let already = collector.remarks().iter().any(|r| {
                r.pass_name == "licm"
                    && r.kind == RemarkKind::Missed
                    && r.symbol == Some(func.symbol)
                    && r.message == msg
            });
            if !already {
                collector.record_missed(
                    "licm",
                    func_remark_span(func),
                    Some(func.symbol),
                    fn_name,
                    msg,
                    None,
                    None,
                    smallvec![],
                );
            }
        }
        return 0;
    }

    let mut total_hoisted = 0usize;
    let mut skipped_multi_entry = 0u64;
    for loop_id in worklist {
        let lp = &forest.loops[loop_id.as_usize()];
        let Some(preheader) = lp.single_entry_pred else {
            skipped_multi_entry += 1;
            continue;
        };
        total_hoisted += hoist_loop(
            func,
            lp,
            preheader,
            doms,
            order,
            alias,
            interner,
            literal_pool,
            symbols,
            summaries,
        );
    }

    if total_hoisted > 0
        && let Some(collector) = remarks.as_deref_mut()
    {
        let fn_name = func_remark_name(symbols, func.symbol);
        collector.record_passed(
            "licm",
            func_remark_span(func),
            Some(func.symbol),
            fn_name,
            format!("hoisted {total_hoisted} loop-invariant statement(s)"),
            None,
            None,
            smallvec![("hoisted", MetricValue::Uint(total_hoisted as u64))],
        );
    }
    if skipped_multi_entry > 0
        && let Some(collector) = remarks
    {
        let fn_name = func_remark_name(symbols, func.symbol);
        let msg = format!("{skipped_multi_entry} loop(s) skipped due to multiple entry edges");
        let already = collector.remarks().iter().any(|r| {
            r.pass_name == "licm"
                && r.kind == RemarkKind::Missed
                && r.symbol == Some(func.symbol)
                && r.message == msg
        });
        if !already {
            collector.record_missed(
                "licm",
                func_remark_span(func),
                Some(func.symbol),
                fn_name,
                msg,
                None,
                None,
                smallvec![("loops_skipped", MetricValue::Uint(skipped_multi_entry))],
            );
        }
    }

    total_hoisted
}

/// Values available at `preheader` with exactly one definition outside `body`.
/// Header parameters are not available before their incoming edge executes.
pub(crate) fn compute_invariant(
    func: &AmirFunc,
    preheader: BlockId,
    body: &[BlockId],
    doms: &Dominators,
) -> FxHashSet<TempId> {
    let mut definitions = vec![Vec::new(); func.temps.len()];
    for block in &func.blocks {
        for param in func.block_params(block.params) {
            definitions[param.id.as_usize()].push(block.id);
        }
        for stmt in func.block_stmts(block.id) {
            if let AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } = stmt {
                definitions[lhs.as_usize()].push(block.id);
            }
        }
    }
    let mut invariant = FxHashSet::default();
    for &param in func
        .params
        .iter()
        .chain(func.receiver.iter().map(|r| &r.temp))
    {
        if definitions[param.as_usize()].is_empty() {
            invariant.insert(param);
        }
    }
    for (index, defs) in definitions.iter().enumerate() {
        if let [block] = defs.as_slice()
            && !body.contains(block)
            && doms.dominates(*block, preheader)
        {
            invariant.insert(TempId::from_usize(index));
        }
    }
    invariant
}

fn operand_is_invariant(op: &AmirOperand, invariant: &FxHashSet<TempId>) -> bool {
    match op {
        AmirOperand::Copy(t) => invariant.contains(t),
        AmirOperand::Move(_) => false,
        AmirOperand::Constant(_) | AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => true,
    }
}

fn rvalue_operands_invariant(rv: &AmirRvalue, invariant: &FxHashSet<TempId>) -> bool {
    let mut all_invariant = true;
    crate::amir::visit::for_each_rvalue_operand(rv, |op| {
        if !operand_is_invariant(op, invariant) {
            all_invariant = false;
        }
    });
    all_invariant
}

#[allow(clippy::too_many_arguments)]
fn can_hoist_memory_load(
    func: &AmirFunc,
    lp: &NaturalLoop,
    load_block: BlockId,
    place: &AmirPlace,
    doms: &Dominators,
    alias: &PlaceAliasAnalysis,
    symbols: Option<&SymbolTable>,
    interner: Option<&TypeInterner>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> bool {
    let Some(preheader) = lp.dedicated_preheader else {
        return false;
    };
    let Some(local_meta) = func.locals.get(place.local.as_usize()) else {
        return false;
    };
    if lp.body.iter().any(|&bid| {
        matches!(
            func.blocks[bid.as_usize()].terminator,
            AmirTerminator::Suspend { .. }
        )
    }) {
        return false;
    }

    let has_deref = place
        .projections
        .iter()
        .any(|p| matches!(p, AmirProjection::Deref));
    if has_deref {
        // Sound single-Deref hoisting from Ref/RefMut parameters:
        // 1. Place shape is strictly `[Deref, (Field | TupleField)*]` on a non-null Ref/RefMut local.
        if place.projections.first() != Some(&AmirProjection::Deref)
            || !place.projections[1..]
                .iter()
                .all(|p| matches!(p, AmirProjection::Field(_) | AmirProjection::TupleField(_)))
        {
            return false;
        }
        let Some(ti) = interner else {
            return false;
        };
        if !matches!(
            ti.resolve(local_meta.ty),
            crate::types::ArType::Ref(_) | crate::types::ArType::RefMut(_)
        ) {
            return false;
        }
        if alias.is_address_taken(place.local) {
            return false;
        }

        // 2. The local holding the reference has a single direct store in the entire function,
        //    outside the loop and dominating `preheader`, copying a Ref/RefMut parameter.
        let mut init_param: Option<(BlockId, TempId)> = None;
        let mut store_count = 0usize;
        for b in &func.blocks {
            for stmt in func.block_stmts(b.id) {
                if let AmirStmt::Store { lhs, rhs } = stmt
                    && lhs.local == place.local
                    && lhs.projections.is_empty()
                {
                    store_count += 1;
                    if let AmirOperand::Copy(t) | AmirOperand::Move(t) = rhs {
                        init_param = Some((b.id, *t));
                    }
                }
            }
        }
        let Some((def_block, param_temp)) = init_param else {
            return false;
        };
        let is_param = func.params.contains(&param_temp)
            || func.receiver.as_ref().is_some_and(|r| r.temp == param_temp);
        if store_count != 1
            || !is_param
            || lp.body.contains(&def_block)
            || !doms.dominates(def_block, preheader)
        {
            return false;
        }
    } else {
        if place
            .projections
            .iter()
            .any(|p| matches!(p, AmirProjection::Index { .. }))
        {
            return false;
        }

        // Either the load sits at the loop header (executes unconditionally on loop entry)
        // or a dominating store guarantees the local is already initialized at preheader.
        let initialized_at_preheader = load_block == lp.header
            || func.blocks.iter().any(|b| {
                !lp.body.contains(&b.id)
                    && doms.dominates(b.id, preheader)
                    && func.block_stmts(b.id).any(|stmt| {
                        matches!(
                            stmt,
                            AmirStmt::Store { lhs, .. } if lhs.local == place.local && lhs.projections.is_empty()
                        )
                    })
            });
        if !initialized_at_preheader {
            return false;
        }
    }

    // No statement inside the loop body may write/clobber this place.
    for &bid in &lp.body {
        for stmt in func.block_stmts(bid) {
            if stmt_mod_ref_place_with_summaries(stmt, place, alias, symbols, summaries).writes() {
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn can_hoist_header_gen_get(
    func: &AmirFunc,
    lp: &NaturalLoop,
    stmt_block: BlockId,
    stmt_id: InstrId,
    gen_ref: &AmirOperand,
    invariant: &FxHashSet<TempId>,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> bool {
    if lp.dedicated_preheader.is_none() || stmt_block != lp.header {
        return false;
    }
    if !operand_is_invariant(gen_ref, invariant) {
        return false;
    }
    // Preserve trap ordering: earlier statements in header must be trap-free/pure.
    for prev_id in func.block_stmt_ids(lp.header) {
        if prev_id == stmt_id {
            break;
        }
        let eff = stmt_memory_effects_with_summaries(func.stmt(prev_id), symbols, summaries);
        if eff.may_trap || eff.may_diverge || eff.global.writes() {
            return false;
        }
    }
    // No statement inside the loop body may mutate/recycle slots in the gen arena.
    for &bid in &lp.body {
        for stmt in func.block_stmts(bid) {
            let eff = stmt_memory_effects_with_summaries(stmt, symbols, summaries);
            if eff.touches_gen_arena && eff.global.writes() {
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn hoist_loop(
    func: &mut AmirFunc,
    lp: &NaturalLoop,
    preheader: BlockId,
    doms: &Dominators,
    order: &[BlockId],
    alias: &PlaceAliasAnalysis,
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
    symbols: Option<&SymbolTable>,
    summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> usize {
    let invariant = compute_invariant(func, preheader, &lp.body, doms);
    let mut definitions = vec![0usize; func.temps.len()];
    for &param in func
        .params
        .iter()
        .chain(func.receiver.iter().map(|r| &r.temp))
    {
        definitions[param.as_usize()] += 1;
    }
    for block in &func.blocks {
        for param in func.block_params(block.params) {
            definitions[param.id.as_usize()] += 1;
        }
        for stmt in func.block_stmts(block.id) {
            if let AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } = stmt {
                definitions[lhs.as_usize()] += 1;
            }
        }
    }

    let mut candidates: Vec<(BlockId, InstrId, TempId)> = Vec::new();
    for &bid in &lp.body {
        for stmt_id in func.block_stmt_ids(bid) {
            let Some(AmirStmt::Assign { lhs, rhs }) = func.try_stmt(stmt_id) else {
                continue;
            };
            let result_ty = func.temps.get(lhs.as_usize()).map(|temp| temp.ty);
            // The result must not already be available at the preheader.
            if invariant.contains(lhs)
                || definitions[lhs.as_usize()] != 1
                || !func.temps[lhs.as_usize()].is_copy
            {
                continue;
            }

            let pure_speculatable = rvalue_can_speculate(rhs, result_ty, interner, literal_pool)
                && rvalue_operands_invariant(rhs, &invariant);

            let memory_hoistable = if lp.dedicated_preheader == Some(preheader) {
                match rhs {
                    AmirRvalue::Load(place)
                        if interner.is_none_or(|ti| {
                            result_ty.is_some_and(|ty| {
                                crate::memory_opt::is_scalar_value_type(ty, Some(ti))
                            })
                        }) =>
                    {
                        can_hoist_memory_load(
                            func, lp, bid, place, doms, alias, symbols, interner, summaries,
                        )
                    }
                    AmirRvalue::GenGet { gen_ref, .. } => can_hoist_header_gen_get(
                        func, lp, bid, stmt_id, gen_ref, &invariant, symbols, summaries,
                    ),
                    _ => false,
                }
            } else {
                false
            };

            if pure_speculatable || memory_hoistable {
                candidates.push((bid, stmt_id, *lhs));
            }
        }
    }

    if candidates.is_empty() {
        return 0;
    }

    // Deterministic order keeps the transform reproducible.
    let rank = |b: &BlockId| order.iter().position(|x| x == b).unwrap_or(usize::MAX);
    candidates.sort_by_key(|(b, s, _)| (rank(b), s.as_usize()));

    let mut hoisted: Vec<AmirStmt> = Vec::new();
    let mut blanked: Vec<InstrId> = Vec::new();
    for (_, stmt_id, lhs) in &candidates {
        if let Some(AmirStmt::Assign { rhs, .. }) = func.try_stmt(*stmt_id) {
            hoisted.push(AmirStmt::Assign {
                lhs: *lhs,
                rhs: rhs.clone(),
            });
            blanked.push(*stmt_id);
        }
    }
    if hoisted.is_empty() {
        return 0;
    }
    let hoisted_count = hoisted.len();

    let preheader_ids: Vec<InstrId> = func.block_stmt_ids(preheader).collect();
    let mut table = AmirStmtTable::new();
    let mut blocks: Vec<AmirBasicBlock> = Vec::with_capacity(func.blocks.len());

    for (bi, block) in func.blocks.iter().enumerate() {
        let bid = BlockId::from_usize(bi);
        let start = table.len();
        if bid == preheader {
            for id in &preheader_ids {
                if let Some(s) = func.try_stmt(*id) {
                    table.push(s.clone());
                }
            }
            for s in &hoisted {
                table.push(s.clone());
            }
        } else {
            for id in func.block_stmt_ids(bid) {
                if blanked.contains(&id) {
                    table.push(AmirStmt::Nop);
                } else if let Some(s) = func.try_stmt(id) {
                    table.push(s.clone());
                }
            }
        }
        let len = table.len() - start;
        blocks.push(AmirBasicBlock {
            id: block.id,
            params: block.params,
            statements: crate::layout::DenseRange::new(start, len),
            terminator: block.terminator.clone(),
        });
    }

    func.stmts = table;
    func.blocks = blocks;
    // Terminators and CFG edges are unchanged; cached Dominators/LoopForest stay valid.
    hoisted_count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirConstant, AmirLocal, AmirTemp, AmirTerminator, GenArenaDomain, LocalId};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::ArType;

    #[test]
    fn hoists_unmodified_initialized_local_load_and_header_gen_get_but_respects_clobbers() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(crate::types::Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(crate::types::Primitive::Bool));
        let gen_ty = interner.intern(ArType::GenRef);
        let p0 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };
        let p1 = AmirPlace {
            local: LocalId::from_usize(1),
            projections: smallvec![],
        };

        // b0 (dedicated preheader): store p0 = t0; goto b1
        // b1 (header): t2 = GenGet(t1); branch(t3, b2, b3)
        // b2 (body): t4 = Load(p0); store p1 = t4; goto b1
        // b3 (exit): return
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Store {
            lhs: p0.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(0)),
        });
        crate::amir::program::extend_block_range(&mut r0, s0);

        let mut r1 = DenseRange::empty();
        let s_gen = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::GenGet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(1)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: crate::Span::new(0, 0, 0),
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s_gen);

        let mut r2 = DenseRange::empty();
        let s_load = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Load(p0.clone()),
        });
        let s_store = stmts.push(AmirStmt::Store {
            lhs: p1.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(4)),
        });
        crate::amir::program::extend_block_range(&mut r2, s_load);
        crate::amir::program::extend_block_range(&mut r2, s_store);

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
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(3)),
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
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(3),
            ],
            locals: vec![mk_local(0), mk_local(1)],
            temps: vec![
                mk_temp(0, int_ty),
                mk_temp(1, gen_ty),
                mk_temp(2, int_ty),
                mk_temp(3, bool_ty),
                mk_temp(4, int_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = AnalysisManager::new();
        let hoisted = licm_with_analyses(&mut func, &mut am, Some(&interner), None, None, None);
        assert_eq!(hoisted, 2, "both Load(p0) and header GenGet must hoist");
        assert!(func.block_stmts(BlockId::from_usize(0)).any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(_),
                ..
            }
        )));
        assert!(func.block_stmts(BlockId::from_usize(0)).any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::GenGet { .. },
                ..
            }
        )));

        // Adding a GenSet in body must prevent hoisting GenGet!
        let mut func_clobbered = AmirFunc {
            symbol: func.symbol,
            return_type: int_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(3),
            ],
            locals: vec![mk_local(0)],
            temps: vec![
                mk_temp(0, int_ty),
                mk_temp(1, gen_ty),
                mk_temp(2, int_ty),
                mk_temp(3, bool_ty),
                mk_temp(4, gen_ty),
            ],
            blocks: Vec::new(),
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg: compute_cfg_edges(&[]),
        };
        let mut s2_tbl = AmirStmtTable::new();
        let mut rb0 = DenseRange::empty();
        let g0 = s2_tbl.push(AmirStmt::Store {
            lhs: p0.clone(),
            rhs: AmirOperand::Copy(TempId::from_usize(0)),
        });
        crate::amir::program::extend_block_range(&mut rb0, g0);
        let mut rb1 = DenseRange::empty();
        let g1 = s2_tbl.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::GenGet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(1)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: crate::Span::new(0, 0, 0),
            },
        });
        crate::amir::program::extend_block_range(&mut rb1, g1);
        let mut rb2 = DenseRange::empty();
        let g2 = s2_tbl.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::GenSet {
                gen_ref: AmirOperand::Copy(TempId::from_usize(1)),
                value: AmirOperand::Constant(AmirConstant::Bool(true)),
                payload_ty: int_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: crate::Span::new(0, 0, 0),
            },
        });
        crate::amir::program::extend_block_range(&mut rb2, g2);
        let b2_blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: rb0,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: rb1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(3)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: rb2,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        func_clobbered.cfg = compute_cfg_edges(&b2_blocks);
        func_clobbered.blocks = b2_blocks;
        func_clobbered.stmts = s2_tbl;
        let mut am2 = AnalysisManager::new();
        assert_eq!(
            licm_with_analyses(
                &mut func_clobbered,
                &mut am2,
                Some(&interner),
                None,
                None,
                None,
            ),
            0,
            "GenSet inside loop must block GenGet hoisting"
        );
    }

    #[test]
    fn hoists_single_deref_ref_field_load_but_blocks_aliasing_write_or_opaque_call() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(crate::types::Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(crate::types::Primitive::Bool));
        let span = crate::Span::new(0, 0, 0);
        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let fn_sym = symbols
            .define(root, "hoist_ref", crate::SymbolKind::Func, span)
            .unwrap();
        let struct_sym = symbols
            .define(root, "Pair", crate::SymbolKind::Struct, span)
            .unwrap();
        let field_sym = symbols
            .define(root, "len", crate::SymbolKind::Field, span)
            .unwrap();
        let pair_ty = interner.intern(ArType::Named(struct_sym, crate::hir::IndexRange::empty()));
        let ref_pair = interner.intern(ArType::Ref(pair_ty));
        let ref_mut_pair = interner.intern(ArType::RefMut(pair_ty));

        let mk_temp = |id: usize, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mk_local = |id: usize, ty| AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: false,
            symbol: None,
            span,
            use_span: None,
        };

        let p_deref_field = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![AmirProjection::Deref, AmirProjection::Field(field_sym)],
        };
        let p_other_deref = AmirPlace {
            local: LocalId::from_usize(1),
            projections: smallvec![AmirProjection::Deref, AmirProjection::Field(field_sym)],
        };
        let p_local_acc = AmirPlace {
            local: LocalId::from_usize(2),
            projections: smallvec![],
        };

        // Case 1: (*p).len loaded in body with only non-aliasing local store -> HOISTED.
        let mut s1 = AmirStmtTable::new();
        let mut rb0 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut rb0,
            s1.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec![],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut rb0,
            s1.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(1),
                    projections: smallvec![],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            }),
        );
        let rb1 = DenseRange::empty();
        let mut rb2 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut rb2,
            s1.push(AmirStmt::Assign {
                lhs: TempId::from_usize(3),
                rhs: AmirRvalue::Load(p_deref_field.clone()),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut rb2,
            s1.push(AmirStmt::Store {
                lhs: p_local_acc.clone(),
                rhs: AmirOperand::Copy(TempId::from_usize(3)),
            }),
        );
        let blocks1 = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: rb0,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: rb1,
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
                statements: rb2,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let mut func_ok = AmirFunc {
            symbol: fn_sym,
            return_type: int_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
            ],
            locals: vec![
                mk_local(0, ref_pair),
                mk_local(1, ref_mut_pair),
                mk_local(2, int_ty),
            ],
            temps: vec![
                mk_temp(0, ref_pair),
                mk_temp(1, ref_mut_pair),
                mk_temp(2, bool_ty),
                mk_temp(3, int_ty),
            ],
            cfg: compute_cfg_edges(&blocks1),
            blocks: blocks1.clone(),
            block_params: Vec::new(),
            stmts: s1.clone(),
        };
        let mut am_ok = AnalysisManager::new();
        assert_eq!(
            licm_with_analyses(
                &mut func_ok,
                &mut am_ok,
                Some(&interner),
                None,
                Some(&symbols),
                None,
            ),
            1,
            "single-Deref Ref field load must hoist when loop has no aliasing write or call"
        );
        assert!(
            func_ok
                .block_stmts(BlockId::from_usize(0))
                .any(|s| matches!(
                    s,
                    AmirStmt::Assign {
                        rhs: AmirRvalue::Load(_),
                        ..
                    }
                ))
        );

        // Case 2: Storing through another RefMut param in loop body MUST block hoisting.
        let mut s2 = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r0,
            s2.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec![],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r0,
            s2.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(1),
                    projections: smallvec![],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            }),
        );
        let mut r2 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r2,
            s2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(3),
                rhs: AmirRvalue::Load(p_deref_field.clone()),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r2,
            s2.push(AmirStmt::Store {
                lhs: p_other_deref,
                rhs: AmirOperand::Copy(TempId::from_usize(3)),
            }),
        );
        let mut blocks2 = blocks1.clone();
        blocks2[0].statements = r0;
        blocks2[2].statements = r2;
        let mut func_aliased = AmirFunc {
            stmts: s2,
            blocks: blocks2,
            ..func_ok.clone()
        };
        func_aliased.cfg = compute_cfg_edges(&func_aliased.blocks);
        let mut am_aliased = AnalysisManager::new();
        assert_eq!(
            licm_with_analyses(
                &mut func_aliased,
                &mut am_aliased,
                Some(&interner),
                None,
                Some(&symbols),
                None,
            ),
            0,
            "potentially aliasing write through RefMut param must block single-Deref hoisting"
        );

        // Case 3: Opaque Call inside loop MUST block hoisting.
        let mut s3 = AmirStmtTable::new();
        let mut r0_3 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r0_3,
            s3.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec![],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        let mut r2_3 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r2_3,
            s3.push(AmirStmt::Assign {
                lhs: TempId::from_usize(3),
                rhs: AmirRvalue::Load(p_deref_field),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r2_3,
            s3.push(AmirStmt::Call {
                lhs: None,
                callee: AmirOperand::FunctionRef(fn_sym),
                args: smallvec![],
                return_borrow: None,
            }),
        );
        let mut blocks3 = blocks1;
        blocks3[0].statements = r0_3;
        blocks3[2].statements = r2_3;
        let mut func_call = AmirFunc {
            stmts: s3,
            blocks: blocks3,
            ..func_ok
        };
        func_call.cfg = compute_cfg_edges(&func_call.blocks);
        let mut am_call = AnalysisManager::new();
        assert_eq!(
            licm_with_analyses(
                &mut func_call,
                &mut am_call,
                Some(&interner),
                None,
                Some(&symbols),
                None,
            ),
            0,
            "opaque Call inside loop must block single-Deref hoisting"
        );
    }
}
