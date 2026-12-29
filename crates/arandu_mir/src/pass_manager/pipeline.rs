//! Standard pipelines per [`OptLevel`].
//!
//! New passes join these lists at named positions. Keep O0 empty (LLVM-style:
//! only semantically required work belongs at O0 — here, nothing).

use smallvec::smallvec;

use super::{
    FunctionPass, OptLevel, PassOutcome, PassResources, PreservedAnalyses, func_remark_name,
    func_remark_span,
};
use crate::Diagnostic;
use crate::amir::AmirFunc;
use crate::bounds_check_elim::eliminate_bounds_checks_with_summaries;
use crate::remarks::MetricValue;
use crate::{
    dce::mark_sweep_dce_with_removable_calls, gvn::gvn_with_dominators_counted,
    inst_simplify::inst_simplify, licm::licm_with_analyses_and_summaries,
    loop_deletion::delete_dead_loops_with_analyses, memory_opt::run_memory_opt_with_summaries,
    partial_escape::run_partial_escape, sccp::sccp, simplify_cfg::simplify_cfg_with_interner,
    sroa::sroa_with_context,
};

fn outcome(changed: bool, preserved: PreservedAnalyses) -> PassOutcome {
    if changed {
        PassOutcome::Changed(preserved)
    } else {
        PassOutcome::Unchanged
    }
}

/// Sparse conditional constant propagation + branch folding.
struct SccpPass;

impl FunctionPass for SccpPass {
    fn name(&self) -> &'static str {
        "sccp"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        let changed = sccp(
            func,
            resources.literal_pool,
            resources.bump,
            resources.interner,
        );
        if changed && let Some(collector) = resources.remarks.as_deref_mut() {
            collector.record_passed(
                "sccp",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                "folded constants / simplified branches",
                None,
                None,
                smallvec![],
            );
        }
        Ok(changed)
    }
}

/// Well-founded typed algebraic canonicalization and bounded reassociation (`OPT.5`).
struct InstSimplifyPass;

impl FunctionPass for InstSimplifyPass {
    fn name(&self) -> &'static str {
        "inst_simplify"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let doms = resources.analyses.dominators(func);
        let rewritten = inst_simplify(func, resources.literal_pool, resources.interner, doms);
        if rewritten > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "inst_simplify",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!("canonicalized {rewritten} expression(s)"),
                None,
                None,
                smallvec![("rewritten", MetricValue::Uint(rewritten as u64))],
            );
        }
        Ok(outcome(rewritten > 0, PreservedAnalyses::cfg_only()))
    }
}

/// Scalar Replacement of Aggregates — limited to aggregate field forwarding.
///
/// Propagates scalar operands from `StructLiteral`/`Tuple` assignments into
/// subsequent `FieldAccess` projections. Does **not** decompose stack slots,
/// model escapes, or handle stores through projections.
struct SroaPass;

impl FunctionPass for SroaPass {
    fn name(&self) -> &'static str {
        "sroa"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let (doms, alias, _) =
            resources
                .analyses
                .mem_opt_analyses(func, resources.interner, resources.symbols, false);
        let changed = sroa_with_context(
            func,
            Some(doms),
            Some(alias),
            Some(resources.literal_pool),
            resources.interner,
        );
        if changed && let Some(collector) = resources.remarks.as_deref_mut() {
            collector.record_passed(
                "sroa",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                "forwarded aggregate scalar fields",
                None,
                None,
                smallvec![],
            );
        }
        Ok(outcome(changed, PreservedAnalyses::cfg_only()))
    }
}

/// Scoped DomTree Global Value Numbering (GVN).
struct GvnPass;

impl FunctionPass for GvnPass {
    fn name(&self) -> &'static str {
        "gvn"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let doms = resources.analyses.dominators(func);
        let eliminated = gvn_with_dominators_counted(func, doms);
        if eliminated > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "gvn",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!("eliminated {eliminated} redundant expression(s)"),
                None,
                None,
                smallvec![("eliminated", MetricValue::Uint(eliminated as u64))],
            );
        }
        Ok(outcome(eliminated > 0, PreservedAnalyses::cfg_only()))
    }
}

/// Flow-sensitive Partial Escape Analysis (`OPT.7`: scalarize non-escaping GenInsert
/// & stack-promote small linear allocations, lazily materializing cold escapes).
struct PartialEscapePass;

