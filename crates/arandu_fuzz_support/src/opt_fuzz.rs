//! Policy-driven metamorphic optimization fuzzing (`OptFuzz`, RFC 0025).
//!
//! Synthesizes deterministic `(baseline, variant)` source pairs across
//! optimization stress policies (`InlinePolicy`, `EscapePolicy`, `GenRefPolicy`,
//! `LoopInvariantPolicy`), compiles them at `O0` and `O2` using `RemarkCollector`,
//! and verifies structural optimization invariants plus minimal AST shrinking.

use arandu_middle::amir::{AmirFunc, AmirProjection, AmirRvalue, AmirStmt};
use arandu_middle::remarks::RemarkCollector;
use arandu_mir::{optimize_amir_checked_with_remarks, OptLevel};

use crate::shrinker::{shrink_source_with_budget, ShrinkResult};
use crate::smith::oracle::lower_validated_source;

/// Stress policy targeted by an `OptFuzz` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OptFuzzPolicy {
    InlinePolicy,
    EscapePolicy,
    GenRefPolicy,
    LoopInvariantPolicy,
    BoundsPolicy,
    SlpPolicy,
    LoopVecPolicy,
}

impl OptFuzzPolicy {
    pub const ALL: [Self; 7] = [
        Self::InlinePolicy,
        Self::EscapePolicy,
        Self::GenRefPolicy,
        Self::LoopInvariantPolicy,
        Self::BoundsPolicy,
        Self::SlpPolicy,
        Self::LoopVecPolicy,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::InlinePolicy => "InlinePolicy",
            Self::EscapePolicy => "EscapePolicy",
            Self::GenRefPolicy => "GenRefPolicy",
            Self::LoopInvariantPolicy => "LoopInvariantPolicy",
            Self::BoundsPolicy => "BoundsPolicy",
            Self::SlpPolicy => "SlpPolicy",
            Self::LoopVecPolicy => "LoopVecPolicy",
        }
    }
}

/// Metrics observed in an optimized AMIR function/program.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OptMetrics {
    pub heap_allocs: usize,
    pub calls: usize,
    pub gen_ops: usize,
    pub elided_bounds_checks: usize,
    pub vector_ops: usize,
}

/// Result of verifying one metamorphic pair under a policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyCheckOutcome {
    pub policy: OptFuzzPolicy,
    pub seed: u64,
    pub baseline_o2: OptMetrics,
    pub variant_o2: OptMetrics,
}

