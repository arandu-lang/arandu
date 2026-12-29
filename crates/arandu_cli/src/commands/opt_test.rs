//! `arandu opt-test` runner verifying optimization remarks and IR invariants (`RFC 0025`).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use arandu_middle::amir::{AmirFunc, AmirRvalue, AmirStmt};
use arandu_middle::layout::DataLayout;
use arandu_middle::remarks::{RemarkCollector, RemarkKind};
use arandu_mir::{OptLevel, optimize_amir_checked_with_remarks};
use arandu_query::DatabaseImpl;

use crate::cli_error::{CliFailure, CliResult, CliSuccess};
use crate::pipeline::{attach_stdlib, find_aru_files, pipeline_lower, try_open_entry_file};
use crate::project::ProjectFlags;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptTestBackend {
    Amir,
    Llvm,
}

#[derive(Debug, Clone)]
enum Directive {
    RemarkCheck {
        negate: bool,
        func: Option<String>,
        pass: String,
        kind: Option<RemarkKind>,
        contains: Option<String>,
    },
    HeapAllocs {
        func: Option<String>,
        expected: usize,
    },
    CallCount {
        func: Option<String>,
        expected: usize,
    },
    BoundsChecks {
        func: Option<String>,
        expected: usize,
    },
    FuncCount {
        expected: usize,
    },
    IrCheck {
        negate: bool,
        func: Option<String>,
        substr: String,
    },
}

struct ParsedSpec {
    level: OptLevel,
    backend: OptTestBackend,
    tree_shake: bool,
    directives: Vec<Directive>,
}

