use crate::output::{errln, outln};
use std::fs;
use std::path::Path;

use super::{CliFailure, CliSuccess, llvm_product};
use crate::artifact;
use crate::cli_error::CliResult;
use crate::linker;
use crate::pipeline::diagnostics_failure;
use crate::project::{self, ProjectFlags};
use arandu_middle::layout::DataLayout;
use arandu_query::ArandCompilerDb;

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_wasm_artifact(
    flags: &ProjectFlags,
    opt: bool,
    ctx: &project::ProjectContext,
    profile: artifact::NativeProfile,
    wasm_triple: &str,
    session_config: &crate::incremental::SessionConfig<'_>,
    reusable_input_fingerprints: Option<
        std::collections::BTreeMap<String, crate::incremental::fingerprint::FileFingerprint>,
    >,
    filepath: String,
    type_check: &arandu_typeck::TypeCheckResult,
    amir: &arandu_middle::amir::AmirProgram,
) -> CliResult {
    let is_component = ctx.target_kind == project::TargetKind::Component
        || wasm_triple.contains("wasi")
        || wasm_triple == "wasm32";
    let wasm_layout = arandu_middle::layout::DataLayout::ptr_width(4);
    let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
        amir,
        type_check.symbols.as_ref(),
        &type_check.type_info.type_interner,
        Some(type_check.type_info.as_ref()),
    );
    let wasm_bytes = if is_component {
        let pkg_name = arandu_backend_wasm::wit_gen::to_wit_ident(&ctx.name);
        let emit = if flags.size {
            arandu_backend_wasm::emit_component_for_size_with_alias_metadata
        } else {
            arandu_backend_wasm::emit_component_with_alias_metadata
        };
        emit(
            amir,
            type_check.symbols.as_ref(),
            &type_check.type_info.type_interner,
            type_check.type_info.as_ref(),
            wasm_layout,
            &pkg_name,
            Some(&alias_meta),
        )
        .map_err(|diag| diagnostics_failure(std::iter::once(diag), &filepath))?
    } else {
        let emit = if flags.size {
            arandu_backend_wasm::emit_wasm_for_size_with_alias_metadata
        } else {
            arandu_backend_wasm::emit_wasm_with_alias_metadata
        };
        emit(
            amir,
            type_check.symbols.as_ref(),
            &type_check.type_info.type_interner,
            type_check.type_info.as_ref(),
            wasm_layout,
            Some(&alias_meta),
        )
        .map_err(|diag| diagnostics_failure(std::iter::once(diag), &filepath))?
    };

    let optimized_wasm = crate::wasm_opt::optimize_wasm_if_available(
        wasm_bytes,
        opt && !is_component,
        flags.release && !is_component,
        flags.size && !is_component,
        flags.verbose,
    )?;

    let artifact = artifact::publish_wasm_artifact(
        &ctx.root,
        &ctx.name,
        &ctx.version,
        profile,
        wasm_triple,
        &optimized_wasm,
    )?;
    crate::machine::record_target(wasm_triple);
    crate::machine::record_artifact(&artifact.path);

    {
        arandu_base::time_pass!("incremental-record");
        crate::incremental::record_session(
            session_config,
            &artifact.path,
            Some(artifact.digest),
            reusable_input_fingerprints,
        )?;
    }

    let backend_label = if is_component {
        "wasm-component"
    } else {
        "wasm-core"
    };
    if !flags.quiet {
        outln!(
            "built {} v{} (backend={}, entry={}, artifact={})",
            ctx.name,
            ctx.version,
            backend_label,
            ctx.entry_rel,
            artifact.path.display()
        );
    }
    Ok(CliSuccess::Done)
}

pub(super) fn lld_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("ld.lld")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

