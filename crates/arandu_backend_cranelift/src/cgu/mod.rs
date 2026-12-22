//! Partitioned Ahead-Of-Time (AOT) Code Generation Units (CGUs).
//!
//! A CGU digest is a versioned, canonical encoding of machine-code inputs. It
//! deliberately excludes source spans and diagnostics, while including the
//! compiler identity, target, optimization policy, AMIR, concrete layouts and
//! direct-callee signatures.

use crate::aot::{AotOptimization, CraneliftObjectBackend};
use crate::jit::isa::codegen_ice;
use arandu_middle::amir::{AmirFunc, AmirProgram};
use arandu_middle::type_context::CodegenTypeContext;
use arandu_middle::{Diagnostic, SymbolId, SymbolTable};
use target_lexicon::Triple;

pub(crate) mod dependencies;

mod hash_func;
mod hash_rvalue;
mod hash_stmt;
mod hash_type;

// v7: functions of x86-64 ELF/PE and AArch64 Mach-O CGUs are padded to their
// `slot_capacity`, and the Cranelift identity reflects 0.138.0.
const CGU_HASH_SCHEMA: &[u8] = b"arandu-cgu-input-v7\0";
const CRANELIFT_IDENTITY: &[u8] = b"cranelift-0.138.0\0";

/// Trap instruction bytes that pad each defined dev CGU function up to its
/// [`slot_capacity`], so a jump into unused slot space traps cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotPadding {
    /// x86-64 `int3` (`0xCC`) — ELF and PE/COFF.
    X86Int3,
    /// AArch64 `brk #0` (`0x00, 0x00, 0x20, 0xD4`) — Mach-O arm64.
    Aarch64Brk0,
}

impl SlotPadding {
    /// Returns the slot padding sequence for targets that support in-place
    /// patching, or `None` where dev binaries are never patched in place.
    #[must_use]
    pub const fn for_target(target: &Triple) -> Option<Self> {
        match (target.architecture, target.binary_format) {
            (
                target_lexicon::Architecture::X86_64,
                target_lexicon::BinaryFormat::Elf | target_lexicon::BinaryFormat::Coff,
            ) => Some(Self::X86Int3),
            (target_lexicon::Architecture::Aarch64(_), target_lexicon::BinaryFormat::Macho) => {
                Some(Self::Aarch64Brk0)
            }
            _ => None,
        }
    }

    /// Raw trap instruction bytes to repeat up to `slot_capacity`.
    #[must_use]
    pub const fn bytes(self) -> &'static [u8] {
        match self {
            Self::X86Int3 => &[0xCC],
            Self::Aarch64Brk0 => &[0x00, 0x00, 0x20, 0xD4],
        }
    }
}

/// Shared, read-only index built once per partitioned build (INC.3e).
///
/// Gives each CGU O(1) lookup of its own function and its direct-callee
/// signatures without repeatedly scanning the full [`AmirProgram`] or cloning
/// per-unit state.
pub struct CguProgramIndex<'a> {
    pub(crate) program: &'a AmirProgram,
    pub(crate) funcs_by_symbol: rustc_hash::FxHashMap<SymbolId, usize>,
    pub(crate) gen_shutdown: bool,
}

impl<'a> CguProgramIndex<'a> {
    /// Builds the shared index once for all CGUs of `program`.
    #[must_use]
    pub fn new(
        program: &'a AmirProgram,
        symbols: &SymbolTable,
        type_info: &dyn CodegenTypeContext,
    ) -> Self {
        let mut funcs_by_symbol = rustc_hash::FxHashMap::with_capacity_and_hasher(
            program.funcs.len(),
            Default::default(),
        );
        for (index, func) in program.funcs.iter().enumerate() {
            funcs_by_symbol.insert(func.symbol, index);
        }
        let gen_shutdown = crate::jit::symbols::gen_shutdown_required(program, symbols, type_info);
        Self {
            program,
            funcs_by_symbol,
            gen_shutdown,
        }
    }

    /// Returns the functions to partition into individual CGUs.
    #[must_use]
    pub fn funcs(&self) -> &'a [AmirFunc] {
        &self.program.funcs
    }

    /// Whether the program has `static mut` items requiring a [`STATICS_UNIT`].
    #[must_use]
    pub fn has_statics(&self) -> bool {
        !self.program.statics.is_empty()
    }
}

