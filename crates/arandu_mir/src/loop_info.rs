//! Shared natural loop discovery and speculation safety (`OPT.2`).
//!
//! Replaces the private loop discovery previously duplicated in `licm` and
//! `loop_deletion`. Every analysis structure is deterministic (vectors ordered
//! by `BlockId` / depth, no `HashMap` iteration affecting outputs) and handles
//! irreducible control flow by failing closed.

use std::cmp::Reverse;

use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirRvalue, BlockId, Dominators, VectorOp,
    for_each_rvalue_operand,
};
use crate::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use crate::ops::{BinaryOp, UnaryOp};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};

/// Dense identifier for a natural loop inside a [`LoopForest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LoopId(pub usize);

impl LoopId {
    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0
    }
}

/// A reducible natural loop characterized by a single dominating header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NaturalLoop {
    pub id: LoopId,
    /// Unique entry block dominating all blocks in `body`.
    pub header: BlockId,
    /// Blocks in `body` with a back-edge targeting `header` (sorted by `BlockId`).
    pub latches: Vec<BlockId>,
    /// Blocks belonging to this loop (`header` first, rest sorted by `BlockId`).
    pub body: Vec<BlockId>,
    /// Sole outside predecessor of `header` whose **only** successor is `header`.
    pub dedicated_preheader: Option<BlockId>,
    /// Sole outside predecessor of `header`, even if it has other outgoing edges.
    ///
    /// Strictly speculatable pure computations may be placed here when no
    /// dedicated preheader exists.
    pub single_entry_pred: Option<BlockId>,
    /// Blocks inside `body` with at least one edge leaving `body`.
    pub exiting_blocks: Vec<BlockId>,
    /// Blocks outside `body` directly reachable from `exiting_blocks`.
    pub exit_blocks: Vec<BlockId>,
    /// Immediately enclosing loop, if nested.
    pub parent: Option<LoopId>,
    /// Direct child loops sorted by `LoopId`.
    pub children: Vec<LoopId>,
    /// Nesting depth (`1` for top-level loops).
    pub depth: u32,
}

impl NaturalLoop {
    /// Returns `true` if `block` belongs to this loop's body.
    #[must_use]
    pub fn contains(&self, block: BlockId) -> bool {
        self.body.contains(&block)
    }
}

/// Nesting forest of reducible natural loops in an [`AmirFunc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopForest {
    pub loops: Vec<NaturalLoop>,
    /// Innermost enclosing loop for each block, indexed by `BlockId::as_usize()`.
    pub block_loop: Vec<Option<LoopId>>,
    /// `true` when any CFG back-edge induces an irreducible region (ignored in `loops`).
    pub has_irreducible: bool,
}

