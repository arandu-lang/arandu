//! Conservative in-process PE/COFF x86-64 patching for incremental development (PLAT.3).
//!
//! Linked Windows PE executables carry no COFF symbol table, so the dev profile
//! passes `/OPT:NOREF /OPT:NOICF /MAP:<file>` to `link.exe` or `lld-link` and
//! parses the `.map` output to record verified symbol/thunk/IAT RVAs. Patching
//! accepts only PC-relative COFF relocations (`REL32`..`REL32_5`) when `.pdata`
//! and `.xdata` are unchanged, and explicitly refuses new `ADDR64` relocations
//! (which would require `.reloc` base-relocation entries).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use arandu_backend_cranelift::CodegenUnit;
use arandu_backend_cranelift::object::{
    self, File as ObjectFile, Object, ObjectSection, ObjectSymbol, RelocationFlags,
    RelocationTarget, SymbolKind,
};
use serde::{Deserialize, Serialize};
use tracing::trace;

use crate::artifact;
use crate::cli_error::CliFailure;

const PE_LAYOUT_SCHEMA: u32 = 1;

// COFF x86-64 relocation types (`IMAGE_REL_AMD64_*`).
const IMAGE_REL_AMD64_ADDR64: u16 = 0x0001;
const IMAGE_REL_AMD64_REL32: u16 = 0x0004;
const IMAGE_REL_AMD64_REL32_1: u16 = 0x0005;
const IMAGE_REL_AMD64_REL32_2: u16 = 0x0006;
const IMAGE_REL_AMD64_REL32_3: u16 = 0x0007;
const IMAGE_REL_AMD64_REL32_4: u16 = 0x0008;
const IMAGE_REL_AMD64_REL32_5: u16 = 0x0009;

struct PreparedPatch {
    file_offset: usize,
    name: String,
    hash: String,
    bytes: Vec<u8>,
}

/// Verified symbol and slot locations inside a linked PE32+ x86-64 executable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeLayout {
    pub schema_version: u32,
    pub binary_hash: String,
    pub binary_size: u64,
    pub image_base: u64,
    pub text_rva: u64,
    pub text_file_offset: u64,
    pub text_size: u64,
    pub cgu_hashes: BTreeMap<String, String>,
    pub function_slots: BTreeMap<String, PeSlot>,
    /// Global functions, thunks and IAT entries (`__imp_*`) keyed by symbol
    /// name, storing their RVA relative to `image_base`.
    pub global_symbols: BTreeMap<String, u64>,
}

/// Exact code slot for one function inside `.text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeSlot {
    pub symbol_name: String,
    pub rva: u64,
    pub file_offset: u64,
    pub code_size: u64,
    pub capacity: u64,
    pub cgu_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdata_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xdata_hash: Option<String>,
}

/// Parsed output of a `link.exe` or `lld-link` `/MAP` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPeMap {
    pub image_base: u64,
    /// Symbol name -> RVA (`rva_plus_base - image_base`).
    pub symbols: BTreeMap<String, u64>,
}