/// Capacity of a function slot holding `code` bytes: the smallest of a fixed
/// sequence of 16-byte multiples, each about 1.25 times the previous. It
/// depends only on the code size, so a clean build reproduces the slot a
/// patched executable keeps for an edited body of the same class.
#[must_use]
pub fn slot_capacity(code: usize) -> usize {
    let mut class = 16;
    while class < code {
        class = (class + class / 4).next_multiple_of(16).max(class + 16);
    }
    class
}

/// Key of the unit that defines every `static mut` of the program. It is no
/// source symbol, so no function unit can collide with it.
pub const STATICS_UNIT: SymbolId = SymbolId::new(u32::MAX, u32::MAX - 1);

/// A discrete compilation unit corresponding to one function or item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodegenUnit {
    /// Human-readable identity of this unit (e.g. `main` or `math_add`).
    pub name: String,
    /// Canonical `SymbolId` of the primary function.
    pub symbol: SymbolId,
    /// BLAKE3 digest of every machine-code input represented by this CGU.
    pub hash: String,
}

/// Partition `program` into individual [`CodegenUnit`]s with deterministic hashes.
pub fn partition_program(
    program: &AmirProgram,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    toolchain_fingerprint: &str,
) -> Vec<CodegenUnit> {
    let mut units = Vec::with_capacity(program.funcs.len());

    for func in &program.funcs {
        units.push(codegen_unit(
            func,
            program,
            symbols,
            type_info,
            target,
            optimization,
            toolchain_fingerprint,
        ));
    }
    if !program.statics.is_empty() {
        units.push(statics_unit(
            program,
            type_info,
            target,
            toolchain_fingerprint,
        ));
    }

    units
}

/// The unit holding the data of every `static mut`: an edit of an initial
/// value changes only this unit; function units name the storage only.
pub fn statics_unit(
    program: &AmirProgram,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    toolchain_fingerprint: &str,
) -> CodegenUnit {
    let mut hash = StableHash::new();
    hash.bytes(CGU_HASH_SCHEMA);
    hash.bytes(CRANELIFT_IDENTITY);
    hash.str(toolchain_fingerprint);
    hash.str(&target.to_string());
    hash.str("statics");
    let little = target
        .endianness()
        .is_ok_and(|endianness| endianness == target_lexicon::Endianness::Little);
    let pointer = target
        .pointer_width()
        .map_or(8, |width| u64::from(width.bytes()));
    for item in &program.statics {
        hash.str(&item.name);
        match arandu_middle::ctfe::const_value_bytes(
            &item.init,
            item.ty,
            type_info.type_interner(),
            type_info,
            arandu_middle::layout::DataLayout::ptr_width(pointer),
            little,
        ) {
            Some(image) => {
                hash.u64(image.alignment);
                hash.bytes(&image.bytes);
                let objects = std::iter::once((&image.relocations, &[][..])).chain(
                    image
                        .objects
                        .iter()
                        .map(|object| (&object.relocations, &object.bytes[..])),
                );
                for (relocations, bytes) in objects {
                    hash.u64(bytes.len() as u64);
                    hash.bytes(bytes);
                    hash.u64(relocations.len() as u64);
                    for relocation in relocations {
                        hash.u64(relocation.offset);
                        hash.u64(relocation.target as u64);
                    }
                }
                for object in &image.objects {
                    hash.u64(object.alignment);
                }
            }
            None => hash.tag(255),
        }
    }
    CodegenUnit {
        name: "__arandu_statics".to_owned(),
        symbol: STATICS_UNIT,
        hash: hash.finish(),
    }
}

/// The [`CodegenUnit`] of one function using a shared [`CguProgramIndex`]
/// (INC.3e), avoiding per-unit scans of `program.funcs`.
pub fn codegen_unit_indexed(
    func: &AmirFunc,
    index: &CguProgramIndex<'_>,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    toolchain_fingerprint: &str,
) -> CodegenUnit {
    let name = symbols.try_get(func.symbol).map_or_else(
        || format!("symbol_{}_{}", func.symbol.file_id, func.symbol.local_id.0),
        |symbol| symbols.host_func_name(symbol).to_owned(),
    );
    CodegenUnit {
        name,
        symbol: func.symbol,
        hash: compute_cgu_hash_inner(
            func,
            index.program,
            Some(&index.funcs_by_symbol),
            Some(index.gen_shutdown),
            symbols,
            type_info,
            target,
            optimization,
            toolchain_fingerprint,
        ),
    }
}

