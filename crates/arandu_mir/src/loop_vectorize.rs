//! Counted-loop vectorizer for AMIR (`OPT.8`).
//!
//! Transforms canonical innermost counted loops (`iv < limit`, `iv += 1`) into
//! a vectorized loop (`W = 4` for 32-bit lanes, `W = 2` for 64-bit lanes) plus
//! the original scalar tail loop:
//!
//! - **Kernel A — Elementwise `MutSlice` loop**: loads `W` contiguous
//!   `in_bounds` elements from `Slice(T)` (with optional second distinct
//!   `Slice(T)` or loop-invariant splatted scalar), applies a portable
//!   [`VectorOp`], and stores via `VectorStoreUnaligned` into a non-aliasing
//!   `MutSlice(T)`.
//! - **Kernel B — Horizontal `I32x4` sum reduction loop**: accumulates `W = 4`
//!   contiguous `in_bounds` `i32` elements into a `v_acc: I32x4` block
//!   parameter across vector iterations, then reduces via
//!   [`VectorReduceOp::Add`] on entry to the scalar tail loop.
//!
//! Every transformed loop uses an overflow-free guard
//! (`iv < limit && (limit - iv) >= W` in two-step short-circuit blocks) and
//! preserves all existing dominance edges and `BlockParam` alignments.

use arandu_middle::alias_metadata::ProgramAliasMetadata;
use arandu_middle::amir::{
    AmirBasicBlock, AmirConstant, AmirFunc, AmirLocal, AmirOperand, AmirPlace, AmirProjection,
    AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp, AmirTerminator, BlockId, BlockParam, InstrId,
    LocalId, TempId, VectorOp, VectorReduceOp,
};
use arandu_middle::cfg::compute_cfg_edges;
use arandu_middle::layout::DenseRange;
use arandu_middle::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use arandu_middle::ops::BinaryOp;
use arandu_middle::types::{ArType, Primitive, TypeId, TypeInterner, VectorType};
use arandu_middle::{Span, SymbolTable};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::alias_analysis::{AliasResult, PlaceAliasAnalysis, ProvenanceRoot};
use crate::loop_info::{LoopForest, NaturalLoop};
use crate::memory_effects::stmt_memory_effects_with_summaries;

/// Statistics returned by [`run_loop_vectorize`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopVecStats {
    pub loops_vectorized: usize,
    pub lanes_vectorized: usize,
    pub reductions_vectorized: usize,
}

impl LoopVecStats {
    #[must_use]
    pub const fn total_changes(&self) -> usize {
        self.loops_vectorized + self.reductions_vectorized
    }
}

#[derive(Debug, Clone)]
enum SliceSource {
    Local {
        local: LocalId,
        slice_ty: TypeId,
    },
    Operand {
        operand: AmirOperand,
        slice_ty: TypeId,
    },
}

impl SliceSource {
    fn slice_ty(&self) -> TypeId {
        match self {
            Self::Local { slice_ty, .. } | Self::Operand { slice_ty, .. } => *slice_ty,
        }
    }

    fn emit_load_slice(
        &self,
        func: &mut AmirFunc,
        span: Span,
        stmts: &mut Vec<AmirStmt>,
    ) -> AmirOperand {
        match self {
            Self::Local { local, slice_ty } => {
                let slice_t = alloc_temp(func, *slice_ty, span);
                stmts.push(AmirStmt::Assign {
                    lhs: slice_t,
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: *local,
                        projections: smallvec::SmallVec::new(),
                    }),
                });
                AmirOperand::Copy(slice_t)
            }
            Self::Operand { operand, .. } => copy_operand(operand),
        }
    }
}

#[derive(Debug, Clone)]
enum RhsSource {
    /// No binary op — straight copy from `src[iv]` to `dst_local[iv]`.
    Identity,
    /// Binary op against a second distinct `Slice(elem_ty)`.
    Slice { op: VectorOp, src: SliceSource },
    /// Binary op against a loop-invariant scalar operand (splatted once in `vec_body`).
    InvariantScalar { op: VectorOp, operand: AmirOperand },
}

#[derive(Debug, Clone)]
enum LoopKernel {
    Elementwise {
        elem_ty: TypeId,
        shape: VectorType,
        src: SliceSource,
        dst_local: LocalId,
        dst_slice_ty: TypeId,
        rhs: RhsSource,
        /// `true` when the invariant scalar appeared on the left of a non-commutative op.
        invariant_on_left: bool,
    },
    ReductionIntAdd {
        elem_ty: TypeId,
        shape: VectorType,
        src: SliceSource,
        acc_pos: usize,
    },
}

#[derive(Debug, Clone)]
struct VectorizableLoop {
    preheader: BlockId,
    header: BlockId,
    body: BlockId,
    iv_pos: usize,
    iv_ty: TypeId,
    iv_span: Span,
    limit: AmirOperand,
    /// Pure invariant statements lifted from `header` (e.g. `Len(slice)`) so
    /// `limit` dominates `vec_header` and `vec_check`.
    limit_setup: Vec<(TempId, TypeId, Span, AmirRvalue)>,
    /// `true` when header compared `iv < limit`, `false` when `limit > iv`.
    cond_ty: TypeId,
    pre_args: Vec<AmirOperand>,
    header_params: Vec<BlockParam>,
    kernel: LoopKernel,
}

/// Runs counted-loop vectorization on `func`, returning transformation stats.
pub fn run_loop_vectorize(
    func: &mut AmirFunc,
    loops: &LoopForest,
    alias: &PlaceAliasAnalysis,
    literal_pool: &mut AmirLiteralPool,
    interner: Option<&TypeInterner>,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
) -> LoopVecStats {
    let Some(interner) = interner else {
        return LoopVecStats::default();
    };
    if loops.has_irreducible || loops.loops.is_empty() {
        return LoopVecStats::default();
    }

    let mut stats = LoopVecStats::default();
    // Process innermost loops in deterministic LoopId order. Only transform
    // loops whose preheader/header/body haven't already been rewritten.
    let mut touched_blocks: FxHashSet<BlockId> = FxHashSet::default();
    let mut candidates: Vec<VectorizableLoop> = Vec::new();

    for loop_id in loops.innermost_first() {
        let lp = &loops.loops[loop_id.as_usize()];
        if let Some(cand) = match_vectorizable_loop(
            func,
            lp,
            alias,
            literal_pool,
            interner,
            symbols,
            call_summaries,
        ) {
            if touched_blocks.contains(&cand.preheader)
                || touched_blocks.contains(&cand.header)
                || touched_blocks.contains(&cand.body)
            {
                continue;
            }
            touched_blocks.insert(cand.preheader);
            touched_blocks.insert(cand.header);
            touched_blocks.insert(cand.body);
            candidates.push(cand);
        }
    }

    for cand in candidates {
        match &cand.kernel {
            LoopKernel::Elementwise { shape, .. } => {
                stats.loops_vectorized += 1;
                stats.lanes_vectorized += usize::from(shape.lanes());
            }
            LoopKernel::ReductionIntAdd { shape, .. } => {
                stats.reductions_vectorized += 1;
                stats.lanes_vectorized += usize::from(shape.lanes());
            }
        }
        apply_vectorization(func, cand, literal_pool, interner);
    }

    if stats.total_changes() > 0 {
        func.cfg = compute_cfg_edges(&func.blocks);
    }
    stats
}

