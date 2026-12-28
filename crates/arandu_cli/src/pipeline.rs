//! Canonical pipeline execution and diagnostic emission for Arandu CLI.
//!
//! Enforces: CST (`syntax_tree`) → AST (`parse`) → `resolve` → `type_check` → `lower_amir` → backend.

use crate::output::errln;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;

use crate::cli_error::{CliFailure, CliResult};
use arandu_middle::layout::DataLayout;

pub fn finish(result: CliResult) -> ! {
    let emitted_machine = crate::machine::finish_and_emit(&result);
    let code = match result {
        Ok(success) => success.exit_code(),
        Err(failure) => {
            if !emitted_machine {
                failure.render();
            }
            failure.exit_code()
        }
    };
    arandu_base::print_perf_summary();
    arandu_base::finalize_self_profile();
    // `process::exit` skips destructors, including the standard output
    // buffers. Flush both streams explicitly so CLI output is not lost on
    // platforms whose stdout/stderr are block-buffered (notably Windows).
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    process::exit(code);
}

pub fn fail_usage(message: impl Into<String>) -> ! {
    finish(Err(CliFailure::usage(message)))
}

/// Guards JIT execution, which runs inside the host process, against a
/// non-host layout. Returns a usage error for `run`/`test`/`bench`.
pub(crate) fn ensure_host_jit_layout(data_layout: DataLayout) -> Result<(), CliFailure> {
    let host_width = std::mem::size_of::<usize>() as u64;
    if data_layout.pointer_width() == host_width {
        return Ok(());
    }
    Err(CliFailure::usage(format!(
        "JIT execution requires the host layout (got pointer width {}, host is {}-bit); \
         use `--layout=host` or the `build`/`emit-c` commands for non-host layouts",
        data_layout.pointer_width(),
        host_width * 8,
    )))
}

pub fn fail_operational(
    operation: &'static str,
    context: Option<PathBuf>,
    source: impl Into<String>,
) -> ! {
    finish(Err(CliFailure::operational(operation, context, source)))
}

/// The failure that renders `diagnostics` against `filepath`. Paths that keep
/// the process alive (build sessions) return it instead of exiting.
pub fn diagnostics_failure(
    diagnostics: impl IntoIterator<Item = arandu_middle::Diagnostic>,
    filepath: &str,
) -> CliFailure {
    let source_path = (!filepath.is_empty()).then(|| PathBuf::from(filepath));
    CliFailure::diagnostics(diagnostics, source_path)
}

pub fn print_diagnostics_and_exit(
    diagnostics: impl IntoIterator<Item = arandu_middle::Diagnostic>,
    filepath: &str,
) -> ! {
    finish(Err(diagnostics_failure(diagnostics, filepath)))
}

pub fn print_parse_error_and_exit(err: &arandu_parser::ParseError, filepath: &str) -> ! {
    let diag = arandu_middle::Diagnostic::from(err.clone());
    print_diagnostics_and_exit(std::iter::once(diag), filepath);
}

fn active_remark_filter() -> arandu_middle::remarks::RemarkFilter {
    let explicit = arandu_middle::remarks::RemarkFilter {
        include_passed: arandu_base::remarks_opt(),
        include_missed: arandu_base::remarks_missed(),
        include_analysis: arandu_base::remarks_analysis(),
    };
    if !explicit.any() && crate::machine::is_active() {
        arandu_middle::remarks::RemarkFilter::passed_only()
    } else {
        explicit
    }
}

fn emit_collected_remarks(
    collector: &arandu_middle::remarks::RemarkCollector,
    filter: arandu_middle::remarks::RemarkFilter,
) {
    if crate::machine::is_active() {
        crate::machine::record_remarks(collector, filter);
        return;
    }
    let rendered = if arandu_base::remarks_json() {
        collector.render_json(filter)
    } else {
        collector.render_text(filter)
    };
    if !rendered.is_empty() {
        crate::output::write(crate::output::Stream::Stderr, &rendered);
        if arandu_base::remarks_json() && !rendered.ends_with('\n') {
            crate::output::write(crate::output::Stream::Stderr, "\n");
        }
    }
}