/// Parses an MSVC `link.exe` or LLVM `lld-link` `/MAP` file to extract the
/// preferred image base and every public symbol / thunk / IAT RVA.
///
/// Supports both:
/// - `link.exe` format (`Preferred load address is <hex>` + `Address / Publics by Value / Rva+Base`)
/// - `lld-link` format (`Address Size Align Out In Symbol`, with optional `Preferred load address`)
pub(crate) fn parse_pe_map(text: &str) -> Option<ParsedPeMap> {
    let mut image_base: Option<u64> = None;
    let mut symbols = BTreeMap::new();
    let mut in_link_exe_publics = false;
    let mut in_lld_table = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Preferred load address is") {
            let hex = rest
                .trim()
                .trim_start_matches("0x")
                .trim_start_matches("0X");
            image_base = u64::from_str_radix(hex, 16).ok();
            continue;
        }
        if line.starts_with("Address") && line.contains("Publics by Value") {
            in_link_exe_publics = true;
            in_lld_table = false;
            continue;
        }
        if line.starts_with("Address")
            && line.contains("Size")
            && line.contains("Align")
            && line.contains("Symbol")
        {
            in_lld_table = true;
            in_link_exe_publics = false;
            continue;
        }
        if line.starts_with("entry point at") || line.starts_with("Static symbols") {
            in_link_exe_publics = false;
            continue;
        }

        if in_link_exe_publics {
            // Standard `link.exe` line:
            //   0001:00001000       main                       0000000140002000 f   o0.obj
            //   0001:00001020       __imp_ExitProcess          0000000140010000     kernel32:KERNEL32.dll
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 3 || !parts[0].contains(':') {
                continue;
            }
            let name = parts[1];
            let rva_plus_base = u64::from_str_radix(
                parts[2].trim_start_matches("0x").trim_start_matches("0X"),
                16,
            )
            .ok()?;
            let base = image_base.unwrap_or(0x0000_0001_4000_0000);
            if let Some(rva) = rva_plus_base.checked_sub(base) {
                symbols.insert(name.to_owned(), rva);
            }
        } else if in_lld_table {
            // Standard `lld-link` `/MAP` line:
            //   00001010 00000040    16                 main
            //   00004000 00000008     8                 __imp_ExitProcess
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            let Ok(addr) = u64::from_str_radix(
                parts[0].trim_start_matches("0x").trim_start_matches("0X"),
                16,
            ) else {
                continue;
            };
            let Ok(_size) = u64::from_str_radix(
                parts[1].trim_start_matches("0x").trim_start_matches("0X"),
                16,
            ) else {
                continue;
            };
            if parts[2].parse::<u64>().is_err() {
                continue;
            }
            let name = parts[3];
            // Skip section headers (`.text`, `.rdata`) and object file rows (`o0.obj:(.text)`).
            if name.starts_with('.')
                || name.contains(':')
                || name.ends_with(".obj")
                || name.ends_with(".lib")
                || name.ends_with(".o")
            {
                continue;
            }
            let base = image_base.unwrap_or(0x0000_0001_4000_0000);
            let rva = if addr >= base { addr - base } else { addr };
            symbols.insert(name.to_owned(), rva);
        }
    }

    let image_base = image_base.unwrap_or(0x0000_0001_4000_0000);
    (!symbols.is_empty()).then_some(ParsedPeMap {
        image_base,
        symbols,
    })
}

/// Returns whether an untrusted recorded layout proves the exact current CGU
/// closure was linked into the verified executable.
pub fn layout_matches_cgus(layout_file: &Path, units: &[CodegenUnit]) -> bool {
    let Ok(bytes) = fs::read(layout_file) else {
        return false;
    };
    let Ok(layout) = serde_json::from_slice::<PeLayout>(&bytes) else {
        return false;
    };
    if layout.schema_version != PE_LAYOUT_SCHEMA || layout.cgu_hashes.len() != units.len() {
        return false;
    }
    units.iter().all(|unit| {
        layout
            .cgu_hashes
            .get(&unit.name)
            .is_some_and(|hash| hash == &unit.hash)
    })
}

