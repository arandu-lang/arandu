//! Basic-block Superword-Level Parallelism (SLP) vectorizer for AMIR.
//!
//! Targets the closed set of portable 128-bit [`VectorType`] shapes already
//! supported by all four backends (Cranelift, C, LLVM, Wasm):
//!
//! - `F32x4` (`Primitive::F32`, 4 lanes)
//! - `I32x4` (`Primitive::I32`, 4 lanes)
//! - `F64x2` (`Primitive::F64`, 2 lanes)
//! - `I64x2` (`Primitive::I64`, 2 lanes)
//!
//! Target-sized `Primitive::Int` / `Primitive::Float` are intentionally excluded
//! because `VectorType` only models fixed-width hardware lanes.
//!
//! Three sound, deterministic transformations run inside each basic block:
//! 1. **Contiguous `in_bounds` `MutSlice` store SLP**: packs `W` scalar stores
//!    at consecutive indices into `VectorStoreUnaligned`, recursively building
//!    an SLP tree of `VectorLoadUnaligned`, `VectorOp`, `VectorUnary`,
//!    `VectorSplat`, and `Pack` (`VectorSplat` + `VectorInsertLane`) leaves.
//! 2. **Horizontal `I32x4` sum reduction SLP**: folds an associative chain of
//!    `W = 4` `in_bounds` `Slice(i32)` additions into `VectorLoadUnaligned` +
//!    `VectorReduce { op: VectorReduceOp::Add }`.
//! 3. **Register / tree SLP**: packs `W` independent same-op scalar expressions
//!    when profitable even after counting the `W` `VectorExtractLane` ops.
//!
//! Original intermediate scalar assignments are left intact for
//! `MarkSweepDcePass` to reclaim if dead, preventing dangling uses outside the
//! bundle while replacing original scalar stores / roots with `Nop` (or the
//! reduction rvalue).

use arandu_middle::alias_metadata::ProgramAliasMetadata;
use arandu_middle::amir::visit::for_each_stmt_operand;
use arandu_middle::amir::{
    AmirBasicBlock, AmirConstant, AmirFunc, AmirOperand, AmirPlace, AmirProjection, AmirRvalue,
    AmirStmt, AmirStmtTable, AmirTemp, BlockId, InstrId, LocalId, TempId, VectorOp, VectorReduceOp,
    VectorUnaryOp,
};
use arandu_middle::layout::DenseRange;
use arandu_middle::literal_pool::{AmirLiteralPool, parse_int_literal};
use arandu_middle::ops::{BinaryOp, UnaryOp};
use arandu_middle::types::{ArType, Primitive, TypeId, TypeInterner, VectorType};
use arandu_middle::{Span, SymbolTable};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::memory_effects::stmt_memory_effects_with_summaries;

const MAX_TREE_DEPTH: usize = 6;
const MAX_REDUCTION_DEPTH: usize = 8;

/// Statistics returned by [`run_slp_vectorize`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SlpStats {
    pub bundles_vectorized: usize,
    pub lanes_vectorized: usize,
    pub reductions_vectorized: usize,
}

