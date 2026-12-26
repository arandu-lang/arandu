use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;

use crate::Span;

/// `(module, member)` to the member, for namespace lookup.
pub type ModuleMembers = FxHashMap<(SmolStr, SmolStr), SymbolId>;
/// `(type, method)` to the associated function.
pub type AssociatedMembers = FxHashMap<(SymbolId, SmolStr), SymbolId>;
/// A named type to its type parameters, in declaration order.
pub type TypeParams = FxHashMap<SymbolId, smallvec::SmallVec<[SymbolId; 4]>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LocalSymbolId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SymbolId {
    pub file_id: crate::db::FileId,
    pub local_id: LocalSymbolId,
}

impl SymbolId {
    /// High bit of [`LocalSymbolId`]. Body checkers mint these ids from a
    /// span so parallel item typeck cannot collide, and they never occupy a
    /// dense slot in [`SymbolTable`]'s source vector.
    pub const SYNTHETIC_LOCAL_BIT: u32 = 0x8000_0000;
    /// Distinguishes deterministic `@Export` wrapper thunks from other
    /// synthetic functions (such as closures and derived methods).
    pub const EXPORT_THUNK_BIT: u32 = 0x4000_0000;

    pub const DUMMY: Self = Self {
        file_id: 0,
        local_id: LocalSymbolId(u32::MAX),
    };

    pub const fn new(file_id: crate::db::FileId, local_id: u32) -> Self {
        Self {
            file_id,
            local_id: LocalSymbolId(local_id),
        }
    }

    #[must_use]
    pub const fn is_synthetic(self) -> bool {
        self.local_id.0 & Self::SYNTHETIC_LOCAL_BIT != 0
    }

    /// Deterministic thunk [`SymbolId`] wrapping an `@Export` function
    /// whose ABI uses aggregates. Preserves `target.file_id`.
    #[must_use]
    pub const fn export_thunk_for(target: Self) -> Self {
        Self::new(
            target.file_id,
            Self::SYNTHETIC_LOCAL_BIT | Self::EXPORT_THUNK_BIT | (target.local_id.0 & 0x3FFF_FFFF),
        )
    }