fn match_vectorizable_loop(
    func: &AmirFunc,
    lp: &NaturalLoop,
    alias: &PlaceAliasAnalysis,
    literal_pool: &AmirLiteralPool,
    interner: &TypeInterner,
    symbols: Option<&SymbolTable>,
    call_summaries: Option<&ProgramAliasMetadata>,
) -> Option<VectorizableLoop> {
    if !lp.children.is_empty() || lp.latches.len() != 1 || lp.body.len() != 2 {
        return None;
    }
    let preheader = lp.dedicated_preheader?;
    let header = lp.header;
    let body = lp.latches[0];
    if body == header || lp.exiting_blocks != [header] || lp.exit_blocks.len() != 1 {
        return None;
    }

    // Idempotency guard: if this loop's preheader is already fed by a vector
    // header branching into a vectorized body, or if body already has vector
    // ops, do not vectorize again.
    if block_has_vector_ops(func, body) || preheader_follows_vector_loop(func, preheader) {
        return None;
    }

    let exit = lp.exit_blocks[0];
    let AmirTerminator::Goto {
        target: pre_target,
        args: pre_args,
    } = &func.block(preheader).terminator
    else {
        return None;
    };
    if *pre_target != header {
        return None;
    }

    let header_params: Vec<BlockParam> = func.block_params(func.block(header).params).to_vec();
    if header_params.is_empty() || pre_args.len() != header_params.len() {
        return None;
    }
    if !func.block(body).params.is_empty() {
        return None;
    }

    let AmirTerminator::Branch {
        condition,
        if_true,
        true_args,
        if_false,
        ..
    } = &func.block(header).terminator
    else {
        return None;
    };
    if *if_true != body || *if_false != exit || !true_args.is_empty() {
        return None;
    }
    let cond_temp = operand_temp(condition)?;
    let cond_ty = func.temps.get(cond_temp.as_usize())?.ty;

    let AmirTerminator::Goto {
        target: latch_target,
        args: latch_args,
    } = &func.block(body).terminator
    else {
        return None;
    };
    if *latch_target != header || latch_args.len() != header_params.len() {
        return None;
    }

    // Inspect header statements: allow pure assignments feeding `cond_temp`
    // (including `Len(slice)` and bare `Load(local)` of loop-invariant locals).
    let mut header_defs: FxHashMap<TempId, AmirRvalue> = FxHashMap::default();
    for stmt in func.block_stmts(header) {
        match stmt {
            AmirStmt::Nop | AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) => {}
            AmirStmt::Assign { lhs, rhs } => {
                let allowed = matches!(
                    rhs,
                    AmirRvalue::Binary {
                        op: BinaryOp::Lt | BinaryOp::Gt,
                        ..
                    } | AmirRvalue::Use(_)
                        | AmirRvalue::Len(_)
                ) || matches!(rhs, AmirRvalue::Load(place) if place.projections.is_empty());
                if !allowed {
                    return None;
                }
                header_defs.insert(*lhs, rhs.clone());
            }
            _ => return None,
        }
    }

    let (iv_temp, limit_op) = match peel_use_map(cond_temp, &header_defs)? {
        AmirRvalue::Binary {
            op: BinaryOp::Lt,
            left,
            right,
        } => (operand_temp(left)?, *right),
        AmirRvalue::Binary {
            op: BinaryOp::Gt,
            left,
            right,
        } => (operand_temp(right)?, *left),
        _ => return None,
    };

    let iv_pos = header_params.iter().position(|p| p.id == iv_temp)?;
    let iv_ty = header_params[iv_pos].ty;
    let iv_span = func.temps.get(iv_temp.as_usize())?.span;
    if !matches!(
        interner.resolve(iv_ty),
        ArType::Primitive(p) if p.is_integer()
    ) {
        return None;
    }

    // Collect body statements and reject calls, traps, allocations, or unknown side effects.
    let mut body_defs: FxHashMap<TempId, AmirRvalue> = FxHashMap::default();
    let mut body_stores: Vec<(AmirPlace, AmirOperand)> = Vec::new();
    let mut stored_locals: FxHashSet<LocalId> = FxHashSet::default();
    let mut whole_stored_locals: FxHashSet<LocalId> = FxHashSet::default();
    for stmt in func.block_stmts(body) {
        match stmt {
            AmirStmt::Nop | AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) => {}
            AmirStmt::Assign { lhs, rhs } => {
                if matches!(
                    rhs,
                    AmirRvalue::VectorOp { .. }
                        | AmirRvalue::VectorLoadUnaligned { .. }
                        | AmirRvalue::VectorReduce { .. }
                        | AmirRvalue::VectorSplat { .. }
                        | AmirRvalue::VectorUnary { .. }
                        | AmirRvalue::VectorFma { .. }
                        | AmirRvalue::VectorShift { .. }
                        | AmirRvalue::VectorShuffle { .. }
                        | AmirRvalue::VectorSelect { .. }
                        | AmirRvalue::VectorCompare { .. }
                        | AmirRvalue::VectorExtractLane { .. }
                        | AmirRvalue::VectorInsertLane { .. }
                        | AmirRvalue::VectorBitmask { .. }
                ) {
                    return None;
                }
                let eff = stmt_memory_effects_with_summaries(stmt, symbols, call_summaries);
                if eff.global.writes()
                    || eff.arg_effects.iter().any(|e| e.writes())
                    || eff.may_trap
                    || eff.may_diverge
                    || eff.frees
                    || eff.touches_gen_arena
                {
                    return None;
                }
                body_defs.insert(*lhs, rhs.clone());
            }
            AmirStmt::Store { lhs, rhs } => {
                stored_locals.insert(lhs.local);
                if lhs.projections.is_empty() {
                    whole_stored_locals.insert(lhs.local);
                }
                body_stores.push((lhs.clone(), *rhs));
            }
            _ => return None,
        }
    }

    // Verify `limit` is loop-invariant or defined by pure invariant `header`
    // statements (`Load(local)` / `Len(slice)`) that can be hoisted to `preheader`.
    let loop_defs = collect_loop_temp_defs(func, header, body, &header_params);
    let mut limit_setup = Vec::new();
    let mut visited_limit = FxHashSet::default();
    if !collect_limit_setup(
        func,
        &limit_op,
        &header_defs,
        &loop_defs,
        &stored_locals,
        &header_params,
        &mut visited_limit,
        &mut limit_setup,
        0,
    ) {
        return None;
    }

    // Verify `latch_args[iv_pos]` is `iv + 1` (or `1 + iv`), allowing constants
    // hoisted into `preheader` by `LicmPass`.
    let iv_next_temp = operand_temp(&latch_args[iv_pos])?;
    if !is_unit_increment(func, iv_next_temp, iv_temp, &body_defs, literal_pool) {
        return None;
    }

    // Classify non-iv header params.
    let mut changed_params: Vec<usize> = Vec::new();
    for (idx, param) in header_params.iter().enumerate() {
        if idx == iv_pos {
            continue;
        }
        let unchanged = operand_temp(&latch_args[idx]) == Some(param.id);
        if !unchanged {
            changed_params.push(idx);
        }
    }

    let kernel = if body_stores.len() == 1 && changed_params.is_empty() {
        match_elementwise_kernel(
            func,
            &body_stores[0].0,
            &body_stores[0].1,
            iv_temp,
            &body_defs,
            &header_defs,
            &loop_defs,
            &whole_stored_locals,
            alias,
            interner,
        )?
    } else if body_stores.is_empty() && changed_params.len() == 1 {
        let acc_pos = changed_params[0];
        let acc_param = &header_params[acc_pos];
        let acc_next_temp = operand_temp(&latch_args[acc_pos])?;
        match_int_reduction_kernel(
            func,
            acc_pos,
            acc_param.id,
            acc_param.ty,
            acc_next_temp,
            iv_temp,
            &body_defs,
            &header_defs,
            &loop_defs,
            &stored_locals,
            interner,
        )?
    } else {
        return None;
    };

    Some(VectorizableLoop {
        preheader,
        header,
        body,
        iv_pos,
        iv_ty,
        iv_span,
        limit: limit_op,
        limit_setup,
        cond_ty,
        pre_args: pre_args.clone(),
        header_params,
        kernel,
    })
}