impl FunctionPass for PartialEscapePass {
    fn name(&self) -> &'static str {
        "partial_escape"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let (doms, _, loops, alias) = resources.analyses.licm_analyses(func, resources.interner);
        let stats = run_partial_escape(
            func,
            doms,
            loops,
            alias,
            resources.interner,
            resources.literal_pool,
        );
        let total = stats.total_changes();
        if total > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "partial_escape",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!(
                    "eliminated {} GenInsert, lazily materialized {}, stack-promoted {} alloc(s)",
                    stats.gen_eliminated, stats.gen_lazy_materialized, stats.alloc_stack_promoted
                ),
                None,
                None,
                smallvec![
                    (
                        "gen_eliminated",
                        MetricValue::Uint(stats.gen_eliminated as u64)
                    ),
                    (
                        "gen_lazy_materialized",
                        MetricValue::Uint(stats.gen_lazy_materialized as u64),
                    ),
                    (
                        "alloc_stack_promoted",
                        MetricValue::Uint(stats.alloc_stack_promoted as u64),
                    ),
                ],
            );
        }
        Ok(outcome(total > 0, PreservedAnalyses::cfg_only()))
    }
}

/// Layered load forwarding & DSE (`OPT.6`: intra-block at O1/Os, +MemorySSA at O2).
struct MemoryOptPass {
    use_memory_ssa: bool,
}

impl FunctionPass for MemoryOptPass {
    fn name(&self) -> &'static str {
        "memory_opt"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let (doms, alias, mssa) = resources.analyses.mem_opt_analyses_with_summaries(
            func,
            resources.interner,
            resources.symbols,
            self.use_memory_ssa,
            resources.call_summaries,
        );
        #[cfg(debug_assertions)]
        if let Some(m) = mssa
            && let Err(reason) = m.validate(func, doms)
        {
            let span = func_remark_span(func);
            return Err(crate::Diagnostic::ice(
                crate::DiagCode::ICEO001,
                format!("MemorySSA invariant failed: {reason}"),
                span,
            ));
        }
        let stats = run_memory_opt_with_summaries(
            func,
            doms,
            alias,
            mssa,
            resources.interner,
            resources.symbols,
            resources.call_summaries,
        );
        let total = stats.total_changes();
        if total > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "memory_opt",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!(
                    "forwarded {} load(s) ({} global) and eliminated {} dead store(s)",
                    stats.local_loads_forwarded + stats.global_loads_forwarded,
                    stats.global_loads_forwarded,
                    stats.local_stores_eliminated
                ),
                None,
                None,
                smallvec![
                    (
                        "local_forwarded",
                        MetricValue::Uint(stats.local_loads_forwarded as u64),
                    ),
                    (
                        "global_forwarded",
                        MetricValue::Uint(stats.global_loads_forwarded as u64),
                    ),
                    (
                        "stores_eliminated",
                        MetricValue::Uint(stats.local_stores_eliminated as u64),
                    ),
                ],
            );
        }
        Ok(outcome(total > 0, PreservedAnalyses::cfg_only()))
    }
}

/// Mark-sweep dead code elimination (keeps side effects and jump arguments).
struct MarkSweepDcePass;

impl FunctionPass for MarkSweepDcePass {
    fn name(&self) -> &'static str {
        "mark_sweep_dce"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        mark_sweep_dce_with_removable_calls(func, resources.removable_callees)
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let changed = mark_sweep_dce_with_removable_calls(func, resources.removable_callees)?;
        // Mark-sweep DCE only drops dead statements without altering terminators or CFG edges.
        Ok(outcome(changed, PreservedAnalyses::cfg_only()))
    }
}

/// Bounds-check elimination from dominating guards and Value-Range Analysis (`OPT.4`).
struct BoundsCheckElimPass;

impl FunctionPass for BoundsCheckElimPass {
    fn name(&self) -> &'static str {
        "bounds_check_elim"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let discharged = resources.interner.map_or(0, |interner| {
            eliminate_bounds_checks_with_summaries(
                func,
                interner,
                resources.literal_pool,
                resources.types,
                resources.analyses,
                resources.call_summaries,
            )
        });
        if discharged > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "bounds_check_elim",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!("eliminated {discharged} bounds check(s)"),
                None,
                None,
                smallvec![("discharged", MetricValue::Uint(discharged as u64))],
            );
        }
        Ok(outcome(discharged > 0, PreservedAnalyses::cfg_only()))
    }
}