impl SlpStats {
    #[must_use]
    pub const fn total_changes(&self) -> usize {
        self.bundles_vectorized + self.reductions_vectorized
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum IndexBase {
    Const,
    Temp(TempId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexExpr {
    base: IndexBase,
    offset: i128,
}

#[derive(Debug, Clone)]
struct ScalarDef {
    pos: usize,
    rhs: AmirRvalue,
}

#[derive(Debug, Clone)]
enum SlpNode {
    Splat(AmirOperand),
    SliceLoad {
        local: LocalId,
        start_index: AmirOperand,
        load_positions: Vec<usize>,
    },
    Binary {
        op: VectorOp,
        left: Box<SlpNode>,
        right: Box<SlpNode>,
        def_positions: Vec<usize>,
    },
    Unary {
        op: VectorUnaryOp,
        operand: Box<SlpNode>,
        def_positions: Vec<usize>,
    },
    Pack(Vec<AmirOperand>),
}

impl SlpNode {
    fn scalar_cost(&self, width: usize) -> usize {
        match self {
            Self::Splat(_) | Self::Pack(_) => 0,
            Self::SliceLoad { .. } => width,
            Self::Binary { left, right, .. } => {
                width + left.scalar_cost(width) + right.scalar_cost(width)
            }
            Self::Unary { operand, .. } => width + operand.scalar_cost(width),
        }
    }

    fn vector_cost(&self, width: usize) -> usize {
        match self {
            Self::Splat(_) => 1,
            Self::Pack(_) => width,
            Self::SliceLoad { .. } => 2,
            Self::Binary { left, right, .. } => {
                1 + left.vector_cost(width) + right.vector_cost(width)
            }
            Self::Unary { operand, .. } => 1 + operand.vector_cost(width),
        }
    }

    fn earliest_load_pos(&self) -> Option<usize> {
        match self {
            Self::Splat(_) | Self::Pack(_) => None,
            Self::SliceLoad { load_positions, .. } => load_positions.iter().copied().min(),
            Self::Binary { left, right, .. } => {
                match (left.earliest_load_pos(), right.earliest_load_pos()) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                }
            }
            Self::Unary { operand, .. } => operand.earliest_load_pos(),
        }
    }

    fn collect_slice_locals(&self, out: &mut FxHashSet<LocalId>) {
        match self {
            Self::Splat(_) | Self::Pack(_) => {}
            Self::SliceLoad { local, .. } => {
                out.insert(*local);
            }
            Self::Binary { left, right, .. } => {
                left.collect_slice_locals(out);
                right.collect_slice_locals(out);
            }
            Self::Unary { operand, .. } => operand.collect_slice_locals(out),
        }
    }

    fn collect_leaf_operands<'a>(&'a self, out: &mut Vec<&'a AmirOperand>) {
        match self {
            Self::Splat(op) => out.push(op),
            Self::Pack(ops) => out.extend(ops.iter()),
            Self::SliceLoad { start_index, .. } => out.push(start_index),
            Self::Binary { left, right, .. } => {
                left.collect_leaf_operands(out);
                right.collect_leaf_operands(out);
            }
            Self::Unary { operand, .. } => operand.collect_leaf_operands(out),
        }
    }

    fn collect_positions(&self, out: &mut Vec<usize>) {
        match self {
            Self::Splat(_) | Self::Pack(_) => {}
            Self::SliceLoad { load_positions, .. } => out.extend_from_slice(load_positions),
            Self::Binary {
                left,
                right,
                def_positions,
                ..
            } => {
                out.extend_from_slice(def_positions);
                left.collect_positions(out);
                right.collect_positions(out);
            }
            Self::Unary {
                operand,
                def_positions,
                ..
            } => {
                out.extend_from_slice(def_positions);
                operand.collect_positions(out);
            }
        }
    }

    fn contains_slice_load(&self) -> bool {
        match self {
            Self::SliceLoad { .. } => true,
            Self::Splat(_) | Self::Pack(_) => false,
            Self::Binary { left, right, .. } => {
                left.contains_slice_load() || right.contains_slice_load()
            }
            Self::Unary { operand, .. } => operand.contains_slice_load(),
        }
    }
}

struct BlockEdit {
    nops: FxHashSet<usize>,
    replacements: FxHashMap<usize, AmirStmt>,
    insertions: FxHashMap<usize, Vec<AmirStmt>>,
}

impl BlockEdit {
    fn new() -> Self {
        Self {
            nops: FxHashSet::default(),
            replacements: FxHashMap::default(),
            insertions: FxHashMap::default(),
        }
    }

    fn is_empty(&self) -> bool {
        self.nops.is_empty() && self.replacements.is_empty() && self.insertions.is_empty()
    }
}

/// Runs basic-block SLP vectorization across `func`.
pub fn run_slp_vectorize(
    func: &mut AmirFunc,
    literal_pool: &mut AmirLiteralPool,
    interner: Option<&TypeInterner>,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
) -> SlpStats {
    let Some(interner) = interner else {
        return SlpStats::default();
    };
    let mut stats = SlpStats::default();
    let mut block_edits: FxHashMap<BlockId, BlockEdit> = FxHashMap::default();
    let mut new_temps: Vec<AmirTemp> = Vec::new();
    let mut next_temp_id = func.temps.len();

    let block_count = func.blocks.len();
    for bi in 0..block_count {
        let block_id = func.blocks[bi].id;
        let sids: Vec<InstrId> = func.blocks[bi].statements.iter_ids::<InstrId>().collect();
        if sids.len() < 2 {
            continue;
        }
        let stmts: Vec<AmirStmt> = sids.iter().map(|sid| func.stmt(*sid).clone()).collect();
        let mut defs: FxHashMap<TempId, ScalarDef> = FxHashMap::default();
        for (pos, stmt) in stmts.iter().enumerate() {
            if let AmirStmt::Assign { lhs, rhs } = stmt {
                defs.insert(
                    *lhs,
                    ScalarDef {
                        pos,
                        rhs: rhs.clone(),
                    },
                );
            }
        }
        let mut consumed = vec![false; stmts.len()];
        let mut edit = BlockEdit::new();

        // 1. Contiguous in-bounds MutSlice store seeds.
        vectorize_store_seeds(
            func,
            &stmts,
            &defs,
            &mut consumed,
            &mut edit,
            &mut new_temps,
            &mut next_temp_id,
            literal_pool,
            interner,
            symbols,
            call_summaries,
            &mut stats,
        );

        // 2. Horizontal I32x4 sum reductions from contiguous Slice(i32) loads.
        vectorize_i32_reductions(
            func,
            &stmts,
            &defs,
            &mut consumed,
            &mut edit,
            &mut new_temps,
            &mut next_temp_id,
            literal_pool,
            interner,
            symbols,
            call_summaries,
            &mut stats,
        );

        // 3. Register / tree SLP (without store seeds).
        vectorize_tree_roots(
            func,
            &stmts,
            &defs,
            &mut consumed,
            &mut edit,
            &mut new_temps,
            &mut next_temp_id,
            literal_pool,
            interner,
            symbols,
            call_summaries,
            &mut stats,
        );

        if !edit.is_empty() {
            block_edits.insert(block_id, edit);
        }
    }

    if !block_edits.is_empty() {
        func.temps.extend(new_temps);
        rebuild_stmts(func, block_edits);
    }
    stats
}

#[allow(clippy::too_many_arguments)]
fn vectorize_store_seeds(
    func: &AmirFunc,
    stmts: &[AmirStmt],
    defs: &FxHashMap<TempId, ScalarDef>,
    consumed: &mut [bool],
    edit: &mut BlockEdit,
    new_temps: &mut Vec<AmirTemp>,
    next_temp_id: &mut usize,
    literal_pool: &mut AmirLiteralPool,
    interner: &TypeInterner,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
    stats: &mut SlpStats,
) {
    struct StoreCandidate {
        pos: usize,
        dest_local: LocalId,
        index_op: AmirOperand,
        index_expr: IndexExpr,
        value: AmirOperand,
    }

    let mut groups: Vec<(LocalId, VectorType, TypeId, IndexBase, Vec<StoreCandidate>)> = Vec::new();
    let mut group_index: FxHashMap<(LocalId, VectorType, IndexBase), usize> = FxHashMap::default();

    for (pos, stmt) in stmts.iter().enumerate() {
        if consumed[pos] {
            continue;
        }
        let AmirStmt::Store {
            lhs: dest,
            rhs: value,
        } = stmt
        else {
            continue;
        };
        if dest.projections.len() != 1 {
            continue;
        }
        let AmirProjection::Index {
            index,
            in_bounds: true,
        } = &dest.projections[0]
        else {
            continue;
        };
        let Some(local) = func.locals.get(dest.local.as_usize()) else {
            continue;
        };
        let ArType::MutSlice(elem_ty) = interner.resolve(local.ty) else {
            continue;
        };
        let Some(shape) = vector_shape_for_elem(elem_ty, interner) else {
            continue;
        };
        let Some(index_expr) = normalize_index_expr(index, defs, literal_pool) else {
            continue;
        };
        let key = (dest.local, shape, index_expr.base);
        let entry = StoreCandidate {
            pos,
            dest_local: dest.local,
            index_op: *index,
            index_expr,
            value: *value,
        };
        if let Some(&idx) = group_index.get(&key) {
            groups[idx].4.push(entry);
        } else {
            let idx = groups.len();
            group_index.insert(key, idx);
            groups.push((dest.local, shape, elem_ty, index_expr.base, vec![entry]));
        }
    }

    for (_local, shape, elem_ty, _base, mut candidates) in groups {
        let width = shape.lanes() as usize;
        if candidates.len() < width {
            continue;
        }
        candidates.sort_by_key(|c| (c.index_expr.offset, c.pos));
        let mut cursor = 0;
        while cursor + width <= candidates.len() {
            let window = &candidates[cursor..cursor + width];
            let base_offset = window[0].index_expr.offset;
            let contiguous = window
                .iter()
                .enumerate()
                .all(|(k, c)| !consumed[c.pos] && c.index_expr.offset == base_offset + k as i128);
            if !contiguous {
                cursor += 1;
                continue;
            }
            let values: Vec<AmirOperand> = window.iter().map(|c| c.value).collect();
            let store_positions: Vec<usize> = window.iter().map(|c| c.pos).collect();
            let store_pos_set: FxHashSet<usize> = store_positions.iter().copied().collect();
            let dest_local = window[0].dest_local;

            let Some(insert_pos) = store_positions.iter().copied().max() else {
                cursor += 1;
                continue;
            };
            let tree = build_slp_tree(
                &values,
                shape,
                elem_ty,
                Some(dest_local),
                func,
                defs,
                consumed,
                literal_pool,
                interner,
                0,
            );
            let scalar_cost = width + tree.scalar_cost(width);
            let vector_cost = 2 + tree.vector_cost(width);
            if vector_cost >= scalar_cost {
                cursor += 1;
                continue;
            }

            // Ensure no intervening write/effect between earliest store/load and insert_pos.
            let earliest_store = store_positions.iter().copied().min().unwrap_or(insert_pos);
            let earliest_load = tree.earliest_load_pos().unwrap_or(insert_pos);
            let earliest = earliest_store.min(earliest_load);
            if !operands_dominate(&tree, insert_pos, defs)
                || !window_is_memory_safe(
                    stmts,
                    earliest,
                    insert_pos,
                    &store_pos_set,
                    Some(dest_local),
                    &tree,
                    symbols,
                    call_summaries,
                )
            {
                cursor += 1;
                continue;
            }
            let start_idx_op = copy_operand(&window[0].index_op);
            if let Some(tid) = operand_temp(&start_idx_op)
                && let Some(def) = defs.get(&tid)
                && def.pos >= insert_pos
            {
                cursor += 1;
                continue;
            }

            let span = func
                .locals
                .get(dest_local.as_usize())
                .map_or_else(|| Span::new(func.symbol.file_id, 0, 0), |l| l.span);
            let mut emitted = Vec::new();
            let vec_root = emit_slp_tree(
                &tree,
                shape,
                elem_ty,
                span,
                &mut emitted,
                new_temps,
                next_temp_id,
                literal_pool,
                interner,
            );

            let mut_slice_ty = interner.intern(ArType::MutSlice(elem_ty));
            let dest_slice = alloc_temp(new_temps, next_temp_id, mut_slice_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: dest_slice,
                rhs: AmirRvalue::Load(AmirPlace {
                    local: dest_local,
                    projections: smallvec::SmallVec::new(),
                }),
            });
            let len_id = literal_pool.intern_int(width.to_string());
            let dest_sub = alloc_temp(new_temps, next_temp_id, mut_slice_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: dest_sub,
                rhs: AmirRvalue::SliceSubslice {
                    slice: AmirOperand::Copy(dest_slice),
                    start: start_idx_op,
                    len: AmirOperand::Constant(AmirConstant::Pool(len_id)),
                },
            });
            emitted.push(AmirStmt::VectorStoreUnaligned {
                dest: AmirOperand::Copy(dest_sub),
                value: AmirOperand::Copy(vec_root),
            });

            for &pos in &store_positions {
                consumed[pos] = true;
                edit.nops.insert(pos);
            }
            let mut tree_positions = Vec::new();
            tree.collect_positions(&mut tree_positions);
            for pos in tree_positions {
                consumed[pos] = true;
            }
            edit.insertions
                .entry(insert_pos)
                .or_default()
                .extend(emitted);
            stats.bundles_vectorized += 1;
            stats.lanes_vectorized += width;
            cursor += width;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn vectorize_i32_reductions(
    func: &AmirFunc,
    stmts: &[AmirStmt],
    defs: &FxHashMap<TempId, ScalarDef>,
    consumed: &mut [bool],
    edit: &mut BlockEdit,
    new_temps: &mut Vec<AmirTemp>,
    next_temp_id: &mut usize,
    literal_pool: &mut AmirLiteralPool,
    interner: &TypeInterner,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
    stats: &mut SlpStats,
) {
    let shape = VectorType::I32x4;
    let width = shape.lanes() as usize;
    let elem_ty = interner.intern(ArType::Primitive(Primitive::I32));
    let mut visited_add: FxHashSet<TempId> = FxHashSet::default();

    // Scan backwards so outermost add chains are matched before inner sub-adds.
    for pos in (0..stmts.len()).rev() {
        if consumed[pos] {
            continue;
        }
        let AmirStmt::Assign {
            lhs: root_temp,
            rhs:
                AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left,
                    right,
                },
        } = &stmts[pos]
        else {
            continue;
        };
        if visited_add.contains(root_temp) {
            continue;
        }
        let Some(root_info) = func.temps.get(root_temp.as_usize()) else {
            continue;
        };
        if interner.resolve(root_info.ty) != ArType::Primitive(Primitive::I32) {
            continue;
        }
        let mut leaves = Vec::new();
        let mut add_positions = vec![pos];
        let mut add_temps = vec![*root_temp];
        if !collect_i32_add_leaves(
            left,
            defs,
            consumed,
            0,
            &mut leaves,
            &mut add_positions,
            &mut add_temps,
        ) || !collect_i32_add_leaves(
            right,
            defs,
            consumed,
            0,
            &mut leaves,
            &mut add_positions,
            &mut add_temps,
        ) {
            continue;
        }
        if leaves.len() != width {
            continue;
        }
        let mut parsed: Vec<(LocalId, IndexExpr, AmirOperand, usize)> = Vec::with_capacity(width);
        let mut ok = true;
        for leaf in &leaves {
            let Some((local, index_op, load_pos)) =
                match_slice_load(leaf, elem_ty, func, defs, consumed, interner)
            else {
                ok = false;
                break;
            };
            let Some(expr) = normalize_index_expr(&index_op, defs, literal_pool) else {
                ok = false;
                break;
            };
            parsed.push((local, expr, index_op, load_pos));
        }
        if !ok {
            continue;
        }
        let first_local = parsed[0].0;
        let first_base = parsed[0].1.base;
        if parsed
            .iter()
            .any(|(l, e, _, _)| *l != first_local || e.base != first_base)
        {
            continue;
        }
        parsed.sort_by_key(|(_, e, _, _)| e.offset);
        let base_off = parsed[0].1.offset;
        if !parsed
            .iter()
            .enumerate()
            .all(|(k, (_, e, _, _))| e.offset == base_off + k as i128)
        {
            continue;
        }
        let earliest_load = parsed.iter().map(|(_, _, _, p)| *p).min().unwrap_or(pos);
        let start_idx_op = copy_operand(&parsed[0].2);
        if let Some(tid) = operand_temp(&start_idx_op)
            && let Some(def) = defs.get(&tid)
            && def.pos >= pos
        {
            continue;
        }
        let mut safe = true;
        for (mid_pos, mid_stmt) in stmts.iter().enumerate().take(pos).skip(earliest_load) {
            if stmt_clobbers_memory(mid_stmt, symbols, call_summaries) {
                safe = false;
                break;
            }
            let _ = mid_pos;
        }
        if !safe {
            continue;
        }

        let span = root_info.span;
        let slice_ty = interner.intern(ArType::Slice(elem_ty));
        let vec_ty = interner.intern(ArType::Vector(shape));
        let slice_val = alloc_temp(new_temps, next_temp_id, slice_ty, span);
        let sub_val = alloc_temp(new_temps, next_temp_id, slice_ty, span);
        let vec_val = alloc_temp(new_temps, next_temp_id, vec_ty, span);
        let len_id = literal_pool.intern_int(width.to_string());

        let pre = vec![
            AmirStmt::Assign {
                lhs: slice_val,
                rhs: AmirRvalue::Load(AmirPlace {
                    local: first_local,
                    projections: smallvec::SmallVec::new(),
                }),
            },
            AmirStmt::Assign {
                lhs: sub_val,
                rhs: AmirRvalue::SliceSubslice {
                    slice: AmirOperand::Copy(slice_val),
                    start: start_idx_op,
                    len: AmirOperand::Constant(AmirConstant::Pool(len_id)),
                },
            },
            AmirStmt::Assign {
                lhs: vec_val,
                rhs: AmirRvalue::VectorLoadUnaligned {
                    source: AmirOperand::Copy(sub_val),
                },
            },
        ];

        edit.insertions.entry(pos).or_default().extend(pre);
        edit.replacements.insert(
            pos,
            AmirStmt::Assign {
                lhs: *root_temp,
                rhs: AmirRvalue::VectorReduce {
                    op: VectorReduceOp::Add,
                    vector: AmirOperand::Copy(vec_val),
                },
            },
        );
        for p in add_positions {
            consumed[p] = true;
        }
        for (_, _, _, lp) in parsed {
            consumed[lp] = true;
        }
        for t in add_temps {
            visited_add.insert(t);
        }
        stats.reductions_vectorized += 1;
        stats.lanes_vectorized += width;
    }
}

#[allow(clippy::too_many_arguments)]
fn vectorize_tree_roots(
    func: &AmirFunc,
    stmts: &[AmirStmt],
    defs: &FxHashMap<TempId, ScalarDef>,
    consumed: &mut [bool],
    edit: &mut BlockEdit,
    new_temps: &mut Vec<AmirTemp>,
    next_temp_id: &mut usize,
    literal_pool: &mut AmirLiteralPool,
    interner: &TypeInterner,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
    stats: &mut SlpStats,
) {
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum RootOp {
        Binary(VectorOp),
        Unary(VectorUnaryOp),
    }

    struct RootCandidate {
        pos: usize,
        lhs: TempId,
        left: AmirOperand,
        right: Option<AmirOperand>,
    }

    let mut groups: Vec<(RootOp, VectorType, TypeId, Vec<RootCandidate>)> = Vec::new();
    let mut group_idx: FxHashMap<(RootOp, VectorType), usize> = FxHashMap::default();

    for (pos, stmt) in stmts.iter().enumerate() {
        if consumed[pos] {
            continue;
        }
        let AmirStmt::Assign { lhs, rhs } = stmt else {
            continue;
        };
        let Some(temp) = func.temps.get(lhs.as_usize()) else {
            continue;
        };
        let Some(shape) = vector_shape_for_elem(temp.ty, interner) else {
            continue;
        };
        let (root_op, left, right) = match rhs {
            AmirRvalue::Binary { op, left, right } => {
                let Some(vop) = map_binary_op(*op, shape) else {
                    continue;
                };
                (RootOp::Binary(vop), *left, Some(*right))
            }
            AmirRvalue::Unary { op, operand } => {
                let Some(vop) = map_unary_op(*op, shape) else {
                    continue;
                };
                (RootOp::Unary(vop), *operand, None)
            }
            _ => continue,
        };
        let key = (root_op, shape);
        let cand = RootCandidate {
            pos,
            lhs: *lhs,
            left,
            right,
        };
        if let Some(&idx) = group_idx.get(&key) {
            groups[idx].3.push(cand);
        } else {
            let idx = groups.len();
            group_idx.insert(key, idx);
            groups.push((root_op, shape, temp.ty, vec![cand]));
        }
    }

    for (root_op, shape, elem_ty, candidates) in groups {
        let width = shape.lanes() as usize;
        if candidates.len() < width {
            continue;
        }
        let mut start = candidates.len() - width + 1;
        while start > 0 {
            start -= 1;
            let window = &candidates[start..start + width];
            if window.iter().any(|c| consumed[c.pos]) {
                continue;
            }
            let root_positions: Vec<usize> = window.iter().map(|c| c.pos).collect();
            let root_temps: FxHashSet<TempId> = window.iter().map(|c| c.lhs).collect();
            let Some(insert_pos) = root_positions.iter().copied().max() else {
                continue;
            };
            // Ensure no root temp is used between its original def and insert_pos.
            let mut root_used_early = false;
            for c in window {
                for stmt in stmts.iter().take(insert_pos).skip(c.pos + 1) {
                    for_each_stmt_operand(stmt, |op: &AmirOperand| {
                        if let Some(tid) = operand_temp(op)
                            && root_temps.contains(&tid)
                        {
                            root_used_early = true;
                        }
                    });
                }
            }
            if root_used_early {
                continue;
            }

            let tree = match root_op {
                RootOp::Binary(vop) => {
                    let lefts: Vec<AmirOperand> = window.iter().map(|c| c.left).collect();
                    let rights: Vec<AmirOperand> = window.iter().filter_map(|c| c.right).collect();
                    if rights.len() != width {
                        continue;
                    }
                    let ltree = build_slp_tree(
                        &lefts,
                        shape,
                        elem_ty,
                        None,
                        func,
                        defs,
                        consumed,
                        literal_pool,
                        interner,
                        1,
                    );
                    let rtree = build_slp_tree(
                        &rights,
                        shape,
                        elem_ty,
                        None,
                        func,
                        defs,
                        consumed,
                        literal_pool,
                        interner,
                        1,
                    );
                    SlpNode::Binary {
                        op: vop,
                        left: Box::new(ltree),
                        right: Box::new(rtree),
                        def_positions: root_positions.clone(),
                    }
                }
                RootOp::Unary(vop) => {
                    let ops: Vec<AmirOperand> = window.iter().map(|c| c.left).collect();
                    let otree = build_slp_tree(
                        &ops,
                        shape,
                        elem_ty,
                        None,
                        func,
                        defs,
                        consumed,
                        literal_pool,
                        interner,
                        1,
                    );
                    SlpNode::Unary {
                        op: vop,
                        operand: Box::new(otree),
                        def_positions: root_positions.clone(),
                    }
                }
            };

            let scalar_cost = tree.scalar_cost(width);
            // Count `width` extractlane ops to materialize the scalar root temps.
            let vector_cost = tree.vector_cost(width) + width;
            if vector_cost >= scalar_cost {
                continue;
            }
            if !operands_dominate(&tree, insert_pos, defs) {
                continue;
            }
            if tree.contains_slice_load() {
                let earliest = tree.earliest_load_pos().unwrap_or(insert_pos);
                let empty_set = FxHashSet::default();
                if !window_is_memory_safe(
                    stmts,
                    earliest,
                    insert_pos,
                    &empty_set,
                    None,
                    &tree,
                    symbols,
                    call_summaries,
                ) {
                    continue;
                }
            }

            let span = func
                .temps
                .get(window[0].lhs.as_usize())
                .map_or_else(|| Span::new(func.symbol.file_id, 0, 0), |t| t.span);
            let mut emitted = Vec::new();
            let vec_root = emit_slp_tree(
                &tree,
                shape,
                elem_ty,
                span,
                &mut emitted,
                new_temps,
                next_temp_id,
                literal_pool,
                interner,
            );
            for (lane, c) in window.iter().enumerate() {
                emitted.push(AmirStmt::Assign {
                    lhs: c.lhs,
                    rhs: AmirRvalue::VectorExtractLane {
                        vector: AmirOperand::Copy(vec_root),
                        lane: lane as u8,
                    },
                });
                consumed[c.pos] = true;
                edit.nops.insert(c.pos);
            }
            let mut tree_positions = Vec::new();
            tree.collect_positions(&mut tree_positions);
            for pos in tree_positions {
                consumed[pos] = true;
            }
            edit.insertions
                .entry(insert_pos)
                .or_default()
                .extend(emitted);
            stats.bundles_vectorized += 1;
            stats.lanes_vectorized += width;
            start = start.saturating_sub(width.saturating_sub(1));
        }
    }
}

fn peel_use<'a>(
    mut op: &'a AmirOperand,
    defs: &'a FxHashMap<TempId, ScalarDef>,
) -> &'a AmirOperand {
    for _ in 0..8 {
        let Some(tid) = operand_temp(op) else {
            break;
        };
        let Some(def) = defs.get(&tid) else {
            break;
        };
        let AmirRvalue::Use(inner) = &def.rhs else {
            break;
        };
        op = inner;
    }
    op
}