/// Inspect a freshly linked PE32+ x86-64 executable and its `.map` file,
/// atomically recording its verified layout.
pub fn record_pe_layout(
    executable_path: &Path,
    cgu_objects: &[PathBuf],
    map_file: Option<&Path>,
    layout_file: &Path,
) -> Result<(), CliFailure> {
    let Some(map_path) = map_file.filter(|path| path.is_file()) else {
        return Ok(());
    };
    let Ok(map_text) = fs::read_to_string(map_path) else {
        return Ok(());
    };
    let Some(parsed_map) = parse_pe_map(&map_text) else {
        return Ok(());
    };

    let bytes = fs::read(executable_path).map_err(|error| {
        failure(
            "read linked PE for incremental layout",
            executable_path,
            error.to_string(),
        )
    })?;
    let file = match ObjectFile::parse(bytes.as_slice()) {
        Ok(file)
            if file.format() == object::BinaryFormat::Pe
                && file.architecture() == object::Architecture::X86_64 =>
        {
            file
        }
        _ => return Ok(()),
    };
    let Some(text) = file.section_by_name(".text") else {
        return Ok(());
    };
    let Some((text_file_offset, text_size)) = text.file_range() else {
        return Ok(());
    };
    let Some(text_rva) = text.address().checked_sub(parsed_map.image_base) else {
        return Ok(());
    };
    let Some(text_file_end) = text_file_offset.checked_add(text_size) else {
        return Ok(());
    };
    let Ok(binary_size) = u64::try_from(bytes.len()) else {
        return Ok(());
    };
    if text_file_end > binary_size {
        return Ok(());
    }

    let mut cgu_info = BTreeMap::new();
    for object_path in cgu_objects {
        let object_bytes = fs::read(object_path).map_err(|error| {
            failure(
                "read CGU object for PE layout",
                object_path,
                error.to_string(),
            )
        })?;
        let object = ObjectFile::parse(object_bytes.as_slice()).map_err(|error| {
            failure(
                "parse CGU object for PE layout",
                object_path,
                error.to_string(),
            )
        })?;
        if object.kind() != object::ObjectKind::Relocatable
            || object.architecture() != object::Architecture::X86_64
        {
            return Ok(());
        }
        let cgu_hash = cgu_hash_from_path(object_path).unwrap_or_default();
        let pdata_hash = section_hash(&object, ".pdata");
        let xdata_hash = section_hash(&object, ".xdata");
        let text_len = object
            .section_by_name(".text")
            .map(|section| section.size())
            .unwrap_or(0);
        let mut text_defs: Vec<(u64, String, bool, u64)> = object
            .symbols()
            .filter_map(|symbol| {
                if symbol.is_definition()
                    && symbol.kind() == SymbolKind::Text
                    && let Ok(name) = symbol.name()
                {
                    Some((
                        symbol.address(),
                        name.to_owned(),
                        symbol.is_global(),
                        symbol.size(),
                    ))
                } else {
                    None
                }
            })
            .collect();
        text_defs.sort_by_key(|(addr, _, _, _)| *addr);
        for (idx, (addr, name, is_global, explicit_size)) in text_defs.iter().enumerate() {
            if !is_global {
                continue;
            }
            let next_addr = text_defs
                .get(idx + 1)
                .map_or(text_len, |(next, _, _, _)| *next);
            let code_size = if *explicit_size > 0 {
                *explicit_size
            } else {
                next_addr.saturating_sub(*addr)
            };
            if code_size == 0 {
                continue;
            }
            cgu_info.insert(
                name.clone(),
                (
                    code_size,
                    cgu_hash.clone(),
                    pdata_hash.clone(),
                    xdata_hash.clone(),
                ),
            );
        }
    }

    let cgu_hashes = cgu_info
        .iter()
        .map(|(name, (_, hash, _, _))| (name.clone(), hash.clone()))
        .collect();
    let mut function_slots = BTreeMap::new();
    for (name, (code_size, cgu_hash, pdata_hash, xdata_hash)) in cgu_info {
        let Some(&rva) = parsed_map.symbols.get(&name) else {
            continue;
        };
        let Some(relative) = rva.checked_sub(text_rva) else {
            continue;
        };
        let Some(file_offset) = text_file_offset.checked_add(relative) else {
            continue;
        };
        let Some(slot_end) = file_offset.checked_add(code_size) else {
            continue;
        };
        if slot_end > text_file_end {
            continue;
        }
        function_slots.insert(
            name.clone(),
            PeSlot {
                symbol_name: name,
                rva,
                file_offset,
                code_size,
                capacity: code_size,
                cgu_hash,
                pdata_hash,
                xdata_hash,
            },
        );
    }

    let layout = PeLayout {
        schema_version: PE_LAYOUT_SCHEMA,
        binary_hash: blake3::hash(&bytes).to_hex().to_string(),
        binary_size,
        image_base: parsed_map.image_base,
        text_rva,
        text_file_offset,
        text_size,
        cgu_hashes,
        function_slots,
        global_symbols: parsed_map.symbols,
    };
    if let Some(parent) = layout_file.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            failure(
                "create PE incremental layout directory",
                parent,
                error.to_string(),
            )
        })?;
    }
    let mut encoded = serde_json::to_vec_pretty(&layout).map_err(|error| {
        failure(
            "serialize PE incremental layout",
            layout_file,
            error.to_string(),
        )
    })?;
    encoded.push(b'\n');
    artifact::replace_derived(layout_file, &encoded)
}