/// Generates a valid `(baseline, variant)` source pair for `policy` and `seed`.
#[must_use]
pub fn synthesize_metamorphic_pair(policy: OptFuzzPolicy, seed: u64) -> (String, String) {
    let a = ((seed % 17) + 1) as i64;
    let b = (((seed / 17) % 13) + 2) as i64;
    let n = (((seed / 221) % 7) + 3) as i64;

    match policy {
        OptFuzzPolicy::InlinePolicy => {
            let baseline = format!(
                "func leaf_op(x: int): int {{\n    return x + {a}\n}}\n\nfunc main(): int {{\n    return leaf_op({b})\n}}\n"
            );
            let variant = format!(
                "func leaf_op(x: int): int {{\n    return x + {a}\n}}\n\nfunc wrap_op(x: int): int {{\n    return leaf_op(x)\n}}\n\nfunc main(): int {{\n    return wrap_op({b})\n}}\n"
            );
            (baseline, variant)
        }
        OptFuzzPolicy::EscapePolicy => {
            let baseline =
                format!("func main(): int {{\n    let x: int = {a} + {b}\n    return x\n}}\n");
            let variant = format!(
                "struct Wrapper {{ val: int }}\n\nfunc main(): int {{\n    let w: Wrapper = Wrapper {{ val: {a} + {b} }}\n    return w.val\n}}\n"
            );
            (baseline, variant)
        }
        OptFuzzPolicy::GenRefPolicy => {
            let baseline = format!(
                "func sum_ref(n: int): int {{\n    let x: int = {a}\n    let mut i: int = 0\n    let mut acc: int = 0\n    while i < n {{\n        acc = acc + x\n        i = i + 1\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    return sum_ref({n})\n}}\n"
            );
            let variant = format!(
                "func sum_ref(n: int): int {{\n    let x: int = {a}\n    let rx = &x\n    let mut i: int = 0\n    let mut acc: int = 0\n    while i < n {{\n        acc = acc + *rx\n        i = i + 1\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    return sum_ref({n})\n}}\n"
            );
            (baseline, variant)
        }
        OptFuzzPolicy::LoopInvariantPolicy => {
            let baseline = format!(
                "func kernel(n: int, x: int, y: int): int {{\n    let mut i: int = 0\n    let mut acc: int = 0\n    while i < n {{\n        acc = acc + (x * y)\n        i = i + 1\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    return kernel({n}, {a}, {b})\n}}\n"
            );
            let variant = format!(
                "func kernel(n: int, x: int, y: int): int {{\n    let mut i: int = 0\n    let mut acc: int = 0\n    while i < n {{\n        acc = acc + (x * y) + (y * x) - (x * y)\n        i = i + 1\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    return kernel({n}, {a}, {b})\n}}\n"
            );
            (baseline, variant)
        }
        OptFuzzPolicy::BoundsPolicy => {
            let baseline = format!(
                "func sum_arr(xs: [8]int): int {{\n    let mut i: int = 0\n    let mut acc: int = 0\n    while i < 8 {{\n        acc = acc + xs[i]\n        i = i + 1\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    let arr: [8]int = [{a}, {b}, 1, 2, 3, 4, 5, 6]\n    return sum_arr(arr)\n}}\n"
            );
            let variant = format!(
                "func sum_arr(xs: [8]int): int {{\n    let mut i: int = 0\n    let mut acc: int = 0\n    while i < 8 {{\n        if i >= 0 {{\n            acc = acc + xs[i]\n        }}\n        i = i + 1\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    let arr: [8]int = [{a}, {b}, 1, 2, 3, 4, 5, 6]\n    return sum_arr(arr)\n}}\n"
            );
            (baseline, variant)
        }
        OptFuzzPolicy::SlpPolicy => {
            let baseline = format!(
                "func vec4_poly(x0: f32, x1: f32, x2: f32, x3: f32, s: f32, t: f32, u: f32, v: f32): f32 {{\n    let a0 = x0 * s + t\n    let a1 = x1 * s + t\n    let a2 = x2 * s + t\n    let a3 = x3 * s + t\n    let b0 = a0 * u + v\n    let b1 = a1 * u + v\n    let b2 = a2 * u + v\n    let b3 = a3 * u + v\n    let c0 = b0 * s + t\n    let c1 = b1 * s + t\n    let c2 = b2 * s + t\n    let c3 = b3 * s + t\n    return (c0 + c1) + (c2 + c3)\n}}\n\nfunc main(): int {{\n    let mut i: int = 0\n    let mut acc: f32 = 0.0\n    while i < {n} {{\n        let f: f32 = i as f32\n        acc = acc + vec4_poly(f, f + 1.0, f + 2.0, f + 3.0, {a}.0, {b}.0, 1.5, 0.5)\n        i = i + 1\n    }}\n    return acc as int\n}}\n"
            );
            let variant = format!(
                "func affine(x: f32, m: f32, k: f32): f32 {{\n    return x * m + k\n}}\n\nfunc vec4_poly(x0: f32, x1: f32, x2: f32, x3: f32, s: f32, t: f32, u: f32, v: f32): f32 {{\n    let a0 = affine(x0, s, t)\n    let a1 = affine(x1, s, t)\n    let a2 = affine(x2, s, t)\n    let a3 = affine(x3, s, t)\n    let b0 = affine(a0, u, v)\n    let b1 = affine(a1, u, v)\n    let b2 = affine(a2, u, v)\n    let b3 = affine(a3, u, v)\n    let c0 = affine(b0, s, t)\n    let c1 = affine(b1, s, t)\n    let c2 = affine(b2, s, t)\n    let c3 = affine(b3, s, t)\n    return (c0 + c1) + (c2 + c3)\n}}\n\nfunc main(): int {{\n    let mut i: int = 0\n    let mut acc: f32 = 0.0\n    while i < {n} {{\n        let f: f32 = i as f32\n        acc = acc + vec4_poly(f, f + 1.0, f + 2.0, f + 3.0, {a}.0, {b}.0, 1.5, 0.5)\n        i = i + 1\n    }}\n    return acc as int\n}}\n"
            );
            (baseline, variant)
        }
        OptFuzzPolicy::LoopVecPolicy => {
            let baseline = format!(
                "import std.core.slice as slice\n\nfunc sum_slice(a: []i32): i32 {{\n    let mut i: usize = 0 as usize\n    let mut acc: i32 = 0\n    while i < slice.len<i32>(a) {{\n        acc = acc + a[i]\n        i = i + (1 as usize)\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    let arr: [8]i32 = [{a}, {b}, 1, 2, 3, 4, 5, 6]\n    let s: []i32 = arr[0..8]\n    return sum_slice(s) as int\n}}\n"
            );
            let variant = format!(
                "import std.core.slice as slice\n\nfunc sum_slice(a: []i32): i32 {{\n    let n: usize = slice.len<i32>(a)\n    let mut i: usize = 0 as usize\n    let mut acc: i32 = 0\n    while i < n {{\n        acc = acc + a[i]\n        i = i + (1 as usize)\n    }}\n    return acc\n}}\n\nfunc main(): int {{\n    let arr: [8]i32 = [{a}, {b}, 1, 2, 3, 4, 5, 6]\n    let s: []i32 = arr[0..8]\n    return sum_slice(s) as int\n}}\n"
            );
            (baseline, variant)
        }
    }
}

