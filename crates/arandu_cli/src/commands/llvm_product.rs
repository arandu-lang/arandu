//! Freestanding LLVM products: object, staticlib, IR, or a user-scripted ELF.
//!
//! The compiler never invents a chip memory map. A final executable exists only
//! when the user passes `--linker-script`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::artifact::{self, NativeProfile, PublishedNativeArtifact};
use crate::cli_error::CliFailure;
use crate::project::ProjectFlags;
use arandu_middle::{EmbeddedProfile, embedded_profile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LlvmStop {
    /// Host link with the packaged runtime. Unchanged for host LLVM builds.
    Executable,
    Ir,
    Header,
    Object,
    Staticlib,
    Elf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LlvmPlan {
    pub embedded: Option<&'static EmbeddedProfile>,
    pub stop: LlvmStop,
}

pub(crate) fn prepare(is_llvm: bool, flags: &ProjectFlags) -> Result<LlvmPlan, CliFailure> {
    let triple = flags.target.as_deref();
    let embedded = triple.and_then(embedded_profile);
    let wasm = triple.is_some_and(|target| target.starts_with("wasm32"));
    let stop = classify(flags, embedded.is_some())?;
    if triple.is_some() {
        if embedded.is_none() && !wasm && is_llvm {
            return Err(CliFailure::usage(
                "LLVM --target accepts thumbv6m-none-eabi, thumbv7em-none-eabihf, or riscv32imc-unknown-none-elf; the compiler does not guess other chips",
            ));
        }
        // A header is derived from type information alone, so describing a
        // bare-metal target does not require a code generator.
        if embedded.is_some() && !is_llvm && stop != LlvmStop::Header {
            return Err(CliFailure::usage("bare-metal targets require -b llvm"));
        }
        if wasm && is_llvm {
            return Err(CliFailure::usage(
                "experimental LLVM build supports only the host target and the canonical bare-metal triples",
            ));
        }
    }
    if (flags.cpu.is_some() || flags.target_feature.is_some()) && (embedded.is_some() || wasm) {
        return Err(CliFailure::usage(
            "--cpu and --target-feature are not supported with bare-metal or wasm32 targets",
        ));
    }
    if (flags.codegen_units.is_some() || flags.lto.is_some())
        && (!is_llvm || embedded.is_some() || wasm || stop != LlvmStop::Executable)
    {
        return Err(CliFailure::usage(
            "--codegen-units and --lto are supported only for host `-b llvm` executable builds",
        ));
    }
    if !is_llvm
        && stop != LlvmStop::Executable
        && stop != LlvmStop::Header
        && stop != LlvmStop::Object
    {
        return Err(CliFailure::usage(
            "--emit=llvm-ir, --crate-type and --linker-script require -b llvm",
        ));
    }
    Ok(LlvmPlan { embedded, stop })
}

fn classify(flags: &ProjectFlags, embedded: bool) -> Result<LlvmStop, CliFailure> {
    let emit = flags.emit.as_deref();
    let crate_type = flags.crate_type.as_deref();
    let script = flags.linker_script.is_some();
    if emit.is_some_and(|value| value != "obj" && value != "llvm-ir" && value != "header") {
        return Err(CliFailure::usage("--emit accepts obj, llvm-ir, or header"));
    }
    if crate_type.is_some_and(|value| value != "staticlib") {
        return Err(CliFailure::usage("--crate-type accepts staticlib"));
    }
    if (crate_type.is_some() || script) && !embedded {
        return Err(CliFailure::usage(
            "--crate-type=staticlib and --linker-script are bare-metal LLVM options",
        ));
    }
    match (emit, crate_type, script, embedded) {
        (Some("llvm-ir"), None, false, _) => Ok(LlvmStop::Ir),
        (Some("header"), None, false, _) => Ok(LlvmStop::Header),
        (Some("obj"), None, false, _) => Ok(LlvmStop::Object),
        (None, Some("staticlib"), false, true) => Ok(LlvmStop::Staticlib),
        (None, None, true, true) => Ok(LlvmStop::Elf),
        (None, None, false, true) => Ok(LlvmStop::Object),
        (None, None, false, false) => Ok(LlvmStop::Executable),
        (Some("llvm-ir"), _, _, _) => Err(CliFailure::usage(
            "--emit=llvm-ir writes IR and does not archive or link",
        )),
        (Some("header"), _, _, _) => Err(CliFailure::usage(
            "--emit=header writes a C header and does not archive or link",
        )),
        (_, Some("staticlib"), true, _) => Err(CliFailure::usage(
            "--linker-script and --crate-type=staticlib select different artifacts",
        )),
        _ => Err(CliFailure::usage(
            "combine --emit=obj, --emit=llvm-ir, --crate-type=staticlib, or --linker-script as a single artifact",
        )),
    }
}

pub(crate) fn session_backend(stop: LlvmStop) -> &'static str {
    match stop {
        LlvmStop::Executable => "llvm",
        LlvmStop::Ir => "llvm-ir",
        LlvmStop::Header => "c-header",
        LlvmStop::Object => "llvm-obj",
        LlvmStop::Staticlib => "llvm-staticlib",
        LlvmStop::Elf => "llvm-elf",
    }
}

pub(crate) fn status_label(stop: LlvmStop) -> &'static str {
    match stop {
        LlvmStop::Executable => "llvm-release",
        other => session_backend(other),
    }
}