pub fn optimize_amir_or_exit(
    amir: &mut arandu_middle::amir::AmirProgram,
    type_check: &arandu_typeck::TypeCheckResult,
    filepath: &str,
) {
    let filter = active_remark_filter();
    let mut collector = filter
        .any()
        .then(arandu_middle::remarks::RemarkCollector::new);
    if let Err(diag) = arandu_mir::optimize_amir_checked_with_context(
        amir,
        type_check.symbols.as_ref(),
        &type_check.type_info.type_interner,
        Some(type_check.type_info.as_ref()),
        arandu_mir::OptLevel::O1,
        collector.as_mut(),
    ) {
        print_diagnostics_and_exit(std::iter::once(diag), filepath);
    }
    if let Some(collector) = collector.as_ref() {
        emit_collected_remarks(collector, filter);
    }
}

/// AMIR level a product is built with for these flags; `None` keeps the
/// baseline AMIR. Inspection commands share it with `build` so they print what
/// would be compiled. `always_optimized` marks products that never consume
/// baseline AMIR (LLVM).
#[must_use]
pub fn product_opt_level(
    opt: bool,
    flags: &crate::project::ProjectFlags,
    always_optimized: bool,
) -> Option<arandu_mir::OptLevel> {
    if flags.size {
        Some(arandu_mir::OptLevel::Os)
    } else if flags.release || always_optimized {
        Some(arandu_mir::OptLevel::O2)
    } else if opt {
        Some(arandu_mir::OptLevel::O1)
    } else {
        None
    }
}

/// The AMIR a product consumes: optimized at `level` (with tree-shaking at `O2`/`Os`), or `None` for baseline.
pub fn product_amir(
    amir: &arandu_middle::amir::AmirProgram,
    type_check: &arandu_typeck::TypeCheckResult,
    level: Option<arandu_mir::OptLevel>,
    filepath: &str,
) -> Result<Option<arandu_middle::amir::AmirProgram>, CliFailure> {
    product_amir_impl(amir, type_check, level, filepath, true)
}

/// Same optimization pipeline as [`product_amir`] without dead-function pruning,
/// for `arandu amir` inspection commands.
pub fn inspection_amir_or_exit(
    amir: &arandu_middle::amir::AmirProgram,
    type_check: &arandu_typeck::TypeCheckResult,
    level: Option<arandu_mir::OptLevel>,
    filepath: &str,
) -> Option<arandu_middle::amir::AmirProgram> {
    product_amir_impl(amir, type_check, level, filepath, false)
        .unwrap_or_else(|failure| finish(Err(failure)))
}

fn product_amir_impl(
    amir: &arandu_middle::amir::AmirProgram,
    type_check: &arandu_typeck::TypeCheckResult,
    level: Option<arandu_mir::OptLevel>,
    filepath: &str,
    prune: bool,
) -> Result<Option<arandu_middle::amir::AmirProgram>, CliFailure> {
    let Some(level) = level else {
        return Ok(None);
    };
    arandu_base::time_pass!("optimize-amir");
    let mut amir = amir.clone();
    let filter = active_remark_filter();
    let mut collector = filter
        .any()
        .then(arandu_middle::remarks::RemarkCollector::new);
    arandu_mir::optimize_amir_checked_with_context(
        &mut amir,
        type_check.symbols.as_ref(),
        &type_check.type_info.type_interner,
        Some(type_check.type_info.as_ref()),
        level,
        collector.as_mut(),
    )
    .map_err(|diag| diagnostics_failure(std::iter::once(diag), filepath))?;
    if prune && matches!(level, arandu_mir::OptLevel::O2 | arandu_mir::OptLevel::Os) {
        let _ = arandu_mir::reachability::prune_unreachable_program(
            &mut amir,
            type_check.symbols.as_ref(),
            &type_check.type_info.type_interner,
            type_check.type_info.as_ref(),
            collector.as_mut(),
        );
    }
    if let Some(collector) = collector.as_ref() {
        emit_collected_remarks(collector, filter);
    }
    Ok(Some(amir))
}

pub fn product_amir_or_exit(
    amir: &arandu_middle::amir::AmirProgram,
    type_check: &arandu_typeck::TypeCheckResult,
    level: Option<arandu_mir::OptLevel>,
    filepath: &str,
) -> Option<arandu_middle::amir::AmirProgram> {
    product_amir(amir, type_check, level, filepath).unwrap_or_else(|failure| finish(Err(failure)))
}