impl LoopForest {
    /// Discovers natural loops and builds the loop nesting tree for `func`.
    #[must_use]
    pub fn compute(func: &AmirFunc, doms: &Dominators) -> Self {
        let n_blocks = func.blocks.len();
        if n_blocks == 0 {
            return Self {
                loops: Vec::new(),
                block_loop: Vec::new(),
                has_irreducible: false,
            };
        }

        let mut headers: Vec<BlockId> = Vec::new();
        let mut back_edges: Vec<(BlockId, BlockId)> = Vec::new();
        for bi in 0..n_blocks {
            let bid = BlockId::from_usize(bi);
            if doms.immediate_dominator(bid).is_none() {
                continue;
            }
            for &succ in func.successors(bid) {
                if succ.as_usize() < n_blocks && doms.dominates(succ, bid) {
                    if !back_edges.contains(&(bid, succ)) {
                        back_edges.push((bid, succ));
                    }
                    if !headers.contains(&succ) {
                        headers.push(succ);
                    }
                }
            }
        }

        // Hecht-Ullman (1972) characterization: a CFG is irreducible iff the
        // subgraph obtained by removing all dominating back-edges still contains
        // a cycle among reachable blocks.
        let mut has_irreducible = has_forward_cycle(func, doms);

        if headers.is_empty() {
            return Self {
                loops: Vec::new(),
                block_loop: vec![None; n_blocks],
                has_irreducible,
            };
        }

        headers.sort_by_key(|b| b.as_usize());

        let mut loops: Vec<NaturalLoop> = Vec::new();

        for header in headers {
            let mut latches: Vec<BlockId> = back_edges
                .iter()
                .filter(|&&(_, h)| h == header)
                .map(|&(u, _)| u)
                .collect();
            latches.sort_by_key(|b| b.as_usize());
            latches.dedup();

            // Natural loop body: reverse walk from back-edge sources without
            // crossing backwards past `header`.
            let mut in_body = vec![false; n_blocks];
            in_body[header.as_usize()] = true;
            let mut rest: Vec<BlockId> = Vec::new();
            let mut worklist: Vec<BlockId> = Vec::new();

            for &latch in &latches {
                if !in_body[latch.as_usize()] {
                    in_body[latch.as_usize()] = true;
                    rest.push(latch);
                    worklist.push(latch);
                }
            }

            while let Some(b) = worklist.pop() {
                for &p in func.predecessors(b) {
                    let idx = p.as_usize();
                    if idx < n_blocks
                        && doms.immediate_dominator(p).is_some()
                        && p != header
                        && !in_body[idx]
                    {
                        in_body[idx] = true;
                        rest.push(p);
                        worklist.push(p);
                    }
                }
            }

            rest.sort_by_key(|b| b.as_usize());
            let mut body = Vec::with_capacity(1 + rest.len());
            body.push(header);
            body.extend_from_slice(&rest);

            // Fail closed on irreducible regions (paths reaching body without passing header).
            if body.iter().any(|&block| !doms.dominates(header, block)) {
                has_irreducible = true;
                continue;
            }

            let mut outside_preds: Vec<BlockId> = func
                .predecessors(header)
                .iter()
                .copied()
                .filter(|&p| {
                    p.as_usize() < n_blocks
                        && doms.immediate_dominator(p).is_some()
                        && !in_body[p.as_usize()]
                })
                .collect();
            outside_preds.sort_by_key(|b| b.as_usize());
            outside_preds.dedup();

            let single_entry_pred = if outside_preds.len() == 1 {
                Some(outside_preds[0])
            } else {
                None
            };
            let dedicated_preheader = single_entry_pred.filter(|&p| {
                let succs = func.successors(p);
                !succs.is_empty() && succs.iter().all(|&s| s == header)
            });

            let mut exiting_blocks: Vec<BlockId> = Vec::new();
            let mut exit_blocks: Vec<BlockId> = Vec::new();
            for &b in &body {
                let mut is_exiting = false;
                for &succ in func.successors(b) {
                    if succ.as_usize() < n_blocks && !in_body[succ.as_usize()] {
                        is_exiting = true;
                        if !exit_blocks.contains(&succ) {
                            exit_blocks.push(succ);
                        }
                    }
                }
                if is_exiting {
                    exiting_blocks.push(b);
                }
            }
            exiting_blocks.sort_by_key(|b| b.as_usize());
            exit_blocks.sort_by_key(|b| b.as_usize());

            let id = LoopId(loops.len());
            loops.push(NaturalLoop {
                id,
                header,
                latches,
                body,
                dedicated_preheader,
                single_entry_pred,
                exiting_blocks,
                exit_blocks,
                parent: None,
                children: Vec::new(),
                depth: 1,
            });
        }

        // Build nesting tree: smallest strictly enclosing loop is the immediate parent.
        let n_loops = loops.len();
        for i in 0..n_loops {
            let child_len = loops[i].body.len();
            let child_header = loops[i].header;
            let mut best_parent: Option<(usize, usize)> = None;
            for j in 0..n_loops {
                if i == j {
                    continue;
                }
                let cand_len = loops[j].body.len();
                if cand_len > child_len
                    && loops[j].contains(child_header)
                    && loops[i].body.iter().all(|&b| loops[j].contains(b))
                {
                    let replace = match best_parent {
                        None => true,
                        Some((_, best_len)) => cand_len < best_len,
                    };
                    if replace {
                        best_parent = Some((j, cand_len));
                    }
                }
            }
            if let Some((parent_idx, _)) = best_parent {
                loops[i].parent = Some(LoopId(parent_idx));
                loops[parent_idx].children.push(LoopId(i));
            }
        }

        // Assign depths from outermost to innermost.
        let mut by_size_desc: Vec<usize> = (0..n_loops).collect();
        by_size_desc.sort_by_key(|&i| Reverse(loops[i].body.len()));
        for i in by_size_desc {
            if let Some(parent) = loops[i].parent {
                loops[i].depth = loops[parent.0].depth + 1;
            }
        }

        // Assign innermost enclosing loop for each block.
        let mut block_loop: Vec<Option<LoopId>> = vec![None; n_blocks];
        let mut by_depth_desc: Vec<usize> = (0..n_loops).collect();
        by_depth_desc.sort_by_key(|&i| (Reverse(loops[i].depth), loops[i].body.len(), i));
        for (bi, slot) in block_loop.iter_mut().enumerate() {
            let bid = BlockId::from_usize(bi);
            for &li in &by_depth_desc {
                if loops[li].contains(bid) {
                    *slot = Some(LoopId(li));
                    break;
                }
            }
        }

        Self {
            loops,
            block_loop,
            has_irreducible,
        }
    }