#[allow(clippy::too_many_arguments)]
fn build_slp_tree(
    raw_ops: &[AmirOperand],
    shape: VectorType,
    elem_ty: TypeId,
    forbidden_load_local: Option<LocalId>,
    func: &AmirFunc,
    defs: &FxHashMap<TempId, ScalarDef>,
    consumed: &[bool],
    literal_pool: &AmirLiteralPool,
    interner: &TypeInterner,
    depth: usize,
) -> SlpNode {
    let ops_vec: Vec<AmirOperand> = raw_ops.iter().map(|o| *peel_use(o, defs)).collect();
    let ops = ops_vec.as_slice();
    if ops.len() >= 2 && ops.iter().all(|o| operands_equal(&ops[0], o)) {
        return SlpNode::Splat(copy_operand(&ops[0]));
    }
    if depth >= MAX_TREE_DEPTH {
        return SlpNode::Pack(ops.iter().map(copy_operand).collect());
    }

    // Try contiguous in-bounds Slice(elem) load leaf.
    let mut loads: Vec<(LocalId, AmirOperand, usize)> = Vec::with_capacity(ops.len());
    let mut all_loads = true;
    for op in ops {
        if let Some((local, idx_op, pos)) =
            match_slice_load(op, elem_ty, func, defs, consumed, interner)
        {
            if forbidden_load_local == Some(local) {
                all_loads = false;
                break;
            }
            loads.push((local, idx_op, pos));
        } else {
            all_loads = false;
            break;
        }
    }
    if all_loads && loads.len() == ops.len() {
        let first_local = loads[0].0;
        let same_local = loads.iter().all(|(l, _, _)| *l == first_local);
        if same_local {
            let mut exprs = Vec::with_capacity(loads.len());
            for (_, idx_op, _) in &loads {
                if let Some(expr) = normalize_index_expr(idx_op, defs, literal_pool) {
                    exprs.push(expr);
                } else {
                    break;
                }
            }
            if exprs.len() == loads.len() {
                let base = exprs[0].base;
                let off0 = exprs[0].offset;
                let consecutive = exprs
                    .iter()
                    .enumerate()
                    .all(|(k, e)| e.base == base && e.offset == off0 + k as i128);
                if consecutive {
                    let load_positions = loads.iter().map(|(_, _, p)| *p).collect();
                    return SlpNode::SliceLoad {
                        local: first_local,
                        start_index: copy_operand(&loads[0].1),
                        load_positions,
                    };
                }
            }
        }
    }

    // Try matching identical BinaryOp across all lanes.
    let mut bin_op: Option<VectorOp> = None;
    let mut lefts = Vec::with_capacity(ops.len());
    let mut rights = Vec::with_capacity(ops.len());
    let mut def_positions = Vec::with_capacity(ops.len());
    let mut all_bin = true;
    for op in ops {
        let Some(tid) = operand_temp(op) else {
            all_bin = false;
            break;
        };
        let Some(def) = defs.get(&tid) else {
            all_bin = false;
            break;
        };
        if consumed[def.pos] {
            all_bin = false;
            break;
        }
        let AmirRvalue::Binary {
            op: bop,
            left,
            right,
        } = &def.rhs
        else {
            all_bin = false;
            break;
        };
        let Some(vop) = map_binary_op(*bop, shape) else {
            all_bin = false;
            break;
        };
        if let Some(prev) = bin_op {
            if prev != vop {
                all_bin = false;
                break;
            }
        } else {
            bin_op = Some(vop);
        }
        lefts.push(*left);
        rights.push(*right);
        def_positions.push(def.pos);
    }
    if all_bin && let Some(op) = bin_op {
        let left = build_slp_tree(
            &lefts,
            shape,
            elem_ty,
            forbidden_load_local,
            func,
            defs,
            consumed,
            literal_pool,
            interner,
            depth + 1,
        );
        let right = build_slp_tree(
            &rights,
            shape,
            elem_ty,
            forbidden_load_local,
            func,
            defs,
            consumed,
            literal_pool,
            interner,
            depth + 1,
        );
        return SlpNode::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            def_positions,
        };
    }

    // Try matching UnaryOp::Neg across all lanes.
    let mut unary_op: Option<VectorUnaryOp> = None;
    let mut inner_ops = Vec::with_capacity(ops.len());
    let mut u_positions = Vec::with_capacity(ops.len());
    let mut all_unary = true;
    for op in ops {
        let Some(tid) = operand_temp(op) else {
            all_unary = false;
            break;
        };
        let Some(def) = defs.get(&tid) else {
            all_unary = false;
            break;
        };
        if consumed[def.pos] {
            all_unary = false;
            break;
        }
        let AmirRvalue::Unary { op: uop, operand } = &def.rhs else {
            all_unary = false;
            break;
        };
        let Some(vop) = map_unary_op(*uop, shape) else {
            all_unary = false;
            break;
        };
        if let Some(prev) = unary_op {
            if prev != vop {
                all_unary = false;
                break;
            }
        } else {
            unary_op = Some(vop);
        }
        inner_ops.push(*operand);
        u_positions.push(def.pos);
    }
    if all_unary && let Some(op) = unary_op {
        let operand = build_slp_tree(
            &inner_ops,
            shape,
            elem_ty,
            forbidden_load_local,
            func,
            defs,
            consumed,
            literal_pool,
            interner,
            depth + 1,
        );
        return SlpNode::Unary {
            op,
            operand: Box::new(operand),
            def_positions: u_positions,
        };
    }

    SlpNode::Pack(ops.iter().map(copy_operand).collect())
}

