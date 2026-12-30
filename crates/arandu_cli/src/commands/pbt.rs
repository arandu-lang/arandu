//! Deterministic contract-guided property-based testing (`arandu test --pbt`).
//!
//! Discovers eligible scalar/ranged functions annotated with `requires`/`ensures`,
//! extracts linear domain bounds from `TypeRangeConstraint` and `requires`,
//! compiles ONE wrapper binary per target function under `ContractMode::Enforce`,
//! generates boundary + SplitMix64 cases, and deterministically shrinks failing
//! inputs to a minimal counterexample.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use arandu_middle::layout::DataLayout;
use arandu_parser::ast_pool::{AstPool, ExprId, ExprKind};
use arandu_parser::{BinaryOp, ContractKind, FuncDecl, FuncName, TopLevelDecl, TypeExpr, UnaryOp};

use crate::cli_error::{CliFailure, CliResult, CliSuccess};
use crate::output::{errln, outln};
use crate::project::{self, ProjectFlags};

/// Default deterministic seed when `--seed` is omitted (`0`).
pub const DEFAULT_PBT_SEED: u64 = 0xA2A9_D05E_ED00_0001;
/// Special exit code emitted by generated wrappers when a `requires` clause fails.
const PRECONDITION_SKIP_EXIT: i32 = 42;
const DEFAULT_SIGNED_BOUND: i128 = 10_000;
const DEFAULT_UNSIGNED_BOUND: i128 = 10_000;
const MAX_SHRINK_STEPS: usize = 256;

#[derive(Debug, Clone)]
struct PbtParam {
    name: String,
    type_src: String,
    is_bool: bool,
    lo: i128,
    hi: i128,
}

#[derive(Debug, Clone)]
struct PbtTarget {
    name: String,
    source_path: PathBuf,
    params: Vec<PbtParam>,
    requires_exprs: Vec<String>,
}

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, lo: i128, hi: i128) -> i128 {
        if lo >= hi {
            return lo;
        }
        let span = (hi - lo) as u128 + 1;
        let r = self.next_u64() as u128;
        lo + (r % span) as i128
    }
}

fn fnv1a_64(text: &str) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01B3);
    }
    hash
}

fn base_type_bounds(name: &str) -> Option<(bool, i128, i128, i128, i128)> {
    // Returns: (is_bool, hard_min, hard_max, default_lo, default_hi)
    match name {
        "bool" => Some((true, 0, 1, 0, 1)),
        "i8" => Some((
            false,
            i8::MIN as i128,
            i8::MAX as i128,
            i8::MIN as i128,
            i8::MAX as i128,
        )),
        "i16" => Some((
            false,
            i16::MIN as i128,
            i16::MAX as i128,
            -DEFAULT_SIGNED_BOUND,
            DEFAULT_SIGNED_BOUND,
        )),
        "i32" | "int" => Some((
            false,
            i32::MIN as i128,
            i32::MAX as i128,
            -DEFAULT_SIGNED_BOUND,
            DEFAULT_SIGNED_BOUND,
        )),
        "i64" | "isize" => Some((
            false,
            i64::MIN as i128,
            i64::MAX as i128,
            -DEFAULT_SIGNED_BOUND,
            DEFAULT_SIGNED_BOUND,
        )),
        "u8" => Some((false, 0, u8::MAX as i128, 0, u8::MAX as i128)),
        "u16" => Some((false, 0, u16::MAX as i128, 0, DEFAULT_UNSIGNED_BOUND)),
        "u32" | "uint" => Some((false, 0, u32::MAX as i128, 0, DEFAULT_UNSIGNED_BOUND)),
        "u64" | "usize" => Some((false, 0, i64::MAX as i128, 0, DEFAULT_UNSIGNED_BOUND)),
        _ => None,
    }
}

fn eval_int_literal(pool: &AstPool, expr_id: ExprId) -> Option<i128> {
    match pool.expr(expr_id) {
        ExprKind::Int { value } => value.replace('_', "").parse::<i128>().ok(),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => eval_int_literal(pool, *expr).map(|v| -v),
        ExprKind::Group { expr } => eval_int_literal(pool, *expr),
        ExprKind::Cast { expr, .. } => eval_int_literal(pool, *expr),
        _ => None,
    }
}