    /// Extracts the underlying `@Export` target if `self` is an export thunk.
    #[must_use]
    pub const fn export_thunk_target(self) -> Option<Self> {
        let mask = Self::SYNTHETIC_LOCAL_BIT | Self::EXPORT_THUNK_BIT;
        if (self.local_id.0 & mask) == mask {
            Some(Self::new(self.file_id, self.local_id.0 & 0x3FFF_FFFF))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopeId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SymbolKind {
    Module,
    ImportValue,
    ImportType,
    Func,
    Const,
    StaticMut,
    TypeAlias,
    Struct,
    Enum,
    Interface,
    ExternFunc,
    Param,
    Local,
    Field,
    EnumVariant,
    TypeParam,
    ConstParam,
    NamespaceMember,
    AssociatedFunc,
}

impl SymbolKind {
    #[must_use]
    pub fn is_value(self) -> bool {
        matches!(
            self,
            SymbolKind::ImportValue
                | SymbolKind::Func
                | SymbolKind::Const
                | SymbolKind::StaticMut
                | SymbolKind::ExternFunc
                | SymbolKind::Param
                | SymbolKind::Local
                | SymbolKind::EnumVariant
                | SymbolKind::ConstParam
                | SymbolKind::NamespaceMember
        )
    }

    #[must_use]
    pub fn is_type(self) -> bool {
        matches!(
            self,
            SymbolKind::ImportType
                | SymbolKind::TypeAlias
                | SymbolKind::Struct
                | SymbolKind::Enum
                | SymbolKind::Interface
                | SymbolKind::TypeParam
                | SymbolKind::ConstParam
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum LangItem {
    Option,
    OptionSome,
    OptionNone,
    Result,
    ResultOk,
    ResultErr,
    Poll,
    PollReady,
    PollPending,
    Coroutine,
    String,
    Vec,
    Str,
    Slice,
    Char,
    Int,
    Float,
    Ptr,
    NonNull,
    Copy,
    Clone,
    Send,
    Sync,
    Eq,
    Display,
    /// Cooperative executor handle; its opaque ID is not a transfer proof.
    TaskHandle,
    Alloc,
    Free,
    U32,
    U64,
    Usize,
    I32,
    I64,
    /// Bit intrinsic explicitly declared with the compiler intrinsic ABI.
    /// Spelling alone must not replace an ordinary or foreign function call.
    BitIntrinsic,
    /// Atomic operation explicitly declared with the compiler intrinsic ABI.
    AtomicIntrinsic,
    /// Other compiler operations explicitly declared with the intrinsic ABI.
    CompilerIntrinsic,
    /// Canonical `std.testing.blackBox` optimization barrier.
    BlackBox,
    /// Closed native SIMD types from the canonical core module.
    VectorF32x4,
    VectorF64x2,
    VectorI32x4,
    VectorI16x8,
    VectorU8x16,
    VectorI64x2,
    /// SIMD operations explicitly declared with the intrinsic ABI.
    SimdIntrinsic,
    UnsafeCell,
    RwLock,
    Mutex,
    RwLockReadGuard,
    RwLockWriteGuard,
    MutexGuard,
    Condvar,
    Arc,
    ArcWeak,
    ThreadJob,
    ThreadSpawn,
    ThreadParkTimeout,
    ThreadPark,
    ThreadUnpark,
    /// Any other `std.thread` operation. Bare-metal targets reject the module.
    StdThread,
    /// Any `std.fs` operation. Bare-metal targets reject the module.
    StdFs,
    /// Owning closure `own (A) -> R` (RFC 0032, L3).
    Closure,
    /// Owning closure that may cross threads: `own (A) -> R + Send`.
    SendClosure,
    /// The `ThreadJob` that runs an owning `Send` closure without parameters;
    /// `thread.spawn(c)` wraps such a closure `c` in it.
    ClosureJob,
    /// Owning closure consumed by its call: `own once (A) -> R`.
    OnceClosure,
    /// `own once (A) -> R + Send`.
    SendOnceClosure,
    /// `a..b` as a value: `std.core.range.Range<T>`.
    Range,
    /// `a..=b` as a value: `std.core.range.RangeInclusive<T>`.
    RangeInclusive,
    /// `todo`: a typed hole, the expression the programmer has not written
    /// yet (RFC 0036, H1). Shadowed by any declaration named `todo`.
    Hole,
    /// Total ordering interface: `std.core.cmp.Ord`.
    Ord,
    /// Three-way comparison result enum: `std.core.cmp.Ordering`.
    Ordering,
    /// `Ordering.Less` variant.
    OrderingLess,
    /// `Ordering.Equal` variant.
    OrderingEqual,
    /// `Ordering.Greater` variant.
    OrderingGreater,
    /// Partial equality interface: `std.core.cmp.PartialEq`.
    PartialEq,
    /// Hashing interface: `std.core.hash.Hash`.
    Hash,
    /// Streaming hasher interface: `std.core.hash.Hasher`.
    Hasher,
    /// Debug formatting interface: `std.core.fmt.Debug`.
    Debug,
    /// Allocation-free formatter buffer: `std.core.fmt.Formatter`.
    Formatter,
    /// Formatting error enum: `std.core.fmt.FmtError`.
    FmtError,
    /// Zero-sized type marker: `std.core.marker.PhantomData`.
    PhantomData,
    /// Shared indexing operator: `std.core.ops.Index`.
    Index,
    /// Mutable indexing operator: `std.core.ops.IndexMut`.
    IndexMut,
    /// Primitive 32-bit float type (`f32`).
    F32,
    /// Primitive 64-bit float type (`f64`).
    F64,
    /// Internal runtime `extern "C"` bridge declared inside canonical `std.*` modules.
    StdRuntimeExtern,
}

/// What an owning closure type allows (RFC 0032, L3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwningClosureKind {
    /// `+ Send`: the closure may move to another thread.
    pub send: bool,
    /// `once`: the call consumes the closure.
    pub once: bool,
}

impl LangItem {
    /// The owning closure type this lang item spells, if any.
    #[must_use]
    pub const fn owning_closure(self) -> Option<OwningClosureKind> {
        match self {
            Self::Closure => Some(OwningClosureKind {
                send: false,
                once: false,
            }),
            Self::SendClosure => Some(OwningClosureKind {
                send: true,
                once: false,
            }),
            Self::OnceClosure => Some(OwningClosureKind {
                send: false,
                once: true,
            }),
            Self::SendOnceClosure => Some(OwningClosureKind {
                send: true,
                once: true,
            }),
            _ => None,
        }
    }

    /// The lang item of an owning closure type.
    #[must_use]
    pub const fn for_owning_closure(kind: OwningClosureKind) -> Self {
        match (kind.send, kind.once) {
            (false, false) => Self::Closure,
            (true, false) => Self::SendClosure,
            (false, true) => Self::OnceClosure,
            (true, true) => Self::SendOnceClosure,
        }
    }

    #[must_use]
    pub const fn vector_shape(self) -> Option<crate::types::VectorType> {
        use crate::types::VectorType;
        match self {
            Self::VectorF32x4 => Some(VectorType::F32x4),
            Self::VectorF64x2 => Some(VectorType::F64x2),
            Self::VectorI32x4 => Some(VectorType::I32x4),
            Self::VectorI16x8 => Some(VectorType::I16x8),
            Self::VectorU8x16 => Some(VectorType::U8x16),
            Self::VectorI64x2 => Some(VectorType::I64x2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub id: SymbolId,
    pub name: SmolStr,
    pub kind: SymbolKind,
    pub span: Span,
    pub scope: ScopeId,
    /// Source-level visibility retained after resolution for export filtering.
    pub visibility: crate::Visibility,
    /// Canonical core item classification (zero-indirection, 1 byte).
    pub lang_item: Option<LangItem>,
}

#[derive(Debug, Clone)]
pub struct Scope {
    pub parent: Option<ScopeId>,
    symbols: Vec<SymbolId>,
}

impl Scope {
    #[must_use]
    pub fn symbols(&self) -> &[SymbolId] {
        &self.symbols
    }
}

/// Flat, contiguous struct of canonical core type symbols.
/// Stored inline in SymbolTable without heap indirection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuiltinTypes {
    pub option: Option<SymbolId>,
    pub result: Option<SymbolId>,
    pub poll: Option<SymbolId>,
    pub coroutine: Option<SymbolId>,
    pub string: Option<SymbolId>,
    pub vec: Option<SymbolId>,
    pub str_type: Option<SymbolId>,
    pub slice_type: Option<SymbolId>,
    pub char_type: Option<SymbolId>,
    pub int_type: Option<SymbolId>,
    pub float_type: Option<SymbolId>,
    pub f32_type: Option<SymbolId>,
    pub f64_type: Option<SymbolId>,
    pub ptr_type: Option<SymbolId>,
    pub u32_type: Option<SymbolId>,
    pub u64_type: Option<SymbolId>,
    pub usize_type: Option<SymbolId>,
    pub i32_type: Option<SymbolId>,
    pub i64_type: Option<SymbolId>,
}

#[derive(Debug, Clone)]
pub struct SymbolTable {
    pub file_id: crate::db::FileId,
    scopes: Vec<Scope>,
    symbols: Vec<Symbol>,
    /// Span-derived symbols that are not dense source locals. Empty for every
    /// program that does not synthesize a thread capture.
    synthetic_symbols: FxHashMap<u32, Symbol>,
    /// Symbols of other files. Shared between the tables cloned from one
    /// another until one of them registers a symbol, so a consumer can tell
    /// equal import sets apart by pointer; mutate through
    /// [`SymbolTable::imported_symbols_mut`].
    pub imported_symbols: std::sync::Arc<FxHashMap<SymbolId, Symbol>>,
    /// Shared like [`Self::imported_symbols`]; mutate through
    /// [`SymbolTable::module_members_mut`].
    pub module_members: std::sync::Arc<ModuleMembers>,
    /// Module aliases whose source import failed. Semantic passes use this
    /// error state to avoid diagnosing members of the same failed import.
    pub unresolved_module_aliases: std::collections::BTreeSet<SmolStr>,
    /// Shared like [`Self::imported_symbols`]; mutate through
    /// [`SymbolTable::associated_members_mut`].
    pub associated_members: std::sync::Arc<AssociatedMembers>,
    /// Interface symbols declared with the `sealed` modifier.
    pub sealed_interfaces: FxHashSet<SymbolId>,
    /// Explicit type/interface implementation declarations.
    pub interface_implementations: FxHashSet<(SymbolId, SymbolId)>,
    /// Canonical backend identities of functions and nominal type arguments,
    /// computed once from defining module paths, never from import aliases.
    pub host_function_names: FxHashMap<SymbolId, SmolStr>,
    /// Functions published to the linker by `@Export`. Every other definition
    /// keeps internal linkage, so a module never leaks symbols it did not
    /// explicitly export.
    pub exported_functions: FxHashSet<SymbolId>,
    /// Functions marked `@Cold` to suppress inlining and emit cold-path hints.
    pub cold_functions: FxHashSet<SymbolId>,
    /// Functions marked `@TargetFeature(...)` with canonical, sorted, deduplicated feature names.
    pub target_feature_functions: FxHashMap<SymbolId, Vec<String>>,
    /// Functions invoked by tooling rather than source calls (`@Test`, `@Benchmark`).
    pub tooling_entrypoints: FxHashSet<SymbolId>,
    pub module_scopes: FxHashMap<SymbolId, ScopeId>,
    /// Type-parameter symbols for named types (`struct` / `enum` / …), in declaration order.
    /// Used so methods on `Box<T>` can import `T` into their type scope.
    /// Shared like [`Self::imported_symbols`]; mutate through
    /// [`SymbolTable::type_params_mut`].
    pub type_params: std::sync::Arc<TypeParams>,
    global_scope_id: ScopeId,
    pub builtins: BuiltinTypes,
    pub builtin_alloc: Option<SymbolId>,
    pub builtin_free: Option<SymbolId>,
    /// Whether this file was loaded from a trusted standard-library source.
    /// Grants `extern "arandu-intrinsic"` authority without inspecting module names.
    pub trusted_stdlib: bool,
}

impl Default for SymbolTable {
    fn default() -> Self {
        Self::new(0)
    }
}

impl SymbolTable {
    #[must_use]
    pub fn new(file_id: crate::db::FileId) -> Self {
        Self {
            file_id,
            scopes: vec![Scope {
                parent: None,
                symbols: Vec::new(),
            }],
            symbols: Vec::new(),
            synthetic_symbols: FxHashMap::default(),
            imported_symbols: std::sync::Arc::default(),
            module_members: std::sync::Arc::default(),
            unresolved_module_aliases: std::collections::BTreeSet::new(),
            associated_members: std::sync::Arc::default(),
            sealed_interfaces: FxHashSet::default(),
            interface_implementations: FxHashSet::default(),
            host_function_names: FxHashMap::default(),
            exported_functions: FxHashSet::default(),
            cold_functions: FxHashSet::default(),
            target_feature_functions: FxHashMap::default(),
            tooling_entrypoints: FxHashSet::default(),
            module_scopes: FxHashMap::default(),
            type_params: std::sync::Arc::default(),
            global_scope_id: ScopeId(0),
            builtins: BuiltinTypes::default(),
            builtin_alloc: None,
            builtin_free: None,
            trusted_stdlib: false,
        }
    }
}

mod define;
mod lookup;

#[cfg(test)]
mod tests {
    use super::*;
    const S: Span = Span::new(0, 0, 0);

    #[test]
    fn new_table_has_global_scope() {
        let table = SymbolTable::new(0);
        assert_eq!(table.global_scope(), ScopeId(0));
    }

    #[test]
    fn define_and_get_symbol() {
        let mut table = SymbolTable::new(0);
        let id = table
            .define(ScopeId(0), "foo", SymbolKind::Func, S)
            .unwrap();
        assert_eq!(id, SymbolId::new(0, 0));
        assert_eq!(table.get(id).name, "foo");
        assert_eq!(table.get(id).kind, SymbolKind::Func);
    }

    #[test]
    fn define_duplicate_in_same_scope_fails() {
        let mut table = SymbolTable::new(0);
        table
            .define(ScopeId(0), "dup", SymbolKind::Const, S)
            .unwrap();
        let result = table.define(ScopeId(0), "dup", SymbolKind::Const, S);
        assert!(result.is_err());
    }

    #[test]
    fn lookup_any_walks_scope_chain() {
        let mut table = SymbolTable::new(0);
        let outer = ScopeId(0);
        let inner = table.new_scope(outer);
        table.define(outer, "a", SymbolKind::Const, S).unwrap();
        assert!(table.lookup_any(inner, "a").is_some());
    }

    #[test]
    fn lookup_any_not_found() {
        let table = SymbolTable::new(0);
        assert!(table.lookup_any(ScopeId(0), "nonexistent").is_none());
    }

    #[test]
    fn lookup_value_skips_type_symbols() {
        let mut table = SymbolTable::new(0);
        table
            .define(ScopeId(0), "MyType", SymbolKind::Struct, S)
            .unwrap();
        assert!(table.lookup_value(ScopeId(0), "MyType").is_none());
        assert!(table.lookup_type(ScopeId(0), "MyType").is_some());
    }

    #[test]
    fn new_scope_increases_scope_count() {
        let mut table = SymbolTable::new(0);
        assert_eq!(table.scopes.len(), 1);
        let child = table.new_scope(ScopeId(0));
        assert_eq!(child, ScopeId(1));
        assert_eq!(table.scopes.len(), 2);
    }

    #[test]
    fn module_members_basic() {
        let mut table = SymbolTable::new(0);
        let id = table.define_module_member("mod1", "foo", S).unwrap();
        assert_eq!(table.lookup_module_member("mod1", "foo"), Some(id));
        assert_eq!(table.lookup_module_member("mod1", "bar"), None);
    }

    #[test]
    fn associated_members_basic() {
        let mut table = SymbolTable::new(0);
        let struct_id = table
            .define(ScopeId(0), "MyStruct", SymbolKind::Struct, S)
            .unwrap();
        let id = table
            .define_associated_member(struct_id, "method", S)
            .unwrap();
        assert_eq!(
            table.lookup_associated_member(struct_id, "method"),
            Some(id)
        );
    }

    #[test]
    fn value_candidates_filters_type() {
        let mut table = SymbolTable::new(0);
        table
            .define(ScopeId(0), "fn1", SymbolKind::Func, S)
            .unwrap();
        table
            .define(ScopeId(0), "St", SymbolKind::Struct, S)
            .unwrap();
        let vals = table.value_candidates(ScopeId(0));
        assert_eq!(vals.len(), 1);
        assert_eq!(vals[0].name, "fn1");
    }

    #[test]
    fn type_candidates_filters_value() {
        let mut table = SymbolTable::new(0);
        table
            .define(ScopeId(0), "fn1", SymbolKind::Func, S)
            .unwrap();
        table
            .define(ScopeId(0), "St", SymbolKind::Struct, S)
            .unwrap();
        let types = table.type_candidates(ScopeId(0));
        assert_eq!(types.len(), 1);
        assert_eq!(types[0].name, "St");
    }

    #[test]
    fn merge_from_basic() {
        let mut table1 = SymbolTable::new(0);
        let mut table2 = SymbolTable::new(0);
        let _id = table2
            .define(ScopeId(0), "other", SymbolKind::Const, S)
            .unwrap();
        let len_before = table1.symbols.len();
        table1.merge_from(table2);
        assert_eq!(table1.symbols.len(), len_before + 1);
        assert!(table1.lookup_any(ScopeId(0), "other").is_some());
    }

    #[test]
    fn iter_includes_all_symbols() {
        let mut table = SymbolTable::new(0);
        table.define(ScopeId(0), "a", SymbolKind::Func, S).unwrap();
        table.define(ScopeId(0), "b", SymbolKind::Const, S).unwrap();
        let names: Vec<&str> = table.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
    }

    #[test]
    fn kind_classification() {
        assert!(SymbolKind::Func.is_value());
        assert!(!SymbolKind::Func.is_type());
        assert!(SymbolKind::Struct.is_type());
        assert!(!SymbolKind::Struct.is_value());
        assert!(SymbolKind::Local.is_value());
        assert!(SymbolKind::TypeParam.is_type());
    }
}