#[allow(clippy::too_many_arguments)]
fn emit_slp_tree(
    node: &SlpNode,
    shape: VectorType,
    elem_ty: TypeId,
    span: Span,
    emitted: &mut Vec<AmirStmt>,
    new_temps: &mut Vec<AmirTemp>,
    next_temp_id: &mut usize,
    literal_pool: &mut AmirLiteralPool,
    interner: &TypeInterner,
) -> TempId {
    let vec_ty = interner.intern(ArType::Vector(shape));
    match node {
        SlpNode::Splat(op) => {
            let val = materialize_scalar(op, elem_ty, span, emitted, new_temps, next_temp_id);
            let out = alloc_temp(new_temps, next_temp_id, vec_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: out,
                rhs: AmirRvalue::VectorSplat { value: val },
            });
            out
        }
        SlpNode::Pack(ops) => {
            let v0 = materialize_scalar(&ops[0], elem_ty, span, emitted, new_temps, next_temp_id);
            let mut cur = alloc_temp(new_temps, next_temp_id, vec_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: cur,
                rhs: AmirRvalue::VectorSplat { value: v0 },
            });
            for (lane, op) in ops.iter().enumerate().skip(1) {
                let vk = materialize_scalar(op, elem_ty, span, emitted, new_temps, next_temp_id);
                let next = alloc_temp(new_temps, next_temp_id, vec_ty, span);
                emitted.push(AmirStmt::Assign {
                    lhs: next,
                    rhs: AmirRvalue::VectorInsertLane {
                        vector: AmirOperand::Copy(cur),
                        lane: lane as u8,
                        value: vk,
                    },
                });
                cur = next;
            }
            cur
        }
        SlpNode::SliceLoad {
            local, start_index, ..
        } => {
            let slice_ty = interner.intern(ArType::Slice(elem_ty));
            let slice_val = alloc_temp(new_temps, next_temp_id, slice_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: slice_val,
                rhs: AmirRvalue::Load(AmirPlace {
                    local: *local,
                    projections: smallvec::SmallVec::new(),
                }),
            });
            let len_id = literal_pool.intern_int(shape.lanes().to_string());
            let sub = alloc_temp(new_temps, next_temp_id, slice_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: sub,
                rhs: AmirRvalue::SliceSubslice {
                    slice: AmirOperand::Copy(slice_val),
                    start: copy_operand(start_index),
                    len: AmirOperand::Constant(AmirConstant::Pool(len_id)),
                },
            });
            let out = alloc_temp(new_temps, next_temp_id, vec_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: out,
                rhs: AmirRvalue::VectorLoadUnaligned {
                    source: AmirOperand::Copy(sub),
                },
            });
            out
        }
        SlpNode::Binary {
            op, left, right, ..
        } => {
            let lv = emit_slp_tree(
                left,
                shape,
                elem_ty,
                span,
                emitted,
                new_temps,
                next_temp_id,
                literal_pool,
                interner,
            );
            let rv = emit_slp_tree(
                right,
                shape,
                elem_ty,
                span,
                emitted,
                new_temps,
                next_temp_id,
                literal_pool,
                interner,
            );
            let out = alloc_temp(new_temps, next_temp_id, vec_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: out,
                rhs: AmirRvalue::VectorOp {
                    op: *op,
                    left: AmirOperand::Copy(lv),
                    right: AmirOperand::Copy(rv),
                },
            });
            out
        }
        SlpNode::Unary { op, operand, .. } => {
            let ov = emit_slp_tree(
                operand,
                shape,
                elem_ty,
                span,
                emitted,
                new_temps,
                next_temp_id,
                literal_pool,
                interner,
            );
            let out = alloc_temp(new_temps, next_temp_id, vec_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: out,
                rhs: AmirRvalue::VectorUnary {
                    op: *op,
                    operand: AmirOperand::Copy(ov),
                },
            });
            out
        }
    }
}