/// The [`CodegenUnit`] of one function of `program`; [`partition_program`]
/// maps it over every function, and a caller may map it in parallel.
pub fn codegen_unit(
    func: &AmirFunc,
    program: &AmirProgram,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    toolchain_fingerprint: &str,
) -> CodegenUnit {
    let name = symbols.try_get(func.symbol).map_or_else(
        || format!("symbol_{}_{}", func.symbol.file_id, func.symbol.local_id.0),
        |symbol| symbols.host_func_name(symbol).to_owned(),
    );
    CodegenUnit {
        name,
        symbol: func.symbol,
        hash: compute_cgu_hash(
            func,
            program,
            symbols,
            type_info,
            target,
            optimization,
            toolchain_fingerprint,
        ),
    }
}

/// Compute a stable digest for one function's complete machine-code inputs.
pub fn compute_cgu_hash(
    func: &AmirFunc,
    program: &AmirProgram,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    toolchain_fingerprint: &str,
) -> String {
    compute_cgu_hash_inner(
        func,
        program,
        None,
        None,
        symbols,
        type_info,
        target,
        optimization,
        toolchain_fingerprint,
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_cgu_hash_inner(
    func: &AmirFunc,
    program: &AmirProgram,
    funcs_by_symbol: Option<&rustc_hash::FxHashMap<SymbolId, usize>>,
    precomputed_gen_shutdown: Option<bool>,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    toolchain_fingerprint: &str,
) -> String {
    let mut hash = StableHash::new();
    hash.bytes(CGU_HASH_SCHEMA);
    hash.bytes(CRANELIFT_IDENTITY);
    hash.str(toolchain_fingerprint);
    hash.str(&target.to_string());
    hash.tag(match optimization {
        AotOptimization::Baseline => 0,
        AotOptimization::Speed => 1,
        AotOptimization::Size => 2,
    });

    let mut context = HashContext {
        hash: &mut hash,
        program,
        funcs_by_symbol,
        symbols,
        type_info,
        named_type_stack: Vec::new(),
    };
    context.func(func);
    context.direct_callee_signatures(func);
    if symbols
        .try_get(func.symbol)
        .is_some_and(|symbol| symbol.name == "main")
    {
        let gen_shutdown = precomputed_gen_shutdown.unwrap_or_else(|| {
            crate::jit::symbols::gen_shutdown_required(program, symbols, type_info)
        });
        context.hash.bool(gen_shutdown);
    }
    // Object emission uses this same function-local declaration closure.
    // ABI/layout and implicit destructor dependencies remain in the digest;
    // unrelated declarations no longer affect object metadata or the key.
    hash.finish()
}

struct StableHash(blake3::Hasher);

impl StableHash {
    fn new() -> Self {
        Self(blake3::Hasher::new())
    }

    fn tag(&mut self, value: u8) {
        self.0.update(&[value]);
    }

    fn bool(&mut self, value: bool) {
        self.tag(u8::from(value));
    }

    fn u32(&mut self, value: u32) {
        self.0.update(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.update(&value.to_le_bytes());
    }

    fn usize(&mut self, value: usize) {
        match u64::try_from(value) {
            Ok(value) => {
                self.tag(0);
                self.u64(value);
            }
            Err(_) => self.tag(1),
        }
    }

    fn i128(&mut self, value: i128) {
        self.0.update(&value.to_le_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.usize(value.len());
        self.0.update(value);
    }

    fn str(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }

    fn finish(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

struct HashContext<'a> {
    hash: &'a mut StableHash,
    program: &'a AmirProgram,
    funcs_by_symbol: Option<&'a rustc_hash::FxHashMap<SymbolId, usize>>,
    symbols: &'a SymbolTable,
    type_info: &'a dyn CodegenTypeContext,
    named_type_stack: Vec<SymbolId>,
}

/// Compile a single [`CodegenUnit`] into an in-memory relocatable object.
pub fn compile_cgu(
    unit: &CodegenUnit,
    program: &AmirProgram,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
) -> Result<Vec<u8>, Diagnostic> {
    compile_cgu_measured(unit, program, symbols, type_info, target, optimization)
        .map(|(object, _)| object)
}

/// [`compile_cgu`] with the code bytes of its padded functions before their
/// padding: what an edit grows or shrinks, while the slot shows only its class.
pub fn compile_cgu_measured(
    unit: &CodegenUnit,
    program: &AmirProgram,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
) -> Result<(Vec<u8>, u64), Diagnostic> {
    compile_cgu_inner(
        unit,
        program,
        None,
        None,
        symbols,
        type_info,
        target,
        optimization,
        &arandu_codegen::TargetCpuConfig::default(),
    )
}

/// Compiles a single [`CodegenUnit`] using a shared [`CguProgramIndex`]
/// (INC.3e), touching only the unit's own function and its direct-callee
/// declarations in O(|closure|) time.
pub fn compile_cgu_indexed_measured(
    unit: &CodegenUnit,
    index: &CguProgramIndex<'_>,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
) -> Result<(Vec<u8>, u64), Diagnostic> {
    compile_cgu_indexed_measured_with_config(
        unit,
        index,
        symbols,
        type_info,
        target,
        optimization,
        &arandu_codegen::TargetCpuConfig::default(),
    )
}

/// Variant of [`compile_cgu_indexed_measured`] taking an explicit [`arandu_codegen::TargetCpuConfig`].
#[allow(clippy::too_many_arguments)]
pub fn compile_cgu_indexed_measured_with_config(
    unit: &CodegenUnit,
    index: &CguProgramIndex<'_>,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    cpu: &arandu_codegen::TargetCpuConfig,
) -> Result<(Vec<u8>, u64), Diagnostic> {
    compile_cgu_inner(
        unit,
        index.program,
        Some(&index.funcs_by_symbol),
        Some(index.gen_shutdown),
        symbols,
        type_info,
        target,
        optimization,
        cpu,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_cgu_inner(
    unit: &CodegenUnit,
    program: &AmirProgram,
    funcs_by_symbol: Option<&rustc_hash::FxHashMap<SymbolId, usize>>,
    precomputed_gen_shutdown: Option<bool>,
    symbols: &SymbolTable,
    type_info: &dyn CodegenTypeContext,
    target: &Triple,
    optimization: AotOptimization,
    cpu: &arandu_codegen::TargetCpuConfig,
) -> Result<(Vec<u8>, u64), Diagnostic> {
    let backend =
        CraneliftObjectBackend::for_target_with_config(target.clone(), optimization, cpu)?;
    let mut compiler = backend.into_compiler();
    compiler.slot_padding = SlotPadding::for_target(target);

    compiler.compile_filtered_module_indexed(
        program,
        symbols,
        type_info,
        Some(&[unit.symbol]),
        funcs_by_symbol,
        precomputed_gen_shutdown,
    )?;

    let code_bytes = compiler.code_bytes;
    let product = compiler.module.finish();
    let object = product.emit().map_err(|error| {
        codegen_ice(format!(
            "failed to emit CGU object '{}' for target '{target}': {error}",
            unit.name
        ))
    })?;
    Ok((object, code_bytes))
}

#[cfg(test)]
mod tests {
    use super::{SlotPadding, slot_capacity};
    use std::str::FromStr;

    /// Classes are 16-byte multiples, grow by about a quarter and always
    /// hold the code; equal sizes always share a class.
    #[test]
    fn slot_classes_hold_the_code_and_grow_by_a_quarter() {
        let mut previous = 0;
        for code in 0..20_000 {
            let class = slot_capacity(code);
            assert!(
                class >= code && class.is_multiple_of(16),
                "{code} -> {class}"
            );
            assert!(class >= previous, "classes are monotonic");
            assert!(code < 64 || class * 4 <= code * 5 + 64, "{code} -> {class}");
            previous = class;
        }
        assert_eq!(slot_capacity(100), slot_capacity(110));
    }

    #[test]
    fn slot_padding_selects_target_trap_instructions() {
        let linux_x64 = target_lexicon::Triple::from_str("x86_64-unknown-linux-gnu").unwrap();
        let macos_arm64 = target_lexicon::Triple::from_str("aarch64-apple-darwin").unwrap();
        let win_x64 = target_lexicon::Triple::from_str("x86_64-pc-windows-msvc").unwrap();
        let wasm = target_lexicon::Triple::from_str("wasm32-wasip1").unwrap();

        assert_eq!(
            SlotPadding::for_target(&linux_x64),
            Some(SlotPadding::X86Int3)
        );
        assert_eq!(SlotPadding::X86Int3.bytes(), &[0xCC]);

        assert_eq!(
            SlotPadding::for_target(&macos_arm64),
            Some(SlotPadding::Aarch64Brk0)
        );
        assert_eq!(SlotPadding::Aarch64Brk0.bytes(), &[0x00, 0x00, 0x20, 0xD4]);

        assert_eq!(
            SlotPadding::for_target(&win_x64),
            Some(SlotPadding::X86Int3)
        );
        assert_eq!(SlotPadding::for_target(&wasm), None);
    }
}
