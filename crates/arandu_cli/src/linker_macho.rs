//! Conservative in-process Mach-O arm64 patching for incremental development (PLAT.2).
//!
//! The persisted layout is untrusted. Patching is attempted only when the old
//! executable digest, `__TEXT,__text` geometry, function slot capacity,
//! `__LD,__compact_unwind` digest, all arm64 relocations and the ad-hoc
//! `LC_CODE_SIGNATURE` structure can be proven safe. Every unsupported case
//! returns `Ok(None)` so the caller falls back to a deterministic full link.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use arandu_backend_cranelift::CodegenUnit;
use arandu_backend_cranelift::object::{
    self, File as ObjectFile, Object, ObjectSection, ObjectSymbol, RelocationFlags,
    RelocationTarget, SymbolKind,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::trace;

use crate::artifact;
use crate::cli_error::CliFailure;

const MACHO_LAYOUT_SCHEMA: u32 = 1;

// Mach-O header & load command constants (64-bit little-endian).
const MH_MAGIC_64: u32 = 0xFEED_FACF;
const LC_SYMTAB: u32 = 0x0000_0002;
const LC_DYSYMTAB: u32 = 0x0000_000B;
const LC_SEGMENT_64: u32 = 0x0000_0019;
const LC_UUID: u32 = 0x0000_001B;
const LC_CODE_SIGNATURE: u32 = 0x0000_001D;

/// Non-zero RFC 4122 v5 UUID stamped into patchable dev Mach-O binaries so
/// `dyld` (which rejects missing or all-zero `LC_UUID` on macOS 15+/26) accepts
/// the executable while clean builds and in-place patched builds remain
/// byte-for-byte identical.
const PATCHABLE_MACHO_UUID: [u8; 16] = [
    0xA5, 0xA1, 0xD0, 0x03, 0x01, 0x4D, 0x5A, 0x43, 0x8F, 0x68, 0x6F, 0x50, 0x61, 0x74, 0x63, 0x68,
];

// Mach-O section types (lowest 8 bits of `section_64.flags`).
const S_NON_LAZY_SYMBOL_POINTERS: u32 = 0x06;
const S_LAZY_SYMBOL_POINTERS: u32 = 0x07;
const S_SYMBOL_STUBS: u32 = 0x08;
const INDIRECT_SYMBOL_LOCAL: u32 = 0x8000_0000;
const INDIRECT_SYMBOL_ABS: u32 = 0x4000_0000;

// Apple Code Signing SuperBlob / CodeDirectory constants (big-endian on disk).
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xFADE_0CC0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xFADE_0C02;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CSSLOT_ALTERNATE_CODEDIRECTORIES: u32 = 0x0000_1000;
const CSSLOT_ALTERNATE_CODEDIRECTORIES_LIMIT: u32 = 0x0000_1005;
const CSSLOT_SIGNATURESLOT: u32 = 0x0001_0000;
const CS_ADHOC: u32 = 0x0000_0002;
const CS_HASHTYPE_SHA256: u8 = 2;

// Mach-O arm64 relocation types (`<mach-o/arm64/reloc.h>`).
const ARM64_RELOC_BRANCH26: u8 = 2;
const ARM64_RELOC_PAGE21: u8 = 3;
const ARM64_RELOC_PAGEOFF12: u8 = 4;
const ARM64_RELOC_GOT_LOAD_PAGE21: u8 = 5;
const ARM64_RELOC_GOT_LOAD_PAGEOFF12: u8 = 6;

struct PreparedPatch {
    file_offset: usize,
    name: String,
    hash: String,
    bytes: Vec<u8>,
}

/// Verified symbol and slot locations inside a linked Mach-O arm64 executable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachoLayout {
    pub schema_version: u32,
    pub binary_hash: String,
    pub binary_size: u64,
    pub text_vmaddr: u64,
    pub text_file_offset: u64,
    pub text_size: u64,
    pub cgu_hashes: BTreeMap<String, String>,
    pub function_slots: BTreeMap<String, MachoSlot>,
    /// Global symbols, stubs (`__stubs`) and GOT entries (`__got`) keyed by
    /// canonical symbol name (without Mach-O leading underscore).
    pub global_symbols: BTreeMap<String, u64>,
    /// GOT slot virtual addresses keyed by target symbol name (for
    /// `ARM64_RELOC_GOT_LOAD_PAGE21` / `PAGEOFF12`).
    #[serde(default)]
    pub got_symbols: BTreeMap<String, u64>,
}

/// Exact code slot for one function inside `__TEXT,__text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachoSlot {
    pub symbol_name: String,
    pub vaddr: u64,
    pub file_offset: u64,
    pub code_size: u64,
    pub capacity: u64,
    pub cgu_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unwind_info_hash: Option<String>,
}

/// Returns whether an untrusted recorded layout proves the exact current CGU
/// closure was linked into the verified executable.
pub fn layout_matches_cgus(layout_file: &Path, units: &[CodegenUnit]) -> bool {
    let Ok(bytes) = fs::read(layout_file) else {
        return false;
    };
    let Ok(layout) = serde_json::from_slice::<MachoLayout>(&bytes) else {
        return false;
    };
    if layout.schema_version != MACHO_LAYOUT_SCHEMA || layout.cgu_hashes.len() != units.len() {
        return false;
    }
    units.iter().all(|unit| {
        layout
            .cgu_hashes
            .get(&unit.name)
            .is_some_and(|hash| hash == &unit.hash)
    })
}