#[allow(clippy::too_many_arguments)]
fn match_elementwise_kernel(
    func: &AmirFunc,
    store_place: &AmirPlace,
    store_rhs: &AmirOperand,
    iv_temp: TempId,
    body_defs: &FxHashMap<TempId, AmirRvalue>,
    header_defs: &FxHashMap<TempId, AmirRvalue>,
    loop_defs: &FxHashSet<TempId>,
    stored_locals: &FxHashSet<LocalId>,
    alias: &PlaceAliasAnalysis,
    interner: &TypeInterner,
) -> Option<LoopKernel> {
    let dst_local = store_place.local;
    let dst_slice_ty = func.locals.get(dst_local.as_usize())?.ty;
    let ArType::MutSlice(elem_ty) = interner.resolve(dst_slice_ty) else {
        return None;
    };
    let shape = vector_shape_for_elem(elem_ty, interner)?;
    if !is_in_bounds_iv_index(&store_place.projections, iv_temp, body_defs) {
        return None;
    }

    let val_temp = operand_temp(store_rhs)?;
    let val_rhs = peel_use_map(val_temp, body_defs)?;
    match val_rhs {
        AmirRvalue::Load(_) | AmirRvalue::IndexAccess { .. } => {
            let src = match_slice_load(
                store_rhs,
                iv_temp,
                elem_ty,
                body_defs,
                header_defs,
                loop_defs,
                stored_locals,
                func,
                interner,
            )?;
            if !is_slice_source_safe_for_dst(&src, dst_local, store_place, func, alias) {
                return None;
            }
            Some(LoopKernel::Elementwise {
                elem_ty,
                shape,
                src,
                dst_local,
                dst_slice_ty,
                rhs: RhsSource::Identity,
                invariant_on_left: false,
            })
        }
        AmirRvalue::Binary { op, left, right } => {
            let vop = map_vector_op(*op, shape)?;
            if matches!(vop, VectorOp::Div)
                && !matches!(shape, VectorType::F32x4 | VectorType::F64x2)
            {
                return None;
            }
            let left_load = match_slice_load(
                left,
                iv_temp,
                elem_ty,
                body_defs,
                header_defs,
                loop_defs,
                stored_locals,
                func,
                interner,
            );
            let right_load = match_slice_load(
                right,
                iv_temp,
                elem_ty,
                body_defs,
                header_defs,
                loop_defs,
                stored_locals,
                func,
                interner,
            );
            match (left_load, right_load) {
                (Some(s1), Some(s2)) => {
                    if !is_slice_source_safe_for_dst(&s1, dst_local, store_place, func, alias)
                        || !is_slice_source_safe_for_dst(&s2, dst_local, store_place, func, alias)
                    {
                        return None;
                    }
                    Some(LoopKernel::Elementwise {
                        elem_ty,
                        shape,
                        src: s1,
                        dst_local,
                        dst_slice_ty,
                        rhs: RhsSource::Slice { op: vop, src: s2 },
                        invariant_on_left: false,
                    })
                }
                (Some(s1), None) => {
                    if !is_slice_source_safe_for_dst(&s1, dst_local, store_place, func, alias)
                        || !is_loop_invariant_operand(right, loop_defs)
                    {
                        return None;
                    }
                    Some(LoopKernel::Elementwise {
                        elem_ty,
                        shape,
                        src: s1,
                        dst_local,
                        dst_slice_ty,
                        rhs: RhsSource::InvariantScalar {
                            op: vop,
                            operand: *right,
                        },
                        invariant_on_left: false,
                    })
                }
                (None, Some(s2)) => {
                    if !is_slice_source_safe_for_dst(&s2, dst_local, store_place, func, alias)
                        || !is_loop_invariant_operand(left, loop_defs)
                    {
                        return None;
                    }
                    Some(LoopKernel::Elementwise {
                        elem_ty,
                        shape,
                        src: s2,
                        dst_local,
                        dst_slice_ty,
                        rhs: RhsSource::InvariantScalar {
                            op: vop,
                            operand: *left,
                        },
                        invariant_on_left: true,
                    })
                }
                (None, None) => None,
            }
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn match_int_reduction_kernel(
    func: &AmirFunc,
    acc_pos: usize,
    acc_temp: TempId,
    acc_ty: TypeId,
    acc_next_temp: TempId,
    iv_temp: TempId,
    body_defs: &FxHashMap<TempId, AmirRvalue>,
    header_defs: &FxHashMap<TempId, AmirRvalue>,
    loop_defs: &FxHashSet<TempId>,
    stored_locals: &FxHashSet<LocalId>,
    interner: &TypeInterner,
) -> Option<LoopKernel> {
    let shape = match interner.resolve(acc_ty) {
        ArType::Primitive(Primitive::Int | Primitive::I32) => VectorType::I32x4,
        ArType::Primitive(Primitive::I64) => VectorType::I64x2,
        _ => return None,
    };
    let AmirRvalue::Binary {
        op: BinaryOp::Add,
        left,
        right,
    } = peel_use_map(acc_next_temp, body_defs)?
    else {
        return None;
    };
    let elem_op = if operand_temp(left) == Some(acc_temp) {
        right
    } else if operand_temp(right) == Some(acc_temp) {
        left
    } else {
        return None;
    };
    let src = match_slice_load(
        elem_op,
        iv_temp,
        acc_ty,
        body_defs,
        header_defs,
        loop_defs,
        stored_locals,
        func,
        interner,
    )?;
    Some(LoopKernel::ReductionIntAdd {
        elem_ty: acc_ty,
        shape,
        src,
        acc_pos,
    })
}

#[allow(clippy::too_many_arguments)]
fn match_slice_load(
    op: &AmirOperand,
    iv_temp: TempId,
    expected_elem_ty: TypeId,
    body_defs: &FxHashMap<TempId, AmirRvalue>,
    header_defs: &FxHashMap<TempId, AmirRvalue>,
    loop_defs: &FxHashSet<TempId>,
    stored_locals: &FxHashSet<LocalId>,
    func: &AmirFunc,
    interner: &TypeInterner,
) -> Option<SliceSource> {
    let tid = operand_temp(op)?;
    match peel_use_map(tid, body_defs)? {
        AmirRvalue::Load(place) => {
            let slice_ty = func.locals.get(place.local.as_usize())?.ty;
            let elem_ty = match interner.resolve(slice_ty) {
                ArType::Slice(elem) | ArType::MutSlice(elem) => elem,
                _ => return None,
            };
            if elem_ty != expected_elem_ty
                || !is_in_bounds_iv_index(&place.projections, iv_temp, body_defs)
            {
                return None;
            }
            Some(SliceSource::Local {
                local: place.local,
                slice_ty,
            })
        }
        AmirRvalue::IndexAccess {
            base,
            index,
            in_bounds: true,
        } => {
            if resolve_temp_alias(index, body_defs) != Some(iv_temp) {
                return None;
            }
            let base_tid = operand_temp(base)?;
            if let Some(AmirRvalue::Load(place)) = body_defs
                .get(&base_tid)
                .or_else(|| header_defs.get(&base_tid))
                && place.projections.is_empty()
                && !stored_locals.contains(&place.local)
            {
                let slice_ty = func.locals.get(place.local.as_usize())?.ty;
                let elem_ty = match interner.resolve(slice_ty) {
                    ArType::Slice(elem) | ArType::MutSlice(elem) => elem,
                    _ => return None,
                };
                if elem_ty == expected_elem_ty {
                    return Some(SliceSource::Local {
                        local: place.local,
                        slice_ty,
                    });
                }
            }
            if is_loop_invariant_operand(base, loop_defs) {
                let slice_ty = func.temps.get(base_tid.as_usize())?.ty;
                let elem_ty = match interner.resolve(slice_ty) {
                    ArType::Slice(elem) | ArType::MutSlice(elem) => elem,
                    _ => return None,
                };
                if elem_ty == expected_elem_ty {
                    return Some(SliceSource::Operand {
                        operand: copy_operand(base),
                        slice_ty,
                    });
                }
            }
            None
        }
        _ => None,
    }
}

fn is_slice_source_safe_for_dst(
    src: &SliceSource,
    dst_local: LocalId,
    dst_place: &AmirPlace,
    func: &AmirFunc,
    alias: &PlaceAliasAnalysis,
) -> bool {
    // Exact same-local, same-index elementwise update (`dst[i] = dst[i] op rhs`)
    // has zero loop-carried dependence and is safe to vectorize in place.
    if matches!(src, SliceSource::Local { local, .. } if *local == dst_local) {
        return true;
    }
    is_slice_source_disjoint(src, dst_local, dst_place, func, alias)
}

fn is_slice_source_disjoint(
    src: &SliceSource,
    dst_local: LocalId,
    dst_place: &AmirPlace,
    func: &AmirFunc,
    alias: &PlaceAliasAnalysis,
) -> bool {
    match src {
        SliceSource::Local { local, .. } => {
            let src_place = AmirPlace {
                local: *local,
                projections: dst_place.projections.clone(),
            };
            is_disjoint_slice(*local, &src_place, dst_local, dst_place, alias)
        }
        SliceSource::Operand { operand, .. } => {
            let Some(tid) = operand_temp(operand) else {
                return false;
            };
            let prov = alias.temp_provenance(tid);
            if matches!(prov, ProvenanceRoot::Local(l) if l == dst_local) {
                return false;
            }
            let dst_prov = alias.local_ptr_provenance(dst_local);
            if prov != ProvenanceRoot::Unknown && dst_prov != ProvenanceRoot::Unknown {
                return prov != dst_prov;
            }
            func.params.contains(&tid) && !alias.is_address_taken(dst_local)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_limit_setup(
    func: &AmirFunc,
    op: &AmirOperand,
    header_defs: &FxHashMap<TempId, AmirRvalue>,
    loop_defs: &FxHashSet<TempId>,
    stored_locals: &FxHashSet<LocalId>,
    header_params: &[BlockParam],
    visited: &mut FxHashSet<TempId>,
    out: &mut Vec<(TempId, TypeId, Span, AmirRvalue)>,
    depth: usize,
) -> bool {
    if depth > 4 {
        return false;
    }
    if is_loop_invariant_operand(op, loop_defs) {
        return true;
    }
    let Some(tid) = operand_temp(op) else {
        return false;
    };
    if header_params.iter().any(|p| p.id == tid) {
        return false;
    }
    if !visited.insert(tid) {
        return true;
    }
    let Some(rv) = header_defs.get(&tid) else {
        return false;
    };
    let ok = match rv {
        AmirRvalue::Use(inner) | AmirRvalue::Len(inner) => collect_limit_setup(
            func,
            inner,
            header_defs,
            loop_defs,
            stored_locals,
            header_params,
            visited,
            out,
            depth + 1,
        ),
        AmirRvalue::Load(place) if place.projections.is_empty() => {
            !stored_locals.contains(&place.local)
        }
        _ => false,
    };
    if !ok {
        return false;
    }
    let Some(temp) = func.temps.get(tid.as_usize()) else {
        return false;
    };
    out.push((tid, temp.ty, temp.span, rv.clone()));
    true
}

fn is_disjoint_slice(
    src_local: LocalId,
    src_place: &AmirPlace,
    dst_local: LocalId,
    dst_place: &AmirPlace,
    alias: &PlaceAliasAnalysis,
) -> bool {
    if src_local == dst_local {
        return false;
    }
    alias.alias_places(src_place, dst_place) == AliasResult::NoAlias
}

fn is_in_bounds_iv_index(
    projs: &[AmirProjection],
    iv_temp: TempId,
    body_defs: &FxHashMap<TempId, AmirRvalue>,
) -> bool {
    matches!(
        projs,
        [AmirProjection::Index {
            index,
            in_bounds: true,
        }] if resolve_temp_alias(index, body_defs) == Some(iv_temp)
    )
}

fn is_unit_increment(
    func: &AmirFunc,
    next_temp: TempId,
    iv_temp: TempId,
    body_defs: &FxHashMap<TempId, AmirRvalue>,
    literal_pool: &AmirLiteralPool,
) -> bool {
    let Some(AmirRvalue::Binary {
        op: BinaryOp::Add,
        left,
        right,
    }) = peel_use_map(next_temp, body_defs)
    else {
        return false;
    };
    (resolve_temp_alias(left, body_defs) == Some(iv_temp) && is_int_one(func, right, literal_pool))
        || (resolve_temp_alias(right, body_defs) == Some(iv_temp)
            && is_int_one(func, left, literal_pool))
}

fn single_temp_def(func: &AmirFunc, target: TempId) -> Option<&AmirRvalue> {
    if func.block_params.iter().any(|p| p.id == target) {
        return None;
    }
    let mut found: Option<&AmirRvalue> = None;
    for stmt in func.stmts.payloads.iter() {
        if let AmirStmt::Assign { lhs, rhs } = stmt
            && *lhs == target
        {
            if found.is_some() {
                return None;
            }
            found = Some(rhs);
        }
    }
    found
}

fn is_int_one(func: &AmirFunc, op: &AmirOperand, literal_pool: &AmirLiteralPool) -> bool {
    let mut cur = op;
    for _ in 0..8 {
        match cur {
            AmirOperand::Constant(AmirConstant::Pool(id)) => {
                return matches!(
                    literal_pool.get(*id),
                    AmirLiteralEntry::Int(text) if parse_int_literal(text) == Some(1)
                );
            }
            AmirOperand::Copy(tid) | AmirOperand::Move(tid) => match single_temp_def(func, *tid) {
                Some(AmirRvalue::Use(inner)) => cur = inner,
                _ => return false,
            },
            _ => return false,
        }
    }
    false
}

fn resolve_temp_alias(op: &AmirOperand, defs: &FxHashMap<TempId, AmirRvalue>) -> Option<TempId> {
    let mut cur = operand_temp(op)?;
    for _ in 0..8 {
        match defs.get(&cur) {
            Some(AmirRvalue::Use(inner)) => cur = operand_temp(inner)?,
            _ => return Some(cur),
        }
    }
    Some(cur)
}

fn peel_use_map(mut tid: TempId, defs: &FxHashMap<TempId, AmirRvalue>) -> Option<&AmirRvalue> {
    for _ in 0..8 {
        let rv = defs.get(&tid)?;
        if let AmirRvalue::Use(inner) = rv
            && let Some(next) = operand_temp(inner)
        {
            tid = next;
            continue;
        }
        return Some(rv);
    }
    None
}

fn collect_loop_temp_defs(
    func: &AmirFunc,
    header: BlockId,
    body: BlockId,
    header_params: &[BlockParam],
) -> FxHashSet<TempId> {
    let mut defs = FxHashSet::default();
    for p in header_params {
        defs.insert(p.id);
    }
    for bid in [header, body] {
        for stmt in func.block_stmts(bid) {
            if let AmirStmt::Assign { lhs, .. } = stmt {
                defs.insert(*lhs);
            }
        }
    }
    defs
}

fn is_loop_invariant_operand(op: &AmirOperand, loop_defs: &FxHashSet<TempId>) -> bool {
    match op {
        AmirOperand::Constant(_) | AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => true,
        AmirOperand::Copy(tid) | AmirOperand::Move(tid) => !loop_defs.contains(tid),
    }
}

fn operand_temp(op: &AmirOperand) -> Option<TempId> {
    match op {
        AmirOperand::Copy(tid) | AmirOperand::Move(tid) => Some(*tid),
        _ => None,
    }
}

fn vector_shape_for_elem(elem_ty: TypeId, interner: &TypeInterner) -> Option<VectorType> {
    match interner.resolve(elem_ty) {
        ArType::Primitive(Primitive::F32) => Some(VectorType::F32x4),
        ArType::Primitive(Primitive::Int | Primitive::I32) => Some(VectorType::I32x4),
        ArType::Primitive(Primitive::F64) => Some(VectorType::F64x2),
        ArType::Primitive(Primitive::I64) => Some(VectorType::I64x2),
        _ => None,
    }
}

fn map_vector_op(op: BinaryOp, shape: VectorType) -> Option<VectorOp> {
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

fn block_has_vector_ops(func: &AmirFunc, bid: BlockId) -> bool {
    func.block_stmts(bid).any(|s| {
        matches!(
            s,
            AmirStmt::VectorStoreUnaligned { .. }
                | AmirStmt::Assign {
                    rhs: AmirRvalue::VectorLoadUnaligned { .. }
                        | AmirRvalue::VectorOp { .. }
                        | AmirRvalue::VectorReduce { .. },
                    ..
                }
        )
    })
}

fn preheader_follows_vector_loop(func: &AmirFunc, preheader: BlockId) -> bool {
    func.predecessors(preheader)
        .iter()
        .any(|&pred| match &func.block(pred).terminator {
            AmirTerminator::Branch {
                if_true, if_false, ..
            } if *if_false == preheader => block_has_vector_ops(func, *if_true),
            _ => false,
        })
}

fn copy_operand(op: &AmirOperand) -> AmirOperand {
    match op {
        AmirOperand::Move(tid) => AmirOperand::Copy(*tid),
        other => *other,
    }
}

fn alloc_temp(func: &mut AmirFunc, ty: TypeId, span: Span) -> TempId {
    let id = TempId::from_usize(func.temps.len());
    func.temps.push(AmirTemp {
        id,
        ty,
        is_copy: true,
        is_nullable: false,
        span,
    });
    id
}

fn alloc_local(func: &mut AmirFunc, ty: TypeId, span: Span) -> LocalId {
    let id = LocalId::from_usize(func.locals.len());
    func.locals.push(AmirLocal {
        id,
        ty,
        is_memory: false,
        symbol: None,
        span,
        use_span: None,
    });
    id
}

fn materialize_scalar(
    func: &mut AmirFunc,
    op: &AmirOperand,
    elem_ty: TypeId,
    span: Span,
    stmts: &mut Vec<AmirStmt>,
) -> AmirOperand {
    match op {
        AmirOperand::Constant(_) => {
            let t = alloc_temp(func, elem_ty, span);
            stmts.push(AmirStmt::Assign {
                lhs: t,
                rhs: AmirRvalue::Use(*op),
            });
            AmirOperand::Copy(t)
        }
        other => copy_operand(other),
    }
}

fn append_stmts(table: &mut AmirStmtTable, stmts: Vec<AmirStmt>) -> DenseRange {
    let start = table.len();
    for s in stmts {
        let _ = table.push(s);
    }
    DenseRange::new(start, table.len() - start)
}

fn apply_vectorization(
    func: &mut AmirFunc,
    cand: VectorizableLoop,
    literal_pool: &mut AmirLiteralPool,
    interner: &TypeInterner,
) {
    let span = cand.iv_span;
    let shape = match &cand.kernel {
        LoopKernel::Elementwise { shape, .. } | LoopKernel::ReductionIntAdd { shape, .. } => *shape,
    };
    let width = shape.lanes();
    let vec_ty = interner.intern(ArType::Vector(shape));
    let width_id = literal_pool.intern_int(width.to_string());
    let width_op = AmirOperand::Constant(AmirConstant::Pool(width_id));

    let vec_header_id = BlockId::from_usize(func.blocks.len());
    let vec_check_id = BlockId::from_usize(func.blocks.len() + 1);
    let vec_body_id = BlockId::from_usize(func.blocks.len() + 2);
    let vec_exit_id = BlockId::from_usize(func.blocks.len() + 3);

    // Clone header block params onto `vec_header` with fresh TempIds.
    let params_start = func.block_params.len();
    let mut vec_header_param_ids: Vec<TempId> = Vec::with_capacity(cand.header_params.len());
    for p in &cand.header_params {
        let tid = alloc_temp(func, p.ty, span);
        vec_header_param_ids.push(tid);
        func.block_params.push(BlockParam {
            id: tid,
            local: p.local,
            ty: p.ty,
            from: p.from.clone(),
            moved: false,
        });
    }
    let iv_v = vec_header_param_ids[cand.iv_pos];

    // Extra vector accumulator block param + hoisted header `limit_setup`.
    let mut pre_extra_stmts: Vec<AmirStmt> = Vec::new();
    let mut limit_op = copy_operand(&cand.limit);
    if !cand.limit_setup.is_empty() {
        let mut remap: FxHashMap<TempId, TempId> = FxHashMap::default();
        let remap_op = |op: &AmirOperand, remap: &FxHashMap<TempId, TempId>| match op {
            AmirOperand::Copy(tid) | AmirOperand::Move(tid) => {
                AmirOperand::Copy(remap.get(tid).copied().unwrap_or(*tid))
            }
            other => *other,
        };
        for (old_tid, ty, t_span, rv) in &cand.limit_setup {
            let new_tid = alloc_temp(func, *ty, *t_span);
            let new_rv = match rv {
                AmirRvalue::Use(inner) => AmirRvalue::Use(remap_op(inner, &remap)),
                AmirRvalue::Len(inner) => AmirRvalue::Len(remap_op(inner, &remap)),
                AmirRvalue::Load(place) => AmirRvalue::Load(place.clone()),
                other => other.clone(),
            };
            remap.insert(*old_tid, new_tid);
            pre_extra_stmts.push(AmirStmt::Assign {
                lhs: new_tid,
                rhs: new_rv,
            });
        }
        limit_op = remap_op(&limit_op, &remap);
    }
    let mut vec_pre_args: Vec<AmirOperand> = cand.pre_args.clone();
    let v_acc_param = match &cand.kernel {
        LoopKernel::Elementwise { .. } => None,
        LoopKernel::ReductionIntAdd { elem_ty, .. } => {
            let zero_id = literal_pool.intern_int("0");
            let zero_t = alloc_temp(func, *elem_ty, span);
            pre_extra_stmts.push(AmirStmt::Assign {
                lhs: zero_t,
                rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Pool(zero_id))),
            });
            let v_zero = alloc_temp(func, vec_ty, span);
            pre_extra_stmts.push(AmirStmt::Assign {
                lhs: v_zero,
                rhs: AmirRvalue::VectorSplat {
                    value: AmirOperand::Copy(zero_t),
                },
            });
            vec_pre_args.push(AmirOperand::Copy(v_zero));

            let v_acc_local = alloc_local(func, vec_ty, span);
            let v_acc_tid = alloc_temp(func, vec_ty, span);
            func.block_params.push(BlockParam {
                id: v_acc_tid,
                local: v_acc_local,
                ty: vec_ty,
                from: None,
                moved: false,
            });
            Some(v_acc_tid)
        }
    };
    let vec_header_params_range =
        DenseRange::new(params_start, func.block_params.len() - params_start);

    // vec_header: lt = iv_v < limit; branch(lt, vec_check, vec_exit)
    let lt_t = alloc_temp(func, cand.cond_ty, span);
    let vec_header_stmts = vec![AmirStmt::Assign {
        lhs: lt_t,
        rhs: AmirRvalue::Binary {
            op: BinaryOp::Lt,
            left: AmirOperand::Copy(iv_v),
            right: copy_operand(&limit_op),
        },
    }];

    // vec_check: rem = limit - iv_v; enough = rem >= W; branch(enough, vec_body, vec_exit)
    // Mathematically sound for wrapping signed and unsigned integers because
    // `limit - iv_v` lands in `[W, 2^(N-1)-1]` iff true distance `>= W`.
    let rem_t = alloc_temp(func, cand.iv_ty, span);
    let enough_t = alloc_temp(func, cand.cond_ty, span);
    let vec_check_stmts = vec![
        AmirStmt::Assign {
            lhs: rem_t,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Sub,
                left: copy_operand(&limit_op),
                right: AmirOperand::Copy(iv_v),
            },
        },
        AmirStmt::Assign {
            lhs: enough_t,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::GtEqual,
                left: AmirOperand::Copy(rem_t),
                right: width_op,
            },
        },
    ];

    // vec_body statements + back-edge args.
    let mut vec_body_stmts: Vec<AmirStmt> = Vec::new();
    let mut latch_args: Vec<AmirOperand> = vec_header_param_ids
        .iter()
        .copied()
        .map(AmirOperand::Copy)
        .collect();
    let iv_next_t = alloc_temp(func, cand.iv_ty, span);
    let mut vec_exit_stmts: Vec<AmirStmt> = Vec::new();
    let mut exit_to_header_args: Vec<AmirOperand> = vec_header_param_ids
        .iter()
        .copied()
        .map(AmirOperand::Copy)
        .collect();

    match cand.kernel {
        LoopKernel::Elementwise {
            elem_ty,
            src,
            dst_local,
            dst_slice_ty,
            rhs,
            invariant_on_left,
            ..
        } => {
            let src_slice_ty = src.slice_ty();
            let src_slice = src.emit_load_slice(func, span, &mut vec_body_stmts);
            let src_sub = alloc_temp(func, src_slice_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: src_sub,
                rhs: AmirRvalue::SliceSubslice {
                    slice: src_slice,
                    start: AmirOperand::Copy(iv_v),
                    len: width_op,
                },
            });
            let v_src = alloc_temp(func, vec_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: v_src,
                rhs: AmirRvalue::VectorLoadUnaligned {
                    source: AmirOperand::Copy(src_sub),
                },
            });

            let v_res = match rhs {
                RhsSource::Identity => v_src,
                RhsSource::Slice { op, src: s2 } => {
                    let s2_slice_ty = s2.slice_ty();
                    let s2_slice = s2.emit_load_slice(func, span, &mut vec_body_stmts);
                    let s2_sub = alloc_temp(func, s2_slice_ty, span);
                    vec_body_stmts.push(AmirStmt::Assign {
                        lhs: s2_sub,
                        rhs: AmirRvalue::SliceSubslice {
                            slice: s2_slice,
                            start: AmirOperand::Copy(iv_v),
                            len: width_op,
                        },
                    });
                    let v_s2 = alloc_temp(func, vec_ty, span);
                    vec_body_stmts.push(AmirStmt::Assign {
                        lhs: v_s2,
                        rhs: AmirRvalue::VectorLoadUnaligned {
                            source: AmirOperand::Copy(s2_sub),
                        },
                    });
                    let v_out = alloc_temp(func, vec_ty, span);
                    vec_body_stmts.push(AmirStmt::Assign {
                        lhs: v_out,
                        rhs: AmirRvalue::VectorOp {
                            op,
                            left: AmirOperand::Copy(v_src),
                            right: AmirOperand::Copy(v_s2),
                        },
                    });
                    v_out
                }
                RhsSource::InvariantScalar { op, operand } => {
                    let scalar =
                        materialize_scalar(func, &operand, elem_ty, span, &mut vec_body_stmts);
                    let v_splat = alloc_temp(func, vec_ty, span);
                    vec_body_stmts.push(AmirStmt::Assign {
                        lhs: v_splat,
                        rhs: AmirRvalue::VectorSplat { value: scalar },
                    });
                    let (left, right) = if invariant_on_left {
                        (AmirOperand::Copy(v_splat), AmirOperand::Copy(v_src))
                    } else {
                        (AmirOperand::Copy(v_src), AmirOperand::Copy(v_splat))
                    };
                    let v_out = alloc_temp(func, vec_ty, span);
                    vec_body_stmts.push(AmirStmt::Assign {
                        lhs: v_out,
                        rhs: AmirRvalue::VectorOp { op, left, right },
                    });
                    v_out
                }
            };

            let dst_slice = alloc_temp(func, dst_slice_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: dst_slice,
                rhs: AmirRvalue::Load(AmirPlace {
                    local: dst_local,
                    projections: smallvec::SmallVec::new(),
                }),
            });
            let dst_sub = alloc_temp(func, dst_slice_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: dst_sub,
                rhs: AmirRvalue::SliceSubslice {
                    slice: AmirOperand::Copy(dst_slice),
                    start: AmirOperand::Copy(iv_v),
                    len: width_op,
                },
            });
            vec_body_stmts.push(AmirStmt::VectorStoreUnaligned {
                dest: AmirOperand::Copy(dst_sub),
                value: AmirOperand::Copy(v_res),
            });
        }
        LoopKernel::ReductionIntAdd {
            elem_ty,
            src,
            acc_pos,
            ..
        } => {
            let v_acc = v_acc_param.unwrap_or(iv_v);
            let src_slice_ty = src.slice_ty();
            let src_slice = src.emit_load_slice(func, span, &mut vec_body_stmts);
            let src_sub = alloc_temp(func, src_slice_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: src_sub,
                rhs: AmirRvalue::SliceSubslice {
                    slice: src_slice,
                    start: AmirOperand::Copy(iv_v),
                    len: width_op,
                },
            });
            let v_load = alloc_temp(func, vec_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: v_load,
                rhs: AmirRvalue::VectorLoadUnaligned {
                    source: AmirOperand::Copy(src_sub),
                },
            });
            let v_acc_next = alloc_temp(func, vec_ty, span);
            vec_body_stmts.push(AmirStmt::Assign {
                lhs: v_acc_next,
                rhs: AmirRvalue::VectorOp {
                    op: VectorOp::Add,
                    left: AmirOperand::Copy(v_acc),
                    right: AmirOperand::Copy(v_load),
                },
            });
            latch_args.push(AmirOperand::Copy(v_acc_next));

            let reduced = alloc_temp(func, elem_ty, span);
            vec_exit_stmts.push(AmirStmt::Assign {
                lhs: reduced,
                rhs: AmirRvalue::VectorReduce {
                    op: VectorReduceOp::Add,
                    vector: AmirOperand::Copy(v_acc),
                },
            });
            let tail_acc = alloc_temp(func, elem_ty, span);
            vec_exit_stmts.push(AmirStmt::Assign {
                lhs: tail_acc,
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(vec_header_param_ids[acc_pos]),
                    right: AmirOperand::Copy(reduced),
                },
            });
            exit_to_header_args[acc_pos] = AmirOperand::Copy(tail_acc);
        }
    }

    vec_body_stmts.push(AmirStmt::Assign {
        lhs: iv_next_t,
        rhs: AmirRvalue::Binary {
            op: BinaryOp::Add,
            left: AmirOperand::Copy(iv_v),
            right: width_op,
        },
    });
    latch_args[cand.iv_pos] = AmirOperand::Copy(iv_next_t);

    // Rebuild stmt table only when appending initialization statements to `preheader`.
    if !pre_extra_stmts.is_empty() {
        let mut table = AmirStmtTable::new();
        for bi in 0..func.blocks.len() {
            let block = &func.blocks[bi];
            let start = table.len();
            let sids: Vec<InstrId> = block.statements.iter_ids::<InstrId>().collect();
            for sid in sids {
                let _ = table.push(func.stmt(sid).clone());
            }
            if block.id == cand.preheader {
                for extra in pre_extra_stmts.iter() {
                    let _ = table.push(extra.clone());
                }
            }
            let len = table.len() - start;
            func.blocks[bi].statements = DenseRange::new(start, len);
        }
        func.stmts = table;
    }

    let vh_range = append_stmts(&mut func.stmts, vec_header_stmts);
    let vc_range = append_stmts(&mut func.stmts, vec_check_stmts);
    let vb_range = append_stmts(&mut func.stmts, vec_body_stmts);
    let ve_range = append_stmts(&mut func.stmts, vec_exit_stmts);

    func.block_mut(cand.preheader).terminator = AmirTerminator::Goto {
        target: vec_header_id,
        args: vec_pre_args,
    };

    func.blocks.push(AmirBasicBlock {
        id: vec_header_id,
        params: vec_header_params_range,
        statements: vh_range,
        terminator: AmirTerminator::Branch {
            condition: AmirOperand::Copy(lt_t),
            if_true: vec_check_id,
            true_args: Vec::new(),
            if_false: vec_exit_id,
            false_args: Vec::new(),
        },
    });
    func.blocks.push(AmirBasicBlock {
        id: vec_check_id,
        params: DenseRange::empty(),
        statements: vc_range,
        terminator: AmirTerminator::Branch {
            condition: AmirOperand::Copy(enough_t),
            if_true: vec_body_id,
            true_args: Vec::new(),
            if_false: vec_exit_id,
            false_args: Vec::new(),
        },
    });
    func.blocks.push(AmirBasicBlock {
        id: vec_body_id,
        params: DenseRange::empty(),
        statements: vb_range,
        terminator: AmirTerminator::Goto {
            target: vec_header_id,
            args: latch_args,
        },
    });
    func.blocks.push(AmirBasicBlock {
        id: vec_exit_id,
        params: DenseRange::empty(),
        statements: ve_range,
        terminator: AmirTerminator::Goto {
            target: cand.header,
            args: exit_to_header_args,
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amir::Dominators;
    use arandu_middle::SymbolKind;
    use arandu_middle::amir_validate::validate_amir_func;

    fn mk_symbols() -> (SymbolTable, arandu_middle::SymbolId) {
        let mut symbols = SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(scope, "test_loop_vec", SymbolKind::Func, Span::new(0, 0, 0))
            .expect("define test_loop_vec");
        (symbols, sym)
    }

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

    fn mk_local(locals: &mut Vec<AmirLocal>, ty: TypeId, is_memory: bool) -> LocalId {
        let id = LocalId::from_usize(locals.len());
        locals.push(AmirLocal {
            id,
            ty,
            is_memory,
            symbol: None,
            span: Span::new(0, 0, 0),
            use_span: None,
        });
        id
    }

    fn make_elementwise_f32_loop(
        in_bounds: bool,
        step: &str,
        same_slice: bool,
    ) -> (AmirFunc, AmirLiteralPool, TypeInterner, SymbolTable) {
        let (symbols, sym) = mk_symbols();
        let interner = TypeInterner::new();
        let f32_ty = interner.intern(ArType::Primitive(Primitive::F32));
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_ty = interner.intern(ArType::Slice(f32_ty));
        let mut_slice_ty = interner.intern(ArType::MutSlice(f32_ty));
        let void_ty = interner.intern(ArType::Void);

        let mut pool = AmirLiteralPool::default();
        let c0 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c_step = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int(step)));

        let mut locals = Vec::new();
        let a_local = mk_local(&mut locals, slice_ty, true);
        let b_local = mk_local(&mut locals, slice_ty, true);
        let dst_local = if same_slice {
            a_local
        } else {
            mk_local(&mut locals, mut_slice_ty, true)
        };
        let iv_local = mk_local(&mut locals, i32_ty, false);

        let mut temps = Vec::new();
        let limit = mk_temp(&mut temps, i32_ty);
        let iv = mk_temp(&mut temps, i32_ty);
        let cond = mk_temp(&mut temps, bool_ty);
        let la = mk_temp(&mut temps, f32_ty);
        let lb = mk_temp(&mut temps, f32_ty);
        let sum = mk_temp(&mut temps, f32_ty);
        let iv_next = mk_temp(&mut temps, i32_ty);

        let mut stmts = AmirStmtTable::new();
        let h_range = append_stmts(
            &mut stmts,
            vec![AmirStmt::Assign {
                lhs: cond,
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(iv),
                    right: AmirOperand::Copy(limit),
                },
            }],
        );
        let b_range = append_stmts(
            &mut stmts,
            vec![
                AmirStmt::Assign {
                    lhs: la,
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: a_local,
                        projections: smallvec::smallvec![AmirProjection::Index {
                            index: AmirOperand::Copy(iv),
                            in_bounds,
                        }],
                    }),
                },
                AmirStmt::Assign {
                    lhs: lb,
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: b_local,
                        projections: smallvec::smallvec![AmirProjection::Index {
                            index: AmirOperand::Copy(iv),
                            in_bounds,
                        }],
                    }),
                },
                AmirStmt::Assign {
                    lhs: sum,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(la),
                        right: AmirOperand::Copy(lb),
                    },
                },
                AmirStmt::Store {
                    lhs: AmirPlace {
                        local: dst_local,
                        projections: smallvec::smallvec![AmirProjection::Index {
                            index: AmirOperand::Copy(iv),
                            in_bounds,
                        }],
                    },
                    rhs: AmirOperand::Copy(sum),
                },
                AmirStmt::Assign {
                    lhs: iv_next,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(iv),
                        right: c_step,
                    },
                },
            ],
        );

        let block_params = vec![BlockParam {
            id: iv,
            local: iv_local,
            ty: i32_ty,
            from: None,
            moved: false,
        }];
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![c0],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 1),
                statements: h_range,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(cond),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: b_range,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(iv_next)],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let func = AmirFunc {
            symbol: sym,
            return_type: void_ty,
            receiver: None,
            params: vec![limit],
            locals,
            temps,
            blocks,
            block_params,
            stmts,
            cfg,
        };
        (func, pool, interner, symbols)
    }

    fn run_once(
        func: &mut AmirFunc,
        pool: &mut AmirLiteralPool,
        interner: &TypeInterner,
        symbols: &SymbolTable,
    ) -> LoopVecStats {
        let doms = Dominators::new(func);
        let loops = LoopForest::compute(func, &doms);
        let alias = PlaceAliasAnalysis::analyze_with_types(func, interner);
        run_loop_vectorize(
            func,
            &loops,
            &alias,
            pool,
            Some(interner),
            Some(symbols),
            None,
        )
    }

    #[test]
    fn vectorizes_counted_f32x4_slice_add_loop() {
        let (mut func, mut pool, interner, symbols) = make_elementwise_f32_loop(true, "1", false);
        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.loops_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 4);
        assert!(
            func.stmts
                .payloads
                .iter()
                .any(|s| matches!(s, AmirStmt::VectorStoreUnaligned { .. }))
        );
        let errs = validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");

        // Must be idempotent on a second pass.
        let stats2 = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats2.total_changes(), 0);
    }

    #[test]
    fn vectorizes_counted_i32x4_sum_reduction_loop() {
        let (symbols, sym) = mk_symbols();
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_ty = interner.intern(ArType::Slice(i32_ty));

        let mut pool = AmirLiteralPool::default();
        let c0 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c1 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("1")));

        let mut locals = Vec::new();
        let a_local = mk_local(&mut locals, slice_ty, true);
        let iv_local = mk_local(&mut locals, i32_ty, false);
        let acc_local = mk_local(&mut locals, i32_ty, false);

        let mut temps = Vec::new();
        let limit = mk_temp(&mut temps, i32_ty);
        let iv = mk_temp(&mut temps, i32_ty);
        let acc = mk_temp(&mut temps, i32_ty);
        let cond = mk_temp(&mut temps, bool_ty);
        let elem = mk_temp(&mut temps, i32_ty);
        let acc_next = mk_temp(&mut temps, i32_ty);
        let iv_next = mk_temp(&mut temps, i32_ty);

        let mut stmts = AmirStmtTable::new();
        let h_range = append_stmts(
            &mut stmts,
            vec![AmirStmt::Assign {
                lhs: cond,
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(iv),
                    right: AmirOperand::Copy(limit),
                },
            }],
        );
        let b_range = append_stmts(
            &mut stmts,
            vec![
                AmirStmt::Assign {
                    lhs: elem,
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: a_local,
                        projections: smallvec::smallvec![AmirProjection::Index {
                            index: AmirOperand::Copy(iv),
                            in_bounds: true,
                        }],
                    }),
                },
                AmirStmt::Assign {
                    lhs: acc_next,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(acc),
                        right: AmirOperand::Copy(elem),
                    },
                },
                AmirStmt::Assign {
                    lhs: iv_next,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(iv),
                        right: c1,
                    },
                },
            ],
        );
        let block_params = vec![
            BlockParam {
                id: iv,
                local: iv_local,
                ty: i32_ty,
                from: None,
                moved: false,
            },
            BlockParam {
                id: acc,
                local: acc_local,
                ty: i32_ty,
                from: None,
                moved: false,
            },
        ];
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![c0, c0],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 2),
                statements: h_range,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(cond),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: b_range,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(iv_next), AmirOperand::Copy(acc_next)],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: i32_ty,
            receiver: None,
            params: vec![limit],
            locals,
            temps,
            blocks,
            block_params,
            stmts,
            cfg,
        };

        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.reductions_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 4);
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
        let errs = validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");

        let stats2 = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats2.total_changes(), 0);
    }

    #[test]
    fn rejects_non_unit_stride_loop() {
        let (mut func, mut pool, interner, symbols) = make_elementwise_f32_loop(true, "2", false);
        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.total_changes(), 0);
    }

    #[test]
    fn rejects_unchecked_bounds_loop() {
        let (mut func, mut pool, interner, symbols) = make_elementwise_f32_loop(false, "1", false);
        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.total_changes(), 0);
    }

    #[test]
    fn rejects_same_src_and_dest_slice_loop() {
        let (mut func, mut pool, interner, symbols) = make_elementwise_f32_loop(true, "1", true);
        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.total_changes(), 0);
    }

    #[test]
    fn vectorizes_index_access_with_header_slice_len() {
        let (symbols, sym) = mk_symbols();
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_ty = interner.intern(ArType::Slice(i32_ty));

        let mut pool = AmirLiteralPool::default();
        let c0_usize = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c0_i32 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c1_usize = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("1")));

        let mut locals = Vec::new();
        let a_local = mk_local(&mut locals, slice_ty, true);
        let iv_local = mk_local(&mut locals, usize_ty, false);
        let acc_local = mk_local(&mut locals, i32_ty, false);
        let tmp_local = mk_local(&mut locals, i32_ty, false);

        let mut temps = Vec::new();
        let iv = mk_temp(&mut temps, usize_ty);
        let acc = mk_temp(&mut temps, i32_ty);
        let h_slice = mk_temp(&mut temps, slice_ty);
        let h_len = mk_temp(&mut temps, usize_ty);
        let cond = mk_temp(&mut temps, bool_ty);
        let b_slice = mk_temp(&mut temps, slice_ty);
        let elem = mk_temp(&mut temps, i32_ty);
        let acc_next = mk_temp(&mut temps, i32_ty);
        let step_t = mk_temp(&mut temps, usize_ty);
        let iv_next = mk_temp(&mut temps, usize_ty);

        let mut stmts = AmirStmtTable::new();
        // Simulate `LicmPass` hoisting the step constant `1` into the preheader (`bb0`).
        let p_range = append_stmts(
            &mut stmts,
            vec![AmirStmt::Assign {
                lhs: step_t,
                rhs: AmirRvalue::Use(c1_usize),
            }],
        );
        let h_range = append_stmts(
            &mut stmts,
            vec![
                AmirStmt::Assign {
                    lhs: h_slice,
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: a_local,
                        projections: smallvec::SmallVec::new(),
                    }),
                },
                AmirStmt::Assign {
                    lhs: h_len,
                    rhs: AmirRvalue::Len(AmirOperand::Copy(h_slice)),
                },
                AmirStmt::Assign {
                    lhs: cond,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Lt,
                        left: AmirOperand::Copy(iv),
                        right: AmirOperand::Copy(h_len),
                    },
                },
            ],
        );
        let b_range = append_stmts(
            &mut stmts,
            vec![
                AmirStmt::StorageLive(tmp_local),
                AmirStmt::Assign {
                    lhs: b_slice,
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: a_local,
                        projections: smallvec::SmallVec::new(),
                    }),
                },
                AmirStmt::Assign {
                    lhs: elem,
                    rhs: AmirRvalue::IndexAccess {
                        base: AmirOperand::Copy(b_slice),
                        index: AmirOperand::Copy(iv),
                        in_bounds: true,
                    },
                },
                AmirStmt::Assign {
                    lhs: acc_next,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(acc),
                        right: AmirOperand::Copy(elem),
                    },
                },
                AmirStmt::Assign {
                    lhs: iv_next,
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(iv),
                        right: AmirOperand::Copy(step_t),
                    },
                },
                AmirStmt::StorageDead(tmp_local),
            ],
        );
        let block_params = vec![
            BlockParam {
                id: iv,
                local: iv_local,
                ty: usize_ty,
                from: None,
                moved: false,
            },
            BlockParam {
                id: acc,
                local: acc_local,
                ty: i32_ty,
                from: None,
                moved: false,
            },
        ];
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: p_range,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![c0_usize, c0_i32],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 2),
                statements: h_range,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(cond),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: b_range,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(iv_next), AmirOperand::Copy(acc_next)],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: i32_ty,
            receiver: None,
            params: Vec::new(),
            locals,
            temps,
            blocks,
            block_params,
            stmts,
            cfg,
        };

        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.reductions_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 4);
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
        let errs = validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");

        let stats2 = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats2.total_changes(), 0);
    }

    #[test]
    fn vectorizes_i64x2_horizontal_sum_reduction() {
        let interner = TypeInterner::new();
        let mut pool = AmirLiteralPool::default();
        let mut symbols = SymbolTable::new(0);
        let sym = arandu_middle::SymbolId::new(1, 77);
        symbols.imported_symbols_mut().insert(
            sym,
            arandu_middle::symbol_table::Symbol {
                id: sym,
                name: "sum_i64".into(),
                kind: arandu_middle::symbol_table::SymbolKind::Func,
                span: Span::new(0, 0, 0),
                scope: arandu_middle::symbol_table::ScopeId(0),
                visibility: arandu_middle::Visibility::Public,
                lang_item: None,
            },
        );
        let i64_ty = interner.intern(ArType::Primitive(Primitive::I64));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_i64 = interner.intern(ArType::Slice(i64_ty));
        let span = Span::new(0, 0, 0);

        let locals = vec![
            AmirLocal {
                id: LocalId(0),
                symbol: None,
                ty: usize_ty,
                is_memory: false,
                span,
                use_span: None,
            },
            AmirLocal {
                id: LocalId(1),
                symbol: None,
                ty: i64_ty,
                is_memory: false,
                span,
                use_span: None,
            },
            AmirLocal {
                id: LocalId(2),
                symbol: None,
                ty: slice_i64,
                is_memory: false,
                span,
                use_span: None,
            },
        ];
        let temps = vec![
            AmirTemp {
                id: TempId(0),
                ty: usize_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(1),
                ty: i64_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(2),
                ty: usize_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(3),
                ty: usize_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(4),
                ty: i64_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(5),
                ty: bool_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(6),
                ty: slice_i64,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(7),
                ty: i64_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(8),
                ty: i64_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(9),
                ty: usize_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: TempId(10),
                ty: usize_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
        ];
        let one_u = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("1")));
        let slice_load_t = TempId(11);
        let mut temps = temps;
        temps.push(AmirTemp {
            id: slice_load_t,
            ty: slice_i64,
            is_copy: true,
            is_nullable: false,
            span,
        });
        let mut stmts = AmirStmtTable::default();
        stmts.push(AmirStmt::Assign {
            lhs: TempId(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Pool(
                pool.intern_int("0"),
            ))),
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId(1),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Pool(
                pool.intern_int("0"),
            ))),
        });
        stmts.push(AmirStmt::Assign {
            lhs: slice_load_t,
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId(2),
                projections: smallvec::SmallVec::new(),
            }),
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId(2),
            rhs: AmirRvalue::Len(AmirOperand::Copy(slice_load_t)),
        });
        // Header: cond = iv < limit
        stmts.push(AmirStmt::Assign {
            lhs: TempId(5),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId(3)),
                right: AmirOperand::Copy(TempId(2)),
            },
        });
        // Body: elem = s[iv]; acc_next = acc + elem; iv_next = iv + 1
        stmts.push(AmirStmt::Assign {
            lhs: TempId(6),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId(2),
                projections: smallvec::SmallVec::new(),
            }),
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId(7),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId(6)),
                index: AmirOperand::Copy(TempId(3)),
                in_bounds: true,
            },
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId(8),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(TempId(4)),
                right: AmirOperand::Copy(TempId(7)),
            },
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId(9),
            rhs: AmirRvalue::Use(one_u),
        });
        stmts.push(AmirStmt::Assign {
            lhs: TempId(10),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(TempId(3)),
                right: AmirOperand::Copy(TempId(9)),
            },
        });

        let block_params = vec![
            BlockParam {
                id: TempId(3),
                local: LocalId(0),
                ty: usize_ty,
                from: None,
                moved: false,
            },
            BlockParam {
                id: TempId(4),
                local: LocalId(1),
                ty: i64_ty,
                from: None,
                moved: false,
            },
        ];
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::new(0, 4),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(TempId(0)), AmirOperand::Copy(TempId(1))],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 2),
                statements: DenseRange::new(4, 1),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId(5)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::new(5, 5),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(TempId(10)), AmirOperand::Copy(TempId(8))],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: i64_ty,
            receiver: None,
            params: Vec::new(),
            locals,
            temps,
            blocks,
            block_params,
            stmts,
            cfg,
        };

        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.reductions_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 2);
        assert!(
            func.temps
                .iter()
                .any(|t| interner.resolve(t.ty) == ArType::Vector(VectorType::I64x2))
        );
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
        let errs = validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }

    #[test]
    fn vectorizes_in_place_mut_slice_int_update() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut_slice_ty = interner.intern(ArType::MutSlice(int_ty));
        let span = Span::new(1, 0, 0);
        let mut symbols = SymbolTable::new(0);
        let sym = arandu_middle::SymbolId::new(1, 1);
        symbols.imported_symbols_mut().insert(
            sym,
            arandu_middle::symbol_table::Symbol {
                id: sym,
                name: "in_place_add".into(),
                kind: arandu_middle::symbol_table::SymbolKind::Func,
                span,
                scope: arandu_middle::symbol_table::ScopeId(0),
                visibility: arandu_middle::Visibility::Public,
                lang_item: None,
            },
        );

        let mut pool = AmirLiteralPool::default();
        let c0 = pool.intern(AmirLiteralEntry::Int("0".into()));
        let c1 = pool.intern(AmirLiteralEntry::Int("1".into()));
        let c7 = pool.intern(AmirLiteralEntry::Int("7".into()));

        let locals = vec![AmirLocal {
            id: LocalId::from_usize(0),
            symbol: None,
            ty: mut_slice_ty,
            is_memory: true,
            span,
            use_span: None,
        }];
        let mut temps = Vec::new();
        let mut mk = |ty: TypeId| {
            let id = TempId::from_usize(temps.len());
            temps.push(AmirTemp {
                id,
                ty,
                is_copy: true,
                is_nullable: false,
                span,
            });
            id
        };
        let _ret = mk(int_ty);
        let t_slice_h = mk(mut_slice_ty);
        let t_len = mk(usize_ty);
        let t_iv = mk(usize_ty);
        let t_cond = mk(bool_ty);
        let t_cur = mk(int_ty);
        let t_sum = mk(int_ty);
        let t_next = mk(usize_ty);

        let mut stmts = AmirStmtTable::new();
        let s_ph_slice = stmts.push(AmirStmt::Assign {
            lhs: t_slice_h,
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let s_ph_len = stmts.push(AmirStmt::Assign {
            lhs: t_len,
            rhs: AmirRvalue::Len(AmirOperand::Copy(t_slice_h)),
        });
        let s_h_cmp = stmts.push(AmirStmt::Assign {
            lhs: t_cond,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(t_iv),
                right: AmirOperand::Copy(t_len),
            },
        });
        let s_b_load = stmts.push(AmirStmt::Assign {
            lhs: t_cur,
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Copy(t_iv),
                    in_bounds: true,
                }],
            }),
        });
        let s_b_add = stmts.push(AmirStmt::Assign {
            lhs: t_sum,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(t_cur),
                right: AmirOperand::Constant(AmirConstant::Pool(c7)),
            },
        });
        let s_b_store = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Copy(t_iv),
                    in_bounds: true,
                }],
            },
            rhs: AmirOperand::Copy(t_sum),
        });
        let s_b_next = stmts.push(AmirStmt::Assign {
            lhs: t_next,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(t_iv),
                right: AmirOperand::Constant(AmirConstant::Pool(c1)),
            },
        });
        let _ = (s_ph_slice, s_b_load, s_b_add, s_b_store, s_b_next);

        let block_params = vec![BlockParam {
            id: t_iv,
            local: LocalId::from_usize(0),
            ty: usize_ty,
            from: None,
            moved: false,
        }];
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::new(s_ph_slice.as_usize(), 2),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Constant(AmirConstant::Pool(c0))],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 1),
                statements: DenseRange::new(s_h_cmp.as_usize(), 1),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(t_cond),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::new(s_b_load.as_usize(), 4),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(t_next)],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let _ = s_ph_len;
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals,
            temps,
            blocks,
            block_params,
            stmts,
            cfg,
        };

        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.loops_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 4);
        assert!(
            func.temps
                .iter()
                .any(|t| interner.resolve(t.ty) == ArType::Vector(VectorType::I32x4))
        );
        let errs = validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }

    #[test]
    fn vectorizes_int_mut_slice_reduction_i32x4() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut_slice_ty = interner.intern(ArType::MutSlice(int_ty));
        let span = Span::new(1, 0, 0);
        let mut symbols = SymbolTable::new(0);
        let sym = arandu_middle::SymbolId::new(1, 2);
        symbols.imported_symbols_mut().insert(
            sym,
            arandu_middle::symbol_table::Symbol {
                id: sym,
                name: "sum_int_mut".into(),
                kind: arandu_middle::symbol_table::SymbolKind::Func,
                span,
                scope: arandu_middle::symbol_table::ScopeId(0),
                visibility: arandu_middle::Visibility::Public,
                lang_item: None,
            },
        );

        let mut pool = AmirLiteralPool::default();
        let c0 = pool.intern(AmirLiteralEntry::Int("0".into()));
        let c1 = pool.intern(AmirLiteralEntry::Int("1".into()));

        let locals = vec![AmirLocal {
            id: LocalId::from_usize(0),
            symbol: None,
            ty: mut_slice_ty,
            is_memory: true,
            span,
            use_span: None,
        }];
        let mut temps = Vec::new();
        let mut mk = |ty: TypeId| {
            let id = TempId::from_usize(temps.len());
            temps.push(AmirTemp {
                id,
                ty,
                is_copy: true,
                is_nullable: false,
                span,
            });
            id
        };
        let t_ret = mk(int_ty);
        let t_slice_h = mk(mut_slice_ty);
        let t_len = mk(usize_ty);
        let t_iv = mk(usize_ty);
        let t_acc = mk(int_ty);
        let t_cond = mk(bool_ty);
        let t_elem = mk(int_ty);
        let t_acc_next = mk(int_ty);
        let t_iv_next = mk(usize_ty);

        let mut stmts = AmirStmtTable::new();
        let s_ph_slice = stmts.push(AmirStmt::Assign {
            lhs: t_slice_h,
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let _s_ph_len = stmts.push(AmirStmt::Assign {
            lhs: t_len,
            rhs: AmirRvalue::Len(AmirOperand::Copy(t_slice_h)),
        });
        let s_h_cmp = stmts.push(AmirStmt::Assign {
            lhs: t_cond,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(t_iv),
                right: AmirOperand::Copy(t_len),
            },
        });
        let s_b_elem = stmts.push(AmirStmt::Assign {
            lhs: t_elem,
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Copy(t_iv),
                    in_bounds: true,
                }],
            }),
        });
        let _s_b_acc = stmts.push(AmirStmt::Assign {
            lhs: t_acc_next,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(t_acc),
                right: AmirOperand::Copy(t_elem),
            },
        });
        let _s_b_next = stmts.push(AmirStmt::Assign {
            lhs: t_iv_next,
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(t_iv),
                right: AmirOperand::Constant(AmirConstant::Pool(c1)),
            },
        });
        let s_ret = stmts.push(AmirStmt::Assign {
            lhs: t_ret,
            rhs: AmirRvalue::Use(AmirOperand::Copy(t_acc)),
        });

        let block_params = vec![
            BlockParam {
                id: t_iv,
                local: LocalId::from_usize(0),
                ty: usize_ty,
                from: None,
                moved: false,
            },
            BlockParam {
                id: t_acc,
                local: LocalId::from_usize(0),
                ty: int_ty,
                from: None,
                moved: false,
            },
        ];
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: DenseRange::new(s_ph_slice.as_usize(), 2),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![
                        AmirOperand::Constant(AmirConstant::Pool(c0)),
                        AmirOperand::Constant(AmirConstant::Pool(c0)),
                    ],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 2),
                statements: DenseRange::new(s_h_cmp.as_usize(), 1),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(t_cond),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::new(s_b_elem.as_usize(), 3),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(t_iv_next), AmirOperand::Copy(t_acc_next)],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::new(s_ret.as_usize(), 1),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: sym,
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals,
            temps,
            blocks,
            block_params,
            stmts,
            cfg,
        };

        let stats = run_once(&mut func, &mut pool, &interner, &symbols);
        assert_eq!(stats.reductions_vectorized, 1);
        assert_eq!(stats.lanes_vectorized, 4);
        assert!(
            func.temps
                .iter()
                .any(|t| interner.resolve(t.ty) == ArType::Vector(VectorType::I32x4))
        );
        let errs = validate_amir_func(&func, &symbols, &interner);
        assert!(errs.is_empty(), "validation errors: {errs:?}");
    }
}