fn collect_i32_add_leaves(
    op: &AmirOperand,
    defs: &FxHashMap<TempId, ScalarDef>,
    consumed: &[bool],
    depth: usize,
    leaves: &mut Vec<AmirOperand>,
    add_positions: &mut Vec<usize>,
    add_temps: &mut Vec<TempId>,
) -> bool {
    let op = peel_use(op, defs);
    if depth >= MAX_REDUCTION_DEPTH {
        leaves.push(*op);
        return true;
    }
    if let Some(tid) = operand_temp(op)
        && let Some(def) = defs.get(&tid)
        && !consumed[def.pos]
        && let AmirRvalue::Binary {
            op: BinaryOp::Add,
            left,
            right,
        } = &def.rhs
    {
        add_positions.push(def.pos);
        add_temps.push(tid);
        return collect_i32_add_leaves(
            left,
            defs,
            consumed,
            depth + 1,
            leaves,
            add_positions,
            add_temps,
        ) && collect_i32_add_leaves(
            right,
            defs,
            consumed,
            depth + 1,
            leaves,
            add_positions,
            add_temps,
        );
    }
    leaves.push(*op);
    true
}

fn match_slice_load(
    op: &AmirOperand,
    elem_ty: TypeId,
    func: &AmirFunc,
    defs: &FxHashMap<TempId, ScalarDef>,
    consumed: &[bool],
    interner: &TypeInterner,
) -> Option<(LocalId, AmirOperand, usize)> {
    let tid = operand_temp(peel_use(op, defs))?;
    let def = defs.get(&tid)?;
    if consumed[def.pos] {
        return None;
    }
    let AmirRvalue::Load(place) = &def.rhs else {
        return None;
    };
    if place.projections.len() != 1 {
        return None;
    }
    let AmirProjection::Index {
        index,
        in_bounds: true,
    } = &place.projections[0]
    else {
        return None;
    };
    let local = func.locals.get(place.local.as_usize())?;
    let ArType::Slice(actual_elem) = interner.resolve(local.ty) else {
        return None;
    };
    if actual_elem != elem_ty {
        return None;
    }
    Some((place.local, *index, def.pos))
}