pub fn validate_hir_and_monomorphize(
    hir: &mut arandu_middle::hir::HirProgram,
    type_check: &mut arandu_typeck::TypeCheckResult,
    filepath: &str,
) {
    if let Err(err) = hir.validate_invariants(&hir.pool, &type_check.symbols) {
        let diag = arandu_middle::Diagnostic::ice(
            arandu_middle::DiagCode::ICEL001,
            format!("HIR invariant violation before monomorphization: {err}"),
            arandu_middle::Span::new(0, 0, 0),
        );
        print_diagnostics_and_exit(std::iter::once(diag), filepath);
    }

    if let Err(diags) =
        arandu_semantics::passes::monomorphize::monomorphize_program(type_check, hir)
    {
        print_diagnostics_and_exit(diags, filepath);
    }
}

pub struct CheckedProgram {
    /// Shared with Salsa memo — never deep-clone the AST.
    pub program: std::sync::Arc<arandu_parser::Program>,
    pub type_check: arandu_typeck::TypeCheckResult,
}

pub struct PipelineLowerOutcome {
    pub artifacts: std::sync::Arc<arandu_query::LowerAmirArtifacts>,
    pub diagnostics: Vec<arandu_middle::Diagnostic>,
}

fn dedupe_accumulated_diags(
    diags: &[impl std::ops::Deref<Target = arandu_middle::db::DiagnosticsAccumulator>],
) -> Vec<arandu_middle::Diagnostic> {
    let mut deduped = Vec::with_capacity(diags.len());
    for diagnostic in diags {
        if !deduped.contains(&diagnostic.0) {
            deduped.push(diagnostic.0.clone());
        }
    }
    deduped
}

pub fn render_nonfatal_diagnostics(
    db: &dyn arandu_query::db::ArandCompilerDb,
    diagnostics: &[arandu_middle::Diagnostic],
    filepath: &str,
) {
    for diagnostic in diagnostics {
        let (path_str, text_arc) = if diagnostic.span.file_id != 0 {
            (
                db.file_path(diagnostic.span.file_id)
                    .to_string_lossy()
                    .to_string(),
                db.source_text(diagnostic.span.file_id),
            )
        } else {
            let source = std::fs::read_to_string(filepath).unwrap_or_default();
            (filepath.to_string(), source.into())
        };
        let named_source = miette::NamedSource::new(path_str, text_arc);
        let report = miette::Report::new(diagnostic.clone()).with_source_code(named_source);
        errln!("{:?}", report);
    }
}

pub fn render_pipeline_failure(
    db: &dyn arandu_query::db::ArandCompilerDb,
    diagnostics: Vec<arandu_middle::Diagnostic>,
    filepath: &str,
) -> ! {
    finish(Err(pipeline_failure(db, diagnostics, filepath)))
}

/// The failure of a pipeline whose diagnostics hold an error, rendered with
/// each diagnostic mapped to its own `Span::file_id` source path.
pub fn pipeline_failure(
    db: &dyn arandu_query::db::ArandCompilerDb,
    diagnostics: Vec<arandu_middle::Diagnostic>,
    filepath: &str,
) -> CliFailure {
    let mut file_paths = std::collections::BTreeMap::new();
    for diagnostic in &diagnostics {
        let fid = diagnostic.span.file_id;
        if fid != 0 {
            file_paths
                .entry(fid)
                .or_insert_with(|| db.file_path(fid).to_path_buf());
        }
    }
    let fallback = (!filepath.is_empty()).then(|| PathBuf::from(filepath));
    CliFailure::diagnostics_with_files(diagnostics, fallback, file_paths)
}

/// Render non-fatal Salsa diagnostics or terminate through the typed diagnostic path.
pub fn handle_accumulated_diags(
    db: &dyn arandu_query::db::ArandCompilerDb,
    diags: &[impl std::ops::Deref<Target = arandu_middle::db::DiagnosticsAccumulator>],
    filepath: &str,
    warnings_as_errors: bool,
) {
    if diags.is_empty() {
        return;
    }
    let mut deduped = dedupe_accumulated_diags(diags);
    if warnings_as_errors {
        for diagnostic in &mut deduped {
            diagnostic.promote_warning_to_error();
        }
    }
    if deduped
        .iter()
        .any(|d| matches!(d.severity, arandu_middle::Severity::Error))
    {
        render_pipeline_failure(db, deduped, filepath);
    }
    render_nonfatal_diagnostics(db, &deduped, filepath);
}