pub(crate) fn publish(
    plan: &LlvmPlan,
    flags: &ProjectFlags,
    project_root: &Path,
    package: &str,
    profile: NativeProfile,
    ir: &str,
) -> Result<PublishedNativeArtifact, CliFailure> {
    let extension = match plan.stop {
        LlvmStop::Ir => "ll",
        LlvmStop::Header => "h",
        LlvmStop::Object => "o",
        LlvmStop::Staticlib => "a",
        LlvmStop::Elf => "elf",
        LlvmStop::Executable => "o",
    };
    let output = output_path(plan, flags, project_root, package, profile, extension)?;
    if matches!(plan.stop, LlvmStop::Ir | LlvmStop::Header) {
        return write_bytes(&output, ir.as_bytes());
    }

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp_obj =
        std::env::temp_dir().join(format!("arandu-build-{}-{unique}.o", std::process::id()));
    let cpu_clang_args = if plan.embedded.is_none() {
        let cpu_config = arandu_codegen::TargetCpuConfig::parse(
            flags.cpu.as_deref(),
            flags.target_feature.as_deref(),
        )
        .map_err(CliFailure::usage)?;
        cpu_config
            .clang_args_for_host(std::env::consts::ARCH)
            .map_err(CliFailure::usage)?
    } else {
        Vec::new()
    };
    // clang canonicalizes the public short triple (`thumbv6m-none-eabi`) by
    // inserting the `unknown` vendor. Passing the canonical form keeps the
    // module header and the driver in agreement, avoiding -Woverride-module.
    if let Err(error) = clang_compile_ir(ir, &temp_obj, plan.embedded, &cpu_clang_args) {
        let _ = fs::remove_file(&temp_obj);
        return Err(error);
    }

    let published = match plan.stop {
        LlvmStop::Object => {
            let bytes = fs::read(&temp_obj).map_err(|error| {
                CliFailure::operational(
                    "read object file",
                    Some(temp_obj.clone()),
                    error.to_string(),
                )
            })?;
            write_bytes(&output, &bytes)
        }
        LlvmStop::Staticlib => archive(&temp_obj, &output),
        LlvmStop::Elf => link_elf(&temp_obj, &output, plan.embedded, flags),
        LlvmStop::Ir | LlvmStop::Header | LlvmStop::Executable => {
            return Err(CliFailure::usage(
                "host LLVM executables are published by the runtime linker",
            ));
        }
    };
    let _ = fs::remove_file(&temp_obj);
    published
}

/// Writes a compiled native object (`.o`) produced by Cranelift directly to the
/// requested `-o` path or the package's default object artifact path.
pub(crate) fn write_object_artifact(
    plan: LlvmPlan,
    flags: &ProjectFlags,
    project_root: &Path,
    package: &str,
    profile: NativeProfile,
    bytes: &[u8],
) -> Result<PublishedNativeArtifact, CliFailure> {
    let output = output_path(&plan, flags, project_root, package, profile, "o")?;
    write_bytes(&output, bytes)
}