/// Evaluates `policy` at `seed`, verifying `O0` & `O2` soundness and policy invariants.
pub fn verify_policy_pair(policy: OptFuzzPolicy, seed: u64) -> Result<PolicyCheckOutcome, String> {
    let (baseline, variant) = synthesize_metamorphic_pair(policy, seed);

    let (base_o0, _) = compile_at_level(&baseline, OptLevel::O0)?;
    let (base_o2, _) = compile_at_level(&baseline, OptLevel::O2)?;
    let (var_o0, _) = compile_at_level(&variant, OptLevel::O0)?;
    let (var_o2, var_remarks) = compile_at_level(&variant, OptLevel::O2)?;

    let _ = (base_o0, var_o0);

    match policy {
        OptFuzzPolicy::InlinePolicy => {
            if base_o2.calls != 0 || var_o2.calls != 0 {
                return Err(format!(
                    "InlinePolicy anomaly (seed={seed}): calls remained after O2 (baseline={}, variant={})",
                    base_o2.calls, var_o2.calls
                ));
            }
        }
        OptFuzzPolicy::EscapePolicy => {
            if base_o2.heap_allocs != 0 || var_o2.heap_allocs != 0 {
                return Err(format!(
                    "EscapePolicy anomaly (seed={seed}): heap allocs introduced (baseline={}, variant={})",
                    base_o2.heap_allocs, var_o2.heap_allocs
                ));
            }
        }
        OptFuzzPolicy::GenRefPolicy => {
            if base_o2.gen_ops != 0 || var_o2.gen_ops != 0 {
                return Err(format!(
                    "GenRefPolicy anomaly (seed={seed}): unexpected GenRef promotion for non-escaping borrow (baseline={}, variant={})",
                    base_o2.gen_ops, var_o2.gen_ops
                ));
            }
        }
        OptFuzzPolicy::LoopInvariantPolicy => {
            let hoisted = var_remarks.remarks().iter().any(|r| r.pass_name == "licm");
            if !hoisted {
                return Err(format!(
                    "LoopInvariantPolicy anomaly (seed={seed}): expected LICM remark on invariant loop"
                ));
            }
        }
        OptFuzzPolicy::BoundsPolicy => {
            if base_o2.elided_bounds_checks == 0 || var_o2.elided_bounds_checks == 0 {
                return Err(format!(
                    "BoundsPolicy anomaly (seed={seed}): expected O2 bounds-check elision (baseline={}, variant={})",
                    base_o2.elided_bounds_checks, var_o2.elided_bounds_checks
                ));
            }
        }
        OptFuzzPolicy::SlpPolicy => {
            if base_o2.vector_ops == 0 || var_o2.vector_ops == 0 {
                // Only assert clean O0/O2 compilation + sound vector ops when triggered;
                // report anomaly if neither baseline nor variant vectorized or mismatched.
                return Err(format!(
                    "SlpPolicy anomaly (seed={seed}): expected SLP vector ops at O2 (baseline={}, variant={})",
                    base_o2.vector_ops, var_o2.vector_ops
                ));
            }
        }
        OptFuzzPolicy::LoopVecPolicy => {
            if base_o2.vector_ops == 0 || var_o2.vector_ops == 0 {
                return Err(format!(
                    "LoopVecPolicy anomaly (seed={seed}): expected loop vector ops at O2 (baseline={}, variant={})",
                    base_o2.vector_ops, var_o2.vector_ops
                ));
            }
        }
    }

    Ok(PolicyCheckOutcome {
        policy,
        seed,
        baseline_o2: base_o2,
        variant_o2: var_o2,
    })
}