    /// Loop IDs ordered innermost-first for bottom-up passes such as LICM.
    #[must_use]
    pub fn innermost_first(&self) -> Vec<LoopId> {
        let mut ids: Vec<LoopId> = self.loops.iter().map(|lp| lp.id).collect();
        ids.sort_by_key(|id| {
            let lp = &self.loops[id.0];
            (Reverse(lp.depth), lp.body.len(), lp.header.as_usize())
        });
        ids
    }

    /// Returns `true` if `block` belongs to `loop_id`.
    #[must_use]
    pub fn contains(&self, loop_id: LoopId, block: BlockId) -> bool {
        self.loops
            .get(loop_id.0)
            .is_some_and(|lp| lp.contains(block))
    }

    /// Returns the innermost loop containing `block`, if any.
    #[must_use]
    pub fn loop_for(&self, block: BlockId) -> Option<&NaturalLoop> {
        let loop_id = self.block_loop.get(block.as_usize()).copied().flatten()?;
        self.loops.get(loop_id.0)
    }
}

/// Returns `true` if removing all back-edges `(u -> v where v dominates u)`
/// still leaves a directed cycle among reachable blocks (irreducible CFG).
fn has_forward_cycle(func: &AmirFunc, doms: &Dominators) -> bool {
    let n = func.blocks.len();
    let mut color = vec![0u8; n]; // 0 = unvisited, 1 = on-stack, 2 = done
    let mut stack: Vec<(usize, usize)> = Vec::new();

    for start in 0..n {
        if color[start] != 0
            || doms
                .immediate_dominator(BlockId::from_usize(start))
                .is_none()
        {
            continue;
        }
        color[start] = 1;
        stack.push((start, 0));
        while let Some((u, next_idx)) = stack.last_mut() {
            let uid = BlockId::from_usize(*u);
            let succs = func.successors(uid);
            if let Some(&succ) = succs.get(*next_idx) {
                *next_idx += 1;
                let v = succ.as_usize();
                if v >= n || doms.immediate_dominator(succ).is_none() || doms.dominates(succ, uid) {
                    continue;
                }
                match color[v] {
                    1 => return true,
                    0 => {
                        color[v] = 1;
                        stack.push((v, 0));
                    }
                    _ => {}
                }
            } else {
                color[*u] = 2;
                stack.pop();
            }
        }
    }
    false
}

