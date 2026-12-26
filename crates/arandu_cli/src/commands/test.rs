//! Test discovery, execution, and harness publishing.

use arandu_query::ArandCompilerDb;
use std::fs;
use std::path::{Path, PathBuf};

use crate::artifact;
use crate::cli_error::{CliFailure, CliResult, CliSuccess};
use crate::pipeline::{ensure_host_jit_layout, pipeline_lower_checked};
use crate::project::{self, ProjectFlags};
use crate::test_runner;

#[derive(serde::Serialize)]
pub struct DiscoveryReport {
    pub schema: &'static str,
    pub cases: Vec<DiscoveryCase>,
}

#[derive(serde::Serialize)]
pub struct DiscoveryCase {
    pub id: String,
    pub path: String,
    pub line: u32,
    pub column_utf16: u32,
}

pub fn discovery_position(text: &str, byte_offset: u32) -> (u32, u32) {
    let offset = usize::try_from(byte_offset)
        .unwrap_or(text.len())
        .min(text.len());
    let prefix = text.get(..offset).unwrap_or(text);
    let line =
        u32::try_from(prefix.bytes().filter(|byte| *byte == b'\n').count()).unwrap_or(u32::MAX);
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let column_utf16 =
        u32::try_from(prefix[line_start..].encode_utf16().count()).unwrap_or(u32::MAX);
    (line, column_utf16)
}

pub fn discovery_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn project_test_sources(
    ctx: &project::ProjectContext,
) -> Result<Vec<(PathBuf, String)>, String> {
    let mut sources = std::collections::BTreeMap::new();
    let source_root = ctx
        .entry_path
        .parent()
        .ok_or_else(|| format!("entry {} has no source directory", ctx.entry_path.display()))?;
    for (directory, target) in [
        (source_root.to_path_buf(), ctx.target_kind.as_str()),
        (ctx.root.join("tests"), "test"),
    ] {
        if !directory.is_dir() {
            continue;
        }
        for relative in arandu_query::scan_aru_entries(&directory) {
            let candidate = directory.join(&relative);
            let physical = fs::canonicalize(&candidate).map_err(|error| {
                format!(
                    "cannot canonicalize test source {}: {error}",
                    candidate.display()
                )
            })?;
            if !physical.starts_with(&ctx.root) || !physical.is_file() {
                return Err(format!(
                    "test source {} escapes the project root or is not a file",
                    candidate.display()
                ));
            }
            let module = relative
                .strip_suffix(".aru")
                .unwrap_or(&relative)
                .replace('\\', "/");
            sources.insert(physical, format!("{target}::{module}"));
        }
    }
    Ok(sources.into_iter().collect())
}