/// Shrinks a minimal optimization anomaly reproducer reusing the shared delta shrinker.
pub fn shrink_opt_reproducer(
    source: &str,
    budget: usize,
    still_anomalous: impl FnMut(&str) -> bool,
) -> ShrinkResult {
    shrink_source_with_budget(source, budget, still_anomalous)
}

fn compile_at_level(
    source: &str,
    level: OptLevel,
) -> Result<(OptMetrics, RemarkCollector), String> {
    let lowered = lower_validated_source(source).map_err(|f| f.message)?;
    let mut amir = lowered.amir.clone();
    let mut remarks = RemarkCollector::new();
    optimize_amir_checked_with_remarks(
        &mut amir,
        &lowered.type_check.symbols,
        &lowered.type_check.type_info.type_interner,
        level,
        Some(&mut remarks),
    )
    .map_err(|d| format!("optimizer failed at {level:?}: {}", d.message))?;

    let metrics = measure_metrics(&amir.funcs);
    Ok((metrics, remarks))
}

fn measure_metrics(funcs: &[AmirFunc]) -> OptMetrics {
    let mut metrics = OptMetrics::default();
    for func in funcs {
        for stmt in func.stmts.payloads.iter() {
            match stmt {
                AmirStmt::Call { .. } => metrics.calls += 1,
                AmirStmt::Assign { rhs, .. } => match rhs {
                    AmirRvalue::Alloc(_) | AmirRvalue::ArenaAlloc { .. } => {
                        metrics.heap_allocs += 1;
                    }
                    AmirRvalue::IndexAccess {
                        in_bounds: true, ..
                    } => {
                        metrics.elided_bounds_checks += 1;
                    }
                    AmirRvalue::Load(place)
                    | AmirRvalue::Borrow(place)
                    | AmirRvalue::BorrowMut(place) => {
                        metrics.elided_bounds_checks += place
                            .projections
                            .iter()
                            .filter(|p| {
                                matches!(
                                    p,
                                    AmirProjection::Index {
                                        in_bounds: true,
                                        ..
                                    }
                                )
                            })
                            .count();
                    }
                    AmirRvalue::GenInsert { .. } => {
                        metrics.heap_allocs += 1;
                        metrics.gen_ops += 1;
                    }
                    AmirRvalue::GenGet { .. }
                    | AmirRvalue::GenSet { .. }
                    | AmirRvalue::GenUpsert { .. }
                    | AmirRvalue::GenRemove { .. } => {
                        metrics.gen_ops += 1;
                    }
                    AmirRvalue::VectorOp { .. }
                    | AmirRvalue::VectorUnary { .. }
                    | AmirRvalue::VectorLoadUnaligned { .. }
                    | AmirRvalue::VectorReduce { .. } => {
                        metrics.vector_ops += 1;
                    }
                    _ => {}
                },
                AmirStmt::VectorStoreUnaligned { .. } => {
                    metrics.vector_ops += 1;
                }
                AmirStmt::Assert { .. }
                | AmirStmt::Assume(_)
                | AmirStmt::ObserveContractViolation => {}
                AmirStmt::Store { lhs, .. } => {
                    metrics.elided_bounds_checks += lhs
                        .projections
                        .iter()
                        .filter(|p| {
                            matches!(
                                p,
                                AmirProjection::Index {
                                    in_bounds: true,
                                    ..
                                }
                            )
                        })
                        .count();
                }
                _ => {}
            }
        }
    }
    metrics
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_opt_fuzz_policies_pass_across_deterministic_seeds() {
        for policy in OptFuzzPolicy::ALL {
            for seed in 0..8 {
                let res = verify_policy_pair(policy, seed);
                assert!(
                    res.is_ok(),
                    "{} failed on seed {seed}: {res:?}",
                    policy.name()
                );
            }
        }
    }

    #[test]
    fn opt_fuzz_reducer_minimizes_synthetic_anomaly() {
        let noisy = "\
// noise line 1
// noise line 2
func dead_helper(): int { return 99 }
struct Wrapper { val: int }
func main(): int {
    let w: Wrapper = Wrapper { val: 42 }
    return w.val
}
";
        let shrunk = shrink_opt_reproducer(noisy, 64, |cand| cand.contains("struct Wrapper"));
        assert!(shrunk.reductions > 0, "expected reducer to shrink source");
        assert!(shrunk.source.len() < noisy.len());
        assert!(shrunk.source.contains("struct Wrapper"));
    }
}