/// Returns `true` if `rv` (producing a value of `result_ty`) can be executed
/// speculatively in a loop preheader without altering traps, ownership moves,
/// or observable effects.
#[must_use]
pub fn rvalue_can_speculate(
    rv: &AmirRvalue,
    result_ty: Option<TypeId>,
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
) -> bool {
    let mut moves = false;
    for_each_rvalue_operand(rv, |op| {
        if matches!(op, AmirOperand::Move(_)) {
            moves = true;
        }
    });
    if moves {
        return false;
    }

    match rv {
        AmirRvalue::Use(_) | AmirRvalue::Select { .. } => true,
        AmirRvalue::Unary { op, .. } => matches!(op, UnaryOp::Not | UnaryOp::BitNot),
        AmirRvalue::Binary { op, right, .. } => match op {
            BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::Lt
            | BinaryOp::Gt
            | BinaryOp::LtEqual
            | BinaryOp::GtEqual
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitXor => true,
            BinaryOp::Div | BinaryOp::Mod => {
                can_speculate_div_or_rem(right, result_ty, interner, literal_pool)
            }
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                can_speculate_shift(right, result_ty, interner, literal_pool)
            }
            BinaryOp::Or
            | BinaryOp::And
            | BinaryOp::NullCoalesce
            | BinaryOp::RangeExclusive
            | BinaryOp::RangeInclusive => false,
            _ => false,
        },
        AmirRvalue::VectorOp { op, .. } => !matches!(op, VectorOp::Div),
        AmirRvalue::VectorSelect { .. }
        | AmirRvalue::VectorCompare { .. }
        | AmirRvalue::VectorSplat { .. }
        | AmirRvalue::VectorShuffle { .. }
        | AmirRvalue::VectorExtractLane { .. }
        | AmirRvalue::VectorInsertLane { .. }
        | AmirRvalue::VectorBitmask { .. }
        | AmirRvalue::VectorUnary { .. }
        | AmirRvalue::VectorShift { .. }
        | AmirRvalue::VectorFma { .. }
        | AmirRvalue::VectorReduce { .. } => true,
        AmirRvalue::VectorLoadUnaligned { .. }
        | AmirRvalue::FieldAccess { .. }
        | AmirRvalue::StructLiteral { .. }
        | AmirRvalue::IndexAccess { .. }
        | AmirRvalue::Array { .. }
        | AmirRvalue::Tuple { .. }
        | AmirRvalue::Discriminant { .. }
        | AmirRvalue::EnumPayload { .. }
        | AmirRvalue::EnumConstruct { .. }
        | AmirRvalue::Len(_)
        | AmirRvalue::SliceData(_)
        | AmirRvalue::SliceView { .. }
        | AmirRvalue::SliceSubslice { .. }
        | AmirRvalue::StrBytes { .. }
        | AmirRvalue::StrSubslice { .. }
        | AmirRvalue::StrView { .. }
        | AmirRvalue::Alloc(_)
        | AmirRvalue::Load(_)
        | AmirRvalue::Borrow(_)
        | AmirRvalue::BorrowMut(_)
        | AmirRvalue::RelativeBorrow { .. }
        | AmirRvalue::CoroutineReady { .. }
        | AmirRvalue::GenInsert { .. }
        | AmirRvalue::GenGet { .. }
        | AmirRvalue::GenSet { .. }
        | AmirRvalue::GenUpsert { .. }
        | AmirRvalue::GenRemove { .. }
        | AmirRvalue::StringInterp { .. }
        | AmirRvalue::ToStr { .. }
        | AmirRvalue::BlackBox { .. }
        | AmirRvalue::ArenaAlloc { .. }
        | AmirRvalue::ArenaCheckpoint
        | AmirRvalue::StaticAddr(_) => false,
    }
}

fn fixed_integer_shape(ty: TypeId, interner: &TypeInterner) -> Option<(u32, bool)> {
    let primitive = match interner.resolve(ty) {
        ArType::IntLiteral => Primitive::Int,
        ArType::Primitive(Primitive::ISize | Primitive::USize) => return None,
        ArType::Primitive(p) if p.is_integer() => p,
        _ => return None,
    };
    let integer =
        arandu_middle::ctfe::IntegerType::new(primitive, crate::layout::DataLayout::ptr_width(4))
            .ok()?;
    Some((u32::from(integer.bit_width()), integer.is_signed()))
}

fn const_int_value(op: &AmirOperand, pool: &AmirLiteralPool) -> Option<i128> {
    let AmirOperand::Constant(AmirConstant::Pool(id)) = op else {
        return None;
    };
    match pool.get(*id) {
        AmirLiteralEntry::Int(text) => parse_int_literal(text),
        _ => None,
    }
}

fn normalize_fixed_int(val: i128, width: u32, signed: bool) -> i128 {
    let modulus = 1i128 << width;
    let bits = val.rem_euclid(modulus);
    if signed && bits >= modulus / 2 {
        bits - modulus
    } else {
        bits
    }
}

fn can_speculate_div_or_rem(
    divisor: &AmirOperand,
    result_ty: Option<TypeId>,
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
) -> bool {
    let (Some(ty), Some(interner), Some(pool)) = (result_ty, interner, literal_pool) else {
        return false;
    };
    let Some((width, signed)) = fixed_integer_shape(ty, interner) else {
        return false;
    };
    let Some(raw) = const_int_value(divisor, pool) else {
        return false;
    };
    let val = normalize_fixed_int(raw, width, signed);
    if signed {
        // Guard both division by zero and signed `MIN / -1` (`MIN % -1`) overflow trap.
        val != 0 && val != -1
    } else {
        val != 0
    }
}

