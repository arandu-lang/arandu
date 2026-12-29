use super::{execute_jit_main, execute_llvm_main};
use crate::args::RunBackend;
use crate::commands::run::CliFailure;
use crate::pipeline::{
    ensure_host_jit_layout, fail_operational, fail_usage, finish, inspection_amir_or_exit,
    optimize_amir_or_exit, parse_and_check, pipeline_lower, print_diagnostics_and_exit,
    print_genref_report, product_amir_or_exit, product_opt_level, validate_hir_and_monomorphize,
};
use crate::project::ProjectFlags;
use arandu_middle::layout::DataLayout;
use std::path::{Path, PathBuf};

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_amir_for_file(
    db: &arandu_query::db::DatabaseImpl,
    source_file: arandu_query::db::SourceFile,
    filepath: &str,
    project_flags: &ProjectFlags,
    genref_report: bool,
    debug: bool,
    cfg: bool,
    ascii: bool,
    opt: bool,
) {
    let artifacts = pipeline_lower(db, source_file, filepath, project_flags.warnings_as_errors);
    if genref_report {
        print_genref_report(filepath, &artifacts);
    }
    let symbols = artifacts.type_check.symbols.as_ref();
    let interner = &artifacts.type_check.type_info.type_interner;
    let amir_owned = inspection_amir_or_exit(
        &artifacts.amir,
        &artifacts.type_check,
        product_opt_level(opt, project_flags, false),
        filepath,
    );
    let amir = amir_owned.as_ref().unwrap_or(&artifacts.amir);

    if cfg {
        if ascii {
            print!("{}", amir.render_cfg_ascii(symbols, interner));
        } else {
            print!("{}", amir.render_cfg_dot(symbols, interner));
        }
    } else if debug {
        println!("{amir:#?}");
    } else {
        println!("--- AMIR for {} ---", filepath);
        print!("{}", amir.pretty_print(symbols, interner));
    }
}

pub(super) fn emit_llvm_for_file(
    db: &arandu_query::db::DatabaseImpl,
    source_file: arandu_query::db::SourceFile,
    filepath: &str,
    project_flags: &ProjectFlags,
    genref_report: bool,
    opt: bool,
) {
    let artifacts = pipeline_lower(db, source_file, filepath, project_flags.warnings_as_errors);
    if genref_report {
        print_genref_report(filepath, &artifacts);
    }
    let type_check = &artifacts.type_check;
    let amir_owned = product_amir_or_exit(
        &artifacts.amir,
        type_check,
        product_opt_level(opt, project_flags, true),
        filepath,
    );
    let amir = amir_owned.as_ref().unwrap_or(&artifacts.amir);
    arandu_base::time_pass!("emit-llvm");
    let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
        amir,
        type_check.symbols.as_ref(),
        &type_check.type_info.type_interner,
        Some(type_check.type_info.as_ref()),
    );
    let ir = arandu_backend_llvm::emit_llvm_ir_with_alias_metadata(
        amir,
        type_check.symbols.as_ref(),
        type_check.type_info.as_ref(),
        Some(&alias_meta),
    )
    .unwrap_or_else(|diag| print_diagnostics_and_exit(std::iter::once(diag), filepath));
    print!("{ir}");
}

