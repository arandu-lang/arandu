//! Multi-platform in-place patch dispatcher (ELF x86-64, Mach-O arm64, PE x64).
//!
//! Routes dev-profile layout recording and conservative in-place patching to
//! the format-specific backend (`linker_elf`, `linker_macho`, `linker_pe`).
//! Every unsupported format or failed precondition returns `Ok(None)` so the
//! caller falls back to a deterministic full link.

use std::path::{Path, PathBuf};

use arandu_backend_cranelift::{CodegenUnit, TargetBinaryFormat, Triple};

use crate::cli_error::CliFailure;
use crate::linker::LinkerKind;

/// Returns the incremental layout metadata path for `target`.
pub fn layout_file(incremental_dir: &Path, target: &Triple) -> PathBuf {
    match target.binary_format {
        TargetBinaryFormat::Elf => incremental_dir.join("elf_layout.json"),
        TargetBinaryFormat::Macho => incremental_dir.join("macho_layout.json"),
        TargetBinaryFormat::Coff => incremental_dir.join("pe_layout.json"),
        _ => incremental_dir.join("elf_layout.json"),
    }
}

/// Optional linker `.map` output path (used on Windows PE targets for PLAT.3).
pub fn map_file(incremental_dir: &Path, target: &Triple) -> Option<PathBuf> {
    (target.binary_format == TargetBinaryFormat::Coff)
        .then(|| incremental_dir.join("pe_layout.map"))
}

/// Log tag identifying the in-process patcher for `target`.
pub const fn log_tag(target: &Triple) -> &'static str {
    match target.binary_format {
        TargetBinaryFormat::Macho => "[in-process-macho]",
        TargetBinaryFormat::Coff => "[in-process-pe]",
        _ => "[in-process-elf]",
    }
}

/// Returns whether the recorded layout proves the exact current CGU closure
/// was linked into the verified executable.
pub fn layout_matches_cgus(target: &Triple, layout_file: &Path, units: &[CodegenUnit]) -> bool {
    match target.binary_format {
        TargetBinaryFormat::Elf => crate::linker_elf::layout_matches_cgus(layout_file, units),
        TargetBinaryFormat::Macho => crate::linker_macho::layout_matches_cgus(layout_file, units),
        TargetBinaryFormat::Coff => crate::linker_pe::layout_matches_cgus(layout_file, units),
        _ => false,
    }
}

/// Inspect a freshly linked dev executable and atomically record its layout.
pub fn record_layout(
    target: &Triple,
    executable_path: &Path,
    cgu_objects: &[PathBuf],
    map_file: Option<&Path>,
    layout_file: &Path,
) -> Result<(), CliFailure> {
    match target.binary_format {
        TargetBinaryFormat::Elf => {
            crate::linker_elf::record_elf_layout(executable_path, cgu_objects, layout_file)
        }
        TargetBinaryFormat::Macho => {
            crate::linker_macho::record_macho_layout(executable_path, cgu_objects, layout_file)
        }
        TargetBinaryFormat::Coff => {
            crate::linker_pe::record_pe_layout(executable_path, cgu_objects, map_file, layout_file)
        }
        _ => Ok(()),
    }
}

/// Attempt conservative in-place patching of whole function slots on the
/// staged executable. Returns `Ok(Some((new_digest, kind)))` on success or
/// `Ok(None)` when any precondition requires a deterministic full link.
pub fn try_patch_in_place(
    target: &Triple,
    executable_path: &Path,
    layout_file: &Path,
    current_cgus: &[CodegenUnit],
    recompiled_cgus: &[(&CodegenUnit, &[u8])],
    trusted_digest: Option<&str>,
) -> Result<Option<(String, LinkerKind)>, CliFailure> {
    match target.binary_format {
        TargetBinaryFormat::Elf => crate::linker_elf::try_patch_elf_in_place(
            executable_path,
            layout_file,
            current_cgus,
            recompiled_cgus,
            trusted_digest,
        )
        .map(|opt| opt.map(|digest| (digest, LinkerKind::InProcessElf))),
        TargetBinaryFormat::Macho => crate::linker_macho::try_patch_macho_in_place(
            executable_path,
            layout_file,
            current_cgus,
            recompiled_cgus,
            trusted_digest,
        )
        .map(|opt| opt.map(|digest| (digest, LinkerKind::InProcessMachO))),
        TargetBinaryFormat::Coff => crate::linker_pe::try_patch_pe_in_place(
            executable_path,
            layout_file,
            current_cgus,
            recompiled_cgus,
            trusted_digest,
        )
        .map(|opt| opt.map(|digest| (digest, LinkerKind::InProcessPe))),
        _ => Ok(None),
    }
}
