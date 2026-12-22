use super::local::{LocalId, TempId};
use crate::Span;
use crate::SymbolId;
use crate::literal_pool::LiteralId;
use crate::ops::{BinaryOp, UnaryOp};
use crate::types::TypeId;
use smallvec::SmallVec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmirPlace {
    pub local: LocalId,
    pub projections: SmallVec<[AmirProjection; 2]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmirProjection {
    Field(SymbolId),
    /// Select an enum discriminant during pattern-driven place projection.
    /// It has no address offset; the next `Payload` projection selects a field.
    Variant(usize),
    /// Select one field from the active enum payload.
    Payload {
        variant_tag: usize,
        index: usize,
        field_ty: TypeId,
        /// Present for multi-field enum payloads, whose storage is a tuple.
        tuple_ty: Option<TypeId>,
    },
    /// Select one tuple element by its target-layout field index.
    TupleField(usize),
    Index {
        index: AmirOperand,
        in_bounds: bool,
    },
    /// Select a statically-known array element. Drop elaboration uses this to
    /// materialize element cleanup without requiring a literal-pool context.
    IndexConstant(usize),
    /// One level of indirection: base local holds a pointer (BC.4a heap/`ptr`).
    /// Address of place = value of local (+ later field/index offsets).
    Deref,
}

#[derive(Debug, Clone)]
pub enum AmirRvalue {
    Use(AmirOperand),
    /// Pure lane-wise arithmetic, with wrapping integer semantics.
    VectorOp {
        op: VectorOp,
        left: AmirOperand,
        right: AmirOperand,
    },
    /// Bitwise select; mask is U8x16 and true/false have the result shape.
    VectorSelect {
        mask: AmirOperand,
        if_true: AmirOperand,
        if_false: AmirOperand,
    },
    /// Scalar conditional select (`condition ? if_true : if_false`); `condition`
    /// is `Bool` and both arms match the pure scalar result type.
    Select {
        condition: AmirOperand,
        if_true: AmirOperand,
        if_false: AmirOperand,
    },
    /// Ordered lane comparisons (except Ne, which is unordered for NaN).
    /// Produces U8x16 with every byte of a true lane set to 0xff.
    VectorCompare {
        op: VectorCompareOp,
        left: AmirOperand,
        right: AmirOperand,
    },
    VectorSplat {
        value: AmirOperand,
    },
    /// Byte shuffle over the concatenation of two 128-bit vectors; indices < 32.
    VectorShuffle {
        left: AmirOperand,
        right: AmirOperand,
        mask: [u8; 16],
    },
    VectorExtractLane {
        vector: AmirOperand,
        lane: u8,
    },
    VectorInsertLane {
        vector: AmirOperand,
        lane: u8,
        value: AmirOperand,
    },
    VectorBitmask {
        vector: AmirOperand,
    },
    VectorLoadUnaligned {
        source: AmirOperand,
    },
    VectorUnary {
        op: VectorUnaryOp,
        operand: AmirOperand,
    },
    VectorShift {
        op: VectorShiftOp,
        vector: AmirOperand,
        amount: AmirOperand,
    },
    VectorFma {
        a: AmirOperand,
        b: AmirOperand,
        c: AmirOperand,
    },
    VectorReduce {
        op: VectorReduceOp,
        vector: AmirOperand,
    },
    Binary {
        op: BinaryOp,
        left: AmirOperand,
        right: AmirOperand,
    },
    Unary {
        op: UnaryOp,
        operand: AmirOperand,
    },
    FieldAccess {
        base: AmirOperand,
        field: usize,
    },
    StructLiteral {
        struct_symbol: SymbolId,
        fields: Vec<(smol_str::SmolStr, AmirOperand)>,
    },
    IndexAccess {
        base: AmirOperand,
        index: AmirOperand,
        /// Set only by `bounds_check_elim` once a dominating guard proves
        /// `index < len(base)`. Lowering always emits `false`, and backends
        /// keep the bounds check unless it is `true`.
        in_bounds: bool,
    },
    Array {
        items: Vec<AmirOperand>,
    },
    Tuple {
        items: Vec<AmirOperand>,
    },
    Discriminant {
        value: AmirOperand,
    },
    EnumPayload {
        value: AmirOperand,
        variant: SymbolId,
        variant_tag: usize,
        index: usize,
        field_ty: TypeId,
        /// Present for multi-field payloads stored as a tuple aggregate.
        tuple_ty: Option<TypeId>,
    },
    EnumConstruct {
        variant_tag: usize,
        payload: Option<AmirOperand>,
    },
    Len(AmirOperand),
    /// Extract the raw data pointer from a slice fat pointer.
    SliceData(AmirOperand),

    /// Construct a safe `[]T` view from an owner borrow plus raw storage.
    /// `owner` is compile-time provenance; backends erase it and emit ptr+len.
    SliceView {
        owner: AmirOperand,
        data: AmirOperand,
        len: AmirOperand,
    },
    /// Derive a ptr+len subview while preserving the source slice provenance.
    SliceSubslice {
        slice: AmirOperand,
        start: AmirOperand,
        len: AmirOperand,
    },
    /// Borrow a string's UTF-8 storage as a `[]u8` descriptor.
    StrBytes {
        source: AmirOperand,
    },
    /// Derive a UTF-8 byte subview of `source` starting at byte `start` with length `len`.
    StrSubslice {
        source: AmirOperand,
        start: AmirOperand,
        len: AmirOperand,
    },
    /// Reinterpret the `String` owner prefix (`data`, `len`) as `ref str`.
    /// The owner operand is both the runtime address and borrow provenance.
    StrView {
        owner: AmirOperand,
    },

    Alloc(AmirOperand),
    /// Load value from a stack-allocated local place (memory) into an SSA register.
    Load(AmirPlace),
    /// Create a shared borrow (reference) of a place.
    Borrow(AmirPlace),
    /// Create a mutable borrow (mutable reference) of a place.
    BorrowMut(AmirPlace),
    /// A3.4: pin-free borrow — value is `LocalId` as an index into coroutine /
    /// frame state, **not** a raw address. Survives stack↔heap moves of the
    /// state blob. Loads through it are rewritten to `Load` of the local.
    RelativeBorrow {
        local: LocalId,
        /// When true, surface type is `&mut T`; otherwise `&T`.
        mutable: bool,
    },
    /// A3.0/A3.3: wrap a ready payload as `Coroutine[T]` (pointer to state / payload).
    /// Full multi-state machines land in later A3; ready-only has state = payload at +0.
    CoroutineReady {
        value: AmirOperand,
        /// Payload type `T` inside `Coroutine[T]` (for layout / store width).
        payload_ty: TypeId,
        /// A3.3: when true, backends place state on the **stack** (no malloc).
        /// Set for non-escaping `async {}` values; `async func` returns use `false`
        /// (state must outlive the callee frame). Escape of a stack coroutine is
        /// rewritten to heap or rejected by analysis.
        stack: bool,
    },
    /// Insert `value` into a generational arena.
    ///
    /// `payload_ty` is semantic metadata: it prevents backends from recovering
    /// `T` from an incidental machine representation when producing layout and
    /// drop glue. `origin` preserves the source escape that introduced the
    /// operation for diagnostics and deterministic traps.
    GenInsert {
        value: AmirOperand,
        payload_ty: TypeId,
        arena: GenArenaDomain,
        origin: Span,
    },
    /// Borrow/load a payload through a gen ref (traps on an invalid handle).
    GenGet {
        gen_ref: AmirOperand,
        payload_ty: TypeId,
        arena: GenArenaDomain,
        origin: Span,
    },
    /// Replace the payload behind a live gen ref and return the same handle.
    ///
    /// Returning the handle keeps the operation in SSA form while preserving
    /// the arena identity shared by every alias. It is effectful even when the
    /// result is unused because the previous payload may be dropped.
    GenSet {
        gen_ref: AmirOperand,
        value: AmirOperand,
        payload_ty: TypeId,
        arena: GenArenaDomain,
        origin: Span,
    },
    /// Insert when `gen_ref` is the reserved zero handle, otherwise replace
    /// the live payload, returning the canonical handle in either case.
    ///
    /// This models path-sensitive initialization without speculating that one
    /// textual store dominates every CFG path.
    GenUpsert {
        gen_ref: AmirOperand,
        value: AmirOperand,
        payload_ty: TypeId,
        arena: GenArenaDomain,
        origin: Span,
    },
    /// Move a payload out and recycle/retire its slot, invalidating the ref.
    GenRemove {
        gen_ref: AmirOperand,
        payload_ty: TypeId,
        arena: GenArenaDomain,
        origin: Span,
    },
    /// Concatenate a sequence of `str` operands into a single `str` value.
    /// Generated by the compiler for string interpolation (`"hello $name"`).
    StringInterp {
        parts: Vec<AmirOperand>,
    },
    /// Format a ToStr-v0.1-supported value as `str` (fat pointer).
    /// `src_ty` is the source type so backends can pick the right conversion
    /// without re-inferring from the operand alone.
    ToStr {
        value: AmirOperand,
        src_ty: TypeId,
    },
    /// Benchmark-only optimization barrier. It is an identity operation at
    /// runtime, but remains observable to AMIR optimizations and is lowered to
    /// an opaque runtime call by every backend.
    BlackBox {
        value: AmirOperand,
        value_ty: TypeId,
    },
    /// Allocate `size` bytes with `align` alignment in the linear `TaskArena` (RFC 0043).
    ///
    /// Returns a direct native pointer (`ArType::Ptr(payload_ty)`) to the bump-allocated
    /// storage slot (`\lambda_store = TaskArena`, `\lambda_ref = DirectPtr`).
    ArenaAlloc {
        size: u32,
        align: u32,
        payload_ty: TypeId,
    },
    /// Capture the current `TaskArena` bump cursor as a 64-bit mark (`i64`) for loop rewind.
    ArenaCheckpoint,
    /// Address of a `static mut`'s storage (`ptr[T]`), listed in
    /// [`super::AmirProgram::statics`].
    StaticAddr(SymbolId),
}

/// Logical arena selected by a Gen operation.
///
/// The compiler-managed fallback is deliberately distinct from the explicit
/// `GenArena<T>` surface API. A future explicit-arena AMIR form can extend this
/// enum without changing the meaning of existing fallback operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GenArenaDomain {
    CompilerManaged,
}