pub fn cmd_opt_test(
    args: &[String],
    project_flags: &ProjectFlags,
    opt_flag: bool,
    data_layout: DataLayout,
) -> CliResult {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut override_level: Option<OptLevel> = if project_flags.size {
        Some(OptLevel::Os)
    } else if project_flags.release {
        Some(OptLevel::O2)
    } else if opt_flag {
        Some(OptLevel::O1)
    } else {
        None
    };

    for arg in args {
        if let Some(val) = arg.strip_prefix("--opt-level=") {
            override_level = Some(parse_opt_level(val)?);
        } else if arg.starts_with('-') {
            return Err(CliFailure::usage(format!(
                "unknown option '{arg}' for 'opt-test'; see 'arandu opt-test --help'"
            )));
        } else {
            paths.push(PathBuf::from(arg));
        }
    }

    if paths.is_empty() {
        return Err(CliFailure::usage(
            "usage: arandu opt-test <file-or-dir>... [--release|--opt]",
        ));
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for path in &paths {
        if path.is_dir() {
            find_aru_files(path, &mut files).map_err(|e| {
                CliFailure::operational(
                    "scan opt-test directory",
                    Some(path.clone()),
                    e.to_string(),
                )
            })?;
        } else if path.exists() {
            files.push(path.clone());
        } else {
            return Err(CliFailure::operational(
                "read opt-test path",
                Some(path.clone()),
                "path does not exist",
            ));
        }
    }
    files.sort();
    files.dedup();

    if files.is_empty() {
        return Err(CliFailure::operational(
            "discover opt-test files",
            None,
            "no .aru test files found",
        ));
    }

    let mut passed = 0usize;
    let mut failures: Vec<(PathBuf, Vec<String>)> = Vec::new();

    for file in &files {
        match run_single_opt_test(file, override_level, project_flags, data_layout) {
            Ok(assertion_count) => {
                passed += 1;
                if !project_flags.quiet {
                    println!(
                        "opt-test ok: {} ({assertion_count} assertion(s))",
                        file.display()
                    );
                }
            }
            Err(errs) => failures.push((file.clone(), errs)),
        }
    }

    if failures.is_empty() {
        if !project_flags.quiet {
            println!("opt-test summary: {passed} passed, 0 failed");
        }
        Ok(CliSuccess::Done)
    } else {
        let mut details = String::new();
        for (path, errs) in &failures {
            let _ = writeln!(details, "FAIL {}:", path.display());
            for err in errs {
                let _ = writeln!(details, "  - {err}");
            }
        }
        let _ = writeln!(
            details,
            "opt-test summary: {passed} passed, {} failed",
            failures.len()
        );
        Err(CliFailure::operational("run opt-test suite", None, details))
    }
}

fn run_single_opt_test(
    path: &Path,
    override_level: Option<OptLevel>,
    project_flags: &ProjectFlags,
    data_layout: DataLayout,
) -> Result<usize, Vec<String>> {
    let source = fs::read_to_string(path).map_err(|e| vec![format!("failed to read file: {e}")])?;
    let spec = parse_directives(&source)?;
    if spec.directives.is_empty() {
        return Err(vec![
            "opt-test file must declare at least one directive (e.g. OPT-CHECK, HEAP-ALLOCS, CALL-COUNT, BOUNDS-CHECKS, IR-CHECK)"
                .to_string(),
        ]);
    }
    let level = override_level.unwrap_or(spec.level);

    let mut db = DatabaseImpl::new();
    db.set_target_config(data_layout);
    db.set_contract_mode(
        project_flags.effective_contract_mode(project_flags.release || project_flags.size),
    );
    attach_stdlib(&mut db, project_flags.stdlib_path.clone());
    let mut registry = arandu_base::SourceRegistry::default();
    let (source_file, filepath) = try_open_entry_file(&db, &mut registry, path)
        .map_err(|e| vec![format!("failed to register source file: {e:?}")])?;

    let artifacts = pipeline_lower(
        &db,
        source_file,
        &filepath,
        project_flags.warnings_as_errors,
    );
    let symbols = artifacts.type_check.symbols.as_ref();
    let interner = &artifacts.type_check.type_info.type_interner;
    let mut amir = artifacts.amir.clone();
    let mut remarks = RemarkCollector::new();

    if let Err(diag) =
        optimize_amir_checked_with_remarks(&mut amir, symbols, interner, level, Some(&mut remarks))
    {
        return Err(vec![format!("optimization failed: {}", diag.message)]);
    }
    if spec.tree_shake {
        let _ = arandu_mir::reachability::prune_unreachable_program(
            &mut amir,
            symbols,
            interner,
            artifacts.type_check.type_info.as_ref(),
            Some(&mut remarks),
        );
    }

    let llvm_ir = if spec.backend == OptTestBackend::Llvm {
        let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
            &amir,
            symbols,
            interner,
            Some(artifacts.type_check.type_info.as_ref()),
        );
        match arandu_backend_llvm::emit_llvm_ir_with_alias_metadata(
            &amir,
            symbols,
            artifacts.type_check.type_info.as_ref(),
            Some(&alias_meta),
        ) {
            Ok(ir) => Some(ir),
            Err(diag) => {
                return Err(vec![format!("LLVM emission failed: {}", diag.message)]);
            }
        }
    } else {
        None
    };

    let full_amir_text = amir.pretty_print(symbols, interner);
    let source_file_id = amir
        .funcs
        .iter()
        .find(|f| {
            symbols
                .try_get(f.symbol)
                .is_some_and(|s| s.span.file_id != 0)
        })
        .map(|f| f.symbol.file_id);

    let mut errors = Vec::new();
    for directive in &spec.directives {
        match directive {
            Directive::RemarkCheck {
                negate,
                func,
                pass,
                kind,
                contains,
            } => {
                let matched = remarks.remarks().iter().any(|r| {
                    r.pass_name == pass
                        && kind.is_none_or(|k| r.kind == k)
                        && func
                            .as_deref()
                            .is_none_or(|name| r.function_name.as_deref() == Some(name))
                        && contains
                            .as_deref()
                            .is_none_or(|sub| r.message.contains(sub))
                });
                if !negate && !matched {
                    errors.push(format!(
                        "OPT-CHECK failed: expected remark pass={pass} kind={kind:?} func={func:?} contains={contains:?}\n    collected remarks:\n{}",
                        remarks.render_text(arandu_middle::remarks::RemarkFilter::all())
                    ));
                } else if *negate && matched {
                    errors.push(format!(
                        "OPT-NOT failed: unexpected remark pass={pass} kind={kind:?} func={func:?} contains={contains:?}"
                    ));
                }
            }
            Directive::HeapAllocs { func, expected } => {
                let scoped = select_funcs(&amir.funcs, symbols, func.as_deref(), source_file_id);
                if scoped.is_empty() {
                    errors.push(format!("HEAP-ALLOCS: no function matching {func:?}"));
                    continue;
                }
                let actual: usize = scoped.iter().map(|f| count_heap_allocs(f, symbols)).sum();
                if actual != *expected {
                    errors.push(format!(
                        "HEAP-ALLOCS mismatch for {:?}: expected {expected}, got {actual}",
                        func.as_deref().unwrap_or("*")
                    ));
                }
            }
            Directive::CallCount { func, expected } => {
                let scoped = select_funcs(&amir.funcs, symbols, func.as_deref(), source_file_id);
                if scoped.is_empty() {
                    errors.push(format!("CALL-COUNT: no function matching {func:?}"));
                    continue;
                }
                let actual: usize = scoped.iter().map(|f| count_calls(f)).sum();
                if actual != *expected {
                    errors.push(format!(
                        "CALL-COUNT mismatch for {:?}: expected {expected}, got {actual}",
                        func.as_deref().unwrap_or("*")
                    ));
                }
            }
            Directive::BoundsChecks { func, expected } => {
                let scoped = select_funcs(&amir.funcs, symbols, func.as_deref(), source_file_id);
                if scoped.is_empty() {
                    errors.push(format!("BOUNDS-CHECKS: no function matching {func:?}"));
                    continue;
                }
                let actual: usize = scoped.iter().map(|f| count_bounds_checks(f)).sum();
                if actual != *expected {
                    errors.push(format!(
                        "BOUNDS-CHECKS mismatch for {:?}: expected {expected}, got {actual}",
                        func.as_deref().unwrap_or("*")
                    ));
                }
            }
            Directive::FuncCount { expected } => {
                let actual = amir.funcs.len();
                if actual != *expected {
                    errors.push(format!(
                        "FUNC-COUNT mismatch: expected {expected}, got {actual}"
                    ));
                }
            }
            Directive::IrCheck {
                negate,
                func,
                substr,
            } => {
                let haystack: &str = if let Some(llvm) = &llvm_ir {
                    llvm.as_str()
                } else {
                    &full_amir_text
                };
                let target_slice = if let Some(name) = func.as_deref()
                    && llvm_ir.is_none()
                {
                    extract_amir_func_section(haystack, name).unwrap_or("")
                } else {
                    haystack
                };
                let found = target_slice.contains(substr.as_str());
                if !negate && !found {
                    errors.push(format!(
                        "IR-CHECK failed: `{substr}` not found in {:?} IR",
                        func.as_deref().unwrap_or("*")
                    ));
                } else if *negate && found {
                    errors.push(format!(
                        "IR-NOT failed: unexpected `{substr}` found in {:?} IR",
                        func.as_deref().unwrap_or("*")
                    ));
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(spec.directives.len())
    } else {
        Err(errors)
    }
}

fn parse_opt_level(raw: &str) -> Result<OptLevel, CliFailure> {
    match raw.trim() {
        "O0" | "0" => Ok(OptLevel::O0),
        "O1" | "1" => Ok(OptLevel::O1),
        "O2" | "2" => Ok(OptLevel::O2),
        "Os" | "s" => Ok(OptLevel::Os),
        other => Err(CliFailure::usage(format!(
            "invalid OPT-LEVEL '{other}' (expected O0, O1, O2, or Os)"
        ))),
    }
}

fn parse_directives(source: &str) -> Result<ParsedSpec, Vec<String>> {
    let mut level = OptLevel::O2;
    let mut backend = OptTestBackend::Amir;
    let mut tree_shake = false;
    let mut current_func: Option<String> = None;
    let mut directives = Vec::new();
    let mut errors = Vec::new();

    for (line_no, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        let Some(comment) = trimmed.strip_prefix("//") else {
            continue;
        };
        let comment = comment.trim();
        if let Some(rest) = comment.strip_prefix("OPT-LEVEL:") {
            match rest.trim() {
                "O0" | "0" => level = OptLevel::O0,
                "O1" | "1" => level = OptLevel::O1,
                "O2" | "2" => level = OptLevel::O2,
                "Os" | "s" => level = OptLevel::Os,
                other => errors.push(format!("line {}: invalid OPT-LEVEL '{other}'", line_no + 1)),
            }
        } else if let Some(rest) = comment.strip_prefix("BACKEND:") {
            match rest.trim() {
                "amir" => backend = OptTestBackend::Amir,
                "llvm" => backend = OptTestBackend::Llvm,
                other => errors.push(format!("line {}: invalid BACKEND '{other}'", line_no + 1)),
            }
        } else if let Some(rest) = comment.strip_prefix("OPT-FUNC:") {
            let name = rest.trim();
            current_func = if name.is_empty() || name == "*" {
                None
            } else {
                Some(name.to_string())
            };
        } else if let Some(rest) = comment.strip_prefix("OPT-CHECK:") {
            match parse_remark_directive(false, current_func.clone(), rest) {
                Ok(d) => directives.push(d),
                Err(e) => errors.push(format!("line {}: {e}", line_no + 1)),
            }
        } else if let Some(rest) = comment.strip_prefix("OPT-NOT:") {
            match parse_remark_directive(true, current_func.clone(), rest) {
                Ok(d) => directives.push(d),
                Err(e) => errors.push(format!("line {}: {e}", line_no + 1)),
            }
        } else if let Some(rest) = comment.strip_prefix("HEAP-ALLOCS:") {
            match rest.trim().parse::<usize>() {
                Ok(expected) => directives.push(Directive::HeapAllocs {
                    func: current_func.clone(),
                    expected,
                }),
                Err(_) => errors.push(format!(
                    "line {}: HEAP-ALLOCS requires a non-negative integer",
                    line_no + 1
                )),
            }
        } else if let Some(rest) = comment.strip_prefix("CALL-COUNT:") {
            match rest.trim().parse::<usize>() {
                Ok(expected) => directives.push(Directive::CallCount {
                    func: current_func.clone(),
                    expected,
                }),
                Err(_) => errors.push(format!(
                    "line {}: CALL-COUNT requires a non-negative integer",
                    line_no + 1
                )),
            }
        } else if let Some(rest) = comment.strip_prefix("BOUNDS-CHECKS:") {
            match rest.trim().parse::<usize>() {
                Ok(expected) => directives.push(Directive::BoundsChecks {
                    func: current_func.clone(),
                    expected,
                }),
                Err(_) => errors.push(format!(
                    "line {}: BOUNDS-CHECKS requires a non-negative integer",
                    line_no + 1
                )),
            }
        } else if let Some(rest) = comment.strip_prefix("TREE-SHAKE:") {
            match rest.trim() {
                "true" => tree_shake = true,
                "false" => tree_shake = false,
                other => errors.push(format!(
                    "line {}: TREE-SHAKE expects true or false, got '{other}'",
                    line_no + 1
                )),
            }
        } else if let Some(rest) = comment.strip_prefix("FUNC-COUNT:") {
            match rest.trim().parse::<usize>() {
                Ok(expected) => directives.push(Directive::FuncCount { expected }),
                Err(_) => errors.push(format!(
                    "line {}: FUNC-COUNT requires a non-negative integer",
                    line_no + 1
                )),
            }
        } else if let Some(rest) = comment.strip_prefix("IR-CHECK:") {
            let substr = rest.trim();
            if substr.is_empty() {
                errors.push(format!(
                    "line {}: IR-CHECK requires a substring",
                    line_no + 1
                ));
            } else {
                directives.push(Directive::IrCheck {
                    negate: false,
                    func: current_func.clone(),
                    substr: substr.to_string(),
                });
            }
        } else if let Some(rest) = comment.strip_prefix("IR-NOT:") {
            let substr = rest.trim();
            if substr.is_empty() {
                errors.push(format!("line {}: IR-NOT requires a substring", line_no + 1));
            } else {
                directives.push(Directive::IrCheck {
                    negate: true,
                    func: current_func.clone(),
                    substr: substr.to_string(),
                });
            }
        }
    }

    if errors.is_empty() {
        Ok(ParsedSpec {
            level,
            backend,
            tree_shake,
            directives,
        })
    } else {
        Err(errors)
    }
}

fn parse_remark_directive(
    negate: bool,
    mut func: Option<String>,
    rest: &str,
) -> Result<Directive, String> {
    let mut pass: Option<String> = None;
    let mut kind: Option<RemarkKind> = None;
    let mut contains: Option<String> = None;

    for token in split_kv_tokens(rest) {
        let Some((key, val)) = token.split_once('=') else {
            return Err(format!("expected key=value token, got '{token}'"));
        };
        let unquoted = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(val);
        match key {
            "pass" => pass = Some(unquoted.to_string()),
            "func" => func = Some(unquoted.to_string()),
            "kind" => {
                kind = Some(match unquoted {
                    "passed" => RemarkKind::Passed,
                    "missed" => RemarkKind::Missed,
                    "analysis" => RemarkKind::Analysis,
                    other => return Err(format!("unknown remark kind '{other}'")),
                });
            }
            "contains" => contains = Some(unquoted.to_string()),
            other => return Err(format!("unknown remark directive key '{other}'")),
        }
    }

    let pass = pass.ok_or_else(|| "OPT-CHECK/OPT-NOT requires pass=<name>".to_string())?;
    Ok(Directive::RemarkCheck {
        negate,
        func,
        pass,
        kind,
        contains,
    })
}

fn split_kv_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            cur.push(ch);
        } else if ch.is_whitespace() && !in_quotes {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn select_funcs<'a>(
    funcs: &'a [AmirFunc],
    symbols: &arandu_middle::SymbolTable,
    target_name: Option<&str>,
    source_file_id: Option<u32>,
) -> Vec<&'a AmirFunc> {
    funcs
        .iter()
        .filter(|f| {
            let name = symbols.try_get(f.symbol).map(|s| s.name.as_str());
            match target_name {
                Some(want) => name == Some(want),
                None => source_file_id.is_none_or(|fid| f.symbol.file_id == fid),
            }
        })
        .collect()
}

fn count_heap_allocs(func: &AmirFunc, symbols: &arandu_middle::SymbolTable) -> usize {
    let mut count = 0usize;
    for stmt in func.stmts.payloads.iter() {
        match stmt {
            AmirStmt::Assign {
                rhs:
                    AmirRvalue::Alloc(_) | AmirRvalue::ArenaAlloc { .. } | AmirRvalue::GenInsert { .. },
                ..
            } => {
                count += 1;
            }
            AmirStmt::Call {
                callee: arandu_middle::amir::AmirOperand::FunctionRef(sym),
                ..
            } => {
                if let Some(def) = symbols.try_get(*sym)
                    && (def.name == "ar_rt_raw_malloc"
                        || def.name == "ar_vec_malloc"
                        || def.name == "alloc")
                {
                    count += 1;
                }
            }
            _ => {}
        }
    }
    count
}

fn count_calls(func: &AmirFunc) -> usize {
    func.stmts
        .payloads
        .iter()
        .filter(|stmt| matches!(stmt, AmirStmt::Call { .. }))
        .count()
}

fn count_bounds_checks(func: &AmirFunc) -> usize {
    func.stmts
        .payloads
        .iter()
        .filter(|stmt| {
            matches!(
                stmt,
                AmirStmt::Assign {
                    rhs: AmirRvalue::IndexAccess {
                        in_bounds: false,
                        ..
                    },
                    ..
                }
            )
        })
        .count()
}

fn extract_amir_func_section<'a>(amir_text: &'a str, func_name: &str) -> Option<&'a str> {
    let needle = format!("Func {func_name}(");
    let start = amir_text.find(&needle)?;
    let rest = &amir_text[start..];
    if let Some(next_offset) = rest[needle.len()..].find("\nFunc ") {
        Some(&rest[..needle.len() + next_offset])
    } else {
        Some(rest)
    }
}