fn collect_other_file_parse_errors(
    db: &dyn arandu_query::db::ArandCompilerDb,
    entry_file: arandu_query::db::SourceFile,
) -> Vec<arandu_middle::Diagnostic> {
    let Some(impl_db) = db.as_db_impl() else {
        return Vec::new();
    };
    let entry_id = *entry_file.file_id(db);
    let stdlib_root = impl_db.stdlib_root();
    let mut by_id = std::collections::BTreeMap::new();
    for (_key, sf) in impl_db.registered_source_files() {
        let fid = *sf.file_id(db);
        if fid == entry_id {
            continue;
        }
        if let Some(root) = &stdlib_root
            && sf.path(db).starts_with(root)
        {
            continue;
        }
        by_id.entry(fid).or_insert(sf);
    }
    let mut errors = Vec::new();
    for sf in by_id.into_values() {
        for diag in arandu_query::passes::parse_diagnostics(db, sf).iter() {
            if matches!(diag.severity, arandu_middle::Severity::Error) && !errors.contains(diag) {
                errors.push(diag.clone());
            }
        }
    }
    errors
}

/// Pure, non-emitting pipeline boundary used by parallel CLI orchestration.
/// Diagnostics are returned to the caller so observable output can be emitted
/// later in stable input order.
pub fn pipeline_lower_checked(
    db: &dyn arandu_query::db::ArandCompilerDb,
    file: arandu_query::db::SourceFile,
    warnings_as_errors: bool,
) -> Result<PipelineLowerOutcome, Vec<arandu_middle::Diagnostic>> {
    {
        arandu_base::time_pass!("parse");
        let program_res = arandu_query::passes::parse(db, file);
        if let Err(error) = &**program_res {
            return Err(vec![arandu_middle::Diagnostic::from(error.clone())]);
        }
    }

    {
        arandu_base::time_pass!("type_check");
        let _ = arandu_query::passes::type_check(db, file);
    }
    let type_accumulated = arandu_query::passes::type_check::accumulated::<
        arandu_middle::db::DiagnosticsAccumulator,
    >(db, file);
    let mut diagnostics = dedupe_accumulated_diags(&type_accumulated);
    if warnings_as_errors {
        for diagnostic in &mut diagnostics {
            diagnostic.promote_warning_to_error();
        }
    }
    if diagnostics
        .iter()
        .any(|diagnostic| matches!(diagnostic.severity, arandu_middle::Severity::Error))
    {
        let mut parse_errors = collect_other_file_parse_errors(db, file);
        if !parse_errors.is_empty() {
            parse_errors.extend(diagnostics);
            return Err(parse_errors);
        }
        return Err(diagnostics);
    }

    let artifacts = {
        arandu_base::time_pass!("lower-amir");
        arandu_query::passes::lower_amir(db, file)
    };
    let lower_accumulated = arandu_query::passes::lower_amir::accumulated::<
        arandu_middle::db::DiagnosticsAccumulator,
    >(db, file);
    for mut diagnostic in dedupe_accumulated_diags(&lower_accumulated) {
        if warnings_as_errors {
            diagnostic.promote_warning_to_error();
        }
        if !diagnostics.contains(&diagnostic) {
            diagnostics.push(diagnostic);
        }
    }
    if diagnostics
        .iter()
        .any(|diagnostic| matches!(diagnostic.severity, arandu_middle::Severity::Error))
    {
        return Err(diagnostics);
    }

    Ok(PipelineLowerOutcome {
        artifacts: std::sync::Arc::clone(&artifacts.value),
        diagnostics,
    })
}

/// Single pipeline entry for check / run / amir / emit-c:
/// parse → type_check (diags once) → lower_amir (lower diags once).
/// Salsa memos each step; no second HIR/mono outside the query.
pub fn pipeline_lower(
    db: &dyn arandu_query::db::ArandCompilerDb,
    file: arandu_query::db::SourceFile,
    filepath: &str,
    warnings_as_errors: bool,
) -> std::sync::Arc<arandu_query::LowerAmirArtifacts> {
    lower(db, file, filepath, warnings_as_errors).unwrap_or_else(|failure| finish(Err(failure)))
}