/// Inspect a freshly linked Mach-O arm64 executable and atomically record its
/// verified layout.
pub fn record_macho_layout(
    executable_path: &Path,
    cgu_objects: &[PathBuf],
    layout_file: &Path,
) -> Result<(), CliFailure> {
    let bytes = fs::read(executable_path).map_err(|error| {
        failure(
            "read linked Mach-O for incremental layout",
            executable_path,
            error.to_string(),
        )
    })?;
    let file = match ObjectFile::parse(bytes.as_slice()) {
        Ok(file)
            if file.format() == object::BinaryFormat::MachO
                && file.architecture() == object::Architecture::Aarch64 =>
        {
            file
        }
        _ => return Ok(()),
    };
    let Some(text) = file.section_by_name("__text") else {
        return Ok(());
    };
    let Some((text_file_offset, text_size)) = text.file_range() else {
        return Ok(());
    };
    let text_vmaddr = text.address();
    let Some(text_file_end) = text_file_offset.checked_add(text_size) else {
        return Ok(());
    };
    let Ok(binary_size) = u64::try_from(bytes.len()) else {
        return Ok(());
    };
    if text_file_end > binary_size {
        return Ok(());
    }

    let mut global_symbols = BTreeMap::new();
    for symbol in file.symbols() {
        if symbol.is_definition()
            && let Ok(name) = symbol.name()
            && !name.is_empty()
        {
            let canonical = strip_macho_underscore(name);
            global_symbols.insert(canonical.to_owned(), symbol.address());
        }
    }

    // Resolve external `__TEXT,__stubs` (for `BRANCH26` calls to dylibs/libc)
    // and `__DATA_CONST,__got` / `__la_symbol_ptr` (for `GOT_LOAD_*`) via
    // `LC_DYSYMTAB` + `LC_SYMTAB`.
    let (stub_symbols, got_symbols) = extract_indirect_stubs_and_got(&bytes);
    for (name, addr) in stub_symbols {
        global_symbols.entry(name).or_insert(addr);
    }

    // Collect CGU function definitions, sizes and compact unwind hashes.
    let mut cgu_info = BTreeMap::new();
    for object_path in cgu_objects {
        let object_bytes = fs::read(object_path).map_err(|error| {
            failure(
                "read CGU object for Mach-O layout",
                object_path,
                error.to_string(),
            )
        })?;
        let object = ObjectFile::parse(object_bytes.as_slice()).map_err(|error| {
            failure(
                "parse CGU object for Mach-O layout",
                object_path,
                error.to_string(),
            )
        })?;
        if object.kind() != object::ObjectKind::Relocatable
            || object.architecture() != object::Architecture::Aarch64
        {
            return Ok(());
        }
        let cgu_hash = cgu_hash_from_path(object_path).unwrap_or_default();
        let unwind_hash = compact_unwind_hash(&object);
        let text_len = object
            .section_by_name("__text")
            .map(|section| section.size())
            .unwrap_or(0);
        // Compute exact per-symbol code sizes from sorted `__text` definitions
        // (Mach-O `nlist_64` carries no explicit size field, so if a CGU also
        // defines a local drop shim, `text_len - addr` would overestimate).
        let mut text_defs: Vec<(u64, String, bool, u64)> = object
            .symbols()
            .filter_map(|symbol| {
                if symbol.is_definition()
                    && symbol.kind() == SymbolKind::Text
                    && let Ok(name) = symbol.name()
                {
                    Some((
                        symbol.address(),
                        strip_macho_underscore(name).to_owned(),
                        symbol.is_global(),
                        symbol.size(),
                    ))
                } else {
                    None
                }
            })
            .collect();
        text_defs.sort_by_key(|(addr, _, _, _)| *addr);
        for (idx, (addr, canonical, is_global, explicit_size)) in text_defs.iter().enumerate() {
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
            if code_size == 0 || code_size % 4 != 0 {
                continue;
            }
            cgu_info.insert(
                canonical.clone(),
                (code_size, cgu_hash.clone(), unwind_hash.clone()),
            );
        }
    }

    let cgu_hashes = cgu_info
        .iter()
        .map(|(name, (_, hash, _))| (name.clone(), hash.clone()))
        .collect();
    let mut function_slots = BTreeMap::new();
    for (name, (code_size, cgu_hash, unwind_info_hash)) in cgu_info {
        let Some(&vaddr) = global_symbols.get(&name) else {
            continue;
        };
        let Some(relative) = vaddr.checked_sub(text_vmaddr) else {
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
            MachoSlot {
                symbol_name: name,
                vaddr,
                file_offset,
                code_size,
                capacity: code_size,
                cgu_hash,
                unwind_info_hash,
            },
        );
    }

    let layout = MachoLayout {
        schema_version: MACHO_LAYOUT_SCHEMA,
        binary_hash: blake3::hash(&bytes).to_hex().to_string(),
        binary_size,
        text_vmaddr,
        text_file_offset,
        text_size,
        cgu_hashes,
        function_slots,
        global_symbols,
        got_symbols,
    };
    if let Some(parent) = layout_file.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            failure(
                "create Mach-O incremental layout directory",
                parent,
                error.to_string(),
            )
        })?;
    }
    let mut encoded = serde_json::to_vec_pretty(&layout).map_err(|error| {
        failure(
            "serialize Mach-O incremental layout",
            layout_file,
            error.to_string(),
        )
    })?;
    encoded.push(b'\n');
    artifact::replace_derived(layout_file, &encoded)
}