#[allow(clippy::too_many_arguments)]
pub(super) fn process_file(
    source_file: arandu_query::db::SourceFile,
    filepath: String,
    source: std::sync::Arc<str>,
    db: arandu_query::db::DatabaseImpl,
    command: &str,
    project_flags: &ProjectFlags,
    explain: bool,
    genref_report: bool,
    debug: bool,
    cfg: bool,
    ascii: bool,
    opt: bool,
    data_layout: DataLayout,
    backend: &RunBackend,
    inv: &crate::args::CliInvocation,
) {
    match command {
        "lex" => match arandu_lexer::lex_to_string(&source) {
            Ok(output) => println!("{output}"),
            Err(err) => {
                fail_operational(
                    "lex source",
                    Some(PathBuf::from(&filepath)),
                    err.to_string(),
                );
            }
        },
        "parse" => match arandu_parser::parse_to_string(&source) {
            Ok(output) => println!("{output}"),
            Err(err) => {
                fail_operational(
                    "parse source",
                    Some(PathBuf::from(&filepath)),
                    err.to_string(),
                );
            }
        },
        "check" => {
            let artifacts = pipeline_lower(
                &db,
                source_file,
                &filepath,
                project_flags.warnings_as_errors,
            );
            if !project_flags.quiet
                && (project_flags.verbose || explain)
                && let Some(log) = db.rebuild_log()
            {
                eprintln!("{}", log.status_line());
            }
            if genref_report {
                print_genref_report(&filepath, &artifacts);
            }
            tracing::info!(
                "Compilation verified successfully — no errors found for {}",
                filepath
            );
            if !project_flags.quiet {
                println!("ok {}", filepath);
            }
        }
        "hir" => {
            let mut checked = parse_and_check(
                &db,
                source_file,
                &filepath,
                project_flags.warnings_as_errors,
            );
            let mut hir = {
                arandu_base::time_pass!("lower-hir");
                match arandu_semantics::lower_to_hir(&mut checked.type_check, &checked.program) {
                    Ok(hir) => hir,
                    Err(diags) => print_diagnostics_and_exit(diags, &filepath),
                }
            };
            validate_hir_and_monomorphize(&mut hir, &mut checked.type_check, &filepath);

            if debug {
                println!("{hir:#?}");
            } else {
                let ctx = arandu_middle::hir::HirPrettyCtx {
                    pool: &hir.pool,
                    symbols: &checked.type_check.symbols,
                    show_spans: false,
                    type_interner: Some(&checked.type_check.type_info.type_interner),
                };
                println!("--- HIR for {} ---", filepath);
                print!("{}", hir.pretty_print(&ctx));
            }
        }
        "amir" => {
            emit_amir_for_file(
                &db,
                source_file,
                &filepath,
                project_flags,
                genref_report,
                debug,
                cfg,
                ascii,
                opt,
            );
        }
        "run" => {
            // Like `run` on a project: profiles belong to `build`, and an
            // accepted flag must not be silently ignored.
            if project_flags.release || project_flags.size {
                finish(Err(CliFailure::usage(
                    "`--release` and `--size` are supported by `build`; `run` remains the interactive Cranelift JIT path",
                )));
            }
            if let Err(failure) = ensure_host_jit_layout(data_layout) {
                finish(Err(failure));
            }
            let artifacts = pipeline_lower(
                &db,
                source_file,
                &filepath,
                project_flags.warnings_as_errors,
            );
            if genref_report {
                print_genref_report(&filepath, &artifacts);
            }
            tracing::info!("AMIR lowering completed (Salsa: single pipeline)");

            if !project_flags.quiet
                && let Some(log) = db.rebuild_log()
            {
                eprintln!("{}", log.status_line());
            }

            let type_check = &artifacts.type_check;
            let mut amir_owned = if opt {
                Some(artifacts.amir.clone())
            } else {
                None
            };
            if let Some(ref mut amir) = amir_owned {
                arandu_base::time_pass!("optimize-amir");
                optimize_amir_or_exit(amir, type_check, &filepath);
                tracing::info!("Optimisation passes applied");
            }
            let amir = match &amir_owned {
                Some(a) => a,
                None => &artifacts.amir,
            };

            if *backend == RunBackend::Llvm {
                let cpu_config = arandu_codegen::TargetCpuConfig::parse(
                    project_flags.cpu.as_deref(),
                    project_flags.target_feature.as_deref(),
                )
                .unwrap_or_else(|msg| crate::pipeline::fail_usage(msg));
                finish(execute_llvm_main(
                    amir,
                    type_check,
                    PathBuf::from(&filepath),
                    &cpu_config,
                    &inv.program_args,
                    "run program",
                ));
            }

            use arandu_codegen::CodegenBackend;
            let output = {
                let backend = {
                    arandu_base::time_pass!("codegen-init");
                    match arandu_backend_cranelift::CraneliftBackend::try_new() {
                        Ok(backend) => backend,
                        Err(diag) => print_diagnostics_and_exit(std::iter::once(diag), &filepath),
                    }
                };
                arandu_base::time_pass!("codegen-translate");
                match CodegenBackend::compile(
                    backend,
                    amir,
                    type_check.symbols.as_ref(),
                    type_check.type_info.as_ref(),
                ) {
                    Ok(out) => out,
                    Err(diag) => print_diagnostics_and_exit(std::iter::once(diag), &filepath),
                }
            };
            tracing::info!("Machine code generated (Cranelift JIT backend)");

            let result = execute_jit_main(
                &output,
                amir,
                type_check,
                PathBuf::from(&filepath),
                &inv.program_args,
                "run program",
            );
            finish(result);
        }
        "emit-c" => {
            let artifacts = pipeline_lower(
                &db,
                source_file,
                &filepath,
                project_flags.warnings_as_errors,
            );
            if genref_report {
                print_genref_report(&filepath, &artifacts);
            }
            let type_check = &artifacts.type_check;
            let amir_owned = product_amir_or_exit(
                &artifacts.amir,
                type_check,
                product_opt_level(opt, project_flags, false),
                &filepath,
            );
            let amir = amir_owned.as_ref().unwrap_or(&artifacts.amir);

            arandu_base::time_pass!("emit-c");
            let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
                amir,
                type_check.symbols.as_ref(),
                &type_check.type_info.type_interner,
                Some(type_check.type_info.as_ref()),
            );
            let c_src = arandu_backend_c::emit_c_with_style_and_alias_metadata(
                amir,
                type_check.symbols.as_ref(),
                type_check.type_info.as_ref(),
                data_layout,
                inv.c_style,
                Some(&alias_meta),
            )
            .unwrap_or_else(|diag| print_diagnostics_and_exit(std::iter::once(diag), &filepath));
            print!("{c_src}");
        }
        "emit-llvm" => {
            emit_llvm_for_file(
                &db,
                source_file,
                &filepath,
                project_flags,
                genref_report,
                opt,
            );
        }
        "emit-wasm" => {
            let artifacts = pipeline_lower(
                &db,
                source_file,
                &filepath,
                project_flags.warnings_as_errors,
            );
            if genref_report {
                print_genref_report(&filepath, &artifacts);
            }
            let type_check = &artifacts.type_check;
            let amir_owned = product_amir_or_exit(
                &artifacts.amir,
                type_check,
                product_opt_level(opt, project_flags, false),
                &filepath,
            );
            let amir = amir_owned.as_ref().unwrap_or(&artifacts.amir);

            // Wasm32 requires ptr_width=4; warn if a different layout was
            // requested via --layout.
            let wasm_layout = if data_layout.pointer_width() == 4 {
                data_layout
            } else {
                tracing::warn!(
                    "emit-wasm requires ptr_width=4 (wasm32); \
                     ignoring requested layout ({})",
                    data_layout.pointer_width()
                );
                arandu_middle::layout::DataLayout::ptr_width(4)
            };

            arandu_base::time_pass!("emit-wasm");
            let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
                amir,
                type_check.symbols.as_ref(),
                &type_check.type_info.type_interner,
                Some(type_check.type_info.as_ref()),
            );
            let emit = if project_flags.size {
                arandu_backend_wasm::emit_wasm_for_size_with_alias_metadata
            } else {
                arandu_backend_wasm::emit_wasm_with_alias_metadata
            };
            let wasm_bytes = emit(
                amir,
                type_check.symbols.as_ref(),
                &type_check.type_info.type_interner,
                type_check.type_info.as_ref(),
                wasm_layout,
                Some(&alias_meta),
            )
            .unwrap_or_else(|diag| print_diagnostics_and_exit(std::iter::once(diag), &filepath));

            // Write bytes to stdout; callers can redirect to a .wasm file.
            use std::io::Write;
            std::io::stdout()
                .write_all(&wasm_bytes)
                .unwrap_or_else(|e| {
                    fail_operational("write wasm output", None, e.to_string());
                });
        }
        "emit-component" => {
            let artifacts = pipeline_lower(
                &db,
                source_file,
                &filepath,
                project_flags.warnings_as_errors,
            );
            if genref_report {
                print_genref_report(&filepath, &artifacts);
            }
            let type_check = &artifacts.type_check;
            let amir_owned = product_amir_or_exit(
                &artifacts.amir,
                type_check,
                product_opt_level(opt, project_flags, false),
                &filepath,
            );
            let amir = amir_owned.as_ref().unwrap_or(&artifacts.amir);

            // Wasm32 requires ptr_width=4; warn if a different layout was
            // requested via --layout.
            let wasm_layout = if data_layout.pointer_width() == 4 {
                data_layout
            } else {
                tracing::warn!(
                    "emit-component requires ptr_width=4 (wasm32); \
                     ignoring requested layout ({})",
                    data_layout.pointer_width()
                );
                arandu_middle::layout::DataLayout::ptr_width(4)
            };

            // WIT package name derived from the source file stem (kebab-case).
            let pkg_name = Path::new(&filepath)
                .file_stem()
                .map(|s| arandu_backend_wasm::wit_gen::to_wit_ident(&s.to_string_lossy()))
                .unwrap_or_else(|| "module".to_owned());

            arandu_base::time_pass!("emit-component");
            let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
                amir,
                type_check.symbols.as_ref(),
                &type_check.type_info.type_interner,
                Some(type_check.type_info.as_ref()),
            );
            let emit = if project_flags.size {
                arandu_backend_wasm::emit_component_for_size_with_alias_metadata
            } else {
                arandu_backend_wasm::emit_component_with_alias_metadata
            };
            let component_bytes = emit(
                amir,
                type_check.symbols.as_ref(),
                &type_check.type_info.type_interner,
                type_check.type_info.as_ref(),
                wasm_layout,
                &pkg_name,
                Some(&alias_meta),
            )
            .unwrap_or_else(|diag| print_diagnostics_and_exit(std::iter::once(diag), &filepath));

            // Write bytes to stdout; callers can redirect to a .wasm file.
            use std::io::Write;
            std::io::stdout()
                .write_all(&component_bytes)
                .unwrap_or_else(|e| {
                    fail_operational("write component output", None, e.to_string());
                });
        }
        "graph" => {
            use arandu_query::db::ArandCompilerDb;
            let dep_graph = arandu_query::passes::module_dependency_graph(&db, source_file);
            let mut dot_graph = petgraph::Graph::<String, ()>::new();
            let mut node_map = std::collections::HashMap::new();
            for node in dep_graph.node_indices() {
                let file_id = dep_graph[node];
                let path = db.file_path(file_id);
                let path_str = path.to_string_lossy().into_owned();
                let new_node = dot_graph.add_node(path_str);
                node_map.insert(node, new_node);
            }
            for edge in dep_graph.edge_indices() {
                let Some((source, target)) = dep_graph.edge_endpoints(edge) else {
                    continue;
                };
                if let (Some(&s), Some(&t)) = (node_map.get(&source), node_map.get(&target)) {
                    dot_graph.add_edge(s, t, ());
                }
            }
            println!("{:?}", petgraph::dot::Dot::with_config(&dot_graph, &[]));
        }
        _ => {
            fail_usage("error: unknown command");
        }
    }
}