/// Deletion of effect-free loops proven to terminate.
struct LoopDeletionPass;

impl FunctionPass for LoopDeletionPass {
    fn name(&self) -> &'static str {
        "loop_deletion"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        let changed = resources.interner.is_some_and(|interner| {
            delete_dead_loops_with_analyses(
                func,
                resources.removable_callees,
                resources.literal_pool,
                interner,
                resources.analyses,
            )
        });
        if changed && let Some(collector) = resources.remarks.as_deref_mut() {
            collector.record_passed(
                "loop_deletion",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                "deleted effect-free counted loop",
                None,
                None,
                smallvec![],
            );
        }
        Ok(changed)
    }
}

/// Loop-Invariant Code Motion.
///
/// Hoists pure, dominating computations (and safe invariant loads / header GenGet)
/// out of natural loops so registers remain hot across iterations.
struct LicmPass;

impl FunctionPass for LicmPass {
    fn name(&self) -> &'static str {
        "licm"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let hoisted = licm_with_analyses_and_summaries(
            func,
            resources.analyses,
            resources.interner,
            Some(resources.literal_pool),
            resources.symbols,
            resources.call_summaries,
            resources.remarks.as_deref_mut(),
        );
        // LICM moves statements to existing preheaders without altering CFG edges.
        Ok(outcome(hoisted > 0, PreservedAnalyses::cfg_only()))
    }
}

/// CFG simplification: block merging, unreachable removal, jump threading.
struct SimplifyCfgPass;

struct TailMergePass;
impl FunctionPass for TailMergePass {
    fn name(&self) -> &'static str {
        "tail_merge"
    }
    fn run(
        &self,
        func: &mut AmirFunc,
        _resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(crate::tail_merge::merge_return_tails(func))
    }
}

impl FunctionPass for SimplifyCfgPass {
    fn name(&self) -> &'static str {
        "simplify_cfg"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        simplify_cfg_with_interner(func, resources.bump, resources.interner)
    }
}

/// Counted-loop vectorizer targeting portable 128-bit vectors (`OPT.8`).
struct LoopVectorizePass;

impl FunctionPass for LoopVectorizePass {
    fn name(&self) -> &'static str {
        "loop_vectorize"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let (_, _, loops, alias) = resources.analyses.licm_analyses(func, resources.interner);
        let stats = crate::loop_vectorize::run_loop_vectorize(
            func,
            loops,
            alias,
            resources.literal_pool,
            resources.interner,
            resources.symbols,
            resources.call_summaries,
        );
        let total = stats.total_changes();
        if total > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "loop_vectorize",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!(
                    "vectorized {} loop(s) and {} reduction(s) ({} lanes)",
                    stats.loops_vectorized, stats.reductions_vectorized, stats.lanes_vectorized
                ),
                None,
                None,
                smallvec![
                    ("loops", MetricValue::Uint(stats.loops_vectorized as u64)),
                    (
                        "reductions",
                        MetricValue::Uint(stats.reductions_vectorized as u64)
                    ),
                    ("lanes", MetricValue::Uint(stats.lanes_vectorized as u64)),
                ],
            );
        }
        Ok(outcome(total > 0, PreservedAnalyses::none()))
    }
}

/// Basic-block Superword-Level Parallelism (SLP) vectorizer targeting portable 128-bit vectors.
struct SlpVectorizePass;

impl FunctionPass for SlpVectorizePass {
    fn name(&self) -> &'static str {
        "slp_vectorize"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let stats = crate::slp_vectorize::run_slp_vectorize(
            func,
            resources.literal_pool,
            resources.interner,
            resources.symbols,
            resources.call_summaries,
        );
        let total = stats.total_changes();
        if total > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "slp_vectorize",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!(
                    "vectorized {} bundle(s) and {} reduction(s) ({} lanes)",
                    stats.bundles_vectorized, stats.reductions_vectorized, stats.lanes_vectorized
                ),
                None,
                None,
                smallvec![
                    (
                        "bundles",
                        MetricValue::Uint(stats.bundles_vectorized as u64)
                    ),
                    (
                        "reductions",
                        MetricValue::Uint(stats.reductions_vectorized as u64)
                    ),
                    ("lanes", MetricValue::Uint(stats.lanes_vectorized as u64)),
                ],
            );
        }
        Ok(outcome(total > 0, PreservedAnalyses::cfg_only()))
    }
}