/// Attempt conservative in-place patching of whole function slots in a staged
/// Mach-O arm64 executable, updating affected ad-hoc `LC_CODE_SIGNATURE`
/// SHA-256 page hashes in process.
///
/// Returns `Ok(None)` whenever any safety or determinism precondition is not
/// met so the caller falls back to a deterministic full link.
pub fn try_patch_macho_in_place(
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
    let mut layout = match serde_json::from_slice::<MachoLayout>(&layout_bytes) {
        Ok(layout) if layout.schema_version == MACHO_LAYOUT_SCHEMA => layout,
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
        trace!("[in-process-macho] linked CGU closure changed");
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
        trace!("[in-process-macho] executable size changed");
        return Ok(None);
    }
    let trusted = trusted_digest.is_some_and(|digest| digest == layout.binary_hash);
    if !trusted && blake3::hash(&executable).to_hex().as_str() != layout.binary_hash {
        trace!("[in-process-macho] executable digest changed");
        return Ok(None);
    }

    let Some(prepared) = prepare_patches(&executable, &layout, recompiled_cgus)? else {
        return Ok(None);
    };

    let mut dirty_ranges = Vec::with_capacity(prepared.len());
    for patch in &prepared {
        let Some(end) = patch.file_offset.checked_add(patch.bytes.len()) else {
            return Ok(None);
        };
        let Some(slot) = executable.get_mut(patch.file_offset..end) else {
            return Ok(None);
        };
        slot.copy_from_slice(&patch.bytes);
        dirty_ranges.push((patch.file_offset, end));
    }

    // Refresh ad-hoc `LC_CODE_SIGNATURE` page hashes in-process. If the binary
    // has a non-ad-hoc signature or an unexpected code directory layout, fail
    // closed and fall back to a full link.
    if !refresh_adhoc_code_signature(&mut executable, &dirty_ranges) {
        trace!("[in-process-macho] code signature refresh declined; falling back");
        return Ok(None);
    }

    let new_digest = blake3::hash(&executable).to_hex().to_string();
    fs::write(executable_path, &executable).map_err(|error| {
        failure(
            "write patched Mach-O staging artifact",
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
            "serialize patched Mach-O layout",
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
    layout: &MachoLayout,
    recompiled_cgus: &[(&CodegenUnit, &[u8])],
) -> Result<Option<Vec<PreparedPatch>>, CliFailure> {
    let Ok(binary_size) = u64::try_from(executable.len()) else {
        return Ok(None);
    };
    let old_macho = match ObjectFile::parse(executable) {
        Ok(file)
            if file.format() == object::BinaryFormat::MachO
                && file.architecture() == object::Architecture::Aarch64 =>
        {
            file
        }
        _ => return Ok(None),
    };
    let Some(text) = old_macho.section_by_name("__text") else {
        return Ok(None);
    };
    let Some((text_offset, text_size)) = text.file_range() else {
        return Ok(None);
    };
    if text.address() != layout.text_vmaddr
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
                    && object.format() == object::BinaryFormat::MachO
                    && object.architecture() == object::Architecture::Aarch64 =>
            {
                object
            }
            _ => return Ok(None),
        };
        if compact_unwind_hash(&object) != slot.unwind_info_hash {
            trace!(
                "[in-process-macho] compact unwind changed for `{}`",
                unit.name
            );
            return Ok(None);
        }
        let Some(obj_text) = object.section_by_name("__text") else {
            return Ok(None);
        };
        // Reject CGUs that introduced extra data/cstring/rodata sections, since
        // patching only overwrites the function's `__text` slot.
        for section in object.sections() {
            let Ok(name) = section.name() else {
                return Ok(None);
            };
            if name != "__text" && name != "__compact_unwind" && section.size() > 0 {
                trace!(
                    "[in-process-macho] extra section `{name}` in `{}`",
                    unit.name
                );
                return Ok(None);
            }
        }
        let Ok(raw_code) = obj_text.data() else {
            return Ok(None);
        };
        let Ok(code_len) = u64::try_from(raw_code.len()) else {
            return Ok(None);
        };
        if code_len != slot.capacity || code_len % 4 != 0 {
            return Ok(None);
        }

        let mut patched = raw_code.to_vec();
        for (reloc_offset, reloc) in obj_text.relocations() {
            let RelocationFlags::MachO {
                r_type,
                r_pcrel: _,
                r_length,
            } = reloc.flags()
            else {
                return Ok(None);
            };
            let r_type = r_type.0;
            if r_length != 2 {
                // Only 32-bit arm64 instruction relocations are supported.
                return Ok(None);
            }
            let RelocationTarget::Symbol(sym_index) = reloc.target() else {
                return Ok(None);
            };
            let Ok(sym) = object.symbol_by_index(sym_index) else {
                return Ok(None);
            };
            let Ok(raw_name) = sym.name() else {
                return Ok(None);
            };
            let target_name = strip_macho_underscore(raw_name);
            let target_addr = match r_type {
                ARM64_RELOC_GOT_LOAD_PAGE21 | ARM64_RELOC_GOT_LOAD_PAGEOFF12 => {
                    let Some(&addr) = layout.got_symbols.get(target_name) else {
                        return Ok(None);
                    };
                    addr
                }
                ARM64_RELOC_BRANCH26 | ARM64_RELOC_PAGE21 | ARM64_RELOC_PAGEOFF12 => {
                    let Some(&addr) = layout.global_symbols.get(target_name) else {
                        return Ok(None);
                    };
                    addr
                }
                _ => return Ok(None),
            };
            let place_vaddr = match slot.vaddr.checked_add(reloc_offset) {
                Some(addr) => addr,
                None => return Ok(None),
            };
            let Ok(offset_usize) = usize::try_from(reloc_offset) else {
                return Ok(None);
            };
            if !apply_arm64_relocation(
                &mut patched,
                offset_usize,
                r_type,
                place_vaddr,
                target_addr,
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

/// Applies a single arm64 Mach-O relocation to the 32-bit instruction at
/// `code[offset..offset + 4]`. Returns `false` on any out-of-range displacement
/// or unsupported instruction encoding.
fn apply_arm64_relocation(
    code: &mut [u8],
    offset: usize,
    r_type: u8,
    place_vaddr: u64,
    target_vaddr: u64,
    addend: i64,
) -> bool {
    let Some(end) = offset.checked_add(4) else {
        return false;
    };
    let Some(slot) = code.get_mut(offset..end) else {
        return false;
    };
    let mut insn = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]);
    let Some(target) = target_vaddr.checked_add_signed(addend) else {
        return false;
    };

    match r_type {
        ARM64_RELOC_BRANCH26 => {
            let delta = (target as i128) - (place_vaddr as i128);
            if delta % 4 != 0 {
                return false;
            }
            let imm26 = delta >> 2;
            if !(-(1 << 25)..(1 << 25)).contains(&imm26) {
                return false;
            }
            insn = (insn & 0xFC00_0000) | ((imm26 as u32) & 0x03FF_FFFF);
        }
        ARM64_RELOC_PAGE21 | ARM64_RELOC_GOT_LOAD_PAGE21 => {
            let target_page = (target & !0xFFF) as i128;
            let place_page = (place_vaddr & !0xFFF) as i128;
            let page_delta = (target_page - place_page) >> 12;
            if !(-(1 << 20)..(1 << 20)).contains(&page_delta) {
                return false;
            }
            let imm21 = (page_delta as u32) & 0x001F_FFFF;
            let immlo = (imm21 & 0x3) << 29;
            let immhi = ((imm21 >> 2) & 0x7_FFFF) << 5;
            insn = (insn & 0x9F00_001F) | immlo | immhi;
        }
        ARM64_RELOC_PAGEOFF12 | ARM64_RELOC_GOT_LOAD_PAGEOFF12 => {
            let page_off = (target & 0xFFF) as u32;
            // Detect `add` immediate (bits 28..24 == 0b10001) vs load/store
            // scaled unsigned immediate (bits 29..24 == 0b111001).
            let shift = if (insn & 0x1F00_0000) == 0x1100_0000 {
                // `ADD (immediate)` — unscaled byte offset.
                0u32
            } else if (insn & 0x3B00_0000) == 0x3900_0000 {
                // `LDR/STR (unsigned offset)` — scale is `size` (bits 31..30),
                // or 4 for 128-bit SIMD (`size == 0 && V == 1 && opc[1] == 1`).
                let size = (insn >> 30) & 0x3;
                let is_simd = ((insn >> 26) & 1) == 1;
                let opc_hi = ((insn >> 23) & 1) == 1;
                if size == 0 && is_simd && opc_hi {
                    4
                } else {
                    size
                }
            } else {
                return false;
            };
            let align_mask = (1u32 << shift) - 1;
            if (page_off & align_mask) != 0 {
                return false;
            }
            let scaled = (page_off >> shift) & 0xFFF;
            insn = (insn & !(0xFFF << 10)) | (scaled << 10);
        }
        _ => return false,
    }

    slot.copy_from_slice(&insn.to_le_bytes());
    true
}

/// Stamps a fixed, non-zero RFC 4122 v5 UUID into the existing `LC_UUID` load
/// command of a freshly linked patchable Mach-O executable and refreshes the
/// affected ad-hoc `LC_CODE_SIGNATURE` page hash in-process.
///
/// Modern macOS `dyld` rejects executables lacking `LC_UUID` (`-Wl,-no_uuid`)
/// or carrying an all-zero UUID, while Apple's `ld` otherwise derives `LC_UUID`
/// from link inputs (breaking byte-for-byte parity between clean and patched
/// builds). Normalizing the UUID in-place satisfies both `dyld`/`codesign` and
/// clean-build equivalence.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn normalize_patchable_macho_uuid(executable_path: &Path) -> Result<(), CliFailure> {
    let mut bytes = fs::read(executable_path).map_err(|error| {
        failure(
            "read Mach-O artifact to normalize LC_UUID",
            executable_path,
            error.to_string(),
        )
    })?;
    if normalize_macho_uuid_bytes(&mut bytes) {
        fs::write(executable_path, &bytes).map_err(|error| {
            failure(
                "write normalized Mach-O artifact",
                executable_path,
                error.to_string(),
            )
        })?;
    }
    Ok(())
}

fn normalize_macho_uuid_bytes(bytes: &mut [u8]) -> bool {
    let Some(uuid_off) = find_uuid_payload_offset(bytes) else {
        return false;
    };
    if bytes[uuid_off..uuid_off + 16] == PATCHABLE_MACHO_UUID {
        return false;
    }
    let original = bytes[uuid_off..uuid_off + 16].to_vec();
    bytes[uuid_off..uuid_off + 16].copy_from_slice(&PATCHABLE_MACHO_UUID);
    if !refresh_adhoc_code_signature(bytes, &[(uuid_off, uuid_off + 16)]) {
        // Restore original bytes if the signature cannot be refreshed cleanly.
        bytes[uuid_off..uuid_off + 16].copy_from_slice(&original);
        return false;
    }
    true
}

fn find_uuid_payload_offset(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 32 || read_le_u32(bytes, 0) != MH_MAGIC_64 {
        return None;
    }
    let ncmds = read_le_u32(bytes, 16) as usize;
    let sizeofcmds = read_le_u32(bytes, 20) as usize;
    let end_cmds = 32usize.checked_add(sizeofcmds)?;
    if end_cmds > bytes.len() {
        return None;
    }
    let mut cursor = 32usize;
    for _ in 0..ncmds {
        if cursor + 8 > end_cmds {
            return None;
        }
        let cmd = read_le_u32(bytes, cursor);
        let cmdsize = read_le_u32(bytes, cursor + 4) as usize;
        if cmdsize < 8 || cursor + cmdsize > end_cmds {
            return None;
        }
        if cmd == LC_UUID && cmdsize >= 24 {
            return Some(cursor + 8);
        }
        cursor += cmdsize;
    }
    None
}

/// Refreshes the SHA-256 `codeSlots` hashes inside an ad-hoc
/// `LC_CODE_SIGNATURE` for every 4 KiB page intersecting `dirty_ranges`.
///
/// Returns `true` when the binary either has no `LC_CODE_SIGNATURE` or its
/// ad-hoc `CodeDirectory` was updated cleanly. Returns `false` if the signature
/// is non-ad-hoc (contains a non-empty CMS blob) or malformed, forcing a full
/// link fallback.
pub(crate) fn refresh_adhoc_code_signature(
    executable: &mut [u8],
    dirty_ranges: &[(usize, usize)],
) -> bool {
    let Some((sig_off, sig_size)) = find_code_signature_command(executable) else {
        // Unsigned Mach-O (e.g., synthetic unit test); nothing to refresh.
        return true;
    };
    let Some(sig_end) = sig_off.checked_add(sig_size) else {
        return false;
    };
    if sig_end > executable.len() || sig_size < 12 {
        return false;
    }

    // Parse CS_SuperBlob (big-endian).
    let magic = read_be_u32(executable, sig_off);
    let length = read_be_u32(executable, sig_off + 4) as usize;
    let count = read_be_u32(executable, sig_off + 8) as usize;
    if magic != CSMAGIC_EMBEDDED_SIGNATURE || length > sig_size || 12 + count * 8 > length {
        return false;
    }

    let mut cd_rel_offset = None;
    for index in 0..count {
        let entry_off = sig_off + 12 + index * 8;
        let slot_type = read_be_u32(executable, entry_off);
        let blob_rel = read_be_u32(executable, entry_off + 4) as usize;
        if slot_type == CSSLOT_SIGNATURESLOT {
            // A non-empty CMS signature cannot be refreshed in-process.
            let Some(cms_off) = sig_off.checked_add(blob_rel) else {
                return false;
            };
            if cms_off + 8 > sig_end {
                return false;
            }
            let cms_len = read_be_u32(executable, cms_off + 4) as usize;
            if cms_len > 8 {
                return false;
            }
        } else if (CSSLOT_ALTERNATE_CODEDIRECTORIES..CSSLOT_ALTERNATE_CODEDIRECTORIES_LIMIT)
            .contains(&slot_type)
        {
            // Refuse binaries with alternate CodeDirectories so we never leave
            // a secondary directory out of sync with the primary one.
            return false;
        } else if slot_type == CSSLOT_CODEDIRECTORY {
            if cd_rel_offset.is_some() {
                return false;
            }
            cd_rel_offset = Some(blob_rel);
        }
    }

    let Some(cd_rel) = cd_rel_offset else {
        return false;
    };
    let Some(cd_off) = sig_off.checked_add(cd_rel) else {
        return false;
    };
    if cd_off + 44 > sig_end {
        return false;
    }
    if read_be_u32(executable, cd_off) != CSMAGIC_CODEDIRECTORY {
        return false;
    }
    let cd_len = read_be_u32(executable, cd_off + 4) as usize;
    if cd_off + cd_len > sig_end {
        return false;
    }
    let cd_version = read_be_u32(executable, cd_off + 8);
    let cd_flags = read_be_u32(executable, cd_off + 12);
    if (cd_flags & CS_ADHOC) == 0 {
        // Refuse non-ad-hoc (identity/certificate) code signatures.
        return false;
    }
    let hash_offset = read_be_u32(executable, cd_off + 16) as usize;
    let n_code_slots = read_be_u32(executable, cd_off + 28) as usize;
    let code_limit = read_be_u32(executable, cd_off + 32) as usize;
    let hash_size = executable[cd_off + 36] as usize;
    let hash_type = executable[cd_off + 37];
    let page_shift = executable[cd_off + 39];
    // `scatterOffset` (offset 44) only exists from CodeDirectory v0x20100.
    let scatter_offset = if cd_version >= 0x0002_0100 && hash_offset >= 48 && cd_len >= 48 {
        read_be_u32(executable, cd_off + 44)
    } else {
        0
    };

    if code_limit == 0
        || scatter_offset != 0
        || hash_type != CS_HASHTYPE_SHA256
        || hash_size != 32
        || page_shift == 0
        || page_shift > 20
    {
        return false;
    }
    let page_size = 1usize << page_shift;
    let Some(slots_base) = cd_off.checked_add(hash_offset) else {
        return false;
    };
    let Some(slots_end) = slots_base.checked_add(n_code_slots.saturating_mul(hash_size)) else {
        return false;
    };
    if slots_end > cd_off + cd_len || code_limit > sig_off {
        return false;
    }

    let mut dirty_pages = BTreeSet::new();
    for &(start, end) in dirty_ranges {
        if start >= end || end > code_limit {
            return false;
        }
        let first_page = start / page_size;
        let last_page = (end - 1) / page_size;
        if last_page >= n_code_slots {
            return false;
        }
        for page in first_page..=last_page {
            dirty_pages.insert(page);
        }
    }

    for page in dirty_pages {
        let page_start = page * page_size;
        let page_end = (page_start + page_size).min(code_limit);
        let digest = Sha256::digest(&executable[page_start..page_end]);
        let slot_pos = slots_base + page * hash_size;
        executable[slot_pos..slot_pos + hash_size].copy_from_slice(&digest);
    }
    true
}

/// Extracts external stub addresses (`__TEXT,__stubs`, `S_SYMBOL_STUBS`) and
/// GOT/lazy-pointer addresses (`S_NON_LAZY_SYMBOL_POINTERS` /
/// `S_LAZY_SYMBOL_POINTERS`) from a 64-bit little-endian Mach-O executable
/// using `LC_SEGMENT_64`, `LC_SYMTAB` and `LC_DYSYMTAB`.
fn extract_indirect_stubs_and_got(bytes: &[u8]) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
    let mut stubs = BTreeMap::new();
    let mut got = BTreeMap::new();
    if bytes.len() < 32 {
        return (stubs, got);
    }
    let magic = read_le_u32(bytes, 0);
    if magic != MH_MAGIC_64 {
        return (stubs, got);
    }
    let ncmds = read_le_u32(bytes, 16) as usize;
    let sizeofcmds = read_le_u32(bytes, 20) as usize;
    let Some(end_cmds) = 32usize.checked_add(sizeofcmds) else {
        return (stubs, got);
    };
    if end_cmds > bytes.len() {
        return (stubs, got);
    }

    struct IndirectSection {
        sec_type: u32,
        addr: u64,
        size: u64,
        reserved1: u32, // starting index into indirect symbol table
        reserved2: u32, // stub stride (for S_SYMBOL_STUBS)
    }

    let mut sections = Vec::new();
    let mut symtab: Option<(usize, usize, usize, usize)> = None; // (symoff, nsyms, stroff, strsize)
    let mut dysymtab: Option<(usize, usize)> = None; // (indirectsymoff, nindirectsyms)

    let mut cursor = 32usize;
    for _ in 0..ncmds {
        if cursor + 8 > end_cmds {
            break;
        }
        let cmd = read_le_u32(bytes, cursor);
        let cmdsize = read_le_u32(bytes, cursor + 4) as usize;
        if cmdsize < 8 || cursor + cmdsize > end_cmds {
            break;
        }
        match cmd {
            LC_SYMTAB if cmdsize >= 24 => {
                let symoff = read_le_u32(bytes, cursor + 8) as usize;
                let nsyms = read_le_u32(bytes, cursor + 12) as usize;
                let stroff = read_le_u32(bytes, cursor + 16) as usize;
                let strsize = read_le_u32(bytes, cursor + 20) as usize;
                symtab = Some((symoff, nsyms, stroff, strsize));
            }
            LC_DYSYMTAB if cmdsize >= 64 => {
                let indirectsymoff = read_le_u32(bytes, cursor + 56) as usize;
                let nindirectsyms = read_le_u32(bytes, cursor + 60) as usize;
                dysymtab = Some((indirectsymoff, nindirectsyms));
            }
            LC_SEGMENT_64 if cmdsize >= 72 => {
                let nsects = read_le_u32(bytes, cursor + 64) as usize;
                let mut sec_cursor = cursor + 72;
                for _ in 0..nsects {
                    if sec_cursor + 80 > cursor + cmdsize {
                        break;
                    }
                    let addr = read_le_u64(bytes, sec_cursor + 32);
                    let size = read_le_u64(bytes, sec_cursor + 40);
                    let flags = read_le_u32(bytes, sec_cursor + 64);
                    let reserved1 = read_le_u32(bytes, sec_cursor + 68);
                    let reserved2 = read_le_u32(bytes, sec_cursor + 72);
                    let sec_type = flags & 0xFF;
                    if matches!(
                        sec_type,
                        S_SYMBOL_STUBS | S_NON_LAZY_SYMBOL_POINTERS | S_LAZY_SYMBOL_POINTERS
                    ) {
                        sections.push(IndirectSection {
                            sec_type,
                            addr,
                            size,
                            reserved1,
                            reserved2,
                        });
                    }
                    sec_cursor += 80;
                }
            }
            _ => {}
        }
        cursor += cmdsize;
    }

    let (Some((symoff, nsyms, stroff, strsize)), Some((indirectsymoff, nindirectsyms))) =
        (symtab, dysymtab)
    else {
        return (stubs, got);
    };
    if stroff.saturating_add(strsize) > bytes.len()
        || symoff.saturating_add(nsyms.saturating_mul(16)) > bytes.len()
        || indirectsymoff.saturating_add(nindirectsyms.saturating_mul(4)) > bytes.len()
    {
        return (stubs, got);
    }

    let strtab = &bytes[stroff..stroff + strsize];
    for section in sections {
        let stride = if section.sec_type == S_SYMBOL_STUBS {
            u64::from(section.reserved2)
        } else {
            8 // 64-bit pointer slot
        };
        if stride == 0 {
            continue;
        }
        let entry_count = (section.size / stride) as usize;
        let first_indirect = section.reserved1 as usize;
        for entry_idx in 0..entry_count {
            let indirect_idx = first_indirect + entry_idx;
            if indirect_idx >= nindirectsyms {
                break;
            }
            let sym_idx = read_le_u32(bytes, indirectsymoff + indirect_idx * 4);
            if (sym_idx & (INDIRECT_SYMBOL_LOCAL | INDIRECT_SYMBOL_ABS)) != 0 {
                continue;
            }
            let sym_idx = sym_idx as usize;
            if sym_idx >= nsyms {
                continue;
            }
            let n_strx = read_le_u32(bytes, symoff + sym_idx * 16) as usize;
            if n_strx >= strtab.len() {
                continue;
            }
            let tail = &strtab[n_strx..];
            let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            let Ok(raw_name) = std::str::from_utf8(&tail[..nul]) else {
                continue;
            };
            if raw_name.is_empty() {
                continue;
            }
            let canonical = strip_macho_underscore(raw_name).to_owned();
            let entry_addr = section.addr.saturating_add((entry_idx as u64) * stride);
            if section.sec_type == S_SYMBOL_STUBS {
                stubs.insert(canonical, entry_addr);
            } else {
                got.insert(canonical, entry_addr);
            }
        }
    }

    (stubs, got)
}

fn read_le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_le_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn find_code_signature_command(bytes: &[u8]) -> Option<(usize, usize)> {
    // Mach-O 64-bit header is 32 bytes.
    if bytes.len() < 32 {
        return None;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != MH_MAGIC_64 {
        return None;
    }
    let ncmds = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    let sizeofcmds = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as usize;
    let end_cmds = 32usize.checked_add(sizeofcmds)?;
    if end_cmds > bytes.len() {
        return None;
    }
    let mut cursor = 32usize;
    for _ in 0..ncmds {
        if cursor + 8 > end_cmds {
            return None;
        }
        let cmd = u32::from_le_bytes([
            bytes[cursor],
            bytes[cursor + 1],
            bytes[cursor + 2],
            bytes[cursor + 3],
        ]);
        let cmdsize = u32::from_le_bytes([
            bytes[cursor + 4],
            bytes[cursor + 5],
            bytes[cursor + 6],
            bytes[cursor + 7],
        ]) as usize;
        if cmdsize < 8 || cursor + cmdsize > end_cmds {
            return None;
        }
        if cmd == LC_CODE_SIGNATURE {
            if cmdsize < 16 {
                return None;
            }
            let dataoff = u32::from_le_bytes([
                bytes[cursor + 8],
                bytes[cursor + 9],
                bytes[cursor + 10],
                bytes[cursor + 11],
            ]) as usize;
            let datasize = u32::from_le_bytes([
                bytes[cursor + 12],
                bytes[cursor + 13],
                bytes[cursor + 14],
                bytes[cursor + 15],
            ]) as usize;
            return Some((dataoff, datasize));
        }
        cursor += cmdsize;
    }
    None
}

fn read_be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn strip_macho_underscore(name: &str) -> &str {
    name.strip_prefix('_').unwrap_or(name)
}

fn compact_unwind_hash(object: &ObjectFile<'_>) -> Option<String> {
    let section = object.section_by_name("__compact_unwind")?;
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
    fn arm64_branch26_relocation_encodes_signed_word_offset() {
        // `bl #0` opcode = 0x9400_0000
        let mut code = 0x9400_0000u32.to_le_bytes().to_vec();
        assert!(apply_arm64_relocation(
            &mut code,
            0,
            ARM64_RELOC_BRANCH26,
            0x1_0000_4000,
            0x1_0000_4100,
            0,
        ));
        let insn = u32::from_le_bytes(code.try_into().unwrap());
        assert_eq!(insn, 0x9400_0040); // +0x100 bytes == +0x40 instructions

        // Out-of-range (>128 MiB) must fail closed.
        let mut far = 0x9400_0000u32.to_le_bytes().to_vec();
        assert!(!apply_arm64_relocation(
            &mut far,
            0,
            ARM64_RELOC_BRANCH26,
            0x1_0000_0000,
            0x1_2000_0000,
            0,
        ));
    }

    #[test]
    fn arm64_page21_and_pageoff12_encode_adrp_and_add_ldr() {
        // `adrp x0, #0` = 0x9000_0000
        let mut adrp = 0x9000_0000u32.to_le_bytes().to_vec();
        assert!(apply_arm64_relocation(
            &mut adrp,
            0,
            ARM64_RELOC_PAGE21,
            0x1_0000_4008,
            0x1_0000_8120,
            0,
        ));
        let insn = u32::from_le_bytes(adrp.try_into().unwrap());
        // Page delta = 4 -> imm21 = 4 -> immlo = 0, immhi = 1 << 5 = 0x20
        assert_eq!(insn, 0x9000_0020);

        // `add x0, x0, #0` = 0x9100_0000
        let mut add = 0x9100_0000u32.to_le_bytes().to_vec();
        assert!(apply_arm64_relocation(
            &mut add,
            0,
            ARM64_RELOC_PAGEOFF12,
            0x1_0000_400C,
            0x1_0000_8120,
            0,
        ));
        let insn = u32::from_le_bytes(add.try_into().unwrap());
        assert_eq!((insn >> 10) & 0xFFF, 0x120);

        // 64-bit `ldr x0, [x0, #0]` = 0xF940_0000 (size=3 -> scale 8)
        let mut ldr = 0xF940_0000u32.to_le_bytes().to_vec();
        assert!(apply_arm64_relocation(
            &mut ldr,
            0,
            ARM64_RELOC_PAGEOFF12,
            0x1_0000_400C,
            0x1_0000_8018,
            0,
        ));
        let insn = u32::from_le_bytes(ldr.try_into().unwrap());
        assert_eq!((insn >> 10) & 0xFFF, 0x18 / 8);
    }

    #[test]
    fn adhoc_code_signature_refreshes_only_dirty_pages() {
        // Build a minimal synthetic Mach-O 64-bit image: 2 pages of code (8192 B)
        // followed by an ad-hoc LC_CODE_SIGNATURE SuperBlob + CodeDirectory.
        let code_limit = 8192usize;
        let cd_header_len = 44usize;
        let n_code_slots = 2usize;
        let cd_len = cd_header_len + n_code_slots * 32;
        let sb_len = 12 + 8 + cd_len;
        let mut image = vec![0u8; code_limit + sb_len];

        // Mach-O 64-bit header with 1 load command (LC_CODE_SIGNATURE, 16 B).
        image[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        image[16..20].copy_from_slice(&1u32.to_le_bytes());
        image[20..24].copy_from_slice(&16u32.to_le_bytes());
        image[32..36].copy_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        image[36..40].copy_from_slice(&16u32.to_le_bytes());
        image[40..44].copy_from_slice(&(code_limit as u32).to_le_bytes());
        image[44..48].copy_from_slice(&(sb_len as u32).to_le_bytes());

        // SuperBlob at `code_limit`
        let sb = code_limit;
        image[sb..sb + 4].copy_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
        image[sb + 4..sb + 8].copy_from_slice(&(sb_len as u32).to_be_bytes());
        image[sb + 8..sb + 12].copy_from_slice(&1u32.to_be_bytes());
        image[sb + 12..sb + 16].copy_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
        image[sb + 16..sb + 20].copy_from_slice(&20u32.to_be_bytes());

        // CodeDirectory at `sb + 20`
        let cd = sb + 20;
        image[cd..cd + 4].copy_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
        image[cd + 4..cd + 8].copy_from_slice(&(cd_len as u32).to_be_bytes());
        image[cd + 8..cd + 12].copy_from_slice(&0x0002_0000u32.to_be_bytes());
        image[cd + 12..cd + 16].copy_from_slice(&CS_ADHOC.to_be_bytes());
        image[cd + 16..cd + 20].copy_from_slice(&(cd_header_len as u32).to_be_bytes());
        image[cd + 28..cd + 32].copy_from_slice(&(n_code_slots as u32).to_be_bytes());
        image[cd + 32..cd + 36].copy_from_slice(&(code_limit as u32).to_be_bytes());
        image[cd + 36] = 32; // hashSize
        image[cd + 37] = CS_HASHTYPE_SHA256;
        image[cd + 39] = 12; // 2^12 = 4096

        let slot0 = cd + cd_header_len;
        let slot1 = slot0 + 32;
        image[slot0..slot0 + 32].fill(0xAA);
        image[slot1..slot1 + 32].fill(0xBB);

        // Mutate only page 1 (offset 4096..4112).
        image[4096..4112].copy_from_slice(&[0x42; 16]);
        assert!(refresh_adhoc_code_signature(&mut image, &[(4096, 4112)]));

        // Page 0 hash untouched; page 1 hash equals SHA-256 of page 1.
        assert_eq!(&image[slot0..slot0 + 32], &[0xAA; 32]);
        let expected = Sha256::digest(&image[4096..8192]);
        assert_eq!(&image[slot1..slot1 + 32], expected.as_slice());

        // Non-ad-hoc signature (missing CS_ADHOC flag) must fail closed.
        image[cd + 12..cd + 16].copy_from_slice(&0u32.to_be_bytes());
        assert!(!refresh_adhoc_code_signature(&mut image, &[(4096, 4112)]));
    }

    #[test]
    fn extract_indirect_stubs_and_got_parses_dysymtab_entries() {
        // Synthetic 64-bit Mach-O with:
        // - LC_SEGMENT_64 containing 1 S_SYMBOL_STUBS section (12-byte stride, 1 entry at 0x100008000)
        //   and 1 S_NON_LAZY_SYMBOL_POINTERS section (8-byte stride, 1 entry at 0x10000C000)
        // - LC_SYMTAB (2 nlist_64 entries: `_malloc`, `_errno`)
        // - LC_DYSYMTAB (2 indirect symbol entries: [0, 1])
        let seg_cmd_size = 72 + 2 * 80;
        let symtab_cmd_size = 24;
        let dysymtab_cmd_size = 80;
        let sizeofcmds = seg_cmd_size + symtab_cmd_size + dysymtab_cmd_size;
        let symoff = 32 + sizeofcmds;
        let nsyms = 2usize;
        let indirectoff = symoff + nsyms * 16;
        let stroff = indirectoff + 2 * 4;
        let strtab = b"\0_malloc\0_errno\0";
        let mut img = vec![0u8; stroff + strtab.len()];

        // Header
        img[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        img[16..20].copy_from_slice(&3u32.to_le_bytes());
        img[20..24].copy_from_slice(&(sizeofcmds as u32).to_le_bytes());

        // LC_SEGMENT_64
        let mut c = 32;
        img[c..c + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        img[c + 4..c + 8].copy_from_slice(&(seg_cmd_size as u32).to_le_bytes());
        img[c + 64..c + 68].copy_from_slice(&2u32.to_le_bytes()); // nsects
        // Section 0: __stubs (S_SYMBOL_STUBS)
        let s0 = c + 72;
        img[s0 + 32..s0 + 40].copy_from_slice(&0x1_0000_8000u64.to_le_bytes());
        img[s0 + 40..s0 + 48].copy_from_slice(&12u64.to_le_bytes());
        img[s0 + 64..s0 + 68].copy_from_slice(&S_SYMBOL_STUBS.to_le_bytes());
        img[s0 + 68..s0 + 72].copy_from_slice(&0u32.to_le_bytes()); // reserved1
        img[s0 + 72..s0 + 76].copy_from_slice(&12u32.to_le_bytes()); // reserved2 (stride)
        // Section 1: __got (S_NON_LAZY_SYMBOL_POINTERS)
        let s1 = s0 + 80;
        img[s1 + 32..s1 + 40].copy_from_slice(&0x1_0000_C000u64.to_le_bytes());
        img[s1 + 40..s1 + 48].copy_from_slice(&8u64.to_le_bytes());
        img[s1 + 64..s1 + 68].copy_from_slice(&S_NON_LAZY_SYMBOL_POINTERS.to_le_bytes());
        img[s1 + 68..s1 + 72].copy_from_slice(&1u32.to_le_bytes()); // reserved1
        c += seg_cmd_size;

        // LC_SYMTAB
        img[c..c + 4].copy_from_slice(&LC_SYMTAB.to_le_bytes());
        img[c + 4..c + 8].copy_from_slice(&(symtab_cmd_size as u32).to_le_bytes());
        img[c + 8..c + 12].copy_from_slice(&(symoff as u32).to_le_bytes());
        img[c + 12..c + 16].copy_from_slice(&(nsyms as u32).to_le_bytes());
        img[c + 16..c + 20].copy_from_slice(&(stroff as u32).to_le_bytes());
        img[c + 20..c + 24].copy_from_slice(&(strtab.len() as u32).to_le_bytes());
        c += symtab_cmd_size;

        // LC_DYSYMTAB
        img[c..c + 4].copy_from_slice(&LC_DYSYMTAB.to_le_bytes());
        img[c + 4..c + 8].copy_from_slice(&(dysymtab_cmd_size as u32).to_le_bytes());
        img[c + 56..c + 60].copy_from_slice(&(indirectoff as u32).to_le_bytes());
        img[c + 60..c + 64].copy_from_slice(&2u32.to_le_bytes());

        // nlist_64 entries (n_strx at offset 0 of each 16-byte entry)
        img[symoff..symoff + 4].copy_from_slice(&1u32.to_le_bytes()); // "_malloc"
        img[symoff + 16..symoff + 20].copy_from_slice(&9u32.to_le_bytes()); // "_errno"

        // indirectsymtab: [0, 1]
        img[indirectoff..indirectoff + 4].copy_from_slice(&0u32.to_le_bytes());
        img[indirectoff + 4..indirectoff + 8].copy_from_slice(&1u32.to_le_bytes());

        // strtab
        img[stroff..stroff + strtab.len()].copy_from_slice(strtab);

        let (stubs, got) = extract_indirect_stubs_and_got(&img);
        assert_eq!(stubs.get("malloc"), Some(&0x1_0000_8000));
        assert_eq!(got.get("errno"), Some(&0x1_0000_C000));
    }

    #[test]
    fn normalize_macho_uuid_stamps_fixed_uuid_and_refreshes_page0_hash() {
        let code_limit = 4096usize;
        let cd_header_len = 44usize;
        let cd_len = cd_header_len + 32;
        let sb_len = 12 + 8 + cd_len;
        let mut image = vec![0u8; code_limit + sb_len];

        // Header with 2 load commands: LC_UUID (24 B) + LC_CODE_SIGNATURE (16 B).
        image[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        image[16..20].copy_from_slice(&2u32.to_le_bytes());
        image[20..24].copy_from_slice(&40u32.to_le_bytes());

        // LC_UUID at offset 32 (payload at 40..56).
        image[32..36].copy_from_slice(&LC_UUID.to_le_bytes());
        image[36..40].copy_from_slice(&24u32.to_le_bytes());
        image[40..56].copy_from_slice(&[0x11; 16]);

        // LC_CODE_SIGNATURE at offset 56.
        image[56..60].copy_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        image[60..64].copy_from_slice(&16u32.to_le_bytes());
        image[64..68].copy_from_slice(&(code_limit as u32).to_le_bytes());
        image[68..72].copy_from_slice(&(sb_len as u32).to_le_bytes());

        // SuperBlob + ad-hoc CodeDirectory for 1 page (4096 B).
        let sb = code_limit;
        image[sb..sb + 4].copy_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
        image[sb + 4..sb + 8].copy_from_slice(&(sb_len as u32).to_be_bytes());
        image[sb + 8..sb + 12].copy_from_slice(&1u32.to_be_bytes());
        image[sb + 12..sb + 16].copy_from_slice(&CSSLOT_CODEDIRECTORY.to_be_bytes());
        image[sb + 16..sb + 20].copy_from_slice(&20u32.to_be_bytes());

        let cd = sb + 20;
        image[cd..cd + 4].copy_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
        image[cd + 4..cd + 8].copy_from_slice(&(cd_len as u32).to_be_bytes());
        image[cd + 8..cd + 12].copy_from_slice(&0x0002_0000u32.to_be_bytes());
        image[cd + 12..cd + 16].copy_from_slice(&CS_ADHOC.to_be_bytes());
        image[cd + 16..cd + 20].copy_from_slice(&(cd_header_len as u32).to_be_bytes());
        image[cd + 28..cd + 32].copy_from_slice(&1u32.to_be_bytes());
        image[cd + 32..cd + 36].copy_from_slice(&(code_limit as u32).to_be_bytes());
        image[cd + 36] = 32;
        image[cd + 37] = CS_HASHTYPE_SHA256;
        image[cd + 39] = 12;

        assert!(normalize_macho_uuid_bytes(&mut image));
        assert_eq!(&image[40..56], &PATCHABLE_MACHO_UUID);
        let expected = Sha256::digest(&image[0..4096]);
        assert_eq!(
            &image[cd + cd_header_len..cd + cd_header_len + 32],
            expected.as_slice()
        );
        assert!(!normalize_macho_uuid_bytes(&mut image));
    }
}