// Use the same deterministic name in discovery and in each harness child.
// Checking all source symbols also avoids collisions with ordinary non-test functions.
fn doctest_function_name(
    db: &arandu_query::DatabaseImpl,
    file: arandu_query::SourceFile,
    index: usize,
) -> String {
    let resolution = arandu_query::passes::resolve(db, file);
    let mut name = format!("doctest_{index}");
    while resolution
        .symbols
        .iter()
        .any(|symbol| symbol.name.as_str() == name)
    {
        name.push('_');
    }
    name
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedTestArgs {
    pub start: PathBuf,
    pub list: bool,
    pub exact: Option<String>,
    pub filter: Option<String>,
    pub harness_child: bool,
    pub doc_tests: bool,
    pub runner: test_runner::RunnerOptions,
}

pub(crate) fn parse_test_args(
    inv: &crate::args::CliInvocation,
    cwd: &Path,
) -> Result<ParsedTestArgs, String> {
    let mut start = None;
    let mut list = false;
    let mut exact = None;
    let mut filter = None;
    let mut harness_child = false;
    let mut doc_tests = false;
    let mut runner = test_runner::RunnerOptions {
        jobs: 1,
        timeout: std::time::Duration::from_secs(300),
        fail_fast: false,
        seed: 0,
        format: test_runner::TestOutputFormat::Human,
        output: None,
        target: inv.project_flags.target.clone(),
        backend: Some(
            // Test and benchmark children currently execute through the dev JIT.
            crate::project::BackendChoice::CraneliftDev
                .label()
                .to_string(),
        ),
        doc_tests: false,
    };
    let mut arguments = inv.args[2..].iter();
    while let Some(argument) = arguments.next() {
        if argument == "--list" {
            list = true;
        } else if argument == "--doc" {
            doc_tests = true;
            runner.doc_tests = true;
        } else if argument == "--harness-child" {
            harness_child = true;
        } else if argument == "--exact" {
            exact = arguments.next().cloned();
            if exact.is_none() {
                return Err("usage: arandu test [package-path] --list [--exact <id>]".to_string());
            }
        } else if argument == "--fail-fast" {
            runner.fail_fast = true;
        } else if argument == "--jobs" {
            runner.jobs = arguments
                .next()
                .and_then(|value| value.parse().ok())
                .filter(|jobs| *jobs > 0)
                .ok_or_else(|| "--jobs requires an integer greater than zero".to_string())?;
        } else if argument == "--timeout" {
            let seconds = arguments
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|seconds| *seconds > 0)
                .ok_or_else(|| "--timeout requires seconds greater than zero".to_string())?;
            runner.timeout = std::time::Duration::from_secs(seconds);
        } else if argument == "--seed" {
            runner.seed = arguments
                .next()
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| "--seed requires an unsigned integer".to_string())?;
        } else if argument == "--format" {
            runner.format = match arguments.next().map(String::as_str) {
                Some("json") => test_runner::TestOutputFormat::Json,
                Some("human") => test_runner::TestOutputFormat::Human,
                Some("junit") => test_runner::TestOutputFormat::Junit,
                _ => return Err("--format requires 'human', 'json' or 'junit'".to_string()),
            };
        } else if argument == "--filter" {
            filter = arguments.next().cloned();
            if filter.is_none() {
                return Err("--filter requires a literal substring".to_string());
            }
        } else if argument == "--output" {
            let path = arguments
                .next()
                .ok_or_else(|| "--output requires a file path".to_string())?;
            let candidate = PathBuf::from(path);
            runner.output = Some(if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            });
        } else if argument.starts_with('-') {
            return Err(crate::commands::unknown_option_error(
                argument,
                Some("test"),
                &[
                    "--list",
                    "--doc",
                    "--harness-child",
                    "--exact",
                    "--fail-fast",
                    "--jobs",
                    "--timeout",
                    "--seed",
                    "--format",
                    "--filter",
                    "--output",
                ],
            ));
        } else if start.is_some() {
            return Err("usage: arandu test [package-path] --list [--exact <id>]".to_string());
        } else {
            start = Some(PathBuf::from(argument));
        }
    }
    let start = match start {
        Some(path) if path.is_absolute() => path,
        Some(path) => cwd.join(path),
        None => cwd.to_path_buf(),
    };
    Ok(ParsedTestArgs {
        start,
        list,
        exact,
        filter,
        harness_child,
        doc_tests,
        runner,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_project_test_list(
    start: &Path,
    flags: &ProjectFlags,
    list_only: bool,
    exact: Option<&str>,
    filter: Option<&str>,
    harness_child: bool,
    runner: &test_runner::RunnerOptions,
    data_layout: arandu_middle::layout::DataLayout,
    doc_tests: bool,
) -> CliResult {
    let mut db = arandu_query::DatabaseImpl::new();
    db.set_target_config(data_layout);
    let ctx = project::load_project(&mut db, start, flags).map_err(|error| {
        CliFailure::operational("load test project", Some(start.to_path_buf()), error)
    })?;
    let mut noop_heartbeat = || {};
    run_tests_on_db(
        &mut db,
        &ctx,
        flags,
        list_only,
        exact,
        filter,
        harness_child,
        runner,
        data_layout,
        doc_tests,
        #[cfg(unix)]
        None,
        &mut noop_heartbeat,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_tests_on_db(
    db: &mut arandu_query::DatabaseImpl,
    ctx: &project::ProjectContext,
    flags: &ProjectFlags,
    list_only: bool,
    exact: Option<&str>,
    filter: Option<&str>,
    harness_child: bool,
    runner: &test_runner::RunnerOptions,
    data_layout: arandu_middle::layout::DataLayout,
    doc_tests: bool,
    #[cfg(unix)] compiled_cache: Option<&mut std::collections::HashMap<PathBuf, CompiledTestFile>>,
    on_heartbeat: &mut dyn FnMut(),
) -> CliResult {
    let sources = project_test_sources(ctx).map_err(|error| {
        CliFailure::operational("discover test sources", Some(ctx.root.clone()), error)
    })?;
    let sources: Vec<(PathBuf, String)> = if harness_child && let Some(target_exact) = exact {
        sources
            .into_iter()
            .filter(|(_, module)| {
                let prefix = format!("{}::{module}::", ctx.name);
                target_exact
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains("::"))
            })
            .collect()
    } else {
        sources
    };
    let mut registry = arandu_codegen::testing::TestRegistry::default();
    let mut discovered = Vec::new();
    let mut case_sources: std::collections::HashMap<
        String,
        (PathBuf, arandu_query::SourceFile, String),
    > = std::collections::HashMap::new();
    for (path, module) in sources {
        let key = path.to_string_lossy().into_owned();
        let file = if let Some(existing) = db.as_source_db().resolve_module_path(&key) {
            existing
        } else {
            let text = fs::read_to_string(&path).map_err(|error| {
                CliFailure::operational("read test source", Some(path.clone()), error.to_string())
            })?;
            db.new_file(key, text)
        };
        let checked = arandu_query::passes::type_check(db, file);
        if checked
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == arandu_middle::Severity::Error)
        {
            return Err(CliFailure::diagnostics(
                checked.diagnostics.clone(),
                Some(path),
            ));
        }
        let text = file.text(db);
        for case in arandu_query::file_test_manifest(db, file).iter() {
            let id = format!("{}::{module}::{}", ctx.name, case.name);
            let (line, column_utf16) = discovery_position(text, case.span.start);
            discovered.push(DiscoveryCase {
                id: id.clone(),
                path: discovery_path(&ctx.root, &path),
                line,
                column_utf16,
            });
            case_sources.insert(id.clone(), (path.clone(), file, case.name.to_string()));
            registry.insert(arandu_codegen::testing::TestEntry {
                id,
                function: case.name.to_string(),
            });
        }
        if doc_tests {
            for (idx, doctest) in arandu_query::file_doctests(db, file).iter().enumerate() {
                let function = doctest_function_name(db, file, idx);
                let id = format!("{}::{module}::{function}", ctx.name);
                discovered.push(DiscoveryCase {
                    id: id.clone(),
                    path: discovery_path(&ctx.root, &path),
                    line: doctest.line_offset,
                    column_utf16: 0,
                });
                registry.insert(arandu_codegen::testing::TestEntry { id, function });
            }
        }
    }
    let cases: Vec<String> = registry.iter().map(|entry| entry.id.clone()).collect();
    let cases: Vec<String> = match filter {
        Some(filter) => cases
            .into_iter()
            .filter(|case| case.contains(filter))
            .collect(),
        None => cases,
    };
    let harness = if harness_child {
        None
    } else {
        Some(artifact::publish_test_harness(&ctx.root, &registry)?)
    };
    if let Some(exact) = exact {
        if !cases.iter().any(|case| case == exact) {
            return Err(CliFailure::operational(
                "select test case",
                Some(ctx.root.clone()),
                format!("test case `{exact}` was not found"),
            ));
        }
        if list_only {
            crate::output::outln!("{exact}");
        } else if harness_child {
            let start = std::time::Instant::now();
            let sequence: u64 = std::env::var("ARANDU_TEST_SEQUENCE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let temp_root = std::env::var_os("ARANDU_TEST_TEMP_ROOT").map(PathBuf::from);
            arandu_runtime::testing_runtime::init_test_context(exact, sequence, temp_root);
            let result = run_exact_test(db, ctx, exact, data_layout, flags.warnings_as_errors);
            let outcome = arandu_runtime::testing_runtime::finish_test_context();

            let (status, failure) =
                if outcome.status == arandu_codegen::testing::TestStatus::Skipped {
                    (
                        arandu_codegen::testing::TestStatus::Skipped,
                        outcome.failure,
                    )
                } else if outcome.status == arandu_codegen::testing::TestStatus::Failed {
                    (arandu_codegen::testing::TestStatus::Failed, outcome.failure)
                } else if let Err(err) = &result {
                    // Preserve labels/notes in captured stderr; keep the IPC
                    // summary concise and free of internal Rust/IR Debug data.
                    err.render();
                    (
                        arandu_codegen::testing::TestStatus::Failed,
                        Some(arandu_codegen::testing::TestFailure::simple(format!(
                            "{err}"
                        ))),
                    )
                } else {
                    (arandu_codegen::testing::TestStatus::Passed, None)
                };

            let event = arandu_codegen::testing::TestEventV1 {
                sequence,
                id: exact.to_string(),
                status,
                duration: start.elapsed(),
                stdout: arandu_codegen::testing::CapturedOutput {
                    bytes: Vec::new(),
                    truncated: false,
                },
                stderr: arandu_codegen::testing::CapturedOutput {
                    bytes: Vec::new(),
                    truncated: false,
                },
                failure,
                secondary_failures: outcome.secondary_failures,
                logs: outcome.logs,
                logs_truncated: outcome.logs_truncated,
            };
            let _ = test_runner::send_child_event(sequence, &event);
            if status == arandu_codegen::testing::TestStatus::Failed {
                return Err(CliFailure::operational(
                    "run test case",
                    None,
                    "test failed",
                ));
            }
            return Ok(CliSuccess::Done);
        } else {
            #[cfg(unix)]
            let passed = if !doc_tests {
                run_cases_fast_unix(
                    db,
                    ctx,
                    vec![exact.to_string()],
                    &case_sources,
                    runner,
                    data_layout,
                    flags.warnings_as_errors,
                    compiled_cache,
                    on_heartbeat,
                )
                .map_err(|error| CliFailure::operational("run tests", None, error))?
            } else {
                test_runner::run_cases(&ctx.root, &ctx.stdlib.path, vec![exact.to_string()], runner)
                    .map_err(|error| CliFailure::operational("run tests", None, error))?
            };
            #[cfg(not(unix))]
            let passed = test_runner::run_cases(
                &ctx.root,
                &ctx.stdlib.path,
                vec![exact.to_string()],
                runner,
            )
            .map_err(|error| CliFailure::operational("run tests", None, error))?;
            if !passed {
                return Err(CliFailure::operational(
                    "run tests",
                    None,
                    "one or more tests failed",
                ));
            }
        }
    } else if list_only {
        if runner.format == test_runner::TestOutputFormat::Json {
            discovered.retain(|case| cases.iter().any(|id| id == &case.id));
            discovered.sort_by(|left, right| left.id.cmp(&right.id));
            let report = DiscoveryReport {
                schema: arandu_codegen::testing::TEST_LIST_PROTOCOL_V1,
                cases: discovered,
            };
            crate::output::outln!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|error| {
                    CliFailure::operational("serialize test discovery", None, error.to_string())
                })?
            );
        } else {
            for case in cases {
                crate::output::outln!("{case}");
            }
        }
    } else {
        if runner.format == test_runner::TestOutputFormat::Human {
            let harness_manifest = harness.as_ref().ok_or_else(|| {
                CliFailure::operational("run tests", None, "missing published harness")
            })?;
            crate::output::errln!(
                "test harness: {} cases (manifest={})",
                cases.len(),
                harness_manifest.display(),
            );
        }
        #[cfg(unix)]
        let passed = if !doc_tests {
            run_cases_fast_unix(
                db,
                ctx,
                cases,
                &case_sources,
                runner,
                data_layout,
                flags.warnings_as_errors,
                compiled_cache,
                on_heartbeat,
            )
            .map_err(|error| CliFailure::operational("run tests", None, error))?
        } else {
            test_runner::run_cases(&ctx.root, &ctx.stdlib.path, cases, runner)
                .map_err(|error| CliFailure::operational("run tests", None, error))?
        };
        #[cfg(not(unix))]
        let passed = test_runner::run_cases(&ctx.root, &ctx.stdlib.path, cases, runner)
            .map_err(|error| CliFailure::operational("run tests", None, error))?;
        if !passed {
            return Err(CliFailure::operational(
                "run tests",
                None,
                "one or more tests failed",
            ));
        }
    }
    Ok(CliSuccess::Done)
}

pub fn run_exact_test(
    db: &mut arandu_query::DatabaseImpl,
    ctx: &project::ProjectContext,
    exact: &str,
    data_layout: arandu_middle::layout::DataLayout,
    warnings_as_errors: bool,
) -> CliResult {
    let function = exact.rsplit("::").next().unwrap_or_default();
    let sources = project_test_sources(ctx).map_err(|error| {
        CliFailure::operational("discover test sources", Some(ctx.root.clone()), error)
    })?;
    for (path, module) in sources {
        let target = format!("{}::{}::{}", ctx.name, module, function);
        if !exact.eq(&target) {
            continue;
        }
        let filepath = path.to_string_lossy().into_owned();
        let file = db.source_file_by_path(&filepath).ok_or_else(|| {
            CliFailure::operational(
                "run test case",
                Some(path.clone()),
                "test source was not registered in the project database",
            )
        })?;

        let is_source_test = arandu_query::file_test_manifest(db, file)
            .iter()
            .any(|case| case.name.as_str() == function);
        let snippet = if is_source_test {
            None
        } else {
            let doctests = arandu_query::file_doctests(db, file);
            doctests.iter().enumerate().find_map(|(index, snippet)| {
                (doctest_function_name(db, file, index) == function).then(|| snippet.clone())
            })
        };
        if let Some(snippet) = snippet {
            let original_text = file.text(db).to_string();
            let synthetic_source = format!(
                "{original_text}\n\nfunc {function}(): void {{\n{}\n}}\n",
                snippet.code
            );
            let doctest_key = format!("{}#{function}", filepath);
            let doctest_file = db.new_file(doctest_key, synthetic_source);
            let artifacts = pipeline_lower_checked(db, doctest_file, warnings_as_errors)
                .map_err(|diagnostics| {
                    crate::pipeline::pipeline_failure(db, diagnostics, &filepath)
                })?
                .artifacts;
            if snippet.no_run {
                return Ok(CliSuccess::Done);
            }
            ensure_host_jit_layout(data_layout)?;
            let backend = arandu_backend_cranelift::CraneliftBackend::try_new()
                .map_err(|diag| crate::pipeline::pipeline_failure(db, vec![diag], &filepath))?;
            let output = arandu_semantics::CodegenBackend::compile(
                backend,
                &artifacts.amir,
                artifacts.type_check.symbols.as_ref(),
                artifacts.type_check.type_info.as_ref(),
            )
            .map_err(|diag| crate::pipeline::pipeline_failure(db, vec![diag], &filepath))?;
            let host_name = artifacts.amir.funcs.iter().find_map(|func_def| {
                let symbol = artifacts.type_check.symbols.get(func_def.symbol);
                (symbol.name.as_str() == function)
                    .then(|| artifacts.type_check.symbols.host_func_name(symbol))
            });
            unsafe {
                if let Some(test_fn) = host_name.as_ref().and_then(|name| {
                    arandu_semantics::CompiledCode::get_fn::<unsafe fn()>(&output, name)
                }) {
                    test_fn();
                    if snippet.should_panic {
                        let outcome = arandu_runtime::testing_runtime::finish_test_context();
                        let temp_root =
                            std::env::var_os("ARANDU_TEST_TEMP_ROOT").map(PathBuf::from);
                        arandu_runtime::testing_runtime::init_test_context(exact, 0, temp_root);
                        if outcome.status == arandu_codegen::testing::TestStatus::Failed {
                            return Ok(CliSuccess::Done);
                        }
                        return Err(CliFailure::operational(
                            "run test case",
                            Some(path),
                            "doctest marked `should_panic` completed without failing",
                        ));
                    }
                    return Ok(CliSuccess::Done);
                }
            }
            return Err(CliFailure::operational(
                "run test case",
                Some(path),
                format!("doctest function `{function}` is not callable as `fn() -> void`"),
            ));
        }

        // A harness child must report compilation failures through its terminal
        // event, not exit inside the pipeline before the IPC frame is written.
        let artifacts = pipeline_lower_checked(db, file, warnings_as_errors)
            .map_err(|diagnostics| crate::pipeline::pipeline_failure(db, diagnostics, &filepath))?
            .artifacts;
        ensure_host_jit_layout(data_layout)?;
        let backend = arandu_backend_cranelift::CraneliftBackend::try_new()
            .map_err(|diag| crate::pipeline::pipeline_failure(db, vec![diag], &filepath))?;
        let output = arandu_semantics::CodegenBackend::compile(
            backend,
            &artifacts.amir,
            artifacts.type_check.symbols.as_ref(),
            artifacts.type_check.type_info.as_ref(),
        )
        .map_err(|diag| crate::pipeline::pipeline_failure(db, vec![diag], &filepath))?;
        let function_def = artifacts.amir.funcs.iter().find(|func_def| {
            artifacts
                .type_check
                .symbols
                .get(func_def.symbol)
                .name
                .as_str()
                == function
        });
        let return_type = function_def.map(|func_def| {
            artifacts
                .type_check
                .type_info
                .type_interner
                .resolve(func_def.return_type)
        });
        let host_name = function_def.map(|func_def| {
            let symbol = artifacts.type_check.symbols.get(func_def.symbol);
            artifacts.type_check.symbols.host_func_name(symbol)
        });
        unsafe {
            if matches!(return_type, Some(arandu_semantics::types::ArType::Void)) {
                if let Some(test_fn) = host_name.as_ref().and_then(|name| {
                    arandu_semantics::CompiledCode::get_fn::<unsafe fn()>(&output, name)
                }) {
                    test_fn();
                    return Ok(CliSuccess::Done);
                }
            } else if let Some(arandu_semantics::types::ArType::Result(ok, _)) = return_type
                && matches!(
                    artifacts.type_check.type_info.type_interner.resolve(ok),
                    arandu_semantics::types::ArType::Void
                )
                && let Some(test_fn) = host_name.as_ref().and_then(|name| {
                    arandu_semantics::CompiledCode::get_fn::<unsafe fn() -> *mut u8>(&output, name)
                })
            {
                let result = test_fn();
                if result.is_null() || *(result.cast::<usize>()) == 0 {
                    return Ok(CliSuccess::Done);
                }
                return Err(CliFailure::operational(
                    "run test case",
                    Some(path),
                    "test returned Result::Err",
                ));
            }
        }
        return Err(CliFailure::operational(
            "run test case",
            Some(path),
            format!("test function `{function}` is not callable as `fn() -> void`"),
        ));
    }
    Err(CliFailure::operational(
        "run test case",
        Some(ctx.root.clone()),
        format!("test case `{exact}` could not be compiled"),
    ))
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum CompiledTestFn {
    Void(unsafe fn()),
    ResultVoid(unsafe fn() -> *mut u8),
}

#[cfg(unix)]
pub(crate) struct CompiledTestFile {
    _output: <arandu_backend_cranelift::CraneliftBackend as arandu_semantics::CodegenBackend>::CompilationOutput,
    fns: std::collections::HashMap<String, CompiledTestFn>,
}

#[cfg(unix)]
fn compile_test_file(
    db: &arandu_query::DatabaseImpl,
    file: arandu_query::SourceFile,
    data_layout: arandu_middle::layout::DataLayout,
    warnings_as_errors: bool,
) -> Result<CompiledTestFile, ()> {
    let outcome = pipeline_lower_checked(db, file, warnings_as_errors).map_err(|_| ())?;
    let artifacts = outcome.artifacts;
    ensure_host_jit_layout(data_layout).map_err(|_| ())?;
    let backend = arandu_backend_cranelift::CraneliftBackend::try_new().map_err(|_| ())?;
    let output = arandu_semantics::CodegenBackend::compile(
        backend,
        &artifacts.amir,
        artifacts.type_check.symbols.as_ref(),
        artifacts.type_check.type_info.as_ref(),
    )
    .map_err(|_| ())?;

    let manifest = arandu_query::file_test_manifest(db, file);
    let mut fns = std::collections::HashMap::with_capacity(manifest.len());
    for case in manifest.iter() {
        let function = case.name.as_str();
        let Some(function_def) = artifacts.amir.funcs.iter().find(|func_def| {
            artifacts
                .type_check
                .symbols
                .get(func_def.symbol)
                .name
                .as_str()
                == function
        }) else {
            continue;
        };
        let return_type = artifacts
            .type_check
            .type_info
            .type_interner
            .resolve(function_def.return_type);
        let symbol = artifacts.type_check.symbols.get(function_def.symbol);
        let host_name = artifacts.type_check.symbols.host_func_name(symbol);
        unsafe {
            if matches!(return_type, arandu_semantics::types::ArType::Void) {
                if let Some(test_fn) =
                    arandu_semantics::CompiledCode::get_fn::<unsafe fn()>(&output, host_name)
                {
                    fns.insert(function.to_string(), CompiledTestFn::Void(test_fn));
                }
            } else if let arandu_semantics::types::ArType::Result(ok, _) = return_type
                && matches!(
                    artifacts.type_check.type_info.type_interner.resolve(ok),
                    arandu_semantics::types::ArType::Void
                )
                && let Some(test_fn) = arandu_semantics::CompiledCode::get_fn::<
                    unsafe fn() -> *mut u8,
                >(&output, host_name)
            {
                fns.insert(function.to_string(), CompiledTestFn::ResultVoid(test_fn));
            }
        }
    }

    Ok(CompiledTestFile {
        _output: output,
        fns,
    })
}

#[cfg(unix)]
fn build_forked_case_exec(
    compiled_fn: Option<CompiledTestFn>,
    id: String,
    function_name: String,
    sequence: u64,
) -> impl FnOnce(PathBuf) -> i32 {
    move |temp_root| {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let started = std::time::Instant::now();
            arandu_runtime::testing_runtime::init_test_context(&id, sequence, Some(temp_root));
            let exec_res: Result<(), String> = match compiled_fn {
                Some(CompiledTestFn::Void(test_fn)) => {
                    unsafe { test_fn() };
                    Ok(())
                }
                Some(CompiledTestFn::ResultVoid(test_fn)) => {
                    let result = unsafe { test_fn() };
                    if result.is_null() || unsafe { *(result.cast::<usize>()) } == 0 {
                        Ok(())
                    } else {
                        Err("test returned Result::Err".to_string())
                    }
                }
                None => Err(format!(
                    "test function `{function_name}` is not callable as `fn() -> void`"
                )),
            };
            let outcome = arandu_runtime::testing_runtime::finish_test_context();
            let (status, failure) =
                if outcome.status == arandu_codegen::testing::TestStatus::Skipped {
                    (
                        arandu_codegen::testing::TestStatus::Skipped,
                        outcome.failure,
                    )
                } else if outcome.status == arandu_codegen::testing::TestStatus::Failed {
                    (arandu_codegen::testing::TestStatus::Failed, outcome.failure)
                } else if let Err(message) = exec_res {
                    eprintln!("error: {message}");
                    (
                        arandu_codegen::testing::TestStatus::Failed,
                        Some(arandu_codegen::testing::TestFailure::simple(message)),
                    )
                } else {
                    (arandu_codegen::testing::TestStatus::Passed, None)
                };
            let event = arandu_codegen::testing::TestEventV1 {
                sequence,
                id,
                status,
                duration: started.elapsed(),
                stdout: arandu_codegen::testing::CapturedOutput {
                    bytes: Vec::new(),
                    truncated: false,
                },
                stderr: arandu_codegen::testing::CapturedOutput {
                    bytes: Vec::new(),
                    truncated: false,
                },
                failure,
                secondary_failures: outcome.secondary_failures,
                logs: outcome.logs,
                logs_truncated: outcome.logs_truncated,
            };
            let _ = test_runner::send_child_event(sequence, &event);
            if status == arandu_codegen::testing::TestStatus::Failed {
                1
            } else {
                0
            }
        }));
        result.unwrap_or(101)
    }
}

