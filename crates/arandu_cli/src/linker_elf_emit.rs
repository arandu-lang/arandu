//! Direct in-process ELF64 x86-64 static executable emitter (zero-linker fast path).
//!
//! Bypasses `.o` → external linker (`cc`/`ld`/`lld`) for self-contained pure
//! Cranelift x86-64 object sets that reference no undefined external symbols
//! (no runtime/libc calls). Every unsupported section, relocation, duplicate
//! symbol, missing `main`, or non-Linux-x86-64 host fails closed by returning
//! `Ok(None)` so the caller falls back cleanly to the system linker.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::collections::BTreeMap;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::fs;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::cli_error::CliFailure;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use arandu_backend_cranelift::object::{
    self, BinaryFormat, File as ObjectFile, Object, ObjectSection, ObjectSymbol, RelocationFlags,
    RelocationTarget, SectionFlags, SectionKind, SymbolKind,
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const BASE_VADDR: u64 = 0x0040_0000;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PAGE_SIZE: u64 = 0x1000;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const EHDR_SIZE: u64 = 64;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PHDR_SIZE: u64 = 56;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const START_STUB_SIZE: usize = 16;

// System V ELF64 ABI constants.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ELFCLASS64: u8 = 2;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ELFDATA2LSB: u8 = 1;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const EV_CURRENT: u8 = 1;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ELFOSABI_NONE: u8 = 0;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const ET_EXEC: u16 = 2;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const EM_X86_64: u16 = 62;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PT_LOAD: u32 = 1;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PF_X: u32 = 1;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PF_W: u32 = 2;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const PF_R: u32 = 4;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const SHF_ALLOC: u64 = 0x2;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const R_X86_64_64: u32 = 1;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const R_X86_64_PC32: u32 = 2;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const R_X86_64_PLT32: u32 = 4;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const R_X86_64_32: u32 = 10;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const R_X86_64_32S: u32 = 11;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const R_X86_64_PC64: u32 = 24;