/// Demotes last-use `Copy(t)` operands to `Move(t)` using temp liveness.
struct LastUseMovePass;

impl FunctionPass for LastUseMovePass {
    fn name(&self) -> &'static str {
        "last_use_move"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        _resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(crate::copy_elision::demote_last_use_copies(func))
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        _resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        Ok(outcome(
            crate::copy_elision::demote_last_use_copies(func),
            PreservedAnalyses::cfg_only(),
        ))
    }
}

/// Eliminates runtime boolean drop flags that are constant on every reachable path.
struct DropFlagCleanupPass;

impl FunctionPass for DropFlagCleanupPass {
    fn name(&self) -> &'static str {
        "drop_flag_cleanup"
    }

    fn run(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<bool, Diagnostic> {
        Ok(self.run_with_preservation(func, resources)?.changed())
    }

    fn run_with_preservation(
        &self,
        func: &mut AmirFunc,
        resources: &mut PassResources<'_>,
    ) -> Result<PassOutcome, Diagnostic> {
        let Some(interner) = resources.interner else {
            return Ok(PassOutcome::Unchanged);
        };
        let changes = crate::drop_elaborate::eliminate_constant_drop_flags(func, interner);
        if changes > 0 {
            crate::simplify_cfg::remove_unreachable_blocks(func, resources.bump)?;
        }
        if changes > 0
            && let Some(collector) = resources.remarks.as_deref_mut()
        {
            collector.record_passed(
                "drop_flag_cleanup",
                func_remark_span(func),
                Some(func.symbol),
                func_remark_name(resources.symbols, func.symbol),
                format!("eliminated {changes} constant drop-flag op(s)"),
                None,
                None,
                smallvec![("changes", MetricValue::Uint(changes as u64))],
            );
        }
        Ok(outcome(changes > 0, PreservedAnalyses::none()))
    }
}

/// Builds the standard pass sequence for `level`.
///
/// O1 runs baseline simplification (`SCCP` -> `InstSimplify` -> `MemoryOpt`
/// local -> `BoundsCheckElim` -> `LoopDeletion` -> `DCE` -> `SimplifyCFG`).
/// O2 adds `SROA`, `GVN`, `MemorySSA` forwarding and `LICM`.
pub fn pipeline_for_level(level: OptLevel) -> Vec<Box<dyn FunctionPass>> {
    match level {
        OptLevel::O0 => Vec::new(),
        OptLevel::O1 => vec![
            Box::new(SccpPass),
            Box::new(InstSimplifyPass),
            Box::new(MemoryOptPass {
                use_memory_ssa: false,
            }),
            Box::new(BoundsCheckElimPass),
            Box::new(LoopDeletionPass),
            Box::new(DropFlagCleanupPass),
            Box::new(MarkSweepDcePass),
            Box::new(SimplifyCfgPass),
            Box::new(LastUseMovePass),
        ],
        OptLevel::Os => vec![
            Box::new(SccpPass),
            Box::new(InstSimplifyPass),
            Box::new(MemoryOptPass {
                use_memory_ssa: false,
            }),
            Box::new(BoundsCheckElimPass),
            Box::new(LoopDeletionPass),
            Box::new(DropFlagCleanupPass),
            Box::new(MarkSweepDcePass),
            Box::new(TailMergePass),
            Box::new(SimplifyCfgPass),
            Box::new(LastUseMovePass),
        ],
        OptLevel::O2 => vec![
            Box::new(SroaPass),
            Box::new(InstSimplifyPass),
            Box::new(GvnPass),
            Box::new(SccpPass),
            Box::new(PartialEscapePass),
            Box::new(MemoryOptPass {
                use_memory_ssa: true,
            }),
            Box::new(LicmPass),
            Box::new(BoundsCheckElimPass),
            Box::new(LoopVectorizePass),
            Box::new(SlpVectorizePass),
            Box::new(LoopDeletionPass),
            Box::new(DropFlagCleanupPass),
            Box::new(MarkSweepDcePass),
            Box::new(TailMergePass),
            Box::new(SimplifyCfgPass),
            Box::new(LastUseMovePass),
        ],
    }
}