fn vector_shape_for_elem(elem_ty: TypeId, interner: &TypeInterner) -> Option<VectorType> {
    match interner.resolve(elem_ty) {
        ArType::Primitive(Primitive::F32) => Some(VectorType::F32x4),
        ArType::Primitive(Primitive::I32) => Some(VectorType::I32x4),
        ArType::Primitive(Primitive::F64) => Some(VectorType::F64x2),
        ArType::Primitive(Primitive::I64) => Some(VectorType::I64x2),
        _ => None,
    }
}

fn map_binary_op(op: BinaryOp, shape: VectorType) -> Option<VectorOp> {
    let vop = match op {
        BinaryOp::Add => VectorOp::Add,
        BinaryOp::Sub => VectorOp::Sub,
        BinaryOp::Mul => VectorOp::Mul,
        BinaryOp::Div => VectorOp::Div,
        BinaryOp::BitAnd => VectorOp::BitAnd,
        BinaryOp::BitOr => VectorOp::BitOr,
        BinaryOp::BitXor => VectorOp::BitXor,
        _ => return None,
    };
    vop.supports(shape).then_some(vop)
}

fn map_unary_op(op: UnaryOp, shape: VectorType) -> Option<VectorUnaryOp> {
    let vop = match op {
        UnaryOp::Neg => VectorUnaryOp::Neg,
        _ => return None,
    };
    vop.supports(shape).then_some(vop)
}

fn normalize_index_expr(
    op: &AmirOperand,
    defs: &FxHashMap<TempId, ScalarDef>,
    literal_pool: &AmirLiteralPool,
) -> Option<IndexExpr> {
    if let Some(k) = const_int_operand(op, defs, literal_pool) {
        return Some(IndexExpr {
            base: IndexBase::Const,
            offset: k,
        });
    }
    let tid = operand_temp(op)?;
    if let Some(def) = defs.get(&tid) {
        if let AmirRvalue::Use(inner) = &def.rhs {
            return normalize_index_expr(inner, defs, literal_pool);
        }
        if let AmirRvalue::Binary {
            op: bop,
            left,
            right,
        } = &def.rhs
        {
            if let (Some(base), Some(k)) = (
                operand_temp(left),
                const_int_operand(right, defs, literal_pool),
            ) {
                match bop {
                    BinaryOp::Add => {
                        return Some(IndexExpr {
                            base: IndexBase::Temp(base),
                            offset: k,
                        });
                    }
                    BinaryOp::Sub => {
                        return Some(IndexExpr {
                            base: IndexBase::Temp(base),
                            offset: k.checked_neg()?,
                        });
                    }
                    _ => {}
                }
            }
            if matches!(bop, BinaryOp::Add)
                && let (Some(k), Some(base)) = (
                    const_int_operand(left, defs, literal_pool),
                    operand_temp(right),
                )
            {
                return Some(IndexExpr {
                    base: IndexBase::Temp(base),
                    offset: k,
                });
            }
        }
    }
    Some(IndexExpr {
        base: IndexBase::Temp(tid),
        offset: 0,
    })
}

fn const_int_operand(
    op: &AmirOperand,
    defs: &FxHashMap<TempId, ScalarDef>,
    literal_pool: &AmirLiteralPool,
) -> Option<i128> {
    match op {
        AmirOperand::Constant(AmirConstant::Pool(id)) => {
            let arandu_middle::literal_pool::AmirLiteralEntry::Int(lexeme) = literal_pool.get(*id)
            else {
                return None;
            };
            parse_int_literal(lexeme)
        }
        AmirOperand::Copy(tid) | AmirOperand::Move(tid) => {
            let def = defs.get(tid)?;
            let AmirRvalue::Use(inner) = &def.rhs else {
                return None;
            };
            const_int_operand(inner, defs, literal_pool)
        }
        _ => None,
    }
}

fn operands_equal(a: &AmirOperand, b: &AmirOperand) -> bool {
    match (a, b) {
        (
            AmirOperand::Copy(x) | AmirOperand::Move(x),
            AmirOperand::Copy(y) | AmirOperand::Move(y),
        ) => x == y,
        (AmirOperand::Constant(x), AmirOperand::Constant(y)) => x == y,
        (AmirOperand::FunctionRef(x), AmirOperand::FunctionRef(y)) => x == y,
        _ => false,
    }
}

fn copy_operand(op: &AmirOperand) -> AmirOperand {
    match op {
        AmirOperand::Move(tid) => AmirOperand::Copy(*tid),
        other => *other,
    }
}