/// Attempt conservative in-place patching of whole function slots in a staged
/// PE32+ x86-64 executable.
///
/// Returns `Ok(None)` whenever any safety or determinism precondition is not
/// met (including `.pdata`/`.xdata` changes or new `ADDR64` relocations).
pub fn try_patch_pe_in_place(
    executable_path: &Path,
    layout_file: &Path,
    current_cgus: &[CodegenUnit],
    recompiled_cgus: &[(&CodegenUnit, &[u8])],
    trusted_digest: Option<&str>,
) -> Result<Option<String>, CliFailure> {
    if recompiled_cgus.is_empty() || !layout_file.is_file() {
        return Ok(None);
    }
    let layout_bytes = match fs::read(layout_file) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let mut layout = match serde_json::from_slice::<PeLayout>(&layout_bytes) {
        Ok(layout) if layout.schema_version == PE_LAYOUT_SCHEMA => layout,
        _ => return Ok(None),
    };
    let recompiled_names: BTreeSet<_> = recompiled_cgus
        .iter()
        .map(|(unit, _)| unit.name.as_str())
        .collect();
    if layout.cgu_hashes.len() != current_cgus.len()
        || !current_cgus.iter().all(|unit| {
            layout.cgu_hashes.get(&unit.name).is_some_and(|old_hash| {
                recompiled_names.contains(unit.name.as_str()) || old_hash == &unit.hash
            })
        })
    {
        trace!("[in-process-pe] linked CGU closure changed");
        return Ok(None);
    }

    let mut executable = match fs::read(executable_path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let Ok(binary_size) = u64::try_from(executable.len()) else {
        return Ok(None);
    };
    if binary_size != layout.binary_size || binary_size == 0 {
        trace!("[in-process-pe] executable size changed");
        return Ok(None);
    }
    let trusted = trusted_digest.is_some_and(|digest| digest == layout.binary_hash);
    if !trusted && blake3::hash(&executable).to_hex().as_str() != layout.binary_hash {
        trace!("[in-process-pe] executable digest changed");
        return Ok(None);
    }

    let Some(prepared) = prepare_patches(&executable, &layout, recompiled_cgus)? else {
        return Ok(None);
    };

    for patch in &prepared {
        let Some(end) = patch.file_offset.checked_add(patch.bytes.len()) else {
            return Ok(None);
        };
        let Some(slot) = executable.get_mut(patch.file_offset..end) else {
            return Ok(None);
        };
        slot.copy_from_slice(&patch.bytes);
    }

    refresh_pe_checksum_if_present(&mut executable);

    let new_digest = blake3::hash(&executable).to_hex().to_string();
    fs::write(executable_path, &executable).map_err(|error| {
        failure(
            "write patched PE staging artifact",
            executable_path,
            error.to_string(),
        )
    })?;

    for patch in prepared {
        layout
            .cgu_hashes
            .insert(patch.name.clone(), patch.hash.clone());
        if let Some(slot) = layout.function_slots.get_mut(&patch.name) {
            slot.cgu_hash = patch.hash;
        }
    }
    layout.binary_hash.clone_from(&new_digest);
    let mut encoded = serde_json::to_vec_pretty(&layout).map_err(|error| {
        failure(
            "serialize patched PE layout",
            layout_file,
            error.to_string(),
        )
    })?;
    encoded.push(b'\n');
    artifact::replace_derived(layout_file, &encoded)?;
    Ok(Some(new_digest))
}

fn prepare_patches(
    executable: &[u8],
    layout: &PeLayout,
    recompiled_cgus: &[(&CodegenUnit, &[u8])],
) -> Result<Option<Vec<PreparedPatch>>, CliFailure> {
    let Ok(binary_size) = u64::try_from(executable.len()) else {
        return Ok(None);
    };
    let old_pe = match ObjectFile::parse(executable) {
        Ok(file)
            if file.format() == object::BinaryFormat::Pe
                && file.architecture() == object::Architecture::X86_64 =>
        {
            file
        }
        _ => return Ok(None),
    };
    let Some(text) = old_pe.section_by_name(".text") else {
        return Ok(None);
    };
    let Some((text_offset, text_size)) = text.file_range() else {
        return Ok(None);
    };
    let Some(text_rva) = text.address().checked_sub(layout.image_base) else {
        return Ok(None);
    };
    if text_rva != layout.text_rva
        || text_offset != layout.text_file_offset
        || text_size != layout.text_size
    {
        return Ok(None);
    }
    let Some(text_end) = text_offset.checked_add(text_size) else {
        return Ok(None);
    };
    if text_end > binary_size {
        return Ok(None);
    }

    let mut prepared = Vec::with_capacity(recompiled_cgus.len());
    for (unit, object_bytes) in recompiled_cgus {
        let Some(slot) = layout.function_slots.get(&unit.name) else {
            return Ok(None);
        };
        if slot.symbol_name != unit.name || slot.capacity != slot.code_size {
            return Ok(None);
        }
        let object = match ObjectFile::parse(*object_bytes) {
            Ok(object)
                if object.kind() == object::ObjectKind::Relocatable
                    && object.format() == object::BinaryFormat::Coff
                    && object.architecture() == object::Architecture::X86_64 =>
            {
                object
            }
            _ => return Ok(None),
        };
        if section_hash(&object, ".pdata") != slot.pdata_hash
            || section_hash(&object, ".xdata") != slot.xdata_hash
        {
            trace!("[in-process-pe] unwind tables changed for `{}`", unit.name);
            return Ok(None);
        }
        let Some(obj_text) = object.section_by_name(".text") else {
            return Ok(None);
        };
        // Reject CGUs that carry extra non-unwind data sections, since patching
        // only overwrites the function's `.text` slot.
        for section in object.sections() {
            let Ok(name) = section.name() else {
                return Ok(None);
            };
            if name != ".text"
                && name != ".pdata"
                && name != ".xdata"
                && !name.starts_with(".drectve")
                && section.size() > 0
            {
                trace!("[in-process-pe] extra section `{name}` in `{}`", unit.name);
                return Ok(None);
            }
        }
        let Ok(raw_code) = obj_text.data() else {
            return Ok(None);
        };
        let Ok(code_len) = u64::try_from(raw_code.len()) else {
            return Ok(None);
        };
        if code_len != slot.capacity {
            return Ok(None);
        }

        let mut patched = raw_code.to_vec();
        for (reloc_offset, reloc) in obj_text.relocations() {
            let RelocationFlags::Coff { typ } = reloc.flags() else {
                return Ok(None);
            };
            let typ = typ.0;
            if typ == IMAGE_REL_AMD64_ADDR64 {
                trace!(
                    "[in-process-pe] refusing ADDR64 relocation in `{}` without .reloc update",
                    unit.name
                );
                return Ok(None);
            }
            let RelocationTarget::Symbol(sym_index) = reloc.target() else {
                return Ok(None);
            };
            let Ok(sym) = object.symbol_by_index(sym_index) else {
                return Ok(None);
            };
            let Ok(sym_name) = sym.name() else {
                return Ok(None);
            };
            let Some(&target_rva) = layout.global_symbols.get(sym_name) else {
                return Ok(None);
            };
            let Some(place_rva) = slot.rva.checked_add(reloc_offset) else {
                return Ok(None);
            };
            let Ok(offset_usize) = usize::try_from(reloc_offset) else {
                return Ok(None);
            };
            if !apply_coff_x64_relocation(
                &mut patched,
                offset_usize,
                typ,
                place_rva,
                target_rva,
                reloc.addend(),
            ) {
                return Ok(None);
            }
        }

        let Ok(file_offset) = usize::try_from(slot.file_offset) else {
            return Ok(None);
        };
        prepared.push(PreparedPatch {
            file_offset,
            name: unit.name.clone(),
            hash: unit.hash.clone(),
            bytes: patched,
        });
    }
    Ok(Some(prepared))
}

/// Applies a single COFF x86-64 PC-relative relocation (`REL32`..`REL32_5`).
/// Explicitly rejects `ADDR64` and any other absolute or unsupported relocation.
fn apply_coff_x64_relocation(
    code: &mut [u8],
    offset: usize,
    typ: u16,
    place_rva: u64,
    target_rva: u64,
    addend: i64,
) -> bool {
    let extra_disp: i128 = match typ {
        IMAGE_REL_AMD64_REL32 => 4,
        IMAGE_REL_AMD64_REL32_1 => 5,
        IMAGE_REL_AMD64_REL32_2 => 6,
        IMAGE_REL_AMD64_REL32_3 => 7,
        IMAGE_REL_AMD64_REL32_4 => 8,
        IMAGE_REL_AMD64_REL32_5 => 9,
        _ => return false,
    };
    let Some(end) = offset.checked_add(4) else {
        return false;
    };
    let Some(slot) = code.get_mut(offset..end) else {
        return false;
    };
    // COFF stores any implicit addend inside the 32-bit field itself.
    let existing = i32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]) as i128;
    let value =
        (target_rva as i128) + (addend as i128) + existing - ((place_rva as i128) + extra_disp);
    let Ok(encoded) = i32::try_from(value) else {
        return false;
    };
    slot.copy_from_slice(&encoded.to_le_bytes());
    true
}

