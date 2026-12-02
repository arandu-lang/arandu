//! Loop-Invariant Code Motion (LICM) pass for AMIR.
//!
//! Hoists computations that are loop-invariant out of their loop, so the
//! register allocator can keep them in registers across iterations instead of
//! rematerialising them from stack slots on every pass.
//!
//! ## Speculation safety
//!
//! Only pure operations proven trap-free by [`rvalue_can_speculate`] move, and
//! their operands must already be available at the preheader. Ownership moves,
//! general loads, dereferences and calls remain in place.

use crate::SymbolTable;
use crate::amir::{
    AmirBasicBlock, AmirFunc, AmirOperand, AmirRvalue, AmirStmt, AmirStmtTable, BlockId,
    Dominators, InstrId, TempId,
};
use crate::literal_pool::AmirLiteralPool;
use crate::loop_info::{NaturalLoop, rvalue_can_speculate};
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
    mut remarks: Option<&mut RemarkCollector>,
) -> usize {
    if func.blocks.is_empty() || func.stmts.is_empty() {
        return 0;
    }

    let (doms, order, forest) = analyses.cfg_analyses(func);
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
        total_hoisted += hoist_loop(func, lp, preheader, doms, order, interner, literal_pool);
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

fn hoist_loop(
    func: &mut AmirFunc,
    lp: &NaturalLoop,
    preheader: BlockId,
    doms: &Dominators,
    order: &[BlockId],
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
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
            // The result must not already be available at the preheader, and
            // the computation must be safe to run earlier than written.
            if invariant.contains(lhs)
                || definitions[lhs.as_usize()] != 1
                || !func.temps[lhs.as_usize()].is_copy
                || !rvalue_can_speculate(rhs, result_ty, interner, literal_pool)
            {
                continue;
            }
            // Every operand must already hold its loop-invariant value in the
            // preheader. Combined with `rvalue_can_speculate` this makes the
            // move safe even when the body never executes.
            if !rvalue_operands_invariant(rhs, &invariant) {
                continue;
            }
            candidates.push((bid, stmt_id, *lhs));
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