/// [`pipeline_lower`] that returns the failure instead of exiting.
pub fn lower(
    db: &dyn arandu_query::db::ArandCompilerDb,
    file: arandu_query::db::SourceFile,
    filepath: &str,
    warnings_as_errors: bool,
) -> Result<std::sync::Arc<arandu_query::LowerAmirArtifacts>, CliFailure> {
    match pipeline_lower_checked(db, file, warnings_as_errors) {
        Ok(outcome) => {
            render_nonfatal_diagnostics(db, &outcome.diagnostics, filepath);
            Ok(outcome.artifacts)
        }
        Err(diagnostics) => Err(pipeline_failure(db, diagnostics, filepath)),
    }
}

/// Parse + type-check for paths that still need a local TypeCheckResult (e.g. `hir`).
pub fn parse_and_check(
    db: &dyn arandu_query::db::ArandCompilerDb,
    file: arandu_query::db::SourceFile,
    filepath: &str,
    warnings_as_errors: bool,
) -> CheckedProgram {
    let program_res = {
        arandu_base::time_pass!("parse");
        arandu_query::passes::parse(db, file)
    };
    let program = match &**program_res {
        Ok(program) => std::sync::Arc::clone(program),
        Err(err) => print_parse_error_and_exit(err, filepath),
    };

    let type_check = {
        arandu_base::time_pass!("type_check");
        arandu_query::passes::type_check(db, file)
    };

    let diagnostics = arandu_query::passes::type_check::accumulated::<
        arandu_middle::db::DiagnosticsAccumulator,
    >(db, file);
    handle_accumulated_diags(db, &diagnostics, filepath, warnings_as_errors);

    // TypeCheckResult is Arc-heavy (symbols/resolved/type_info) — clone is O(1) for IR.
    CheckedProgram {
        program,
        type_check: (**type_check).clone(),
    }
}

/// Opt-in GenRef observability, intentionally outside Salsa queries. This
/// derives metrics from the immutable AMIR artifact and has no query-visible
/// side effects.
pub fn print_genref_report(filepath: &str, artifacts: &arandu_query::LowerAmirArtifacts) {
    use arandu_middle::amir::{AmirRvalue, AmirStmt};

    let mut total_promotions = 0usize;
    let mut total_checks = 0usize;
    let mut rows = Vec::new();
    for func in &artifacts.amir.funcs {
        let mut promotions = 0usize;
        let mut checks = 0usize;
        for stmt in func.stmts.payloads.iter() {
            let AmirStmt::Assign { rhs, .. } = stmt else {
                continue;
            };
            match rhs {
                AmirRvalue::GenInsert { .. } => promotions += 1,
                AmirRvalue::GenGet { .. }
                | AmirRvalue::GenSet { .. }
                | AmirRvalue::GenUpsert { .. }
                | AmirRvalue::GenRemove { .. } => checks += 1,
                _ => {}
            }
        }
        if promotions != 0 || checks != 0 {
            let name = artifacts.type_check.symbols.get(func.symbol).name.clone();
            rows.push((name, promotions, checks));
            total_promotions += promotions;
            total_checks += checks;
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    errln!(
        "[arandu][genref] module={filepath} promotions={total_promotions} checks={total_checks} functions={}",
        rows.len()
    );
    for (name, promotions, checks) in rows {
        errln!("[arandu][genref] function={name} promotions={promotions} checks={checks}");
    }
}

/// Attach resolved stdlib root to the DB (install cascade; never cwd-only).
pub fn attach_stdlib(db: &mut arandu_query::DatabaseImpl, explicit: Option<PathBuf>) {
    match arandu_query::resolve_stdlib_root(arandu_query::StdlibResolveOpts {
        explicit,
        ..Default::default()
    }) {
        Ok(root) => {
            db.set_stdlib_root(root.path.clone());
            register_stdlib_sources(db, &root.path);
        }
        Err(e) => {
            // Soft for single-file tools that only need prelude; hard later on import.
            // Doctor / project mode surface the hard error. Log once at debug.
            tracing::debug!("stdlib resolve deferred: {e}");
        }
    }
}

/// Load the immutable installed stdlib at an explicit orchestration boundary.
/// Semantic module resolution never performs filesystem I/O.
pub fn register_stdlib_sources(db: &mut arandu_query::DatabaseImpl, root: &Path) {
    for relative in arandu_query::scan_aru_entries(root) {
        let path = root.join(&relative);
        let key = path.to_string_lossy().into_owned();
        if db.source_file_by_path(&key).is_some() {
            continue;
        }
        match fs::read_to_string(&path) {
            Ok(text) => {
                db.new_stdlib_file(key, text);
            }
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "stdlib module load deferred");
            }
        }
    }
}