/// SSA/register operands are pure ids + constants — always cheap to copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmirOperand {
    Copy(TempId),
    Move(TempId),
    Constant(AmirConstant),
    FunctionRef(SymbolId),
    GlobalRef(SymbolId),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operand_copy_vs_move() {
        let t = TempId::from_usize(42);
        match AmirOperand::Copy(t) {
            AmirOperand::Copy(id) => assert_eq!(id, t),
            _ => panic!("expected Copy"),
        }
        match AmirOperand::Move(t) {
            AmirOperand::Move(id) => assert_eq!(id, t),
            _ => panic!("expected Move"),
        }
    }

    #[test]
    fn constant_bool() {
        assert_eq!(AmirConstant::Bool(true), AmirConstant::Bool(true));
        assert_ne!(AmirConstant::Bool(true), AmirConstant::Bool(false));
    }

    #[test]
    fn constant_pool() {
        let id = LiteralId(7);
        assert_eq!(AmirConstant::Pool(id), AmirConstant::Pool(id));
        assert_ne!(AmirConstant::Pool(id), AmirConstant::Nil);
    }

    #[test]
    fn place_no_projections() {
        let p = AmirPlace {
            local: LocalId::from_usize(0),
            projections: SmallVec::new(),
        };
        assert!(p.projections.is_empty());
        assert_eq!(p.local, LocalId::from_usize(0));
    }

    #[test]
    fn place_with_field_projection() {
        let sym = SymbolId::new(0, 99);
        let proj = AmirProjection::Field(sym);
        let mut projections = SmallVec::new();
        projections.push(proj);
        let p = AmirPlace {
            local: LocalId::from_usize(1),
            projections,
        };
        assert_eq!(p.projections.len(), 1);
        match &p.projections[0] {
            AmirProjection::Field(s) => assert_eq!(*s, sym),
            _ => panic!("expected Field"),
        }
    }

    #[test]
    fn place_with_index_projection() {
        let idx = AmirOperand::Constant(AmirConstant::Bool(true));
        let proj = AmirProjection::Index {
            index: idx,
            in_bounds: false,
        };
        let mut projections = SmallVec::new();
        projections.push(proj);
        let p = AmirPlace {
            local: LocalId::from_usize(2),
            projections,
        };
        assert_eq!(p.projections.len(), 1);
        match &p.projections[0] {
            AmirProjection::Index { .. } => {}
            _ => panic!("expected Index"),
        }
    }

    #[test]
    fn place_with_deref_projection() {
        let mut projections = SmallVec::new();
        projections.push(AmirProjection::Deref);
        let p = AmirPlace {
            local: LocalId::from_usize(3),
            projections,
        };
        assert_eq!(p.projections.len(), 1);
        assert!(matches!(p.projections[0], AmirProjection::Deref));
    }

    #[test]
    fn rvalue_use_operand() {
        let op = AmirOperand::Constant(AmirConstant::Nil);
        let rv = AmirRvalue::Use(op);
        match rv {
            AmirRvalue::Use(_) => {}
            _ => panic!("expected Use"),
        }
    }

    #[test]
    fn rvalue_unary() {
        let rv = AmirRvalue::Unary {
            op: crate::ops::UnaryOp::Neg,
            operand: AmirOperand::Constant(AmirConstant::Bool(false)),
        };
        match rv {
            AmirRvalue::Unary { op: _, operand: _ } => {}
            _ => panic!("expected Unary"),
        }
    }

    #[test]
    fn rvalue_field_access() {
        let rv = AmirRvalue::FieldAccess {
            base: AmirOperand::Copy(TempId::from_usize(5)),
            field: 1,
        };
        match rv {
            AmirRvalue::FieldAccess { base: _, field } => assert_eq!(field, 1),
            _ => panic!("expected FieldAccess"),
        }
    }

    #[test]
    fn rvalue_discriminant() {
        let rv = AmirRvalue::Discriminant {
            value: AmirOperand::Copy(TempId::from_usize(3)),
        };
        match rv {
            AmirRvalue::Discriminant { value: _ } => {}
            _ => panic!("expected Discriminant"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AmirConstant {
    Pool(LiteralId),
    Bool(bool),
    Nil,
}

/// Operations in the common portable hardware-vector contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorOp {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    BitAnd,
    BitOr,
    BitXor,
}

impl VectorOp {
    #[must_use]
    pub const fn stable_tag(self) -> u8 {
        match self {
            Self::Add => 0,
            Self::Sub => 1,
            Self::Mul => 2,
            Self::Div => 3,
            Self::BitAnd => 4,
            Self::BitOr => 5,
            Self::BitXor => 6,
            Self::Min => 7,
            Self::Max => 8,
        }
    }

    #[must_use]
    pub fn supports(self, vector: crate::types::VectorType) -> bool {
        use crate::types::VectorType;
        match self {
            Self::Add | Self::Sub | Self::Min | Self::Max => true,
            Self::Mul => !matches!(vector, VectorType::U8x16),
            Self::Div => vector.lane().is_float(),
            Self::BitAnd | Self::BitOr | Self::BitXor => !vector.lane().is_float(),
        }
    }
}

/// Unary lane-wise operations on 128-bit hardware vectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorUnaryOp {
    Abs,
    Neg,
    Sqrt,
}

impl VectorUnaryOp {
    #[must_use]
    pub const fn stable_tag(self) -> u8 {
        match self {
            Self::Abs => 0,
            Self::Neg => 1,
            Self::Sqrt => 2,
        }
    }

    #[must_use]
    pub fn supports(self, vector: crate::types::VectorType) -> bool {
        use crate::types::VectorType;
        match self {
            Self::Sqrt => vector.lane().is_float(),
            Self::Abs | Self::Neg => !matches!(vector, VectorType::U8x16),
        }
    }
}

/// Uniform lane-wise bit shifts on 128-bit integer vectors (`Shr` is arithmetic for signed, logical for `U8x16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorShiftOp {
    Shl,
    Shr,
}

impl VectorShiftOp {
    #[must_use]
    pub const fn stable_tag(self) -> u8 {
        match self {
            Self::Shl => 0,
            Self::Shr => 1,
        }
    }

    #[must_use]
    pub fn supports(self, vector: crate::types::VectorType) -> bool {
        !vector.lane().is_float()
    }
}

/// Horizontal lane reductions collapsing a 128-bit vector to a scalar lane value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorReduceOp {
    Add,
    Min,
    Max,
}

impl VectorReduceOp {
    #[must_use]
    pub const fn stable_tag(self) -> u8 {
        match self {
            Self::Add => 0,
            Self::Min => 1,
            Self::Max => 2,
        }
    }

    #[must_use]
    pub const fn supports(self, _vector: crate::types::VectorType) -> bool {
        true
    }
}

/// Comparisons produce canonical all-ones/all-zero lane masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VectorCompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl VectorCompareOp {
    #[must_use]
    pub const fn stable_tag(self) -> u8 {
        match self {
            Self::Eq => 0,
            Self::Ne => 1,
            Self::Lt => 2,
            Self::Le => 3,
            Self::Gt => 4,
            Self::Ge => 5,
        }
    }
}