/// Zeros input-derived `/Brepro` `TimeDateStamp` fields in a freshly linked
/// patchable PE32+ executable (`COFF.TimeDateStamp` and every
/// `IMAGE_DEBUG_DIRECTORY.TimeDateStamp`), analogous to `-Wl,--build-id=none`
/// on Linux ELF. This ensures an in-place patched PE and a clean build of the
/// same edited source are byte-for-byte identical.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn normalize_patchable_pe_timestamps(executable_path: &Path) -> Result<(), CliFailure> {
    let mut bytes = fs::read(executable_path).map_err(|error| {
        failure(
            "read PE artifact to normalize timestamps",
            executable_path,
            error.to_string(),
        )
    })?;
    if zero_pe_timestamps(&mut bytes) {
        fs::write(executable_path, &bytes).map_err(|error| {
            failure(
                "write normalized PE artifact",
                executable_path,
                error.to_string(),
            )
        })?;
    }
    Ok(())
}

/// Zeros `COFF.TimeDateStamp` and `IMAGE_DEBUG_DIRECTORY.TimeDateStamp` entries
/// in-place inside a PE32+ buffer, refreshing `OptionalHeader.CheckSum` if
/// non-zero. Returns `true` if any byte was modified.
fn zero_pe_timestamps(bytes: &mut [u8]) -> bool {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return false;
    }
    let pe_off = u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    // PE signature (4) + COFF header (20) + PE32+ Optional Header fixed fields (112)
    // + at least 7 DataDirectory entries (7 * 8 = 56) for IMAGE_DIRECTORY_ENTRY_DEBUG (index 6).
    let Some(coff_off) = pe_off.checked_add(4) else {
        return false;
    };
    let Some(opt_off) = coff_off.checked_add(20) else {
        return false;
    };
    if opt_off + 2 > bytes.len() || &bytes[pe_off..pe_off + 4] != b"PE\0\0" {
        return false;
    }
    let num_sections = u16::from_le_bytes([bytes[coff_off + 2], bytes[coff_off + 3]]) as usize;
    let opt_size = u16::from_le_bytes([bytes[coff_off + 16], bytes[coff_off + 17]]) as usize;
    let opt_magic = u16::from_le_bytes([bytes[opt_off], bytes[opt_off + 1]]);
    if opt_magic != 0x020B {
        // Only PE32+ (x86-64).
        return false;
    }

    let mut changed = false;
    // 1. COFF FileHeader.TimeDateStamp at `coff_off + 4..coff_off + 8`.
    if bytes[coff_off + 4..coff_off + 8] != [0, 0, 0, 0] {
        bytes[coff_off + 4..coff_off + 8].fill(0);
        changed = true;
    }

    // 2. IMAGE_DIRECTORY_ENTRY_DEBUG (index 6) in PE32+ DataDirectory
    // starts at `opt_off + 112 + 6 * 8 = opt_off + 160`.
    if opt_size >= 168 && opt_off + 168 <= bytes.len() {
        let debug_rva = u32::from_le_bytes([
            bytes[opt_off + 160],
            bytes[opt_off + 161],
            bytes[opt_off + 162],
            bytes[opt_off + 163],
        ]) as u64;
        let debug_size = u32::from_le_bytes([
            bytes[opt_off + 164],
            bytes[opt_off + 165],
            bytes[opt_off + 166],
            bytes[opt_off + 167],
        ]) as usize;
        if debug_rva != 0 && debug_size >= 28 {
            let sec_table_off = opt_off + opt_size;
            if let Some(debug_file_off) =
                pe_rva_to_file_offset(bytes, sec_table_off, num_sections, debug_rva)
            {
                let entries = debug_size / 28;
                for idx in 0..entries {
                    let entry_off = debug_file_off + idx * 28;
                    if entry_off + 28 > bytes.len() {
                        break;
                    }
                    // IMAGE_DEBUG_DIRECTORY.TimeDateStamp is at offset +4..+8.
                    if bytes[entry_off + 4..entry_off + 8] != [0, 0, 0, 0] {
                        bytes[entry_off + 4..entry_off + 8].fill(0);
                        changed = true;
                    }
                }
            }
        }
    }

    if changed {
        refresh_pe_checksum_if_present(bytes);
    }
    changed
}

