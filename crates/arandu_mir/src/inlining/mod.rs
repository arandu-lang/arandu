//! Interprocedural leaf-function inlining pass on AMIR.

pub mod cost;
pub mod splice;

use crate::SymbolTable;
use crate::amir::{AmirOperand, AmirProgram, AmirStmt, BlockId, InstrId, TempId};
use crate::remarks::{MetricValue, RemarkCollector};
use cost::{
    INLINE_LEAF_BUDGET, call_site_effective_cost, evaluate_leaf_inlining_with_intrinsics,
    evaluate_nonleaf_inlining_with_intrinsics, nested_call_targets,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::{SmallVec, smallvec};
use splice::splice_calls;

/// Floor for the per-caller inlining budget, in inlined callee statements.
///
/// Kept so that tiny callers still get a useful number of sites inlined.
pub const MIN_INLINES_PER_CALLER: usize = 32;

/// Reconsider wrappers that become small leaves after their helpers inline.
/// The call-site budget remains cumulative across rounds, not per round.
const MAX_INLINING_ROUNDS: usize = 8;

struct InlinableCall {
    bid: BlockId,
    instr_id: InstrId,
    lhs: Option<TempId>,
    args: SmallVec<[AmirOperand; 4]>,
}

/// Maximum factor by which one caller may grow from inlining, on top of the
/// [`MIN_INLINES_PER_CALLER`] floor.
///
/// The budget is expressed in *callee statements* rather than call sites, and
/// scales with the caller. A fixed per-site cap starves exactly the large
/// functions that carry the hot loops inlining exists to accelerate — that is
/// what left SHA-256's compression body with 400 `callq` and no `ror`.
///
/// Measured against the *pristine* size so the budget cannot chase its own
/// tail: each round inlines, the caller grows, and a budget recomputed from the
/// current size would authorise unbounded growth.
const MAX_GROWTH_FACTOR: usize = 8;

/// Bound the expanded IR, including terminators and storage identities. A
/// statement-only ceiling misses wrappers with many blocks or unused temps.
/// This limits growth introduced by this pass; larger source functions remain
/// valid and are left intact. The existing relative budget still applies.
// The SHA-256 compression kernel already needs more than 16384 combined
// identities/operations after useful helper inlining. Keep headroom for that
// measured workload instead of reintroducing calls in its inner loop.
const MAX_CALLER_IR_SIZE: usize = 32 * 1024;

/// Takes `(cost, growth, site)` candidates in order while each fits both the
/// remaining statement budget and the caller size ceiling. Returns the chosen
/// sites and the budget they use.
fn choose_within_budget<T>(
    candidates: impl IntoIterator<Item = (usize, usize, T)>,
    budget_left: usize,
    mut size: usize,
) -> (Vec<T>, usize) {
    let mut used = 0usize;
    let mut chosen = Vec::new();
    for (cost, growth, site) in candidates {
        let cost = cost.max(1);
        let grown = size.saturating_add(growth);
        if cost > budget_left.saturating_sub(used) || grown > MAX_CALLER_IR_SIZE {
            continue;
        }
        used += cost;
        size = grown;
        chosen.push(site);
    }
    (chosen, used)
}

/// The caller's IR size as the growth ceiling counts it: statements, blocks,
/// temps and locals.
fn current_caller_size(caller: &crate::amir::AmirFunc) -> usize {
    caller
        .stmts
        .len()
        .saturating_add(caller.blocks.len())
        .saturating_add(caller.temps.len())
        .saturating_add(caller.locals.len())
}

/// What one splice adds: it removes the call, adds parameter assignments,
/// appends the callee blocks and a continuation, and maps the callee's return
/// temp.
fn inlining_growth(callee: &crate::amir::AmirFunc, has_lhs: bool) -> usize {
    callee
        .stmts
        .len()
        .saturating_add(callee.params.len())
        .saturating_add(callee.blocks.len())
        .saturating_add(1)
        .saturating_add(callee.temps.len().saturating_sub(1))
        .saturating_add(usize::from(!has_lhs))
        .saturating_add(callee.locals.len())
        .saturating_sub(1)
}

/// Optimizes `program` by inlining eligible small leaf functions into their callers.
///
/// Within a round each caller inlines the *cheapest* eligible callees first,
/// so a caller full of trivial constant getters inlines those before spending
/// budget on a multi-statement helper. All of a round's sites are spliced in
/// one rebuild; calls a splice exposes are considered in the next round.
///
/// Returns the total number of call sites inlined across the program.
pub fn inline_leaf_functions(program: &mut AmirProgram) -> usize {
    let empty = FxHashSet::default();
    inline_leaf_functions_with_options(program, &empty, &empty)
}

/// Optimizes `program` by inlining eligible small functions, skipping any
/// callee marked `@Cold` so slow-path error handlers never bloat hot callers.
pub fn inline_leaf_functions_with_cold(
    program: &mut AmirProgram,
    cold_functions: &FxHashSet<crate::SymbolId>,
) -> usize {
    inline_leaf_functions_with_options(program, cold_functions, &FxHashSet::default())
}

/// Optimizes `program` by inlining eligible small functions, skipping
/// `cold_functions` and treating calls to `inline_intrinsics` as non-blocking
/// codegen operations so stdlib intrinsic wrappers inline cleanly.
pub fn inline_leaf_functions_with_options(
    program: &mut AmirProgram,
    cold_functions: &FxHashSet<crate::SymbolId>,
    inline_intrinsics: &FxHashSet<crate::SymbolId>,
) -> usize {
    inline_leaf_functions_with_remarks(program, cold_functions, inline_intrinsics, None, None)
}

/// Same as [`inline_leaf_functions_with_options`], optionally emitting
/// passed/missed remarks with cost and threshold metrics.
pub fn inline_leaf_functions_with_remarks(
    program: &mut AmirProgram,
    cold_functions: &FxHashSet<crate::SymbolId>,
    inline_intrinsics: &FxHashSet<crate::SymbolId>,
    symbols: Option<&SymbolTable>,
    remarks: Option<&mut RemarkCollector>,
) -> usize {
    inline_leaf_functions_with_budget_and_remarks(
        program,
        cold_functions,
        inline_intrinsics,
        INLINE_LEAF_BUDGET,
        symbols,
        remarks,
    )
}

/// Calibrated inliner entry point with an explicit callee budget (`O1` vs `O2`).
pub fn inline_leaf_functions_with_budget_and_remarks(
    program: &mut AmirProgram,
    cold_functions: &FxHashSet<crate::SymbolId>,
    inline_intrinsics: &FxHashSet<crate::SymbolId>,
    leaf_budget: usize,
    symbols: Option<&SymbolTable>,
    mut remarks: Option<&mut RemarkCollector>,
) -> usize {
    let mut total_inlined = 0usize;
    let mut spent_per_caller = vec![0usize; program.funcs.len()];
    let mut recorded_misses: FxHashSet<(crate::SymbolId, crate::SymbolId, &'static str)> =
        FxHashSet::default();
    // Pinned from the pristine program: every inline grows the caller, so a
    // budget recomputed from the current size would chase its own tail.
    let budgets: Vec<usize> = program
        .funcs
        .iter()
        .map(|f| {
            MIN_INLINES_PER_CALLER.saturating_add(MAX_GROWTH_FACTOR.saturating_mul(f.stmts.len()))
        })
        .collect();
    for _ in 0..MAX_INLINING_ROUNDS {
        // 1. Identify all eligible callees and map SymbolId -> (index, cost).
        //
        // Leaves are tried first at a lower cost, so a wrapper that both could
        // be inlined and contains inlinable helpers is only reached once the
        // cheaper option is unavailable.
        let mut eligible = FxHashMap::default();
        for (idx, func) in program.funcs.iter().enumerate() {
            if cold_functions.contains(&func.symbol) {
                continue;
            }
            if let Some(cost) =
                evaluate_leaf_inlining_with_intrinsics(func, leaf_budget, inline_intrinsics)
            {
                eligible.insert(func.symbol, (idx, cost));
            }
        }
        // A non-leaf callee is only worth inlining when its own calls can be
        // removed too. Splicing `beU32Buf` — which still calls `bufGet` — into
        // sixteen sites would replicate its four inner calls and leave 64 calls
        // where there were 16. Only accept a callee whose every nested target is
        // itself inlinable or lowered inline by codegen; recompute to a fixpoint
        // so a wrapper around a wrapper is admitted once the inner one qualifies.
        let defined_syms: rustc_hash::FxHashSet<crate::SymbolId> =
            program.funcs.iter().map(|f| f.symbol).collect();
        let mut no_opaque: rustc_hash::FxHashSet<crate::SymbolId> = defined_syms.clone();
        loop {
            let mut removed = false;
            for func in &program.funcs {
                if !no_opaque.contains(&func.symbol) {
                    continue;
                }
                let ok = nested_call_targets(func).iter().all(|sym| {
                    no_opaque.contains(sym)
                        || inline_intrinsics.contains(sym)
                        || cold_functions.contains(sym)
                });
                if !ok {
                    no_opaque.remove(&func.symbol);
                    removed = true;
                }
            }
            if !removed {
                break;
            }
        }

        let mut changed = true;
        while changed {
            changed = false;
            for (idx, func) in program.funcs.iter().enumerate() {
                if cold_functions.contains(&func.symbol) || eligible.contains_key(&func.symbol) {
                    continue;
                }
                let Some(cost) =
                    evaluate_nonleaf_inlining_with_intrinsics(func, leaf_budget, inline_intrinsics)
                else {
                    continue;
                };
                let thin_wrapper = cost::is_thin_single_call_wrapper(func, inline_intrinsics);
                let all_nested_inlinable = nested_call_targets(func).iter().all(|sym| {
                    eligible.contains_key(sym)
                        || inline_intrinsics.contains(sym)
                        || cold_functions.contains(sym)
                        || (thin_wrapper && no_opaque.contains(sym))
                });
                if all_nested_inlinable {
                    eligible.insert(func.symbol, (idx, cost));
                    changed = true;
                }
            }
        }

        if eligible.is_empty() && remarks.is_none() {
            break;
        }

        let before_round = total_inlined;

        // 2. For each function in program, inline eligible calls cheapest-first
        for (caller_idx, spent_slot) in spent_per_caller.iter_mut().enumerate() {
            let caller_sym = program.funcs[caller_idx].symbol;
            let budget = budgets[caller_idx];
            let mut spent = *spent_slot;
            if spent >= budget {
                continue;
            }

            // One scan per round: every eligible call site of this caller.
            let caller = &program.funcs[caller_idx];
            let caller_has_suspend = cost::func_has_suspend(caller);
            let caller_name = symbols
                .and_then(|s| s.try_get(caller_sym))
                .map(|def| def.name.clone());
            let caller_span = caller
                .temps
                .first()
                .map(|t| t.span)
                .unwrap_or_else(|| crate::Span::new(caller_sym.file_id, 0, 0));
            let mut candidates: Vec<(usize, usize, InlinableCall)> = Vec::new();
            for (bid_usize, block) in caller.blocks.iter().enumerate() {
                let bid = BlockId::from_usize(bid_usize);
                for instr_id in block.statements.iter_ids::<InstrId>() {
                    let Some(AmirStmt::Call {
                        lhs,
                        callee: AmirOperand::FunctionRef(callee_sym),
                        args,
                        ..
                    }) = caller.try_stmt(instr_id)
                    else {
                        continue;
                    };
                    if *callee_sym == caller_sym {
                        if let Some(collector) = remarks.as_deref_mut()
                            && recorded_misses.insert((caller_sym, *callee_sym, "recursive"))
                        {
                            let callee_name = symbols
                                .and_then(|s| s.try_get(*callee_sym))
                                .map(|d| d.name.clone())
                                .unwrap_or_else(|| smol_str::SmolStr::new_static("<self>"));
                            collector.record_missed(
                                "inlining",
                                caller_span,
                                Some(caller_sym),
                                caller_name.clone(),
                                format!("skipped recursive call to `{callee_name}`"),
                                None,
                                Some(leaf_budget as u32),
                                smallvec![("callee", MetricValue::Text(callee_name))],
                            );
                        }
                        continue;
                    }
                    if let Some(&(callee_idx, base_cost)) = eligible.get(callee_sym) {
                        if caller_has_suspend
                            && cost::func_uses_task_arena_ops(&program.funcs[callee_idx])
                        {
                            if let Some(collector) = remarks.as_deref_mut()
                                && recorded_misses.insert((
                                    caller_sym,
                                    *callee_sym,
                                    "suspend_task_arena",
                                ))
                            {
                                let callee_name = symbols
                                    .and_then(|s| s.try_get(*callee_sym))
                                    .map(|d| d.name.clone())
                                    .unwrap_or_else(|| smol_str::SmolStr::new_static("<fn>"));
                                collector.record_missed(
                                    "inlining",
                                    caller_span,
                                    Some(caller_sym),
                                    caller_name.clone(),
                                    format!(
                                        "caller suspends and callee `{callee_name}` uses TaskArena"
                                    ),
                                    Some(program.funcs[callee_idx].stmts.len() as u32),
                                    Some(leaf_budget as u32),
                                    smallvec![
                                        ("callee", MetricValue::Text(callee_name)),
                                        (
                                            "reason",
                                            MetricValue::Text(smol_str::SmolStr::new_static(
                                                "suspend_task_arena"
                                            ))
                                        ),
                                    ],
                                );
                            }
                            continue;
                        }
                        let cost = call_site_effective_cost(base_cost, args);
                        candidates.push((
                            cost,
                            callee_idx,
                            InlinableCall {
                                bid,
                                instr_id,
                                lhs: *lhs,
                                args: args.clone(),
                            },
                        ));
                    } else if let Some(collector) = remarks.as_deref_mut()
                        && let Some(callee_func) =
                            program.funcs.iter().find(|f| f.symbol == *callee_sym)
                    {
                        let reason = if cold_functions.contains(callee_sym) {
                            "cold"
                        } else {
                            "ineligible"
                        };
                        if recorded_misses.insert((caller_sym, *callee_sym, reason)) {
                            let callee_name = symbols
                                .and_then(|s| s.try_get(*callee_sym))
                                .map(|d| d.name.clone())
                                .unwrap_or_else(|| smol_str::SmolStr::new_static("<fn>"));
                            let callee_stmts = callee_func.stmts.len() as u32;
                            let msg = if reason == "cold" {
                                format!("callee `{callee_name}` is marked @Cold")
                            } else {
                                format!(
                                    "callee `{callee_name}` exceeds leaf/nested inline budget ({callee_stmts} statements)"
                                )
                            };
                            collector.record_missed(
                                "inlining",
                                caller_span,
                                Some(caller_sym),
                                caller_name.clone(),
                                msg,
                                Some(callee_stmts),
                                Some(leaf_budget as u32),
                                smallvec![
                                    ("callee", MetricValue::Text(callee_name)),
                                    (
                                        "reason",
                                        MetricValue::Text(smol_str::SmolStr::new_static(reason))
                                    ),
                                ],
                            );
                        }
                    }
                }
            }
            // Cheapest callees first, as one splice at a time would choose
            // them; source order breaks ties deterministically.
            candidates.sort_by_key(|(cost, _, call)| (*cost, call.bid, call.instr_id));

            let sized = candidates.into_iter().map(|(cost, callee_idx, call)| {
                let growth = inlining_growth(&program.funcs[callee_idx], call.lhs.is_some());
                (cost, growth, (callee_idx, call))
            });
            let (chosen, used) = choose_within_budget(
                sized,
                budget.saturating_sub(spent),
                current_caller_size(caller),
            );
            spent += used;
            if chosen.is_empty() {
                *spent_slot = spent;
                continue;
            }

            if let Some(collector) = remarks.as_deref_mut() {
                for (callee_idx, _) in &chosen {
                    let callee_sym = program.funcs[*callee_idx].symbol;
                    let callee_name = symbols
                        .and_then(|s| s.try_get(callee_sym))
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| smol_str::SmolStr::new_static("<fn>"));
                    let cost = eligible.get(&callee_sym).map(|(_, c)| *c as u32);
                    collector.record_passed(
                        "inlining",
                        caller_span,
                        Some(caller_sym),
                        caller_name.clone(),
                        format!("inlined `{callee_name}` into caller"),
                        cost,
                        Some(leaf_budget as u32),
                        smallvec![("callee", MetricValue::Text(callee_name))],
                    );
                }
            }

            // Clone each distinct callee once so the caller can be rebuilt.
            let mut templates: FxHashMap<usize, crate::amir::AmirFunc> = FxHashMap::default();
            for (callee_idx, _) in &chosen {
                templates
                    .entry(*callee_idx)
                    .or_insert_with(|| program.funcs[*callee_idx].clone());
            }
            let sites: Vec<splice::CallSite<'_>> = chosen
                .iter()
                .map(|(callee_idx, call)| splice::CallSite {
                    bid: call.bid,
                    instr_id: call.instr_id,
                    lhs: call.lhs,
                    args: &call.args,
                    callee: &templates[callee_idx],
                })
                .collect();
            total_inlined += splice_calls(&mut program.funcs[caller_idx], &sites);
            *spent_slot = spent;
        }
        if total_inlined == before_round {
            break;
        }
    }

    total_inlined
}

#[cfg(test)]
mod tests;
