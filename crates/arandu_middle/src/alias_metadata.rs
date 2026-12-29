//! Backend-agnostic alias scopes, borrow windows, and function memory effect contracts.
//!
//! Computed by `arandu_mir` from `FuncBorrowFacts`, `PlaceAliasAnalysis`, and
//! `MemoryEffects`, and consumed by backends (`arandu_backend_llvm`, etc.)
//! without introducing a backend dependency on `arandu_mir`.

use std::collections::BTreeMap;

use crate::SymbolId;
use crate::amir::{BlockId, InstrId, LocalId, TempId};

/// Per-function scoped alias domain identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AliasScopeId(pub u32);

/// Start of an exclusive borrow (`&mut` / `BorrowMut`) scope within a function.
///
/// Backends such as LLVM lower this into `@llvm.experimental.noalias.scope.decl`
/// right before `decl_stmt`, unlocking vectorization across disjoint memory
/// accesses inside the borrow window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExclusiveBorrowWindow {
    pub scope_id: AliasScopeId,
    pub decl_block: BlockId,
    pub decl_stmt: InstrId,
    pub owner_local: LocalId,
    pub ref_temp: TempId,
}

/// Whole-function memory access attributes safe for codegen emission.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FuncMemoryAttrs {
    /// Function does not read or write caller-visible/global memory and cannot trap/diverge.
    pub read_none: bool,
    /// Function may read caller-visible/global memory but never writes it and cannot trap/diverge.
    pub read_only: bool,
    /// Function reads only memory directly pointed to by pointer/reference parameters
    /// (plus local stack allocas), never writes caller/global memory, and cannot trap/diverge.
    pub arg_mem_read_only: bool,
    /// Function may read/write only memory directly pointed to by pointer/reference parameters
    /// (plus local stack allocas) and never calls unknown functions or touches globals/heap.
    pub arg_mem_read_write: bool,
    /// Non-exported `mut ref` parameters guaranteed to satisfy `noalias`.
    pub no_alias_params: Vec<TempId>,
    /// Non-exported immutable `ref T` parameters proven not to mutate or escape.
    pub read_only_params: Vec<TempId>,
    /// Non-exported, non-address-taken internal large `Copy` (>16B) aggregate
    /// parameters proven read-only and non-escaping, passed indirectly as
    /// `readonly noalias` (`ABI.COPY-RO`).
    pub copy_ro_params: Vec<TempId>,
    /// Converged inclusive integer return interval `[min, max]` proven across
    /// every reachable return path, when the return type is an integer scalar.
    pub return_range: Option<(i128, i128)>,
    /// `true` when the return type is a pointer/reference and every reachable
    /// return path produces a provably non-null address.
    pub returns_non_null: bool,
}

/// Per-function alias & memory metadata bundle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FuncAliasMetadata {
    pub memory_attrs: FuncMemoryAttrs,
    /// Scopes declared unconditionally at function entry (`bb0`, when it has no
    /// predecessors), used for disjoint non-escaping `mut []T` slice parameters.
    pub entry_scopes: Vec<AliasScopeId>,
    pub windows: Vec<ExclusiveBorrowWindow>,
    pub stmt_alias_scopes: BTreeMap<InstrId, Vec<AliasScopeId>>,
    pub stmt_noalias_scopes: BTreeMap<InstrId, Vec<AliasScopeId>>,
}

/// Whole-program alias & memory metadata indexed deterministically by `SymbolId`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramAliasMetadata {
    pub funcs: BTreeMap<SymbolId, FuncAliasMetadata>,
}

impl ProgramAliasMetadata {
    #[must_use]
    pub fn for_func(&self, symbol: SymbolId) -> Option<&FuncAliasMetadata> {
        self.funcs.get(&symbol)
    }
}