fn pe_rva_to_file_offset(
    bytes: &[u8],
    sec_table_off: usize,
    num_sections: usize,
    rva: u64,
) -> Option<usize> {
    for i in 0..num_sections {
        let off = sec_table_off.checked_add(i * 40)?;
        if off + 40 > bytes.len() {
            return None;
        }
        let virt_size = u32::from_le_bytes([
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]) as u64;
        let virt_addr = u32::from_le_bytes([
            bytes[off + 12],
            bytes[off + 13],
            bytes[off + 14],
            bytes[off + 15],
        ]) as u64;
        let raw_size = u32::from_le_bytes([
            bytes[off + 16],
            bytes[off + 17],
            bytes[off + 18],
            bytes[off + 19],
        ]) as u64;
        let raw_ptr = u32::from_le_bytes([
            bytes[off + 20],
            bytes[off + 21],
            bytes[off + 22],
            bytes[off + 23],
        ]) as u64;
        let span = virt_size.max(raw_size);
        if rva >= virt_addr && rva < virt_addr.saturating_add(span) {
            let delta = rva - virt_addr;
            if delta < raw_size {
                return usize::try_from(raw_ptr.checked_add(delta)?).ok();
            }
        }
    }
    None
}

/// Recomputes the PE Optional Header `CheckSum` field if it was non-zero.
fn refresh_pe_checksum_if_present(bytes: &mut [u8]) {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return;
    }
    let pe_off = u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    let checksum_off = match pe_off.checked_add(4 + 20 + 64) {
        Some(off) if off + 4 <= bytes.len() => off,
        _ => return,
    };
    if &bytes[pe_off..pe_off + 4] != b"PE\0\0" {
        return;
    }
    let old = u32::from_le_bytes([
        bytes[checksum_off],
        bytes[checksum_off + 1],
        bytes[checksum_off + 2],
        bytes[checksum_off + 3],
    ]);
    if old == 0 {
        return;
    }
    bytes[checksum_off..checksum_off + 4].fill(0);
    let mut sum: u64 = 0;
    let mut chunks = bytes.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u64::from(u16::from_le_bytes([chunk[0], chunk[1]]));
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    if let Some(&last) = chunks.remainder().first() {
        sum += u64::from(last);
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum = (sum & 0xFFFF) + (sum >> 16);
    let checksum = (sum as u32).wrapping_add(bytes.len() as u32);
    bytes[checksum_off..checksum_off + 4].copy_from_slice(&checksum.to_le_bytes());
}