fn operand_temp(op: &AmirOperand) -> Option<TempId> {
    match op {
        AmirOperand::Copy(tid) | AmirOperand::Move(tid) => Some(*tid),
        _ => None,
    }
}

fn operands_dominate(
    tree: &SlpNode,
    insert_pos: usize,
    defs: &FxHashMap<TempId, ScalarDef>,
) -> bool {
    let mut leaves = Vec::new();
    tree.collect_leaf_operands(&mut leaves);
    for op in leaves {
        if let Some(tid) = operand_temp(op)
            && let Some(def) = defs.get(&tid)
            && def.pos >= insert_pos
        {
            return false;
        }
    }
    true
}

fn stmt_clobbers_memory(
    stmt: &AmirStmt,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
) -> bool {
    let effects = stmt_memory_effects_with_summaries(stmt, symbols, call_summaries);
    effects.global.writes()
        || effects.arg_effects.iter().any(|e| e.writes())
        || effects.may_diverge
        || effects.frees
        || effects.touches_gen_arena
        || matches!(stmt, AmirStmt::Call { .. } if effects.may_trap)
}

#[allow(clippy::too_many_arguments)]
fn window_is_memory_safe(
    stmts: &[AmirStmt],
    earliest: usize,
    insert_pos: usize,
    bundle_store_positions: &FxHashSet<usize>,
    dest_local: Option<LocalId>,
    tree: &SlpNode,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
) -> bool {
    let mut loaded_locals = FxHashSet::default();
    tree.collect_slice_locals(&mut loaded_locals);
    if let Some(dest) = dest_local
        && loaded_locals.contains(&dest)
    {
        return false;
    }
    for (pos, stmt) in stmts.iter().enumerate().take(insert_pos).skip(earliest) {
        if bundle_store_positions.contains(&pos) {
            continue;
        }
        if stmt_clobbers_memory(stmt, symbols, call_summaries) {
            return false;
        }
    }
    true
}

fn materialize_scalar(
    op: &AmirOperand,
    elem_ty: TypeId,
    span: Span,
    emitted: &mut Vec<AmirStmt>,
    new_temps: &mut Vec<AmirTemp>,
    next_temp_id: &mut usize,
) -> AmirOperand {
    match op {
        AmirOperand::Constant(_) => {
            let t = alloc_temp(new_temps, next_temp_id, elem_ty, span);
            emitted.push(AmirStmt::Assign {
                lhs: t,
                rhs: AmirRvalue::Use(*op),
            });
            AmirOperand::Copy(t)
        }
        other => copy_operand(other),
    }
}

fn alloc_temp(
    new_temps: &mut Vec<AmirTemp>,
    next_temp_id: &mut usize,
    ty: TypeId,
    span: Span,
) -> TempId {
    let id = TempId::from_usize(*next_temp_id);
    *next_temp_id += 1;
    new_temps.push(AmirTemp {
        id,
        ty,
        is_copy: true,
        is_nullable: false,
        span,
    });
    id
}

fn rebuild_stmts(func: &mut AmirFunc, mut edits: FxHashMap<BlockId, BlockEdit>) {
    let mut table = AmirStmtTable::new();
    let mut new_blocks = Vec::with_capacity(func.blocks.len());
    for bi in 0..func.blocks.len() {
        let block = &func.blocks[bi];
        let edit = edits.remove(&block.id);
        let start = table.len();
        let sids: Vec<InstrId> = block.statements.iter_ids::<InstrId>().collect();
        for (pos, sid) in sids.iter().enumerate() {
            if let Some(ref edit) = edit
                && let Some(extra) = edit.insertions.get(&pos)
            {
                for stmt in extra {
                    let _ = table.push(stmt.clone());
                }
            }
            if let Some(ref edit) = edit
                && edit.nops.contains(&pos)
            {
                let _ = table.push(AmirStmt::Nop);
                continue;
            }
            if let Some(ref edit) = edit
                && let Some(replacement) = edit.replacements.get(&pos)
            {
                let _ = table.push(replacement.clone());
                continue;
            }
            let _ = table.push(func.stmt(*sid).clone());
        }
        let len = table.len() - start;
        new_blocks.push(AmirBasicBlock {
            id: block.id,
            params: block.params,
            statements: DenseRange::new(start, len),
            terminator: block.terminator.clone(),
        });
    }
    func.stmts = table;
    func.blocks = new_blocks;
}

#[cfg(test)]
mod tests {
    use super::*;
    use arandu_middle::amir::{AmirLocal, AmirTerminator};
    use arandu_middle::cfg::compute_cfg_edges;

    fn mk_temp(temps: &mut Vec<AmirTemp>, ty: TypeId) -> TempId {
        let id = TempId::from_usize(temps.len());
        temps.push(AmirTemp {
            id,
            ty,
            is_copy: true,
            is_nullable: false,
            span: Span::new(0, 0, 0),
        });
        id
    }

    fn mk_local(locals: &mut Vec<AmirLocal>, ty: TypeId) -> LocalId {
        let id = LocalId::from_usize(locals.len());
        locals.push(AmirLocal {
            id,
            ty,
            is_memory: true,
            symbol: None,
            span: Span::new(0, 0, 0),
            use_span: None,
        });
        id
    }

    fn mk_symbols() -> (SymbolTable, arandu_middle::SymbolId) {
        let mut symbols = SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(
                scope,
                "test_slp",
                arandu_middle::SymbolKind::Func,
                Span::new(0, 0, 0),
            )
            .expect("define test_slp");
        (symbols, sym)
    }

