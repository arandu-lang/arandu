//! Standard pipelines per [`OptLevel`].
//!
//! New passes join these lists at named positions. Keep O0 empty (LLVM-style:
//! only semantically required work belongs at O0 — here, nothing).

use smallvec::smallvec;

use super::{
    FunctionPass, OptLevel, PassOutcome, PassResources, PreservedAnalyses, func_remark_name,
    func_remark_span,
};
use crate::amir::AmirFunc;
use crate::remarks::MetricValue;
use crate::{
    Diagnostic, bounds_check_elim::eliminate_bounds_checks_with_analyses,
    dce::mark_sweep_dce_with_removable_calls, gvn::gvn_with_dominators_counted,
    licm::licm_with_analyses, loop_deletion::delete_dead_loops_with_analyses, sccp::sccp,
    simplify_cfg::simplify_cfg_with_interner, sroa::sroa,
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
        let changed = sroa(func);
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

/// Global Value Numbering (GVN).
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

/// Bounds-check elimination from dominating unsigned guards.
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
            eliminate_bounds_checks_with_analyses(func, interner, resources.analyses)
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
/// Hoists pure, dominating computations out of natural loops so the register
/// allocator can keep them in registers across iterations.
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
        let hoisted = licm_with_analyses(
            func,
            resources.analyses,
            resources.interner,
            Some(resources.literal_pool),
            resources.symbols,
            resources.remarks.as_deref_mut(),
        );
        // LICM moves pure assigns to existing preheaders without altering CFG edges.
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

/// Builds the standard pass sequence for `level`.
///
/// O1 runs baseline simplification (SCCP → bounds-check elimination → loop
/// deletion → DCE → SimplifyCFG).
/// O2 adds SROA, GVN and LICM before the O1 core.
///
/// LICM runs after SCCP so folded constants are visible to the invariance
/// analysis, and before DCE so hoisted copies that turn out dead are collected
/// in the same round.
///
/// The checked O2 entrypoint also scalarizes nonescaping Copy local fields and
/// eliminates scalar self-tail recursion before this type-independent fixpoint.
pub fn pipeline_for_level(level: OptLevel) -> Vec<Box<dyn FunctionPass>> {
    match level {
        OptLevel::O0 => Vec::new(),
        OptLevel::O1 => vec![
            Box::new(SccpPass),
            Box::new(BoundsCheckElimPass),
            Box::new(LoopDeletionPass),
            Box::new(MarkSweepDcePass),
            Box::new(SimplifyCfgPass),
            Box::new(LastUseMovePass),
        ],
        OptLevel::Os => vec![
            Box::new(SccpPass),
            Box::new(BoundsCheckElimPass),
            Box::new(LoopDeletionPass),
            Box::new(MarkSweepDcePass),
            Box::new(TailMergePass),
            Box::new(SimplifyCfgPass),
            Box::new(LastUseMovePass),
        ],
        OptLevel::O2 => vec![
            Box::new(SroaPass),
            Box::new(GvnPass),
            Box::new(SccpPass),
            Box::new(LicmPass),
            Box::new(BoundsCheckElimPass),
            Box::new(LoopDeletionPass),
            Box::new(MarkSweepDcePass),
            Box::new(TailMergePass),
            Box::new(SimplifyCfgPass),
            Box::new(LastUseMovePass),
        ],
    }
}