fn can_speculate_shift(
    amount: &AmirOperand,
    result_ty: Option<TypeId>,
    interner: Option<&TypeInterner>,
    literal_pool: Option<&AmirLiteralPool>,
) -> bool {
    let (Some(ty), Some(interner), Some(pool)) = (result_ty, interner, literal_pool) else {
        return false;
    };
    let Some((width, _signed)) = fixed_integer_shape(ty, interner) else {
        return false;
    };
    let Some(raw) = const_int_value(amount, pool) else {
        return false;
    };
    raw >= 0 && raw < i128::from(width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirStmtTable, AmirTemp, AmirTerminator, TempId};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::VectorType;

    fn make_block(id: usize, term: AmirTerminator) -> AmirBasicBlock {
        AmirBasicBlock {
            id: BlockId::from_usize(id),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            terminator: term,
        }
    }

    fn make_func(blocks: Vec<AmirBasicBlock>, temps: Vec<AmirTemp>) -> AmirFunc {
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: TypeInterner::new().intern(ArType::Void),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps,
            blocks,
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg,
        }
    }

    fn goto(target: usize) -> AmirTerminator {
        AmirTerminator::Goto {
            target: BlockId::from_usize(target),
            args: Vec::new(),
        }
    }

    fn branch(t: usize, f: usize) -> AmirTerminator {
        AmirTerminator::Branch {
            condition: AmirOperand::Constant(AmirConstant::Bool(true)),
            if_true: BlockId::from_usize(t),
            true_args: Vec::new(),
            if_false: BlockId::from_usize(f),
            false_args: Vec::new(),
        }
    }

    #[test]
    fn nested_loops_and_multiple_latches_compute_tree() {
        // b0 -> b1 (outer header) -> b2 (inner header) -> b3 (inner latch) -> b2 or b4
        // b4 -> b1 (outer latch 1) or b5 (outer latch 2) -> b1 or b6 (exit)
        let blocks = vec![
            make_block(0, goto(1)),
            make_block(1, goto(2)),
            make_block(2, goto(3)),
            make_block(3, branch(2, 4)),
            make_block(4, branch(1, 5)),
            make_block(5, branch(1, 6)),
            make_block(6, AmirTerminator::Return),
        ];
        let func = make_func(blocks, Vec::new());
        let doms = Dominators::new(&func);
        let forest = LoopForest::compute(&func, &doms);

        assert!(!forest.has_irreducible);
        assert_eq!(forest.loops.len(), 2);

        let outer = &forest.loops[0];
        let inner = &forest.loops[1];
        assert_eq!(outer.header, BlockId::from_usize(1));
        assert_eq!(outer.depth, 1);
        assert_eq!(outer.parent, None);
        assert_eq!(outer.children, vec![inner.id]);
        assert_eq!(
            outer.latches,
            vec![BlockId::from_usize(4), BlockId::from_usize(5)]
        );
        assert_eq!(outer.dedicated_preheader, Some(BlockId::from_usize(0)));
        assert_eq!(outer.exit_blocks, vec![BlockId::from_usize(6)]);

        assert_eq!(inner.header, BlockId::from_usize(2));
        assert_eq!(inner.depth, 2);
        assert_eq!(inner.parent, Some(outer.id));
        assert_eq!(inner.latches, vec![BlockId::from_usize(3)]);
        assert_eq!(inner.dedicated_preheader, Some(BlockId::from_usize(1)));
        assert_eq!(inner.exit_blocks, vec![BlockId::from_usize(4)]);

        assert_eq!(
            forest.innermost_first(),
            vec![inner.id, outer.id],
            "inner loop must appear before outer loop"
        );
        assert_eq!(forest.block_loop[3], Some(inner.id));
        assert_eq!(forest.block_loop[4], Some(outer.id));
        assert_eq!(forest.block_loop[6], None);
    }

    #[test]
    fn non_dedicated_preheader_sets_single_entry_pred_only() {
        // b0 branches to loop header b1 or exit b3; b2 latches back to b1 or exits to b3.
        let blocks = vec![
            make_block(0, branch(1, 3)),
            make_block(1, branch(2, 3)),
            make_block(2, goto(1)),
            make_block(3, AmirTerminator::Return),
        ];
        let func = make_func(blocks, Vec::new());
        let doms = Dominators::new(&func);
        let forest = LoopForest::compute(&func, &doms);
        assert_eq!(forest.loops.len(), 1);
        let lp = &forest.loops[0];
        assert_eq!(lp.single_entry_pred, Some(BlockId::from_usize(0)));
        assert_eq!(lp.dedicated_preheader, None);
    }

    #[test]
    fn irreducible_cfg_fails_closed() {
        // b0 -> b1 or b2; b1 <-> b2 (two entries into cycle -> irreducible)
        let blocks = vec![
            make_block(0, branch(1, 2)),
            make_block(1, branch(2, 3)),
            make_block(2, branch(1, 3)),
            make_block(3, AmirTerminator::Return),
        ];
        let func = make_func(blocks, Vec::new());
        let doms = Dominators::new(&func);
        let forest = LoopForest::compute(&func, &doms);
        assert!(forest.has_irreducible);
        assert!(forest.loops.is_empty());
    }

    #[test]
    fn rvalue_speculation_checks_traps_moves_and_simd() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let u32_ty = interner.intern(ArType::Primitive(Primitive::U32));
        let isize_ty = interner.intern(ArType::Primitive(Primitive::ISize));
        let f64_ty = interner.intern(ArType::Primitive(Primitive::F64));
        let vec_ty = interner.intern(ArType::Vector(VectorType::I32x4));

        let mut pool = AmirLiteralPool::default();
        let zero = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let minus_one = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("-1")));
        let three = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("3")));
        let bit_32 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("32")));
        let t1 = AmirOperand::Copy(TempId::from_usize(1));
        let t_move = AmirOperand::Move(TempId::from_usize(1));

        // Moves never speculate.
        assert!(!rvalue_can_speculate(
            &AmirRvalue::Use(t_move),
            Some(i32_ty),
            Some(&interner),
            Some(&pool),
        ));

        // Division/Rem: zero and signed -1 trap; signed nonzero non-(-1) and unsigned nonzero are safe.
        for op in [BinaryOp::Div, BinaryOp::Mod] {
            assert!(!rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: zero,
                },
                Some(u32_ty),
                Some(&interner),
                Some(&pool),
            ));
            assert!(!rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: minus_one,
                },
                Some(i32_ty),
                Some(&interner),
                Some(&pool),
            ));
            assert!(rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: minus_one,
                },
                Some(u32_ty),
                Some(&interner),
                Some(&pool),
            ));
            assert!(rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: three,
                },
                Some(i32_ty),
                Some(&interner),
                Some(&pool),
            ));
            // Unknown pointer-width isize fails closed.
            assert!(!rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: three,
                },
                Some(isize_ty),
                Some(&interner),
                Some(&pool),
            ));
        }

        // Shifts: only in-bounds constants for known fixed integer widths speculate.
        for op in [BinaryOp::ShiftLeft, BinaryOp::ShiftRight] {
            assert!(rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: three,
                },
                Some(i32_ty),
                Some(&interner),
                Some(&pool),
            ));
            assert!(!rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: bit_32,
                },
                Some(i32_ty),
                Some(&interner),
                Some(&pool),
            ));
            assert!(!rvalue_can_speculate(
                &AmirRvalue::Binary {
                    op,
                    left: t1,
                    right: minus_one,
                },
                Some(i32_ty),
                Some(&interner),
                Some(&pool),
            ));
        }

        // Float UnaryOp::Neg stays conservative false, SIMD Add is safe, SIMD Div fails closed.
        assert!(!rvalue_can_speculate(
            &AmirRvalue::Unary {
                op: UnaryOp::Neg,
                operand: t1,
            },
            Some(f64_ty),
            Some(&interner),
            Some(&pool),
        ));
        assert!(rvalue_can_speculate(
            &AmirRvalue::VectorOp {
                op: VectorOp::Add,
                left: t1,
                right: t1,
            },
            Some(vec_ty),
            Some(&interner),
            Some(&pool),
        ));
        assert!(!rvalue_can_speculate(
            &AmirRvalue::VectorOp {
                op: VectorOp::Div,
                left: t1,
                right: t1,
            },
            Some(vec_ty),
            Some(&interner),
            Some(&pool),
        ));
    }
}