    fn build_func(
        symbol: arandu_middle::SymbolId,
        locals: Vec<AmirLocal>,
        temps: Vec<AmirTemp>,
        stmts_list: Vec<AmirStmt>,
        return_type: TypeId,
    ) -> AmirFunc {
        let mut stmts = AmirStmtTable::new();
        let start = stmts.len();
        for s in stmts_list {
            let _ = stmts.push(s);
        }
        let len = stmts.len() - start;
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(start, len),
            terminator: AmirTerminator::Return,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol,
            return_type,
            receiver: None,
            params: Vec::new(),
            locals,
            temps,
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        }
    }

    fn idx_load(
        temps: &mut Vec<AmirTemp>,
        elem_ty: TypeId,
        local: LocalId,
        pool: &mut AmirLiteralPool,
        idx: i64,
        in_bounds: bool,
        stmts: &mut Vec<AmirStmt>,
    ) -> TempId {
        let t = mk_temp(temps, elem_ty);
        let id = pool.intern_int(idx.to_string());
        stmts.push(AmirStmt::Assign {
            lhs: t,
            rhs: AmirRvalue::Load(AmirPlace {
                local,
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Constant(AmirConstant::Pool(id)),
                    in_bounds,
                }],
            }),
        });
        t
    }

    fn idx_store(
        local: LocalId,
        pool: &mut AmirLiteralPool,
        idx: i64,
        in_bounds: bool,
        val: TempId,
        stmts: &mut Vec<AmirStmt>,
    ) {
        let id = pool.intern_int(idx.to_string());
        stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local,
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Constant(AmirConstant::Pool(id)),
                    in_bounds,
                }],
            },
            rhs: AmirOperand::Copy(val),
        });
    }

    fn make_f32_add_store_func(
        in_bounds: bool,
        clobber_between: bool,
        op: BinaryOp,
        prim: Primitive,
    ) -> (AmirFunc, AmirLiteralPool, TypeInterner, SymbolTable) {
        let (symbols, sym) = mk_symbols();
        let interner = TypeInterner::new();
        let elem = interner.intern(ArType::Primitive(prim));
        let slice = interner.intern(ArType::Slice(elem));
        let mut_slice = interner.intern(ArType::MutSlice(elem));
        let void = interner.intern(ArType::Void);

        let mut pool = AmirLiteralPool::default();
        let mut locals = Vec::new();
        let a = mk_local(&mut locals, slice);
        let b = mk_local(&mut locals, slice);
        let out = mk_local(&mut locals, mut_slice);
        let scratch = mk_local(&mut locals, mut_slice);
        let mut temps = Vec::new();
        let mut stmts = Vec::new();

        let mut sums = Vec::new();
        for k in 0..4 {
            let la = idx_load(&mut temps, elem, a, &mut pool, k, in_bounds, &mut stmts);
            let lb = idx_load(&mut temps, elem, b, &mut pool, k, in_bounds, &mut stmts);
            let s = mk_temp(&mut temps, elem);
            stmts.push(AmirStmt::Assign {
                lhs: s,
                rhs: AmirRvalue::Binary {
                    op,
                    left: AmirOperand::Copy(la),
                    right: AmirOperand::Copy(lb),
                },
            });
            sums.push(s);
        }
        for (k, s) in sums.into_iter().enumerate() {
            if clobber_between && k == 2 {
                idx_store(scratch, &mut pool, 0, true, s, &mut stmts);
            }
            idx_store(out, &mut pool, k as i64, in_bounds, s, &mut stmts);
        }
        (
            build_func(sym, locals, temps, stmts, void),
            pool,
            interner,
            symbols,
        )
    }

    #[test]
    fn vectorizes_contiguous_f32x4_slice_add_store() {
        let (mut func, mut pool, interner, symbols) =
            make_f32_add_store_func(true, false, BinaryOp::Add, Primitive::F32);
        let stats = run_slp_vectorize(&mut func, &mut pool, Some(&interner), Some(&symbols), None);
        assert_eq!(stats.bundles_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 4);
        assert!(func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::VectorLoadUnaligned { .. },
                ..
            }
        )));
        assert!(func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::VectorOp {
                    op: VectorOp::Add,
                    ..
                },
                ..
            }
        )));
        assert!(
            func.stmts
                .payloads
                .iter()
                .any(|s| matches!(s, AmirStmt::VectorStoreUnaligned { .. }))
        );
        let errs = arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }

    #[test]
    fn vectorizes_contiguous_i32x4_horizontal_sum_reduction() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let slice = interner.intern(ArType::Slice(i32_ty));
        let void = interner.intern(ArType::Void);

        let mut pool = AmirLiteralPool::default();
        let mut locals = Vec::new();
        let a = mk_local(&mut locals, slice);
        let mut temps = Vec::new();
        let mut stmts = Vec::new();
        let l0 = idx_load(&mut temps, i32_ty, a, &mut pool, 0, true, &mut stmts);
        let l1 = idx_load(&mut temps, i32_ty, a, &mut pool, 1, true, &mut stmts);
        let l2 = idx_load(&mut temps, i32_ty, a, &mut pool, 2, true, &mut stmts);
        let l3 = idx_load(&mut temps, i32_ty, a, &mut pool, 3, true, &mut stmts);
        let s01 = mk_temp(&mut temps, i32_ty);
        stmts.push(AmirStmt::Assign {
            lhs: s01,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(l0),
                right: AmirOperand::Copy(l1),
            },
        });
        let s012 = mk_temp(&mut temps, i32_ty);
        stmts.push(AmirStmt::Assign {
            lhs: s012,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(s01),
                right: AmirOperand::Copy(l2),
            },
        });
        let total = mk_temp(&mut temps, i32_ty);
        stmts.push(AmirStmt::Assign {
            lhs: total,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(s012),
                right: AmirOperand::Copy(l3),
            },
        });

        let (symbols, sym) = mk_symbols();
        let mut func = build_func(sym, locals, temps, stmts, void);
        let stats = run_slp_vectorize(&mut func, &mut pool, Some(&interner), Some(&symbols), None);
        assert_eq!(stats.reductions_vectorized, 1);
        assert!(func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::VectorReduce {
                    op: VectorReduceOp::Add,
                    ..
                },
                ..
            }
        )));
        let errs = arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }

    #[test]
    fn vectorizes_broadcast_assisted_f32x4_register_tree() {
        let interner = TypeInterner::new();
        let f32_ty = interner.intern(ArType::Primitive(Primitive::F32));
        let slice = interner.intern(ArType::Slice(f32_ty));
        let void = interner.intern(ArType::Void);

        let mut pool = AmirLiteralPool::default();
        let mut locals = Vec::new();
        let a = mk_local(&mut locals, slice);
        let mut temps = Vec::new();
        let mut stmts = Vec::new();
        let s_id = pool.intern_float("2.0");
        let t_id = pool.intern_float("1.0");
        let s_op = AmirOperand::Constant(AmirConstant::Pool(s_id));
        let t_op = AmirOperand::Constant(AmirConstant::Pool(t_id));

        let mut muls = Vec::new();
        for k in 0..4 {
            let la = idx_load(&mut temps, f32_ty, a, &mut pool, k, true, &mut stmts);
            let m = mk_temp(&mut temps, f32_ty);
            stmts.push(AmirStmt::Assign {
                lhs: m,
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Mul,
                    left: AmirOperand::Copy(la),
                    right: s_op,
                },
            });
            muls.push(m);
        }
        for m in muls {
            let r = mk_temp(&mut temps, f32_ty);
            stmts.push(AmirStmt::Assign {
                lhs: r,
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(m),
                    right: t_op,
                },
            });
        }

        let (symbols, sym) = mk_symbols();
        let mut func = build_func(sym, locals, temps, stmts, void);
        let stats = run_slp_vectorize(&mut func, &mut pool, Some(&interner), Some(&symbols), None);
        assert_eq!(stats.bundles_vectorized, 1);
        assert!(func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::VectorSplat { .. },
                ..
            }
        )));
        assert!(func.stmts.payloads.iter().any(|s| matches!(
            s,
            AmirStmt::Assign {
                rhs: AmirRvalue::VectorExtractLane { .. },
                ..
            }
        )));
        let errs = arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }

    #[test]
    fn rejects_slice_slp_with_intervening_clobbering_store() {
        let (mut func, mut pool, interner, symbols) =
            make_f32_add_store_func(true, true, BinaryOp::Add, Primitive::F32);
        let _stats = run_slp_vectorize(&mut func, &mut pool, Some(&interner), Some(&symbols), None);
        assert!(
            !func
                .stmts
                .payloads
                .iter()
                .any(|s| matches!(s, AmirStmt::VectorStoreUnaligned { .. })),
            "intervening clobbering store must block VectorStoreUnaligned fusion"
        );
        let errs = arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }

    #[test]
    fn rejects_slice_slp_when_not_in_bounds() {
        let (mut func, mut pool, interner, symbols) =
            make_f32_add_store_func(false, false, BinaryOp::Add, Primitive::F32);
        let stats = run_slp_vectorize(&mut func, &mut pool, Some(&interner), Some(&symbols), None);
        assert_eq!(stats.total_changes(), 0);
    }

    #[test]
    fn rejects_integer_division_slp() {
        let (mut func, mut pool, interner, symbols) =
            make_f32_add_store_func(true, false, BinaryOp::Div, Primitive::I32);
        let stats = run_slp_vectorize(&mut func, &mut pool, Some(&interner), Some(&symbols), None);
        assert_eq!(stats.total_changes(), 0);
    }
}
