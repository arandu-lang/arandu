//! C backend: AMIR → portable C translation unit.
//!
//! Target layout is explicit via [`arandu_middle::layout::DataLayout`]. Use
//! [`emit_c`] with [`LayoutEngine::host`] for host parity or
//! [`DataLayout::i686_sysv`] / [`DataLayout::ptr_width`] for cross targets.
//!
//! [`CEmitBackend`] adapts the same emission to the backend-agnostic
//! [`CodegenBackend`] contract from `arandu_codegen`.

pub mod emitter;

pub use emitter::CEmitter;

use arandu_codegen::{CodegenBackend, CompiledCode};
use arandu_middle::Diagnostic;
use arandu_middle::SymbolTable;
use arandu_middle::amir::AmirProgram;
use arandu_middle::layout::{DataLayout, LayoutEngine, StructLayoutProvider};
use arandu_middle::type_context::CodegenTypeContext;
use arandu_middle::types::TypeInterner;

/// Code generation formatting style for emitted C functions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CStyle {
    /// Label-per-block CFG lowering (`bbN:` + `goto bbN;`).
    #[default]
    Flat,
    /// Structured control flow (`if`/`else`, `while`, `switch`, `break`, `continue`)
    /// via Beyond Relooper + collision-free source local names (`RFC 0018`).
    Pretty,
}

/// Emit a full C translation unit for `program` under `data_layout`.
///
/// Cranelift does not use this path; call with [`DataLayout::host`] only when
/// comparing host C to host JIT. For 32-bit / i686 portable C, pass the
/// matching [`DataLayout`] (emit-only unless a matching C toolchain is used).
pub fn emit_c(
    program: &AmirProgram,
    symbols: &SymbolTable,
    provider: &dyn StructLayoutProvider,
    interner: &TypeInterner,
    data_layout: DataLayout,
) -> Result<String, Diagnostic> {
    if let Some(issue) = arandu_middle::validate_amir_program(program, symbols, interner)
        .into_iter()
        .next()
    {
        return Err(issue);
    }
    let engine = LayoutEngine::from_data_layout(data_layout);
    CEmitter::new(program, symbols, &engine, provider, interner).emit()
}

/// Emit a full C translation unit with access to the full [`CodegenTypeContext`].
pub fn emit_c_with_context(
    program: &AmirProgram,
    symbols: &SymbolTable,
    types: &dyn CodegenTypeContext,
    data_layout: DataLayout,
) -> Result<String, Diagnostic> {
    emit_c_with_style(program, symbols, types, data_layout, CStyle::Flat)
}

/// Emit a full C translation unit using the explicit [`CStyle`] (`Flat` or `Pretty`).
pub fn emit_c_with_style(
    program: &AmirProgram,
    symbols: &SymbolTable,
    types: &dyn CodegenTypeContext,
    data_layout: DataLayout,
    style: CStyle,
) -> Result<String, Diagnostic> {
    emit_c_with_style_and_alias_metadata(program, symbols, types, data_layout, style, None)
}

/// Emit a full C translation unit with explicit [`CStyle`] and optional
/// interprocedural alias/memory metadata (`AR_CONST`, `AR_PURE`, `AR_RESTRICT`).
pub fn emit_c_with_style_and_alias_metadata(
    program: &AmirProgram,
    symbols: &SymbolTable,
    types: &dyn CodegenTypeContext,
    data_layout: DataLayout,
    style: CStyle,
    alias_metadata: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> Result<String, Diagnostic> {
    let interner = types.type_interner();
    if let Some(issue) = arandu_middle::validate_amir_program(program, symbols, interner)
        .into_iter()
        .next()
    {
        return Err(issue);
    }
    let engine = LayoutEngine::from_data_layout(data_layout);
    let mut emitter = CEmitter::new(program, symbols, &engine, types, interner)
        .with_type_context(types)
        .with_style(style);
    if let Some(meta) = alias_metadata {
        emitter = emitter.with_alias_metadata(meta);
    }
    emitter.emit()
}

/// [`CodegenBackend`] adapter around [`emit_c`].
///
/// Holds the explicit target [`DataLayout`]; the [`CodegenTypeContext`]
/// provides both the struct-layout provider and the interner.
pub struct CEmitBackend {
    data_layout: DataLayout,
}

impl CEmitBackend {
    #[must_use]
    pub fn new(data_layout: DataLayout) -> Self {
        Self { data_layout }
    }
}

/// Source-level compilation output: a full C translation unit.
#[derive(Debug, Clone)]
pub struct CTranslationUnit(pub String);

impl CompiledCode for CTranslationUnit {
    unsafe fn get_fn<F>(&self, _name: &str) -> Option<F> {
        // Source output carries no callable handles; execution parity comes
        // from compiling the unit with an external C toolchain (see
        // `tests/parity_tests.rs`).
        None
    }
}

impl CodegenBackend for CEmitBackend {
    type CompilationOutput = CTranslationUnit;

    fn compile(
        self,
        program: &AmirProgram,
        symbols: &SymbolTable,
        types: &dyn CodegenTypeContext,
    ) -> Result<Self::CompilationOutput, Diagnostic> {
        emit_c_with_context(program, symbols, types, self.data_layout).map(CTranslationUnit)
    }
}