/// Attempts to emit a standalone static ELF64 x86-64 executable directly from
/// `objects`.
///
/// Returns `Ok(Some(()))` when emission succeeded, `Ok(None)` when the inputs
/// require a full linker (external symbols, unsupported relocations/sections,
/// missing `main`, or unsupported host), and `Err(_)` only on filesystem I/O
/// failure when writing the validated output.
pub fn try_emit_direct_elf(objects: &[&Path], output: &Path) -> Result<Option<()>, CliFailure> {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = (objects, output);
        Ok(None)
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        emit_linux_x86_64(objects, output)
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SegmentGroup {
    RxText,
    RxRodata,
    RwData,
    RwBss,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct CollectedSection {
    obj_idx: usize,
    group: SegmentGroup,
    align: u64,
    data: Vec<u8>,
    size: u64,
    vaddr: u64,
    file_offset: u64,
    relocs: Vec<(u64, object::Relocation)>,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn align_up(value: u64, align: u64) -> Option<u64> {
    let a = align.max(1);
    if !a.is_power_of_two() {
        return None;
    }
    let mask = a - 1;
    value.checked_add(mask).map(|v| v & !mask)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn section_is_alloc(sec: &object::Section<'_, '_>) -> bool {
    match sec.flags() {
        SectionFlags::Elf { sh_flags, .. } => (sh_flags.0 & SHF_ALLOC) != 0,
        _ => false,
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn classify_section(sec: &object::Section<'_, '_>) -> Option<SegmentGroup> {
    let name = sec.name().ok()?;
    if name == ".eh_frame"
        || name.starts_with(".rela.")
        || name.starts_with(".rel.")
        || name.starts_with(".debug_")
        || name.starts_with(".note.")
        || name == ".comment"
        || name == ".symtab"
        || name == ".strtab"
        || name == ".shstrtab"
        || name == ".gnu.build-id"
    {
        return None;
    }
    if !section_is_alloc(sec) {
        return None;
    }
    match sec.kind() {
        SectionKind::Text => Some(SegmentGroup::RxText),
        SectionKind::ReadOnlyData
        | SectionKind::ReadOnlyString
        | SectionKind::ReadOnlyDataWithRel => Some(SegmentGroup::RxRodata),
        SectionKind::Data => Some(SegmentGroup::RwData),
        SectionKind::UninitializedData => Some(SegmentGroup::RwBss),
        _ => None,
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn prepare_elf_x86_64(objects: &[&Path]) -> Option<Vec<u8>> {
    if objects.is_empty() {
        return None;
    }

    let mut raw_objects = Vec::with_capacity(objects.len());
    for path in objects {
        raw_objects.push(fs::read(path).ok()?);
    }

    let mut sections: Vec<CollectedSection> = Vec::new();
    let mut section_map: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut global_defs: BTreeMap<String, (usize, usize, SegmentGroup)> = BTreeMap::new();
    type ObjSymMap = BTreeMap<usize, (Option<usize>, u64, String, bool)>;
    let mut obj_symbols: Vec<ObjSymMap> = Vec::with_capacity(raw_objects.len());

    for (obj_idx, bytes) in raw_objects.iter().enumerate() {
        let file = ObjectFile::parse(bytes.as_slice()).ok()?;
        if file.format() != BinaryFormat::Elf || file.architecture() != object::Architecture::X86_64
        {
            return None;
        }

        for sec in file.sections() {
            let Some(group) = classify_section(&sec) else {
                if section_is_alloc(&sec) && sec.name().unwrap_or("") != ".eh_frame" {
                    return None;
                }
                continue;
            };
            let align = sec.align().max(1);
            if !align.is_power_of_two() {
                return None;
            }
            let size = sec.size();
            let data = if group == SegmentGroup::RwBss {
                Vec::new()
            } else {
                sec.data().ok()?.to_vec()
            };
            if group != SegmentGroup::RwBss && data.len() as u64 != size {
                return None;
            }
            let relocs: Vec<(u64, object::Relocation)> = sec.relocations().collect();
            let idx = sections.len();
            section_map.insert((obj_idx, sec.index().0), idx);
            sections.push(CollectedSection {
                obj_idx,
                group,
                align,
                data,
                size,
                vaddr: 0,
                file_offset: 0,
                relocs,
            });
        }

        let mut sym_map = BTreeMap::new();
        for sym in file.symbols() {
            let kind = sym.kind();
            if kind == SymbolKind::File {
                continue;
            }
            if kind == SymbolKind::Tls {
                return None;
            }
            let name = sym.name().unwrap_or("").to_string();
            let sec_opt = sym
                .section_index()
                .and_then(|si| section_map.get(&(obj_idx, si.0)).copied());
            let is_global = sym.is_global();
            let is_def = sym.is_definition() && sec_opt.is_some();
            if is_def && is_global {
                let sidx = sec_opt?;
                let is_weak = sym.is_weak();
                if global_defs.contains_key(&name) {
                    if !is_weak {
                        return None;
                    }
                } else {
                    global_defs
                        .insert(name.clone(), (obj_idx, sym.index().0, sections[sidx].group));
                }
            }
            sym_map.insert(sym.index().0, (sec_opt, sym.address(), name, is_def));
        }
        obj_symbols.push(sym_map);
    }

    let &(_, _, main_group) = global_defs.get("main")?;
    if main_group != SegmentGroup::RxText {
        return None;
    }

    let has_rw = sections
        .iter()
        .any(|s| matches!(s.group, SegmentGroup::RwData | SegmentGroup::RwBss));
    let phdr_count: u64 = if has_rw { 2 } else { 1 };

    let start_off = align_up(EHDR_SIZE + phdr_count * PHDR_SIZE, 16)?;
    let start_vaddr = BASE_VADDR + start_off;
    let mut cursor = start_off + START_STUB_SIZE as u64;

    for group in [SegmentGroup::RxText, SegmentGroup::RxRodata] {
        for sec in sections.iter_mut().filter(|s| s.group == group) {
            let aligned = align_up(cursor, sec.align)?;
            sec.file_offset = aligned;
            sec.vaddr = BASE_VADDR + aligned;
            cursor = aligned.checked_add(sec.size)?;
        }
    }
    let rx_filesz = cursor;
    let rx_memsz = cursor;

    let (rw_file_offset, rw_vaddr, rw_filesz, rw_memsz) = if has_rw {
        let seg1_off = align_up(rx_filesz, PAGE_SIZE)?;
        let seg1_vaddr = BASE_VADDR + seg1_off;
        let mut rw_cur = seg1_off;
        for sec in sections
            .iter_mut()
            .filter(|s| s.group == SegmentGroup::RwData)
        {
            let aligned = align_up(rw_cur, sec.align)?;
            sec.file_offset = aligned;
            sec.vaddr = BASE_VADDR + aligned;
            rw_cur = aligned.checked_add(sec.size)?;
        }
        let filesz = rw_cur - seg1_off;
        let mut mem_cur = rw_cur;
        for sec in sections
            .iter_mut()
            .filter(|s| s.group == SegmentGroup::RwBss)
        {
            let aligned = align_up(mem_cur, sec.align)?;
            sec.file_offset = aligned;
            sec.vaddr = BASE_VADDR + aligned;
            mem_cur = aligned.checked_add(sec.size)?;
        }
        let memsz = mem_cur - seg1_off;
        (seg1_off, seg1_vaddr, filesz, memsz)
    } else {
        (0, 0, 0, 0)
    };

    let mut resolved_globals: BTreeMap<String, u64> = BTreeMap::new();
    for (name, (obj_idx, sym_idx, _)) in &global_defs {
        let (Some(sidx), sym_addr, _, true) = obj_symbols.get(*obj_idx)?.get(sym_idx)? else {
            return None;
        };
        let vaddr = sections[*sidx].vaddr.checked_add(*sym_addr)?;
        resolved_globals.insert(name.clone(), vaddr);
    }

    let main_vaddr = *resolved_globals.get("main")?;

    let section_vaddrs: Vec<u64> = sections.iter().map(|s| s.vaddr).collect();
    for sec_i in 0..sections.len() {
        let obj_idx = sections[sec_i].obj_idx;
        let sec_vaddr = section_vaddrs[sec_i];
        let relocs = std::mem::take(&mut sections[sec_i].relocs);
        let group = sections[sec_i].group;
        for (offset, reloc) in relocs {
            if group == SegmentGroup::RwBss {
                return None;
            }
            let target_vaddr = match reloc.target() {
                RelocationTarget::Section(target_sec_idx) => {
                    let &target_idx = section_map.get(&(obj_idx, target_sec_idx.0))?;
                    section_vaddrs[target_idx]
                }
                RelocationTarget::Symbol(sym_idx) => {
                    let (sec_opt, sym_addr, name, is_def) =
                        obj_symbols.get(obj_idx)?.get(&sym_idx.0)?;
                    if *is_def {
                        let sidx = (*sec_opt)?;
                        section_vaddrs[sidx].checked_add(*sym_addr)?
                    } else {
                        *resolved_globals.get(name)?
                    }
                }
                _ => return None,
            };

            let r_type = match reloc.flags() {
                RelocationFlags::Elf { r_type } => r_type.0,
                _ => return None,
            };
            let place_vaddr = sec_vaddr.checked_add(offset)?;
            let addend = i128::from(reloc.addend());
            let s_val = i128::from(target_vaddr);
            let p_val = i128::from(place_vaddr);
            let off_usize = usize::try_from(offset).ok()?;
            let data = &mut sections[sec_i].data;

            match r_type {
                R_X86_64_PC32 | R_X86_64_PLT32 => {
                    let val = i32::try_from(s_val + addend - p_val).ok()?;
                    let end = off_usize.checked_add(4)?;
                    data.get_mut(off_usize..end)?
                        .copy_from_slice(&val.to_le_bytes());
                }
                R_X86_64_64 => {
                    let val = u64::try_from(s_val + addend).ok()?;
                    let end = off_usize.checked_add(8)?;
                    data.get_mut(off_usize..end)?
                        .copy_from_slice(&val.to_le_bytes());
                }
                R_X86_64_32 => {
                    let val = u32::try_from(s_val + addend).ok()?;
                    let end = off_usize.checked_add(4)?;
                    data.get_mut(off_usize..end)?
                        .copy_from_slice(&val.to_le_bytes());
                }
                R_X86_64_32S => {
                    let val = i32::try_from(s_val + addend).ok()?;
                    let end = off_usize.checked_add(4)?;
                    data.get_mut(off_usize..end)?
                        .copy_from_slice(&val.to_le_bytes());
                }
                R_X86_64_PC64 => {
                    let val = i64::try_from(s_val + addend - p_val).ok()?;
                    let end = off_usize.checked_add(8)?;
                    data.get_mut(off_usize..end)?
                        .copy_from_slice(&val.to_le_bytes());
                }
                _ => return None,
            }
        }
    }

    let call_next_vaddr = i128::from(start_vaddr) + 7;
    let main_rel32 = i32::try_from(i128::from(main_vaddr) - call_next_vaddr).ok()?;
    let mut start_stub = [
        0x31, 0xed, // xor ebp, ebp
        0xe8, 0x00, 0x00, 0x00, 0x00, // call main
        0x89, 0xc7, // mov edi, eax
        0xb8, 0x3c, 0x00, 0x00, 0x00, // mov eax, 60 (SYS_exit)
        0x0f, 0x05, // syscall
    ];
    start_stub[3..7].copy_from_slice(&main_rel32.to_le_bytes());

    let total_file_size = if has_rw {
        rw_file_offset + rw_filesz
    } else {
        rx_filesz
    };
    let total_len = usize::try_from(total_file_size).ok()?;
    let mut buf = vec![0u8; total_len];

    write_ehdr(&mut buf[0..64], start_vaddr, phdr_count as u16);
    write_phdr(
        &mut buf[64..120],
        PT_LOAD,
        PF_R | PF_X,
        0,
        BASE_VADDR,
        rx_filesz,
        rx_memsz,
        PAGE_SIZE,
    );
    if has_rw {
        write_phdr(
            &mut buf[120..176],
            PT_LOAD,
            PF_R | PF_W,
            rw_file_offset,
            rw_vaddr,
            rw_filesz,
            rw_memsz,
            PAGE_SIZE,
        );
    }

    let s_off = start_off as usize;
    buf[s_off..s_off + START_STUB_SIZE].copy_from_slice(&start_stub);

    for sec in &sections {
        if sec.group == SegmentGroup::RwBss || sec.data.is_empty() {
            continue;
        }
        let off = sec.file_offset as usize;
        buf[off..off + sec.data.len()].copy_from_slice(&sec.data);
    }

    Some(buf)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn emit_linux_x86_64(objects: &[&Path], output: &Path) -> Result<Option<()>, CliFailure> {
    let Some(buf) = prepare_elf_x86_64(objects) else {
        return Ok(None);
    };

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            CliFailure::operational(
                "create direct ELF output directory",
                Some(parent.to_path_buf()),
                e.to_string(),
            )
        })?;
    }
    let tmp_path = output.with_extension(format!("tmp-direct-elf-{}", std::process::id()));
    fs::write(&tmp_path, &buf).map_err(|e| {
        CliFailure::operational(
            "write direct ELF executable",
            Some(tmp_path.clone()),
            e.to_string(),
        )
    })?;
    if let Err(e) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliFailure::operational(
            "set executable permissions on direct ELF",
            Some(tmp_path),
            e.to_string(),
        ));
    }
    if let Err(e) = fs::rename(&tmp_path, output) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliFailure::operational(
            "publish direct ELF executable",
            Some(output.to_path_buf()),
            e.to_string(),
        ));
    }

    Ok(Some(()))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn write_ehdr(out: &mut [u8], entry: u64, phnum: u16) {
    out[0..4].copy_from_slice(&ELF_MAGIC);
    out[4] = ELFCLASS64;
    out[5] = ELFDATA2LSB;
    out[6] = EV_CURRENT;
    out[7] = ELFOSABI_NONE;
    out[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
    out[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    out[20..24].copy_from_slice(&u32::from(EV_CURRENT).to_le_bytes());
    out[24..32].copy_from_slice(&entry.to_le_bytes());
    out[32..40].copy_from_slice(&EHDR_SIZE.to_le_bytes());
    out[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
    out[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
    out[56..58].copy_from_slice(&phnum.to_le_bytes());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[allow(clippy::too_many_arguments)]
fn write_phdr(
    out: &mut [u8],
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
) {
    out[0..4].copy_from_slice(&p_type.to_le_bytes());
    out[4..8].copy_from_slice(&p_flags.to_le_bytes());
    out[8..16].copy_from_slice(&p_offset.to_le_bytes());
    out[16..24].copy_from_slice(&p_vaddr.to_le_bytes());
    out[24..32].copy_from_slice(&p_vaddr.to_le_bytes());
    out[32..40].copy_from_slice(&p_filesz.to_le_bytes());
    out[40..48].copy_from_slice(&p_memsz.to_le_bytes());
    out[48..56].copy_from_slice(&p_align.to_le_bytes());
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    const ET_REL: u16 = 1;
    const SHT_NULL: u32 = 0;
    const SHT_PROGBITS: u32 = 1;
    const SHT_SYMTAB: u32 = 2;
    const SHT_STRTAB: u32 = 3;
    const SHT_RELA: u32 = 4;
    const SHF_EXECINSTR: u64 = 0x4;
    const STB_GLOBAL: u8 = 1;
    const STT_NOTYPE: u8 = 0;
    const STT_FUNC: u8 = 2;

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        #[allow(clippy::expect_used)]
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "arandu-direct-elf-{label}-{}-{nanos}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn build_minimal_elf_obj(code: &[u8], with_external_reloc: Option<u64>) -> Vec<u8> {
        let mut shstrtab = Vec::new();
        shstrtab.push(0);
        let off_text = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".text\0");
        let off_symtab = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".symtab\0");
        let off_strtab = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".strtab\0");
        let off_rela = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".rela.text\0");
        let off_shstr = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut strtab = Vec::new();
        strtab.push(0);
        let name_main = strtab.len() as u32;
        strtab.extend_from_slice(b"main\0");
        let name_ext = strtab.len() as u32;
        strtab.extend_from_slice(b"external_missing_fn\0");

        let mut symtab = vec![0u8; 24];
        let mut main_sym = [0u8; 24];
        main_sym[0..4].copy_from_slice(&name_main.to_le_bytes());
        main_sym[4] = (STB_GLOBAL << 4) | STT_FUNC;
        main_sym[6..8].copy_from_slice(&1u16.to_le_bytes());
        main_sym[16..24].copy_from_slice(&(code.len() as u64).to_le_bytes());
        symtab.extend_from_slice(&main_sym);
        if with_external_reloc.is_some() {
            let mut ext_sym = [0u8; 24];
            ext_sym[0..4].copy_from_slice(&name_ext.to_le_bytes());
            ext_sym[4] = (STB_GLOBAL << 4) | STT_NOTYPE;
            symtab.extend_from_slice(&ext_sym);
        }

        let mut rela = Vec::new();
        if let Some(r_off) = with_external_reloc {
            let mut ent = [0u8; 24];
            ent[0..8].copy_from_slice(&r_off.to_le_bytes());
            let r_info = (2u64 << 32) | u64::from(R_X86_64_PLT32);
            ent[8..16].copy_from_slice(&r_info.to_le_bytes());
            ent[16..24].copy_from_slice(&(-4i64).to_le_bytes());
            rela.extend_from_slice(&ent);
        }

        let has_rela = !rela.is_empty();
        let shnum: u16 = if has_rela { 6 } else { 5 };
        let shstr_idx: u16 = if has_rela { 5 } else { 4 };

        let mut buf = vec![0u8; 64];
        let text_off = buf.len() as u64;
        buf.extend_from_slice(code);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
        let symtab_off = buf.len() as u64;
        buf.extend_from_slice(&symtab);
        let strtab_off = buf.len() as u64;
        buf.extend_from_slice(&strtab);
        let rela_off = buf.len() as u64;
        buf.extend_from_slice(&rela);
        let shstr_off = buf.len() as u64;
        buf.extend_from_slice(&shstrtab);
        while !buf.len().is_multiple_of(8) {
            buf.push(0);
        }
        let shoff = buf.len() as u64;

        let push_shdr = |buf: &mut Vec<u8>,
                         sh_name: u32,
                         sh_type: u32,
                         sh_flags: u64,
                         sh_offset: u64,
                         sh_size: u64,
                         sh_link: u32,
                         sh_info: u32,
                         sh_addralign: u64,
                         sh_entsize: u64| {
            let mut s = [0u8; 64];
            s[0..4].copy_from_slice(&sh_name.to_le_bytes());
            s[4..8].copy_from_slice(&sh_type.to_le_bytes());
            s[8..16].copy_from_slice(&sh_flags.to_le_bytes());
            s[24..32].copy_from_slice(&sh_offset.to_le_bytes());
            s[32..40].copy_from_slice(&sh_size.to_le_bytes());
            s[40..44].copy_from_slice(&sh_link.to_le_bytes());
            s[44..48].copy_from_slice(&sh_info.to_le_bytes());
            s[48..56].copy_from_slice(&sh_addralign.to_le_bytes());
            s[56..64].copy_from_slice(&sh_entsize.to_le_bytes());
            buf.extend_from_slice(&s);
        };

        push_shdr(&mut buf, 0, SHT_NULL, 0, 0, 0, 0, 0, 0, 0);
        push_shdr(
            &mut buf,
            off_text,
            SHT_PROGBITS,
            SHF_ALLOC | SHF_EXECINSTR,
            text_off,
            code.len() as u64,
            0,
            0,
            16,
            0,
        );
        push_shdr(
            &mut buf,
            off_symtab,
            SHT_SYMTAB,
            0,
            symtab_off,
            symtab.len() as u64,
            3,
            1,
            8,
            24,
        );
        push_shdr(
            &mut buf,
            off_strtab,
            SHT_STRTAB,
            0,
            strtab_off,
            strtab.len() as u64,
            0,
            0,
            1,
            0,
        );
        if has_rela {
            push_shdr(
                &mut buf,
                off_rela,
                SHT_RELA,
                0,
                rela_off,
                rela.len() as u64,
                2,
                1,
                8,
                24,
            );
        }
        push_shdr(
            &mut buf,
            off_shstr,
            SHT_STRTAB,
            0,
            shstr_off,
            shstrtab.len() as u64,
            0,
            0,
            1,
            0,
        );

        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELFCLASS64;
        buf[5] = ELFDATA2LSB;
        buf[6] = EV_CURRENT;
        buf[16..18].copy_from_slice(&ET_REL.to_le_bytes());
        buf[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        buf[20..24].copy_from_slice(&u32::from(EV_CURRENT).to_le_bytes());
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[52..54].copy_from_slice(&64u16.to_le_bytes());
        buf[58..60].copy_from_slice(&64u16.to_le_bytes());
        buf[60..62].copy_from_slice(&shnum.to_le_bytes());
        buf[62..64].copy_from_slice(&shstr_idx.to_le_bytes());
        buf
    }

    #[test]
    fn direct_elf_emits_and_executes_pure_cranelift_object() {
        let dir = TestTempDir::new("pure");
        let obj_path = dir.path().join("pure.o");
        let out_path = dir.path().join("pure_bin");
        // mov eax, 42; ret
        let obj = build_minimal_elf_obj(&[0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3], None);
        fs::write(&obj_path, obj).expect("write obj");

        let emitted = try_emit_direct_elf(&[obj_path.as_path()], &out_path).expect("direct elf");
        assert_eq!(emitted, Some(()));
        let status = Command::new(&out_path).status().expect("run emitted elf");
        assert_eq!(status.code(), Some(42));
    }

    #[test]
    fn direct_elf_returns_none_when_external_symbol_referenced() {
        let dir = TestTempDir::new("ext");
        let obj_path = dir.path().join("ext.o");
        let out_path = dir.path().join("ext_bin");
        // call external_missing_fn; ret
        let obj = build_minimal_elf_obj(&[0xe8, 0x00, 0x00, 0x00, 0x00, 0xc3], Some(1));
        fs::write(&obj_path, obj).expect("write obj");

        let emitted = try_emit_direct_elf(&[obj_path.as_path()], &out_path).expect("direct elf");
        assert_eq!(emitted, None);
        assert!(!out_path.exists());
    }
}