pub(super) fn resolve_llvm_cgu_and_lto(flags: &ProjectFlags) -> (usize, project::LlvmLtoMode) {
    let default_cgus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .clamp(1, 8);
    let cgus = flags.codegen_units.unwrap_or(default_cgus).clamp(1, 256);
    let lto = if cgus <= 1 {
        project::LlvmLtoMode::None
    } else if let Some(explicit) = flags.lto {
        explicit
    } else if cfg!(target_os = "macos") || (cfg!(target_os = "linux") && lld_available()) {
        project::LlvmLtoMode::Thin
    } else {
        project::LlvmLtoMode::None
    };
    (cgus, lto)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_llvm_artifact(
    flags: &ProjectFlags,
    ctx: &project::ProjectContext,
    profile: artifact::NativeProfile,
    plan: llvm_product::LlvmPlan,
    backend_label: &str,
    session_config: &crate::incremental::SessionConfig<'_>,
    reusable_input_fingerprints: Option<
        std::collections::BTreeMap<String, crate::incremental::fingerprint::FileFingerprint>,
    >,
    filepath: String,
    type_check: &arandu_typeck::TypeCheckResult,
    amir: &arandu_middle::amir::AmirProgram,
    docs: &arandu_middle::DocCommentMap,
    seed_attrs: Option<
        &std::collections::BTreeMap<
            arandu_middle::SymbolId,
            arandu_middle::alias_metadata::FuncMemoryAttrs,
        >,
    >,
) -> CliResult {
    arandu_base::time_pass!("codegen-llvm");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());

    if plan.stop != llvm_product::LlvmStop::Executable {
        let ir = if plan.stop == llvm_product::LlvmStop::Header {
            arandu_ffi::header::emit_c_header(
                type_check.type_info.as_ref(),
                type_check.symbols.as_ref(),
                docs,
            )
            .map_err(|diag| diagnostics_failure(std::iter::once(diag), &filepath))?
        } else {
            let alias_meta = if let Some(seed) = seed_attrs {
                arandu_mir::alias_metadata::compute_program_alias_metadata_with_seed(
                    amir,
                    type_check.symbols.as_ref(),
                    &type_check.type_info.type_interner,
                    Some(type_check.type_info.as_ref()),
                    seed,
                )
            } else {
                arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
                    amir,
                    type_check.symbols.as_ref(),
                    &type_check.type_info.type_interner,
                    Some(type_check.type_info.as_ref()),
                )
            };
            arandu_backend_llvm::emit_llvm_ir_with_alias_metadata(
                amir,
                type_check.symbols.as_ref(),
                type_check.type_info.as_ref(),
                Some(&alias_meta),
            )
            .map_err(|diag| diagnostics_failure(std::iter::once(diag), &filepath))?
        };
        let artifact = llvm_product::publish(&plan, flags, &ctx.root, &ctx.name, profile, &ir)?;
        {
            arandu_base::time_pass!("incremental-record");
            crate::incremental::record_session(
                session_config,
                &artifact.path,
                Some(artifact.digest),
                reusable_input_fingerprints,
            )?;
        }
        crate::machine::record_target(backend_label);
        crate::machine::record_artifact(&artifact.path);
        if !flags.quiet {
            outln!(
                "built {} v{} (backend={}, entry={}, artifact={})",
                ctx.name,
                ctx.version,
                backend_label,
                ctx.entry_rel,
                artifact.path.display()
            );
        }
        return Ok(CliSuccess::Done);
    }

    let alias_meta = if let Some(seed) = seed_attrs {
        arandu_mir::alias_metadata::compute_program_alias_metadata_with_seed(
            amir,
            type_check.symbols.as_ref(),
            &type_check.type_info.type_interner,
            Some(type_check.type_info.as_ref()),
            seed,
        )
    } else {
        arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
            amir,
            type_check.symbols.as_ref(),
            &type_check.type_info.type_interner,
            Some(type_check.type_info.as_ref()),
        )
    };
    let (requested_cgus, lto_mode) = resolve_llvm_cgu_and_lto(flags);
    let cgus = arandu_backend_llvm::emit_llvm_cgus(
        amir,
        type_check.symbols.as_ref(),
        type_check.type_info.as_ref(),
        Some(&alias_meta),
        requested_cgus,
    )
    .map_err(|diag| diagnostics_failure(std::iter::once(diag), &filepath))?;
    let effective_lto = if cgus.len() > 1 {
        lto_mode
    } else {
        project::LlvmLtoMode::None
    };

    let cpu_config = arandu_codegen::TargetCpuConfig::parse(
        flags.cpu.as_deref(),
        flags.target_feature.as_deref(),
    )
    .map_err(CliFailure::usage)?;
    let clang_cpu_args = cpu_config
        .clang_args_for_host(std::env::consts::ARCH)
        .map_err(CliFailure::usage)?;

    let cache_dir = artifact::layout(&ctx.root, profile.directory())
        .deps
        .join("llvm-cgu");
    fs::create_dir_all(&cache_dir).map_err(|error| {
        CliFailure::operational(
            "create LLVM CGU cache directory",
            Some(cache_dir.clone()),
            error.to_string(),
        )
    })?;

    let mut obj_paths = Vec::with_capacity(cgus.len());
    let mut misses = Vec::new();
    for cgu in &cgus {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"llvm-cgu-v1\0");
        hasher.update(session_config.toolchain.as_bytes());
        hasher.update(b"\0");
        for arg in &clang_cpu_args {
            hasher.update(arg.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(effective_lto.as_str().as_bytes());
        hasher.update(b"\0contracts=");
        hasher.update(session_config.contracts_mode.as_bytes());
        hasher.update(b"\0");
        hasher.update(cgu.ir.as_bytes());
        let digest = hasher.finalize().to_hex().to_string();
        let obj_path = cache_dir.join(format!("{}-{}.o", cgu.name, &digest[..24]));
        if !obj_path.is_file() {
            misses.push((cgu, obj_path.clone()));
        }
        obj_paths.push(obj_path);
    }

    if !misses.is_empty() {
        use rayon::prelude::*;
        let use_thin_lto = effective_lto == project::LlvmLtoMode::Thin;
        let compile_results: Vec<Result<(), CliFailure>> = misses
            .into_par_iter()
            .map(|(cgu, obj_path)| {
                let tmp_obj = cache_dir.join(format!(
                    ".{}-{}-{unique}.tmp.o",
                    cgu.name,
                    std::process::id()
                ));
                let mut compile = std::process::Command::new("clang");
                compile.args([
                    "-c",
                    "-O3",
                    "-ffunction-sections",
                    "-fdata-sections",
                    "-Wno-override-module",
                ]);
                compile.args(&clang_cpu_args);
                if use_thin_lto {
                    compile.arg("-flto=thin");
                }
                compile
                    .args(["-x", "ir", "-"])
                    .arg("-o")
                    .arg(&tmp_obj)
                    .stdin(std::process::Stdio::piped());
                let mut child = compile.spawn().map_err(|error| {
                    CliFailure::operational(
                        "build native binary via clang",
                        Some(tmp_obj.clone()),
                        format!("failed to start clang: {error}"),
                    )
                })?;
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = stdin.write_all(cgu.ir.as_bytes());
                    // Explicitly drop stdin before waiting so clang observes EOF.
                }
                let compile_status = child.wait().map_err(|error| {
                    let _ = fs::remove_file(&tmp_obj);
                    CliFailure::operational(
                        "build native binary via clang",
                        Some(tmp_obj.clone()),
                        format!("failed while waiting for clang: {error}"),
                    )
                })?;
                if !compile_status.success() {
                    let _ = fs::remove_file(&tmp_obj);
                    let dump = std::env::temp_dir().join(format!(
                        "arandu-llvm-failed-{}-{}-{unique}.ll",
                        cgu.name,
                        std::process::id()
                    ));
                    let _ = fs::write(&dump, &cgu.ir);
                    return Err(CliFailure::operational(
                        "build native binary via clang",
                        Some(filepath.clone().into()),
                        format!(
                            "clang failed to optimize and assemble LLVM IR module {} (IR dumped to {})",
                            cgu.name,
                            dump.display()
                        ),
                    ));
                }
                fs::rename(&tmp_obj, &obj_path).map_err(|error| {
                    let _ = fs::remove_file(&tmp_obj);
                    CliFailure::operational(
                        "publish cached LLVM CGU object",
                        Some(obj_path.clone()),
                        error.to_string(),
                    )
                })?;
                Ok(())
            })
            .collect();
        for res in compile_results {
            res?;
        }
    }

    let use_thin_lto = effective_lto == project::LlvmLtoMode::Thin;
    let artifact = {
        arandu_base::time_pass!("native-artifact");
        artifact::publish_partitioned_native_artifact(
            &ctx.root,
            &ctx.name,
            &ctx.version,
            profile,
            &obj_paths,
            |objects, output| {
                let mut command = std::process::Command::new("clang");
                if use_thin_lto {
                    command.arg("-flto=thin");
                    #[cfg(target_os = "linux")]
                    if lld_available() {
                        command.arg("-fuse-ld=lld");
                    }
                }
                command.args(objects);
                let runtime = linker::runtime_library()?;
                command.arg(runtime);
                command.args(linker::host_runtime_link_args());
                #[cfg(target_os = "linux")]
                command.arg("-Wl,--gc-sections");
                #[cfg(target_os = "macos")]
                command.arg("-Wl,-dead_strip");
                command.arg("-o").arg(output);
                let status = command.status().map_err(|error| {
                    CliFailure::operational(
                        "link native artifact",
                        Some(output.to_path_buf()),
                        format!("failed to start clang: {error}"),
                    )
                })?;
                if !status.success() {
                    return Err(CliFailure::operational(
                        "link native artifact",
                        Some(output.to_path_buf()),
                        "clang failed to compile or link native executable",
                    ));
                }
                Ok(if use_thin_lto {
                    "clang-llvm-O3-thinlto"
                } else {
                    "clang-llvm-O3"
                })
            },
        )?
    };

    {
        arandu_base::time_pass!("incremental-record");
        crate::incremental::record_session(
            session_config,
            &artifact.path,
            Some(artifact.digest),
            reusable_input_fingerprints,
        )?;
    }

    crate::machine::record_target(backend_label);
    crate::machine::record_artifact(&artifact.path);
    if !flags.quiet {
        outln!(
            "built {} v{} (backend={}, entry={}, artifact={})",
            ctx.name,
            ctx.version,
            backend_label,
            ctx.entry_rel,
            artifact.path.display()
        );
    }
    Ok(CliSuccess::Done)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_native_artifact(
    flags: &ProjectFlags,
    debug_info: bool,
    data_layout: DataLayout,
    backend: project::BackendChoice,
    backend_label: &str,
    db: &arandu_query::DatabaseImpl,
    ctx: &project::ProjectContext,
    profile: artifact::NativeProfile,
    compiler_path: &Path,
    session_config: &crate::incremental::SessionConfig<'_>,
    reusable_input_fingerprints: Option<
        std::collections::BTreeMap<String, crate::incremental::fingerprint::FileFingerprint>,
    >,
    filepath: String,
    type_check: &arandu_typeck::TypeCheckResult,
    amir: &arandu_middle::amir::AmirProgram,
    published: &mut Option<artifact::ArtifactIdentity>,
    cgu_trust: &mut crate::cgu::CguTrust,
    superseded: &mut dyn FnMut() -> bool,
) -> CliResult {
    let toolchain_fingerprint = {
        arandu_base::time_pass!("toolchain-fingerprint");
        let base = if let Some(fingerprint) = reusable_input_fingerprints
            .as_ref()
            .and_then(|inputs| inputs.get("toolchain/compiler"))
        {
            std::borrow::Cow::Borrowed(fingerprint.content_hash.as_str())
        } else {
            std::borrow::Cow::Owned(crate::incremental::content_digest(compiler_path)?)
        };
        format!("{base};contracts={}", session_config.contracts_mode)
    };

    let (target, optimization) = {
        let Some(target) =
            arandu_backend_cranelift::aot_triple_for_pointer_width(data_layout.pointer_width())
        else {
            return Err(CliFailure::operational(
                "select AOT target",
                Some(format!("pointer-width={}", data_layout.pointer_width()).into()),
                format!(
                    "no Cranelift AOT target for pointer width {} (host is {}-bit); \
                     32-bit Cranelift emission is unsupported — use a layout matching \
                     the host or the C backend",
                    data_layout.pointer_width(),
                    std::mem::size_of::<usize>() * 8,
                ),
            ));
        };
        let optimization = match backend {
            _ if debug_info => arandu_backend_cranelift::AotOptimization::Baseline,
            _ if flags.size => arandu_backend_cranelift::AotOptimization::Size,
            project::BackendChoice::CraneliftDev => {
                arandu_backend_cranelift::AotOptimization::Baseline
            }
            project::BackendChoice::CraneliftRelease => {
                arandu_backend_cranelift::AotOptimization::Speed
            }
        };
        (target, optimization)
    };

    let cpu_config = arandu_codegen::TargetCpuConfig::parse(
        flags.cpu.as_deref(),
        flags.target_feature.as_deref(),
    )
    .map_err(CliFailure::usage)?;

    let emit_object_only = flags.emit.as_deref() == Some("obj");
    if profile == artifact::NativeProfile::Dev && !debug_info && !emit_object_only {
        let layout = artifact::layout(&ctx.root, profile.directory());
        let cgu_cache_dir = layout.incremental.join("cgu");
        let cas = crate::incremental::cas::GlobalCas::from_cache_dir(flags.cache_dir.as_deref());
        let result = {
            arandu_base::time_pass!("cgu-codegen");
            crate::cgu::compile_partitioned_with_cas(
                amir,
                type_check.symbols.as_ref(),
                type_check.type_info.as_ref(),
                &target,
                optimization,
                &cpu_config,
                toolchain_fingerprint.as_str(),
                &cgu_cache_dir,
                cgu_trust,
                cas.as_ref(),
            )?
        };
        // Cached objects are content-addressed; nothing is published yet.
        if superseded() {
            return Err(super::superseded_failure());
        }
        if flags.verbose {
            errln!(
                "[cgu] {} units: {} cached, {} recompiled",
                result.object_files.len(),
                result.cached_count,
                result.recompiled_count
            );
        }
        let layout_file = crate::linker_patch::layout_file(&layout.incremental, &target);
        let pe_map_file = crate::linker_patch::map_file(&layout.incremental, &target);
        let patch_tag = crate::linker_patch::log_tag(&target);
        let (artifact, linker_label) = {
            arandu_base::time_pass!("native-artifact");
            // An artifact this process published and that is unchanged since is
            // used without hashing it again.
            let candidate = artifact::current_native_artifact_candidate(&ctx.root, profile);
            let trusted = candidate.as_ref().is_some_and(|candidate| {
                published
                    .as_ref()
                    .is_some_and(|identity| identity.verifies(candidate))
            });
            let existing_artifact = if result.recompiled_units.is_empty() && !trusted {
                artifact::current_native_artifact(&ctx.root, profile)
            } else {
                candidate
            };
            let full_link = || -> Result<_, CliFailure> {
                let published = artifact::publish_partitioned_native_artifact(
                    &ctx.root,
                    &ctx.name,
                    &ctx.version,
                    profile,
                    &result.object_files,
                    |objects, output| {
                        linker::link_objects_patchable(objects, output, pe_map_file.as_deref())
                            .map(|kind| kind.label())
                    },
                )?;
                crate::linker_patch::record_layout(
                    &target,
                    &published.path,
                    &result.object_files,
                    pe_map_file.as_deref(),
                    &layout_file,
                )?;
                Ok((published, backend_label))
            };

            if result.recompiled_units.is_empty()
                && crate::linker_patch::layout_matches_cgus(&target, &layout_file, &result.units)
                && let Some(existing) = existing_artifact
            {
                if flags.verbose {
                    errln!(
                        "[incremental-artifact] all CGUs are verified cache hits; reusing {}",
                        existing.path.display()
                    );
                }
                (existing, "incremental-reuse")
            } else if !result.recompiled_units.is_empty()
                && let Some(existing) = existing_artifact
                && layout_file.is_file()
            {
                let staging_dir = layout.bin.join(".staging");
                let _ = fs::create_dir_all(&staging_dir);
                let staging_path = staging_dir.join(format!("patch-{}.tmp", std::process::id()));
                let mut in_place_patched = None;
                // A plain copy with the permissions of the source: `fs::copy`
                // may reflink, which on btrfs waits for the writeback of the
                // executable the last build published.
                let copied = fs::read(&existing.path)
                    .and_then(|bytes| fs::write(&staging_path, bytes))
                    .and_then(|()| fs::metadata(&existing.path))
                    .and_then(|metadata| fs::set_permissions(&staging_path, metadata.permissions()))
                    .is_ok();
                if copied {
                    // The copy holds the published bytes only if the source is
                    // still the same file after the copy.
                    let trusted_digest = (trusted
                        && published
                            .as_ref()
                            .is_some_and(|identity| identity.verifies(&existing)))
                    .then_some(existing.digest.as_str());
                    let recompiled_refs: Vec<(&arandu_backend_cranelift::CodegenUnit, &[u8])> =
                        result
                            .recompiled_units
                            .iter()
                            .map(|(unit, bytes)| (unit, bytes.as_slice()))
                            .collect();
                    match crate::linker_patch::try_patch_in_place(
                        &target,
                        &staging_path,
                        &layout_file,
                        &result.units,
                        &recompiled_refs,
                        trusted_digest,
                    ) {
                        Ok(Some((new_digest, kind))) => {
                            in_place_patched = Some((staging_path, new_digest, kind));
                        }
                        Ok(None) => {
                            if flags.verbose {
                                errln!(
                                    "{patch_tag} safety/determinism precondition not met; falling back to a full link"
                                );
                            }
                            let _ = fs::remove_file(&staging_path);
                        }
                        Err(error) => {
                            if flags.verbose {
                                errln!(
                                    "{patch_tag} patch failed safely ({error:?}); falling back to a full link"
                                );
                            }
                            let _ = fs::remove_file(&staging_path);
                        }
                    }
                }

                if let Some((exec_path, new_digest, kind)) = in_place_patched {
                    if flags.verbose {
                        errln!(
                            "{patch_tag} patched {} CGU(s) in-place in {}",
                            result.recompiled_count,
                            exec_path.display()
                        );
                    }
                    let published = artifact::record_patched_native_artifact(
                        &ctx.root,
                        &ctx.name,
                        &ctx.version,
                        profile,
                        &result.object_files,
                        &exec_path,
                        &new_digest,
                        kind,
                    )?;
                    (published, kind.label())
                } else {
                    full_link()?
                }
            } else {
                full_link()?
            }
        };

        *published = artifact::ArtifactIdentity::of(&artifact);
        {
            arandu_base::time_pass!("incremental-record");
            crate::incremental::record_session(
                session_config,
                &artifact.path,
                Some(artifact.digest),
                reusable_input_fingerprints,
            )?;
        }
        crate::machine::record_target(linker_label);
        crate::machine::record_artifact(&artifact.path);
        if !flags.quiet {
            outln!(
                "built {} v{} (backend={}, entry={}, artifact={})",
                ctx.name,
                ctx.version,
                linker_label,
                ctx.entry_rel,
                artifact.path.display()
            );
        }
        return Ok(CliSuccess::Done);
    }

    let backend_impl = arandu_backend_cranelift::CraneliftObjectBackend::for_target_with_config(
        target,
        optimization,
        &cpu_config,
    );
    let backend_impl = match backend_impl {
        Ok(b) => b,
        Err(diag) => return Err(diagnostics_failure(std::iter::once(diag), &filepath)),
    };
    let debug_sources = debug_info.then(|| {
        amir.funcs
            .iter()
            .map(|function| function.symbol.file_id)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter_map(|file_id| {
                db.source_file_by_id(file_id)?;
                Some(arandu_backend_cranelift::DebugSource {
                    file_id,
                    path: db.file_path(file_id),
                    text: db.source_text(file_id),
                })
            })
            .collect::<Vec<_>>()
    });
    let object = {
        arandu_base::time_pass!("codegen-monolithic");
        match &debug_sources {
            Some(sources) => backend_impl.compile_with_debug_sources(
                amir,
                type_check.symbols.as_ref(),
                type_check.type_info.as_ref(),
                sources,
            ),
            None => backend_impl.compile(
                amir,
                type_check.symbols.as_ref(),
                type_check.type_info.as_ref(),
            ),
        }
    };
    match object {
        Ok(object) => {
            if emit_object_only {
                let plan = llvm_product::LlvmPlan {
                    embedded: None,
                    stop: llvm_product::LlvmStop::Object,
                };
                let artifact = llvm_product::write_object_artifact(
                    plan,
                    flags,
                    &ctx.root,
                    &ctx.name,
                    profile,
                    object.bytes(),
                )?;
                {
                    arandu_base::time_pass!("incremental-record");
                    crate::incremental::record_session(
                        session_config,
                        &artifact.path,
                        Some(artifact.digest),
                        reusable_input_fingerprints,
                    )?;
                }
                crate::machine::record_target("cranelift-obj");
                crate::machine::record_artifact(&artifact.path);
                if !flags.quiet {
                    outln!(
                        "built {} v{} (backend=cranelift-obj, entry={}, artifact={})",
                        ctx.name,
                        ctx.version,
                        ctx.entry_rel,
                        artifact.path.display()
                    );
                }
                return Ok(CliSuccess::Done);
            }
            let artifact = {
                arandu_base::time_pass!("native-artifact");
                artifact::publish_native_artifact(
                    &ctx.root,
                    &ctx.name,
                    &ctx.version,
                    profile,
                    object.bytes(),
                    |object, output| {
                        let link = if flags.size {
                            linker::link_size
                        } else {
                            linker::link
                        };
                        link(object, output).map(|kind| kind.label())
                    },
                )?
            };
            {
                arandu_base::time_pass!("incremental-record");
                crate::incremental::record_session(
                    session_config,
                    &artifact.path,
                    Some(artifact.digest),
                    reusable_input_fingerprints,
                )?;
            }
            crate::machine::record_target(backend_label);
            crate::machine::record_artifact(&artifact.path);
            if !flags.quiet {
                outln!(
                    "built {} v{} (backend={}, entry={}, artifact={})",
                    ctx.name,
                    ctx.version,
                    backend_label,
                    ctx.entry_rel,
                    artifact.path.display()
                );
            }
            Ok(CliSuccess::Done)
        }
        Err(diag) => Err(diagnostics_failure(std::iter::once(diag), &filepath)),
    }
}