#[cfg(unix)]
fn execute_compiled_case(
    project: &Path,
    stdlib_root: &Path,
    id: &str,
    function_name: &str,
    sequence: u64,
    timeout: std::time::Duration,
    compiled: Result<&CompiledTestFile, ()>,
) -> arandu_codegen::testing::TestEventV1 {
    let Ok(compiled_file) = compiled else {
        // Fallback to child process on compile/lowering failure so diagnostic
        // formatting and stderr output match `harness_child` identically.
        return test_runner::process::run_case(project, stdlib_root, id, timeout, sequence, false);
    };
    let compiled_fn = compiled_file.fns.get(function_name).copied();
    let child_exec = build_forked_case_exec(
        compiled_fn,
        id.to_string(),
        function_name.to_string(),
        sequence,
    );
    test_runner::process::run_forked_case(id, timeout, sequence, child_exec)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn run_cases_fast_unix(
    db: &arandu_query::DatabaseImpl,
    ctx: &project::ProjectContext,
    mut cases: Vec<String>,
    case_sources: &std::collections::HashMap<String, (PathBuf, arandu_query::SourceFile, String)>,
    options: &test_runner::RunnerOptions,
    data_layout: arandu_middle::layout::DataLayout,
    warnings_as_errors: bool,
    mut compiled_cache: Option<&mut std::collections::HashMap<PathBuf, CompiledTestFile>>,
    on_heartbeat: &mut dyn FnMut(),
) -> Result<bool, String> {
    use arandu_codegen::testing::TestStatus;
    use std::cell::Cell;
    use std::sync::atomic::Ordering;

    if cases.is_empty() {
        if options.format == test_runner::TestOutputFormat::Human {
            test_runner::reporters::human::report_run_header_human(0);
        }
        let empty_events: Vec<arandu_codegen::testing::TestEventV1> = Vec::new();
        test_runner::reporters::report(&empty_events, options)?;
        return Ok(true);
    }

    let total = cases.len();
    if options.format == test_runner::TestOutputFormat::Human {
        test_runner::reporters::human::report_run_header_human(total);
    }

    test_runner::process::deterministic_shuffle(&mut cases, options.seed);
    let mut events = Vec::with_capacity(total);

    if options.fail_fast {
        let mut local_cache: std::collections::HashMap<PathBuf, Result<CompiledTestFile, ()>> =
            std::collections::HashMap::new();
        for (index, id) in cases.iter().enumerate() {
            if test_runner::process::CANCELLED.load(Ordering::Acquire) {
                break;
            }
            on_heartbeat();
            let sequence = u64::try_from(index).unwrap_or(u64::MAX);
            let event = if let Some((path, file, func)) = case_sources.get(id) {
                let compiled_ref = if let Some(shared_cache) = compiled_cache.as_deref_mut() {
                    if !shared_cache.contains_key(path)
                        && let Ok(compiled) =
                            compile_test_file(db, *file, data_layout, warnings_as_errors)
                    {
                        shared_cache.insert(path.clone(), compiled);
                    }
                    shared_cache.get(path).ok_or(())
                } else {
                    local_cache
                        .entry(path.clone())
                        .or_insert_with(|| {
                            compile_test_file(db, *file, data_layout, warnings_as_errors)
                        })
                        .as_ref()
                        .ok()
                        .ok_or(())
                };
                execute_compiled_case(
                    &ctx.root,
                    &ctx.stdlib.path,
                    id,
                    func,
                    sequence,
                    options.timeout,
                    compiled_ref,
                )
            } else {
                test_runner::process::run_case(
                    &ctx.root,
                    &ctx.stdlib.path,
                    id,
                    options.timeout,
                    sequence,
                    false,
                )
            };
            let is_failure = !matches!(event.status, TestStatus::Passed | TestStatus::Skipped);
            if options.format == test_runner::TestOutputFormat::Human {
                test_runner::reporters::human::report_case_human(&event, events.len() + 1, total);
            }
            events.push(event);
            if is_failure {
                break;
            }
        }
    } else {
        // Group by file while keeping only one freshly compiled JIT module alive
        // in batch mode (or reusing the persistent per-file JIT cache in daemon mode).
        type FileTestBatch = (arandu_query::SourceFile, Vec<(u64, String, String)>);
        let mut file_order: Vec<PathBuf> = Vec::new();
        let mut file_batches: std::collections::HashMap<PathBuf, FileTestBatch> =
            std::collections::HashMap::new();
        let mut fallback_cases: Vec<(u64, String)> = Vec::new();

        for (index, id) in cases.into_iter().enumerate() {
            let sequence = u64::try_from(index).unwrap_or(u64::MAX);
            if let Some((path, file, func)) = case_sources.get(&id) {
                if let Some((_, list)) = file_batches.get_mut(path) {
                    list.push((sequence, id, func.clone()));
                } else {
                    file_order.push(path.clone());
                    file_batches.insert(path.clone(), (*file, vec![(sequence, id, func.clone())]));
                }
            } else {
                fallback_cases.push((sequence, id));
            }
        }

        let max_jobs = options.jobs.max(1);
        let completed_count = Cell::new(0usize);
        for path in file_order {
            if test_runner::process::CANCELLED.load(Ordering::Acquire) {
                break;
            }
            on_heartbeat();
            let Some((file, batch)) = file_batches.remove(&path) else {
                continue;
            };
            let mut batch_failed_compile = false;
            let local_compiled;
            let compiled_file: Option<&CompiledTestFile> =
                if let Some(shared_cache) = compiled_cache.as_deref_mut() {
                    if !shared_cache.contains_key(&path) {
                        match compile_test_file(db, file, data_layout, warnings_as_errors) {
                            Ok(compiled) => {
                                shared_cache.insert(path.clone(), compiled);
                            }
                            Err(()) => {
                                batch_failed_compile = true;
                            }
                        }
                    }
                    if batch_failed_compile {
                        None
                    } else {
                        shared_cache.get(&path)
                    }
                } else {
                    match compile_test_file(db, file, data_layout, warnings_as_errors) {
                        Ok(compiled) => {
                            local_compiled = compiled;
                            Some(&local_compiled)
                        }
                        Err(()) => None,
                    }
                };

            let Some(compiled_file) = compiled_file else {
                for (sequence, id, _func) in batch {
                    fallback_cases.push((sequence, id));
                }
                continue;
            };

            let batch_closures: Vec<_> = batch
                .into_iter()
                .map(|(sequence, id, func)| {
                    let compiled_fn = compiled_file.fns.get(&func).copied();
                    let child_exec =
                        build_forked_case_exec(compiled_fn, id.clone(), func, sequence);
                    (sequence, id, child_exec)
                })
                .collect();

            let mut batch_events = test_runner::process::run_forked_cases_parallel(
                batch_closures,
                options.timeout,
                max_jobs,
                |event| {
                    let done = completed_count.get() + 1;
                    completed_count.set(done);
                    if options.format == test_runner::TestOutputFormat::Human {
                        test_runner::reporters::human::report_case_human(event, done, total);
                    }
                },
                &mut *on_heartbeat,
            );
            events.append(&mut batch_events);
        }

        for (sequence, id) in fallback_cases {
            if test_runner::process::CANCELLED.load(Ordering::Acquire) {
                break;
            }
            on_heartbeat();
            let event = test_runner::process::run_case(
                &ctx.root,
                &ctx.stdlib.path,
                &id,
                options.timeout,
                sequence,
                false,
            );
            let done = completed_count.get() + 1;
            completed_count.set(done);
            if options.format == test_runner::TestOutputFormat::Human {
                test_runner::reporters::human::report_case_human(&event, done, total);
            }
            events.push(event);
        }
    }

    events.sort_by(|left, right| left.id.cmp(&right.id));
    test_runner::reporters::report(&events, options)?;

    Ok(events
        .iter()
        .all(|event| matches!(event.status, TestStatus::Passed | TestStatus::Skipped)))
}

#[cfg(unix)]
pub(crate) struct WarmTestSession {
    start: PathBuf,
    flags: ProjectFlags,
    data_layout: arandu_middle::layout::DataLayout,
    db: arandu_query::DatabaseImpl,
    ctx: project::ProjectContext,
    package_sources: Vec<String>,
    test_sources: Vec<(PathBuf, String)>,
    manifest_digest: Option<blake3::Hash>,
    stamps: std::collections::HashMap<PathBuf, artifact::FileStat>,
    last_scan: Option<std::time::SystemTime>,
    compiled_cache: std::collections::HashMap<PathBuf, CompiledTestFile>,
}

#[cfg(unix)]
impl WarmTestSession {
    pub(crate) fn open(
        start: &Path,
        flags: ProjectFlags,
        data_layout: arandu_middle::layout::DataLayout,
    ) -> Result<Self, CliFailure> {
        let scan = std::time::SystemTime::now();
        let mut db = arandu_query::DatabaseImpl::new();
        db.set_target_config(data_layout);
        let ctx = project::load_project(&mut db, start, &flags).map_err(|error| {
            CliFailure::operational("load test project", Some(start.to_path_buf()), error)
        })?;
        let package_sources = super::build::package_sources(&ctx);
        let test_sources = project_test_sources(&ctx).map_err(|error| {
            CliFailure::operational("discover test sources", Some(ctx.root.clone()), error)
        })?;
        let manifest_digest = super::build::manifest_digest(&ctx);
        let mut stamps = std::collections::HashMap::new();
        for input in &ctx.build_inputs {
            if let Some(stamp) = artifact::FileStat::of(&input.path) {
                stamps.insert(input.path.clone(), stamp);
            }
        }
        for (path, _) in &test_sources {
            if !stamps.contains_key(path)
                && let Some(stamp) = artifact::FileStat::of(path)
            {
                stamps.insert(path.clone(), stamp);
            }
        }
        Ok(Self {
            start: start.to_path_buf(),
            flags,
            data_layout,
            db,
            ctx,
            package_sources,
            test_sources,
            manifest_digest,
            stamps,
            last_scan: Some(scan),
            compiled_cache: std::collections::HashMap::new(),
        })
    }

    pub(crate) fn matches(
        &self,
        start: &Path,
        flags: &ProjectFlags,
        data_layout: arandu_middle::layout::DataLayout,
    ) -> bool {
        self.start == start
            && self.data_layout == data_layout
            && self.flags.stdlib_path == flags.stdlib_path
            && self.flags.cache_dir == flags.cache_dir
            && self.flags.warnings_as_errors == flags.warnings_as_errors
            && self.flags.locked == flags.locked
            && self.flags.offline == flags.offline
            && self.flags.target == flags.target
            && self.flags.cpu == flags.cpu
            && self.flags.target_feature == flags.target_feature
            && self.flags.target_selection == flags.target_selection
    }

    pub(crate) fn refresh(&mut self) -> Result<(), CliFailure> {
        let current_test_sources = project_test_sources(&self.ctx).map_err(|error| {
            CliFailure::operational("discover test sources", Some(self.ctx.root.clone()), error)
        })?;
        if super::build::package_sources(&self.ctx) != self.package_sources
            || current_test_sources != self.test_sources
            || super::build::manifest_digest(&self.ctx) != self.manifest_digest
        {
            *self = Self::open(&self.start, self.flags.clone(), self.data_layout)?;
            return Ok(());
        }

        let scan = std::time::SystemTime::now();
        let mut src_changed = false;
        let mut build_paths = std::collections::HashSet::with_capacity(self.ctx.build_inputs.len());

        for input in &self.ctx.build_inputs {
            build_paths.insert(input.path.clone());
            if !input.path.exists() {
                *self = Self::open(&self.start, self.flags.clone(), self.data_layout)?;
                return Ok(());
            }
            let key = input.path.to_string_lossy();
            let Some(file) = self.db.source_file_by_path(&key) else {
                continue;
            };
            let stamp = artifact::FileStat::of(&input.path);
            if !super::build::needs_read(self.stamps.get(&input.path), stamp, self.last_scan) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&input.path) else {
                *self = Self::open(&self.start, self.flags.clone(), self.data_layout)?;
                return Ok(());
            };
            if file.text(&self.db).as_ref() != text.as_str() {
                self.db.update_file_text(file, text);
                src_changed = true;
            }
            match stamp {
                Some(stamp) => self.stamps.insert(input.path.clone(), stamp),
                None => self.stamps.remove(&input.path),
            };
        }

        let mut changed_test_paths = Vec::new();
        for (path, _) in &self.test_sources {
            if build_paths.contains(path) {
                continue;
            }
            let stamp = artifact::FileStat::of(path);
            if !super::build::needs_read(self.stamps.get(path), stamp, self.last_scan) {
                continue;
            }
            let Ok(text) = fs::read_to_string(path) else {
                *self = Self::open(&self.start, self.flags.clone(), self.data_layout)?;
                return Ok(());
            };
            let key = path.to_string_lossy();
            if let Some(file) = self.db.source_file_by_path(&key) {
                if file.text(&self.db).as_ref() != text.as_str() {
                    self.db.update_file_text(file, text);
                    changed_test_paths.push(path.clone());
                }
            } else {
                self.db.new_file(key.into_owned(), text);
                changed_test_paths.push(path.clone());
            }
            match stamp {
                Some(stamp) => self.stamps.insert(path.clone(), stamp),
                None => self.stamps.remove(path),
            };
        }

        if src_changed {
            self.compiled_cache.clear();
        } else {
            for path in changed_test_paths {
                self.compiled_cache.remove(&path);
            }
        }
        self.last_scan = Some(scan);
        Ok(())
    }

    pub(crate) fn run(
        &mut self,
        parsed: &ParsedTestArgs,
        flags: &ProjectFlags,
        on_heartbeat: &mut dyn FnMut(),
    ) -> CliResult {
        self.refresh()?;
        run_tests_on_db(
            &mut self.db,
            &self.ctx,
            flags,
            parsed.list,
            parsed.exact.as_deref(),
            parsed.filter.as_deref(),
            parsed.harness_child,
            &parsed.runner,
            self.data_layout,
            parsed.doc_tests,
            Some(&mut self.compiled_cache),
            on_heartbeat,
        )
    }
}