fn ident_name(pool: &AstPool, expr_id: ExprId) -> Option<&str> {
    match pool.expr(expr_id) {
        ExprKind::Path { path } if path.len() == 1 => Some(path[0].as_str()),
        ExprKind::Group { expr } => ident_name(pool, *expr),
        _ => None,
    }
}

fn narrow_bounds_from_requires(pool: &AstPool, expr_id: ExprId, params: &mut [PbtParam]) {
    match pool.expr(expr_id) {
        ExprKind::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            narrow_bounds_from_requires(pool, *left, params);
            narrow_bounds_from_requires(pool, *right, params);
        }
        ExprKind::Group { expr } => narrow_bounds_from_requires(pool, *expr, params),
        ExprKind::Binary { op, left, right } => {
            let (name, bound, flipped) = if let (Some(n), Some(c)) =
                (ident_name(pool, *left), eval_int_literal(pool, *right))
            {
                (n, c, false)
            } else if let (Some(c), Some(n)) =
                (eval_int_literal(pool, *left), ident_name(pool, *right))
            {
                (n, c, true)
            } else {
                return;
            };
            let Some(param) = params.iter_mut().find(|p| p.name == name && !p.is_bool) else {
                return;
            };
            let eff_op = if flipped {
                match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::LtEqual => BinaryOp::GtEqual,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::GtEqual => BinaryOp::LtEqual,
                    other => *other,
                }
            } else {
                *op
            };
            match eff_op {
                BinaryOp::GtEqual => param.lo = param.lo.max(bound),
                BinaryOp::Gt => {
                    if let Some(next) = bound.checked_add(1) {
                        param.lo = param.lo.max(next);
                    }
                }
                BinaryOp::LtEqual => param.hi = param.hi.min(bound),
                BinaryOp::Lt => {
                    if let Some(prev) = bound.checked_sub(1) {
                        param.hi = param.hi.min(prev);
                    }
                }
                BinaryOp::Equal => {
                    param.lo = param.lo.max(bound);
                    param.hi = param.hi.min(bound);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn span_slice(text: &str, span: arandu_base::Span) -> Option<&str> {
    let s = usize::try_from(span.start).ok()?;
    let e = usize::try_from(span.end).ok()?;
    text.get(s..e)
}

type TypeAliasMap = BTreeMap<String, (String, Option<(i128, i128)>)>;

fn type_alias_map(program: &arandu_parser::Program) -> TypeAliasMap {
    let mut map = BTreeMap::new();
    for &decl_id in &program.decls {
        if let TopLevelDecl::TypeAlias(ta) = program.pool.decl(decl_id)
            && ta.generic_params.is_empty()
        {
            let base = match program.pool.type_expr(ta.ty) {
                TypeExpr::Primitive { name, .. } => Some(name.to_string()),
                TypeExpr::Named { name, args, .. } if args.is_empty() && name.path.len() == 1 => {
                    Some(name.path[0].to_string())
                }
                _ => None,
            };
            if let Some(base) = base {
                let range = ta.range.as_ref().and_then(|r| {
                    let lo = eval_int_literal(&program.pool, r.low)?;
                    let mut hi = eval_int_literal(&program.pool, r.high)?;
                    if !r.inclusive {
                        hi = hi.checked_sub(1)?;
                    }
                    Some((lo, hi))
                });
                map.insert(ta.name.to_string(), (base, range));
            }
        }
    }
    map
}

fn resolve_param_type(type_name: &str, aliases: &TypeAliasMap) -> Option<(bool, i128, i128)> {
    let mut cur = type_name;
    let mut range_lo: Option<i128> = None;
    let mut range_hi: Option<i128> = None;
    for _ in 0..8 {
        if let Some((is_bool, hard_min, hard_max, def_lo, def_hi)) = base_type_bounds(cur) {
            let mut lo = range_lo.unwrap_or(def_lo).max(hard_min);
            let mut hi = range_hi.unwrap_or(def_hi).min(hard_max);
            if lo > hi {
                lo = hard_min;
                hi = hard_max;
            }
            return Some((is_bool, lo, hi));
        }
        let (next, range) = aliases.get(cur)?;
        if let Some((rlo, rhi)) = range {
            range_lo = Some(range_lo.map_or(*rlo, |v| v.max(*rlo)));
            range_hi = Some(range_hi.map_or(*rhi, |v| v.min(*rhi)));
        }
        cur = next.as_str();
    }
    None
}

fn discover_targets_in_file(
    source_path: &Path,
    source_text: &str,
    filter: Option<&str>,
    exact: Option<&str>,
) -> Vec<PbtTarget> {
    let Ok(program) = arandu_parser::parse(source_text) else {
        return Vec::new();
    };
    let aliases = type_alias_map(&program);
    let mut targets = Vec::new();

    for &decl_id in &program.decls {
        let TopLevelDecl::Func(func) = program.pool.decl(decl_id) else {
            continue;
        };
        let FuncName::Free { name, .. } = &func.name else {
            continue;
        };
        let fn_name = name.as_str();
        if fn_name == "main" || !func.generic_params.is_empty() || func.params.is_empty() {
            continue;
        }
        if func.attrs.iter().any(|a| {
            matches!(
                a.name.as_str(),
                "Spec" | "Test" | "Benchmark" | "Export" | "Unsafe"
            )
        }) {
            continue;
        }
        if let Some(ex) = exact
            && fn_name != ex
        {
            continue;
        }
        if let Some(flt) = filter
            && !fn_name.contains(flt)
        {
            continue;
        }
        let has_contract = func
            .contracts
            .iter()
            .any(|c| matches!(c.kind, ContractKind::Ensures | ContractKind::Requires));
        if !has_contract {
            continue;
        }
        if let Some(params) = build_pbt_params(func, &program.pool, source_text, &aliases) {
            let requires_exprs: Vec<String> = func
                .contracts
                .iter()
                .filter(|c| c.kind == ContractKind::Requires)
                .filter_map(|c| {
                    span_slice(source_text, program.pool.expr_span(c.expr))
                        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                })
                .collect();
            targets.push(PbtTarget {
                name: fn_name.to_string(),
                source_path: source_path.to_path_buf(),
                params,
                requires_exprs,
            });
        }
    }
    targets
}

fn build_pbt_params(
    func: &FuncDecl,
    pool: &AstPool,
    source_text: &str,
    aliases: &TypeAliasMap,
) -> Option<Vec<PbtParam>> {
    let mut params = Vec::with_capacity(func.params.len());
    for param in &func.params {
        if param.ownership.is_some() {
            return None;
        }
        let ty_name = match pool.type_expr(param.ty) {
            TypeExpr::Primitive { name, .. } => name.as_str(),
            TypeExpr::Named { name, args, .. } if args.is_empty() && name.path.len() == 1 => {
                name.path[0].as_str()
            }
            _ => return None,
        };
        let (is_bool, lo, hi) = resolve_param_type(ty_name, aliases)?;
        params.push(PbtParam {
            name: param.name.to_string(),
            type_src: ty_name.to_string(),
            is_bool,
            lo,
            hi,
        });
    }
    for clause in &func.contracts {
        if clause.kind == ContractKind::Requires {
            narrow_bounds_from_requires(pool, clause.expr, &mut params);
        }
    }
    // Keep only feasible domains (or let precondition filter skip impossible combos).
    if params.iter().any(|p| p.lo > p.hi) {
        return None;
    }
    let _ = source_text;
    Some(params)
}

fn strip_main_func(source: &str) -> String {
    let Ok(program) = arandu_parser::parse(source) else {
        return source.to_string();
    };
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &decl_id in &program.decls {
        if let TopLevelDecl::Func(func) = program.pool.decl(decl_id)
            && matches!(&func.name, FuncName::Free { name, .. } if name == "main")
        {
            let s = func.span.start as usize;
            let e = (func.span.end as usize).min(source.len());
            if s <= e {
                ranges.push((s, e));
            }
        }
    }
    if ranges.is_empty() {
        return source.to_string();
    }
    ranges.sort_by_key(|r| r.0);
    let mut out = String::with_capacity(source.len());
    let mut pos = 0;
    for (s, e) in ranges {
        if s >= pos {
            out.push_str(&source[pos..s]);
            pos = e;
        }
    }
    out.push_str(&source[pos..]);
    out
}

fn build_wrapper_source(original_src: &str, target: &PbtTarget) -> String {
    let mut src = String::new();
    src.push_str("import std.env as __pbt_env\n");
    src.push_str("import std.process as __pbt_proc\n");
    src.push_str(&strip_main_func(original_src));
    src.push_str(
        r#"

func __pbt_parse_i64(s: str): i64 {
    let bytes = s.asBytes()
    let mut idx = 0 as usize
    let mut neg = false
    if bytes.len() > 0 && bytes[0] == (45 as u8) {
        neg = true
        idx = 1 as usize
    }
    let mut acc = 0 as i64
    while idx < bytes.len() {
        let d = (bytes[idx] - (48 as u8)) as i64
        acc = acc * (10 as i64) + d
        idx = idx + (1 as usize)
    }
    if neg {
        return (0 as i64) - acc
    }
    return acc
}

func main(): int {
"#,
    );
    for (i, param) in target.params.iter().enumerate() {
        let arg_idx = i + 1;
        if param.is_bool {
            src.push_str(&format!(
                "    let {} = __pbt_parse_i64(__pbt_env.arg({arg_idx})) != (0 as i64)\n",
                param.name
            ));
        } else {
            src.push_str(&format!(
                "    let {} = __pbt_parse_i64(__pbt_env.arg({arg_idx})) as {}\n",
                param.name, param.type_src
            ));
        }
    }
    for req in &target.requires_exprs {
        src.push_str(&format!(
            "    if !({req}) {{ __pbt_proc.exit({PRECONDITION_SKIP_EXIT}); return 0 }}\n"
        ));
    }
    let call_args = target
        .params
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    src.push_str(&format!("    let _ = {}({call_args})\n", target.name));
    src.push_str("    return 0\n}\n");
    src
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn build_wrapper_binary(
    project_root: &Path,
    target: &PbtTarget,
    work_dir: &Path,
) -> Result<PathBuf, String> {
    let proj_dir = work_dir.join(format!("pbt_{}", target.name));
    if proj_dir.exists() {
        let _ = fs::remove_dir_all(&proj_dir);
    }
    fs::create_dir_all(&proj_dir)
        .map_err(|e| format!("create PBT temp dir {}: {e}", proj_dir.display()))?;

    let src_dir = proj_dir.join("src");
    let orig_src_dir = project_root.join("src");
    if orig_src_dir.is_dir() {
        copy_dir_recursive(&orig_src_dir, &src_dir)?;
    } else {
        fs::create_dir_all(&src_dir)
            .map_err(|e| format!("create src dir {}: {e}", src_dir.display()))?;
    }

    let rel_entry = target
        .source_path
        .strip_prefix(&orig_src_dir)
        .ok()
        .map(|p| format!("src/{}", p.to_string_lossy().replace('\\', "/")))
        .unwrap_or_else(|| "src/main.aru".to_string());
    let dst_entry = proj_dir.join(&rel_entry);
    let original_src = fs::read_to_string(&target.source_path)
        .map_err(|e| format!("read {}: {e}", target.source_path.display()))?;
    let wrapped = build_wrapper_source(&original_src, target);
    fs::write(&dst_entry, wrapped)
        .map_err(|e| format!("write wrapper {}: {e}", dst_entry.display()))?;

    let manifest = format!(
        "schema = 1\n\n[package]\nname = \"pbt_harness_{}\"\nversion = \"0.1.0\"\nedition = \"2026\"\n\n[targets.bin]\nname = \"pbt_harness_{}\"\nroot = \"{rel_entry}\"\n",
        target.name, target.name
    );
    fs::write(proj_dir.join("arandu.toml"), manifest)
        .map_err(|e| format!("write PBT manifest: {e}"))?;

    let exe = std::env::current_exe().map_err(|e| format!("locate arandu binary: {e}"))?;
    let output = Command::new(exe)
        .args(["build", "--contracts=enforce"])
        .arg(&proj_dir)
        .output()
        .map_err(|e| format!("invoke arandu build for PBT target '{}': {e}", target.name))?;
    if !output.status.success() {
        return Err(format!(
            "failed to build PBT harness for '{}':\n{}",
            target.name,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let artifact = stdout
        .lines()
        .find_map(|line| {
            line.split("artifact=").nth(1).map(|rest| {
                rest.split(',')
                    .next()
                    .unwrap_or(rest)
                    .trim()
                    .trim_end_matches(')')
                    .to_owned()
            })
        })
        .ok_or_else(|| {
            format!(
                "missing artifact path in PBT build output for '{}':\n{stdout}",
                target.name
            )
        })?;
    Ok(PathBuf::from(artifact))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaseOutcome {
    Pass,
    SkipPrecondition,
    Fail,
}

fn run_case(bin: &Path, values: &[i128]) -> Result<CaseOutcome, String> {
    let mut cmd = Command::new(bin);
    for v in values {
        cmd.arg(v.to_string());
    }
    let output = cmd
        .output()
        .map_err(|e| format!("execute PBT harness {}: {e}", bin.display()))?;
    if output.status.success() {
        Ok(CaseOutcome::Pass)
    } else if output.status.code() == Some(PRECONDITION_SKIP_EXIT) {
        Ok(CaseOutcome::SkipPrecondition)
    } else {
        Ok(CaseOutcome::Fail)
    }
}

fn format_args(params: &[PbtParam], values: &[i128]) -> String {
    params
        .iter()
        .zip(values)
        .map(|(p, v)| {
            if p.is_bool {
                if *v == 0 {
                    "false".to_string()
                } else {
                    "true".to_string()
                }
            } else {
                v.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn boundary_candidates(params: &[PbtParam]) -> Vec<Vec<i128>> {
    let mut tuples = Vec::new();
    let base: Vec<i128> = params
        .iter()
        .map(|p| if p.lo <= 0 && 0 <= p.hi { 0 } else { p.lo })
        .collect();
    tuples.push(base.clone());
    for (i, p) in params.iter().enumerate() {
        let mid = p.lo + (p.hi - p.lo) / 2;
        for v in [p.lo, p.hi, 0, 1, -1, mid] {
            if v < p.lo || v > p.hi {
                continue;
            }
            let mut t = base.clone();
            t[i] = v;
            if !tuples.contains(&t) {
                tuples.push(t);
            }
        }
    }
    tuples
}

fn shrink_counterexample(
    bin: &Path,
    params: &[PbtParam],
    initial: Vec<i128>,
) -> Result<(Vec<i128>, usize), String> {
    let mut best = initial;
    let mut steps = 0usize;
    let mut changed = true;
    while changed && steps < MAX_SHRINK_STEPS {
        changed = false;
        for (i, p) in params.iter().enumerate() {
            let target = if p.lo <= 0 && 0 <= p.hi { 0 } else { p.lo };
            while best[i] != target && steps < MAX_SHRINK_STEPS {
                let cur = best[i];
                let mid = target + (cur - target) / 2;
                let step_one = if cur > target { cur - 1 } else { cur + 1 };
                let mut candidates = Vec::with_capacity(3);
                if target != cur {
                    candidates.push(target);
                }
                if mid != cur && mid != target {
                    candidates.push(mid);
                }
                if step_one != cur && step_one != target && step_one != mid {
                    candidates.push(step_one);
                }
                let mut accepted = false;
                for cand_val in candidates {
                    if cand_val < p.lo || cand_val > p.hi {
                        continue;
                    }
                    let mut cand = best.clone();
                    cand[i] = cand_val;
                    steps += 1;
                    if run_case(bin, &cand)? == CaseOutcome::Fail {
                        best = cand;
                        changed = true;
                        accepted = true;
                        break;
                    }
                }
                if !accepted {
                    break;
                }
            }
        }
    }
    Ok((best, steps))
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_project_pbt(
    start: &Path,
    flags: &ProjectFlags,
    filter: Option<&str>,
    exact: Option<&str>,
    seed: u64,
    cases: usize,
    data_layout: DataLayout,
) -> CliResult {
    let effective_seed = if seed == 0 { DEFAULT_PBT_SEED } else { seed };
    let mut db = arandu_query::DatabaseImpl::new();
    db.set_target_config(data_layout);
    db.set_contract_mode(arandu_base::lang::ContractMode::Enforce);
    let ctx = project::load_project(&mut db, start, flags).map_err(|error| {
        CliFailure::operational("load project for --pbt", Some(start.to_path_buf()), error)
    })?;
    let sources = crate::commands::test::project_test_sources(&ctx).map_err(|error| {
        CliFailure::operational("discover PBT sources", Some(ctx.root.clone()), error)
    })?;

    let mut targets = Vec::new();
    for (path, _label) in sources {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        targets.extend(discover_targets_in_file(&path, &text, filter, exact));
    }
    if targets.is_empty() {
        outln!("pbt: 0 contract targets found (seed={effective_seed})");
        return Ok(CliSuccess::Done);
    }

    let work_dir = std::env::temp_dir().join(format!(
        "arandu-pbt-{}-{}",
        std::process::id(),
        effective_seed
    ));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir)
        .map_err(|e| CliFailure::operational("create PBT temp directory", None, e.to_string()))?;

    let mut failures = Vec::new();
    for target in &targets {
        let bin = match build_wrapper_binary(&ctx.root, target, &work_dir) {
            Ok(path) => path,
            Err(err) => {
                let _ = fs::remove_dir_all(&work_dir);
                return Err(CliFailure::operational("build PBT target", None, err));
            }
        };
        let mut rng = SplitMix64(effective_seed ^ fnv1a_64(&target.name));
        let mut executed = 0usize;
        let mut skipped = 0usize;
        let max_attempts = cases.saturating_mul(8).max(32);
        let mut failing: Option<Vec<i128>> = None;

        for candidate in boundary_candidates(&target.params) {
            if executed >= cases {
                break;
            }
            match run_case(&bin, &candidate) {
                Ok(CaseOutcome::Pass) => executed += 1,
                Ok(CaseOutcome::SkipPrecondition) => skipped += 1,
                Ok(CaseOutcome::Fail) => {
                    failing = Some(candidate);
                    break;
                }
                Err(e) => {
                    let _ = fs::remove_dir_all(&work_dir);
                    return Err(CliFailure::operational("run PBT case", None, e));
                }
            }
        }
        while failing.is_none() && executed < cases && (executed + skipped) < max_attempts {
            let candidate: Vec<i128> = target
                .params
                .iter()
                .map(|p| rng.gen_range(p.lo, p.hi))
                .collect();
            match run_case(&bin, &candidate) {
                Ok(CaseOutcome::Pass) => executed += 1,
                Ok(CaseOutcome::SkipPrecondition) => skipped += 1,
                Ok(CaseOutcome::Fail) => {
                    failing = Some(candidate);
                    break;
                }
                Err(e) => {
                    let _ = fs::remove_dir_all(&work_dir);
                    return Err(CliFailure::operational("run PBT case", None, e));
                }
            }
        }

        if let Some(initial) = failing {
            let orig_args = format_args(&target.params, &initial);
            let (minimal, shrink_steps) = shrink_counterexample(&bin, &target.params, initial)
                .map_err(|e| {
                    let _ = fs::remove_dir_all(&work_dir);
                    CliFailure::operational("shrink PBT counterexample", None, e)
                })?;
            let min_args = format_args(&target.params, &minimal);
            errln!(
                "pbt FAIL {} (seed={effective_seed}): initial={}({orig_args}), shrink_steps={shrink_steps}, minimal counterexample: {}({min_args})",
                target.name,
                target.name,
                target.name
            );
            failures.push(target.name.clone());
        } else if executed == 0 {
            errln!(
                "pbt FAIL {} (seed={effective_seed}): all {skipped} generated inputs violated requires",
                target.name
            );
            failures.push(target.name.clone());
        } else {
            outln!(
                "pbt PASS {} ({executed} cases, {skipped} skipped, seed={effective_seed})",
                target.name
            );
        }
    }

    let _ = fs::remove_dir_all(&work_dir);
    if failures.is_empty() {
        outln!(
            "pbt: {} passed, 0 failed (seed={effective_seed})",
            targets.len()
        );
        Ok(CliSuccess::Done)
    } else {
        Ok(CliSuccess::ProgramExit(1))
    }
}