pub fn open_entry_file(
    db: &arandu_query::DatabaseImpl,
    registry: &mut arandu_base::SourceRegistry,
    entry: &Path,
) -> (arandu_query::SourceFile, String) {
    try_open_entry_file(db, registry, entry).unwrap_or_else(|failure| finish(Err(failure)))
}

/// [`open_entry_file`] that returns the failure instead of exiting.
pub fn try_open_entry_file(
    db: &arandu_query::DatabaseImpl,
    registry: &mut arandu_base::SourceRegistry,
    entry: &Path,
) -> Result<(arandu_query::SourceFile, String), CliFailure> {
    let source = fs::read_to_string(entry).map_err(|err| {
        CliFailure::operational("failed to read", Some(entry.to_path_buf()), err.to_string())
    })?;
    let filepath = entry.to_string_lossy().into_owned();
    let file_id = registry.register(&filepath, &source);
    if let Some(existing) = registered_entry_source(db, entry, &source) {
        return Ok((existing, filepath));
    }
    let code = std::sync::Arc::from(source);
    let source_file =
        arandu_query::SourceFile::new(db, file_id, code, std::sync::Arc::new(entry.to_path_buf()));
    db.register_source_file(filepath.clone(), source_file);
    Ok((source_file, filepath))
}

/// Reuse an exact loader input, including through a canonical path alias.
/// Filesystem normalization belongs to this driver, not tracked queries.
pub(crate) fn registered_entry_source(
    db: &arandu_query::DatabaseImpl,
    path: &Path,
    source: &str,
) -> Option<arandu_query::SourceFile> {
    db.source_file_by_path(&path.to_string_lossy())
        .or_else(|| {
            path.canonicalize()
                .ok()
                .and_then(|path| db.source_file_by_path(&path.to_string_lossy()))
        })
        .filter(|file| file.text(db).as_ref() == source)
}

pub fn find_aru_files(dir: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if dir.is_dir() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                find_aru_files(&path, files)?;
            } else if path.extension().and_then(|s| s.to_str()) == Some("aru") {
                files.push(path);
            }
        }
    }
    Ok(())
}

/// True when `path` should use package mode (dir with Arandu.toml, or the toml itself).
pub fn is_project_target(arg: Option<&str>) -> bool {
    let Some(arg) = arg else {
        return true;
    };
    let p = Path::new(arg);
    if p.file_name().and_then(|s| s.to_str()) == Some(arandu_query::MANIFEST_FILENAME) {
        return true;
    }
    if p.is_dir() && p.join(arandu_query::MANIFEST_FILENAME).is_file() {
        return true;
    }
    // Explicit: if a parent walk finds a manifest and the path is not a .aru file,
    // still allow package mode when the user points at the package root.
    matches!(crate::manifest_io::find_manifest(p), Ok(Some(_)))
        && p.extension().and_then(|e| e.to_str()) != Some("aru")
}

/// Unified freestanding gate (`RFC 0017`) across all 4 backends.
///
/// Inspects only live functions via `arandu_mir::reachability::live_functions`
/// and checks `arandu_middle::runtime_requirements::analyze_func_runtime_requirements`.
/// Fails closed with `U001FeatureNotSupported` naming the offending runtime
/// subsystems whenever any live function requires host/allocator/coroutine/thread support.
pub fn validate_freestanding_requirements(
    amir: &arandu_middle::amir::AmirProgram,
    symbols: &arandu_middle::SymbolTable,
    type_info: &arandu_typeck::TypeInfo,
    target_label: &str,
    filepath: &str,
) -> CliResult {
    let live = arandu_mir::reachability::live_functions(
        amir,
        symbols,
        &type_info.type_interner,
        type_info,
    );
    let mut violations = Vec::new();
    for func in &amir.funcs {
        if !live.contains(&func.symbol) {
            continue;
        }
        let req = arandu_middle::runtime_requirements::analyze_func_runtime_requirements(
            func,
            symbols,
            &type_info.type_interner,
        );
        if req.is_freestanding_compatible() {
            continue;
        }
        let mut needed = Vec::new();
        if req.task_arena {
            needed.push("task_arena");
        }
        if req.gen_arena {
            needed.push("gen_arena");
        }
        if req.heap {
            needed.push("heap");
        }
        if req.coroutine {
            needed.push("coroutine");
        }
        if req.threads {
            needed.push("threads");
        }
        if req.host_io {
            needed.push("host_io");
        }
        let (name, span) = symbols
            .try_get(func.symbol)
            .map_or(("<unknown>", arandu_middle::Span::new(0, 0, 0)), |s| {
                (s.name.as_str(), s.span)
            });
        violations.push(arandu_middle::Diagnostic::error(
            arandu_middle::DiagCode::U001FeatureNotSupported,
            format!(
                "function '{name}' requires runtime subsystem(s) ({}) incompatible with freestanding target '{target_label}'",
                needed.join(", ")
            ),
            span,
        ));
    }
    if violations.is_empty() {
        Ok(crate::cli_error::CliSuccess::Done)
    } else {
        Err(diagnostics_failure(violations, filepath))
    }
}