fn section_hash(object: &ObjectFile<'_>, name: &str) -> Option<String> {
    let section = object.section_by_name(name)?;
    let data = section.data().ok()?;
    (!data.is_empty()).then(|| blake3::hash(data).to_hex().to_string())
}

fn cgu_hash_from_path(object_path: &Path) -> Option<String> {
    let stem = object_path.file_stem()?.to_str()?;
    let (_, hash) = stem.rsplit_once('-')?;
    (hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| hash.to_owned())
}

fn failure(operation: &'static str, path: &Path, detail: String) -> CliFailure {
    CliFailure::operational(operation, Some(path.to_path_buf()), detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pe_map_handles_link_exe_and_lld_link_outputs() {
        let link_exe_map = "\
 app

 Timestamp is 00000000 (Thu Jan  1 00:00:00 1970)

 Preferred load address is 0000000140000000

 Start         Length     Name                   Class
 0001:00000000 00002000H .text                   CODE

  Address         Publics by Value              Rva+Base               Lib:Object

 0001:00000010       main                       0000000140001010 f   o0.obj
 0001:00000080       app_lib_grow               0000000140001080 f   o1.obj
 0002:00000000       __imp_ExitProcess          0000000140004000     kernel32:KERNEL32.dll

 entry point at        0001:00000200
";
        let parsed = parse_pe_map(link_exe_map).expect("parse link.exe map");
        assert_eq!(parsed.image_base, 0x0000_0001_4000_0000);
        assert_eq!(parsed.symbols.get("main"), Some(&0x1010));
        assert_eq!(parsed.symbols.get("app_lib_grow"), Some(&0x1080));
        assert_eq!(parsed.symbols.get("__imp_ExitProcess"), Some(&0x4000));

        let lld_link_map = "\
Address  Size     Align Out     In      Symbol
00001000 00000100  4096 .text
00001000 00000040    16         o0.obj:(.text)
00001000 00000040    16                 main
00001040 00000030    16         o2.obj:(.text)
00001040 00000030    16                 app_lib_after
00004000 00000008     8                 __imp_ExitProcess
";
        let parsed_lld = parse_pe_map(lld_link_map).expect("parse lld-link map");
        assert_eq!(parsed_lld.symbols.get("main"), Some(&0x1000));
        assert_eq!(parsed_lld.symbols.get("app_lib_after"), Some(&0x1040));
        assert_eq!(parsed_lld.symbols.get("__imp_ExitProcess"), Some(&0x4000));
        assert!(!parsed_lld.symbols.contains_key(".text"));
    }

    #[test]
    fn coff_x64_rel32_and_rel32_n_compute_pc_relative_displacement() {
        // `call rel32`: E8 00 00 00 00 at offset 0 (reloc at offset 1)
        let mut code = vec![0xE8, 0, 0, 0, 0];
        assert!(apply_coff_x64_relocation(
            &mut code,
            1,
            IMAGE_REL_AMD64_REL32,
            0x1001,
            0x1105,
            0,
        ));
        let disp = i32::from_le_bytes(code[1..5].try_into().unwrap());
        // target (0x1105) - (place (0x1001) + 4) = 0x100
        assert_eq!(disp, 0x100);

        // REL32_1 accounts for 1 trailing immediate byte (place + 5).
        let mut mov = vec![0xC6, 0x05, 0, 0, 0, 0, 0x7F];
        assert!(apply_coff_x64_relocation(
            &mut mov,
            2,
            IMAGE_REL_AMD64_REL32_1,
            0x2002,
            0x3007,
            0,
        ));
        let disp = i32::from_le_bytes(mov[2..6].try_into().unwrap());
        assert_eq!(disp, 0x1000);
    }

    #[test]
    fn coff_x64_refuses_addr64_relocation() {
        let mut code = vec![0u8; 8];
        assert!(!apply_coff_x64_relocation(
            &mut code,
            0,
            IMAGE_REL_AMD64_ADDR64,
            0x1000,
            0x2000,
            0,
        ));
    }

    #[test]
    fn zero_pe_timestamps_clears_coff_and_debug_directory_stamps() {
        // Minimal synthetic PE32+ image with 1 section (`.rdata` at RVA 0x2000,
        // raw offset 0x200) holding a 28-byte IMAGE_DEBUG_DIRECTORY entry.
        let mut pe = vec![0u8; 0x400];
        pe[0..2].copy_from_slice(b"MZ");
        let pe_off = 0x80usize;
        pe[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
        pe[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");

        let coff_off = pe_off + 4;
        pe[coff_off + 2..coff_off + 4].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
        pe[coff_off + 4..coff_off + 8].copy_from_slice(&0x89A7_F639u32.to_le_bytes()); // TimeDateStamp
        let opt_size = 240u16;
        pe[coff_off + 16..coff_off + 18].copy_from_slice(&opt_size.to_le_bytes());

        let opt_off = coff_off + 20;
        pe[opt_off..opt_off + 2].copy_from_slice(&0x020Bu16.to_le_bytes()); // PE32+
        // DataDirectory[6] (Debug) at opt_off + 160
        pe[opt_off + 160..opt_off + 164].copy_from_slice(&0x2000u32.to_le_bytes());
        pe[opt_off + 164..opt_off + 168].copy_from_slice(&28u32.to_le_bytes());

        // Section 0 header at opt_off + 240
        let sec_off = opt_off + usize::from(opt_size);
        pe[sec_off + 8..sec_off + 12].copy_from_slice(&0x100u32.to_le_bytes()); // VirtualSize
        pe[sec_off + 12..sec_off + 16].copy_from_slice(&0x2000u32.to_le_bytes()); // VirtualAddress
        pe[sec_off + 16..sec_off + 20].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfRawData
        pe[sec_off + 20..sec_off + 24].copy_from_slice(&0x200u32.to_le_bytes()); // PointerToRawData

        // IMAGE_DEBUG_DIRECTORY at raw offset 0x200, TimeDateStamp at +4
        pe[0x204..0x208].copy_from_slice(&0x89A7_F639u32.to_le_bytes());

        assert!(zero_pe_timestamps(&mut pe));
        assert_eq!(&pe[coff_off + 4..coff_off + 8], &[0, 0, 0, 0]);
        assert_eq!(&pe[0x204..0x208], &[0, 0, 0, 0]);
        assert!(!zero_pe_timestamps(&mut pe));
    }
}