fn output_path(
    plan: &LlvmPlan,
    flags: &ProjectFlags,
    project_root: &Path,
    package: &str,
    profile: NativeProfile,
    extension: &str,
) -> Result<PathBuf, CliFailure> {
    if let Some(path) = &flags.output {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| {
                CliFailure::operational(
                    "create output directory",
                    Some(parent.to_path_buf()),
                    error.to_string(),
                )
            })?;
        }
        return Ok(path.clone());
    }
    let layout = match plan.embedded {
        Some(embedded) => {
            artifact::layout_for_target(project_root, profile.directory(), embedded.triple())
        }
        None => artifact::layout(project_root, profile.directory()),
    };
    fs::create_dir_all(&layout.deps).map_err(|error| {
        CliFailure::operational(
            "create artifact directory",
            Some(layout.deps.clone()),
            error.to_string(),
        )
    })?;
    Ok(layout.deps.join(format!("{package}.{extension}")))
}

fn clang_compile_ir(
    ir: &str,
    object: &Path,
    embedded: Option<&EmbeddedProfile>,
    host_cpu_args: &[String],
) -> Result<(), CliFailure> {
    use std::io::Write;
    use std::process::Stdio;

    let mut command = Command::new("clang");
    command.args(["-c", "-O3"]);
    if arandu_base::remarks_opt() {
        command.args(["-Rpass=loop-vectorize", "-Rpass=slp-vectorizer"]);
    }
    if arandu_base::remarks_missed() {
        command.args([
            "-Rpass-missed=loop-vectorize",
            "-Rpass-missed=slp-vectorizer",
        ]);
    }
    if let Some(profile) = embedded {
        command.arg(format!("--target={}", profile.llvm_triple()));
        command.args(profile.clang_args());
    } else {
        // Host modules deliberately carry no `target triple` so the artifact is
        // built for the machine compiling it; clang's "override" is the intent.
        command.arg("-Wno-override-module");
        command.args(host_cpu_args);
    }
    command
        .args(["-x", "ir", "-"])
        .arg("-o")
        .arg(object)
        .stdin(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        CliFailure::operational(
            "assemble LLVM IR",
            Some(object.to_path_buf()),
            format!("failed to start clang: {error}"),
        )
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(ir.as_bytes());
    }
    let status = child.wait().map_err(|error| {
        CliFailure::operational(
            "assemble LLVM IR",
            Some(object.to_path_buf()),
            format!("failed while waiting for clang: {error}"),
        )
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(CliFailure::operational(
            "assemble LLVM IR",
            Some(object.to_path_buf()),
            "clang failed to assemble the LLVM IR module",
        ))
    }
}

fn archive(object: &Path, output: &Path) -> Result<PublishedNativeArtifact, CliFailure> {
    let tool = if tool_ok("llvm-ar") { "llvm-ar" } else { "ar" };
    let _ = fs::remove_file(output);
    let status = Command::new(tool)
        .args(["crs"])
        .arg(output)
        .arg(object)
        .status()
        .map_err(|error| {
            CliFailure::operational(
                "archive static library",
                Some(output.to_path_buf()),
                format!("failed to start {tool}: {error}"),
            )
        })?;
    if !status.success() {
        return Err(CliFailure::operational(
            "archive static library",
            Some(output.to_path_buf()),
            format!("{tool} failed to create the static library"),
        ));
    }
    digest_file(output)
}

fn link_elf(
    object: &Path,
    output: &Path,
    embedded: Option<&EmbeddedProfile>,
    flags: &ProjectFlags,
) -> Result<PublishedNativeArtifact, CliFailure> {
    let Some(script) = flags.linker_script.as_ref() else {
        return Err(CliFailure::usage("--linker-script requires a path"));
    };
    if !script.is_file() {
        return Err(CliFailure::operational(
            "read linker script",
            Some(script.clone()),
            "linker script does not exist; the compiler does not invent a memory map",
        ));
    }
    let profile = embedded.ok_or_else(|| {
        CliFailure::usage("--linker-script requires a canonical bare-metal --target")
    })?;
    // `-fuse-ld=lld`: the clang driver otherwise falls back to the host `ld`,
    // which has no ARM or RISC-V emulation on an x86-64 Linux toolchain.
    let status = Command::new("clang")
        .args([
            "-nostdlib",
            "-fuse-ld=lld",
            &format!("--target={}", profile.llvm_triple()),
        ])
        .args(profile.clang_args())
        .arg("-T")
        .arg(script)
        .arg(object)
        .arg("-o")
        .arg(output)
        .status()
        .map_err(|error| {
            CliFailure::operational(
                "link freestanding ELF",
                Some(output.to_path_buf()),
                format!("failed to start clang: {error}"),
            )
        })?;
    if !status.success() {
        return Err(CliFailure::operational(
            "link freestanding ELF",
            Some(output.to_path_buf()),
            "clang -nostdlib failed; no host runtime was linked",
        ));
    }
    digest_file(output)
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<PublishedNativeArtifact, CliFailure> {
    fs::write(path, bytes).map_err(|error| {
        CliFailure::operational(
            "write artifact",
            Some(path.to_path_buf()),
            error.to_string(),
        )
    })?;
    digest_file(path)
}

fn digest_file(path: &Path) -> Result<PublishedNativeArtifact, CliFailure> {
    let bytes = fs::read(path).map_err(|error| {
        CliFailure::operational("read artifact", Some(path.to_path_buf()), error.to_string())
    })?;
    Ok(PublishedNativeArtifact {
        path: path.to_path_buf(),
        digest: blake3::hash(&bytes).to_hex().to_string(),
    })
}

fn tool_ok(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::{LlvmStop, prepare};
    use crate::project::ProjectFlags;

    fn flags(
        target: Option<&str>,
        emit: Option<&str>,
        crate_type: Option<&str>,
        script: bool,
    ) -> ProjectFlags {
        ProjectFlags {
            target: target.map(str::to_owned),
            emit: emit.map(str::to_owned),
            crate_type: crate_type.map(str::to_owned),
            linker_script: script.then(|| std::path::PathBuf::from("memory.ld")),
            ..ProjectFlags::default()
        }
    }

    #[test]
    fn emit_obj_plans_an_object_for_the_canonical_triple() {
        let plan = prepare(
            true,
            &flags(Some("thumbv7em-none-eabihf"), Some("obj"), None, false),
        )
        .expect("obj plan");
        assert_eq!(plan.stop, LlvmStop::Object);
        assert_eq!(
            plan.embedded.map(|profile| profile.triple()),
            Some("thumbv7em-none-eabihf")
        );
    }

    #[test]
    fn bare_metal_without_a_script_publishes_an_object() {
        let plan = prepare(
            true,
            &flags(Some("riscv32imc-unknown-none-elf"), None, None, false),
        )
        .expect("default object");
        assert_eq!(plan.stop, LlvmStop::Object);
    }

    #[test]
    fn cortex_m0_triple_plans_an_object() {
        let plan = prepare(true, &flags(Some("thumbv6m-none-eabi"), None, None, false))
            .expect("cortex-m0 object");
        assert_eq!(plan.stop, LlvmStop::Object);
        assert_eq!(
            plan.embedded.map(|profile| profile.triple()),
            Some("thumbv6m-none-eabi")
        );
    }

    #[test]
    fn unknown_triple_is_not_guessed() {
        let error = prepare(true, &flags(Some("thumbv7em-none-eabi"), None, None, false))
            .expect_err("unknown chip");
        assert!(error.to_string().contains("does not guess"));
    }

    #[test]
    fn cranelift_rejects_a_bare_metal_target() {
        let error = prepare(
            false,
            &flags(Some("thumbv7em-none-eabihf"), None, None, false),
        )
        .expect_err("llvm required");
        assert!(error.to_string().contains("require -b llvm"));
    }
}