#[cfg(test)]
mod tests {
    use super::validate_freestanding_requirements;
    use arandu_middle::SymbolTable;
    use arandu_middle::amir::{
        AmirBasicBlock, AmirFunc, AmirProgram, AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp,
        AmirTerminator, BlockId, TempId,
    };
    use arandu_middle::cfg::compute_cfg_edges;
    use arandu_middle::layout::DenseRange;
    use arandu_middle::symbol_table::{ScopeId, Symbol, SymbolId, SymbolKind};
    use arandu_middle::types::ArType;

    #[test]
    fn freestanding_gate_allows_pure_and_rejects_heap_or_arena() {
        let mut symbols = SymbolTable::new(0);
        let main_sym = SymbolId::new(999, 1);
        symbols.imported_symbols_mut().insert(
            main_sym,
            Symbol {
                id: main_sym,
                name: "main".into(),
                kind: SymbolKind::Func,
                span: arandu_base::Span::new(0, 0, 0),
                scope: ScopeId(0),
                visibility: arandu_middle::Visibility::Public,
                lang_item: None,
            },
        );
        let type_info = arandu_typeck::TypeInfo::new();
        let void_ty = type_info.type_interner.intern(ArType::Void);
        let ptr_ty = type_info.type_interner.intern(ArType::Ptr(void_ty));

        let pure_blocks = vec![AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let pure_cfg = compute_cfg_edges(&pure_blocks);
        let pure_prog = AmirProgram {
            funcs: vec![AmirFunc {
                symbol: main_sym,
                return_type: void_ty,
                receiver: None,
                params: Vec::new(),
                locals: Vec::new(),
                temps: Vec::new(),
                blocks: pure_blocks,
                block_params: Vec::new(),
                stmts: AmirStmtTable::default(),
                cfg: pure_cfg,
            }],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        assert!(
            validate_freestanding_requirements(
                &pure_prog,
                &symbols,
                &type_info,
                "freestanding",
                "main.aru"
            )
            .is_ok()
        );

        let mut arena_stmts = AmirStmtTable::default();
        arena_stmts.push(AmirStmt::Assign {
            lhs: TempId(0),
            rhs: AmirRvalue::ArenaAlloc {
                size: 16,
                align: 8,
                payload_ty: void_ty,
            },
        });
        let arena_blocks = vec![AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(0, 1),
            terminator: AmirTerminator::Return,
        }];
        let arena_cfg = compute_cfg_edges(&arena_blocks);
        let arena_prog = AmirProgram {
            funcs: vec![AmirFunc {
                symbol: main_sym,
                return_type: void_ty,
                receiver: None,
                params: Vec::new(),
                locals: Vec::new(),
                temps: vec![AmirTemp {
                    id: TempId(0),
                    ty: ptr_ty,
                    is_copy: true,
                    is_nullable: false,
                    span: arandu_base::Span::new(0, 0, 0),
                }],
                blocks: arena_blocks,
                block_params: Vec::new(),
                stmts: arena_stmts,
                cfg: arena_cfg,
            }],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        let err = validate_freestanding_requirements(
            &arena_prog,
            &symbols,
            &type_info,
            "freestanding",
            "main.aru",
        )
        .expect_err("task_arena must fail freestanding gate");
        let has_u001 = matches!(
            &err,
            crate::cli_error::CliFailure::Diagnostics { diagnostics, .. }
                if diagnostics.iter().any(|d| d.code == arandu_middle::DiagCode::U001FeatureNotSupported)
        );
        let rendered = format!("{err}");
        assert!(
            rendered.contains("task_arena") && has_u001,
            "unexpected freestanding failure: {rendered}"
        );
    }
}
