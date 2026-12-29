//! Shared forward dataflow engine in RPO and integer Value-Range Analysis (`OPT.4`).
//!
//! All traversals follow deterministic reverse post-order block slices (`&[BlockId]`),
//! cover edge block-parameter arguments across `Goto`/`Branch`/`SwitchInt`/`Suspend`,
//! and guarantee termination on loops via bounded widening.

use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirRvalue, AmirStmt, AmirTerminator, BlockId, TempId,
};
use crate::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use crate::ops::{BinaryOp, UnaryOp};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};

/// Maximum widening threshold before accelerating changing bounds to type extremes.
const WIDEN_AFTER: u8 = 4;

/// Maximum solver rounds to prevent infinite iteration on pathological lattices.
pub const DEFAULT_DATAFLOW_MAX_ROUNDS: usize = 64;

/// Abstract forward dataflow analysis interface over AMIR basic blocks and edges.
pub trait ForwardDataflowAnalysis {
    type State: Clone + PartialEq;

    /// Bottom element (unreachable / uninitialized abstract state).
    fn bottom(&self) -> Self::State;

    /// Abstract state entering block 0 (function entry).
    fn entry_state(&self) -> Self::State;

    /// Pointwise least upper bound at CFG merge points.
    fn join(&self, a: &Self::State, b: &Self::State) -> Self::State;

    /// Transfers `state` across a single [`AmirStmt`].
    fn transfer_stmt(&mut self, block: BlockId, stmt: &AmirStmt, state: &mut Self::State);

    /// Computes outgoing edge state along `from -> to` given `edge_args` passed
    /// to `to`'s block parameters. Returning `None` prunes the edge as infeasible.
    fn transfer_edge(
        &mut self,
        from: BlockId,
        to: BlockId,
        edge_args: &[AmirOperand],
        state: &Self::State,
    ) -> Option<Self::State>;
}

/// Optional per-edge condition refinement hook for conditional branches.
pub trait BranchRefiningDataflowAnalysis: ForwardDataflowAnalysis {
    fn refine_branch_edge(
        &mut self,
        _from: BlockId,
        _condition: &AmirOperand,
        _taken: bool,
        state: &mut Self::State,
    ) {
        let _ = (_from, _condition, _taken, state);
    }
}

/// Converged IN/OUT abstract states per basic block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardDataflowResult<S> {
    pub block_in: Vec<Option<S>>,
    pub block_out: Vec<Option<S>>,
    pub converged: bool,
}

/// Solves a monotonic forward dataflow problem in deterministic RPO order.
pub fn solve_forward_dataflow<A: BranchRefiningDataflowAnalysis>(
    func: &AmirFunc,
    rpo: &[BlockId],
    analysis: &mut A,
    max_rounds: usize,
) -> ForwardDataflowResult<A::State> {
    let n = func.blocks.len();
    let mut block_in: Vec<Option<A::State>> = vec![None; n];
    let mut block_out: Vec<Option<A::State>> = vec![None; n];

    if n == 0 {
        return ForwardDataflowResult {
            block_in,
            block_out,
            converged: true,
        };
    }

    block_in[0] = Some(analysis.entry_state());
    let mut converged = false;

    for _round in 0..max_rounds.max(1) {
        let mut changed = false;

        for &bid in rpo {
            let bi = bid.as_usize();
            let Some(mut state) = block_in.get(bi).and_then(|s| s.clone()) else {
                continue;
            };

            for stmt in func.block_stmts(bid) {
                analysis.transfer_stmt(bid, stmt, &mut state);
            }

            if block_out[bi].as_ref() != Some(&state) {
                block_out[bi] = Some(state.clone());
                changed = true;
            }

            match &func.block(bid).terminator {
                AmirTerminator::Goto { target, args } => {
                    if let Some(edge_state) = analysis.transfer_edge(bid, *target, args, &state)
                        && merge_edge_state(analysis, &mut block_in, *target, edge_state)
                    {
                        changed = true;
                    }
                }
                AmirTerminator::Branch {
                    condition,
                    if_true,
                    true_args,
                    if_false,
                    false_args,
                } => {
                    let mut true_state = state.clone();
                    analysis.refine_branch_edge(bid, condition, true, &mut true_state);
                    if let Some(edge_state) =
                        analysis.transfer_edge(bid, *if_true, true_args, &true_state)
                        && merge_edge_state(analysis, &mut block_in, *if_true, edge_state)
                    {
                        changed = true;
                    }

                    let mut false_state = state;
                    analysis.refine_branch_edge(bid, condition, false, &mut false_state);
                    if let Some(edge_state) =
                        analysis.transfer_edge(bid, *if_false, false_args, &false_state)
                        && merge_edge_state(analysis, &mut block_in, *if_false, edge_state)
                    {
                        changed = true;
                    }
                }
                AmirTerminator::SwitchInt {
                    targets, otherwise, ..
                } => {
                    for (_, target, args) in targets {
                        if let Some(edge_state) = analysis.transfer_edge(bid, *target, args, &state)
                            && merge_edge_state(analysis, &mut block_in, *target, edge_state)
                        {
                            changed = true;
                        }
                    }
                    if let Some(edge_state) =
                        analysis.transfer_edge(bid, otherwise.0, &otherwise.1, &state)
                        && merge_edge_state(analysis, &mut block_in, otherwise.0, edge_state)
                    {
                        changed = true;
                    }
                }
                AmirTerminator::Suspend { resume, args, .. } => {
                    if let Some(edge_state) = analysis.transfer_edge(bid, *resume, args, &state)
                        && merge_edge_state(analysis, &mut block_in, *resume, edge_state)
                    {
                        changed = true;
                    }
                }
                AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
            }
        }

        if !changed {
            converged = true;
            break;
        }
    }

    ForwardDataflowResult {
        block_in,
        block_out,
        converged,
    }
}

fn merge_edge_state<A: ForwardDataflowAnalysis>(
    analysis: &A,
    block_in: &mut [Option<A::State>],
    target: BlockId,
    incoming: A::State,
) -> bool {
    let idx = target.as_usize();
    if idx >= block_in.len() {
        return false;
    }
    match &mut block_in[idx] {
        None => {
            block_in[idx] = Some(incoming);
            true
        }
        Some(existing) => {
            let joined = analysis.join(existing, &incoming);
            if joined != *existing {
                *existing = joined;
                true
            } else {
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Integer Value-Range Analysis (`OPT.4`)
// ---------------------------------------------------------------------------

/// Inclusive signed 128-bit interval for an integer SSA value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IntRange {
    pub min: i128,
    pub max: i128,
    pub non_zero: bool,
}

impl IntRange {
    #[must_use]
    pub fn singleton(value: i128) -> Self {
        Self {
            min: value,
            max: value,
            non_zero: value != 0,
        }
    }

    #[must_use]
    pub fn from_bounds(min: i128, max: i128) -> Self {
        Self {
            min,
            max,
            non_zero: min > 0 || max < 0,
        }
    }

    #[must_use]
    pub fn join(self, other: Self) -> Self {
        let min = self.min.min(other.min);
        let max = self.max.max(other.max);
        let non_zero = if min > 0 || max < 0 {
            true
        } else {
            self.non_zero && other.non_zero
        };
        Self { min, max, non_zero }
    }

    #[must_use]
    pub fn intersect(self, other: Self) -> Option<Self> {
        let min = self.min.max(other.min);
        let max = self.max.min(other.max);
        if min > max {
            return None;
        }
        let non_zero = min > 0 || max < 0 || self.non_zero || other.non_zero;
        if min == 0 && max == 0 && non_zero {
            return None;
        }
        Some(Self { min, max, non_zero })
    }
}

/// Abstract value-range lattice element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RangeLattice {
    #[default]
    Bottom,
    Range(IntRange),
    Top,
}

impl RangeLattice {
    #[must_use]
    pub fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Bottom, x) | (x, Self::Bottom) => x,
            (Self::Top, _) | (_, Self::Top) => Self::Top,
            (Self::Range(a), Self::Range(b)) => Self::Range(a.join(b)),
        }
    }

    #[must_use]
    pub fn is_non_negative(self) -> bool {
        matches!(self, Self::Range(r) if r.min >= 0)
    }

    #[must_use]
    pub fn is_non_zero(self) -> bool {
        matches!(self, Self::Range(r) if r.non_zero || r.min > 0 || r.max < 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RangeEnv {
    values: Vec<RangeLattice>,
}

/// Converged integer value-range summary per block for an [`AmirFunc`].
#[derive(Debug, Clone)]
pub struct ValueRangeInfo {
    block_in: Vec<Option<Vec<RangeLattice>>>,
    block_out: Vec<Option<Vec<RangeLattice>>>,
}

impl ValueRangeInfo {
    /// Computes deterministic integer value ranges over `func` in `rpo` order.
    #[must_use]
    pub fn analyze(
        func: &AmirFunc,
        rpo: &[BlockId],
        interner: &TypeInterner,
        literal_pool: &AmirLiteralPool,
    ) -> Self {
        Self::analyze_with_summaries(func, rpo, interner, literal_pool, None)
    }

    /// Computes deterministic integer value ranges over `func`, seeding call
    /// results with interprocedural `return_range` facts from `call_summaries`.
    #[must_use]
    pub fn analyze_with_summaries(
        func: &AmirFunc,
        rpo: &[BlockId],
        interner: &TypeInterner,
        literal_pool: &AmirLiteralPool,
        call_summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
    ) -> Self {
        let n_blocks = func.blocks.len();
        let n_temps = func.temps.len();
        if n_blocks == 0 || n_temps == 0 {
            return Self {
                block_in: vec![None; n_blocks],
                block_out: vec![None; n_blocks],
            };
        }

        let mut single_def_rhs: Vec<Option<&AmirRvalue>> = vec![None; n_temps];
        let mut def_counts = vec![0u32; n_temps];
        for &p in &func.params {
            def_counts[p.as_usize()] += 1;
        }
        for bp in &func.block_params {
            def_counts[bp.id.as_usize()] += 1;
        }
        for stmt in func.stmts.payloads.iter() {
            match stmt {
                AmirStmt::Assign { lhs, rhs } => {
                    def_counts[lhs.as_usize()] += 1;
                    single_def_rhs[lhs.as_usize()] = Some(rhs);
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => {
                    def_counts[lhs.as_usize()] += 1;
                }
                _ => {}
            }
        }
        for (i, slot) in single_def_rhs.iter_mut().enumerate() {
            if def_counts[i] != 1 {
                *slot = None;
            }
        }

        let mut solver = RangeSolver {
            func,
            interner,
            literal_pool,
            single_def_rhs: &single_def_rhs,
            call_summaries,
            join_counts: vec![0; n_blocks],
        };

        let result = solve_forward_dataflow(func, rpo, &mut solver, DEFAULT_DATAFLOW_MAX_ROUNDS);
        Self {
            block_in: result
                .block_in
                .into_iter()
                .map(|opt| opt.map(|env| env.values))
                .collect(),
            block_out: result
                .block_out
                .into_iter()
                .map(|opt| opt.map(|env| env.values))
                .collect(),
        }
    }

    #[must_use]
    pub fn range_at_entry(&self, block: BlockId, temp: TempId) -> RangeLattice {
        self.block_in
            .get(block.as_usize())
            .and_then(|opt| opt.as_ref())
            .and_then(|vals| vals.get(temp.as_usize()))
            .copied()
            .unwrap_or(RangeLattice::Top)
    }

    #[must_use]
    pub fn range_at_exit(&self, block: BlockId, temp: TempId) -> RangeLattice {
        self.block_out
            .get(block.as_usize())
            .and_then(|opt| opt.as_ref())
            .and_then(|vals| vals.get(temp.as_usize()))
            .copied()
            .unwrap_or(RangeLattice::Top)
    }

    #[must_use]
    pub fn is_non_negative(&self, block: BlockId, temp: TempId) -> bool {
        self.range_at_entry(block, temp).is_non_negative()
    }

    #[must_use]
    pub fn is_non_zero(&self, block: BlockId, temp: TempId) -> bool {
        self.range_at_entry(block, temp).is_non_zero()
    }
}

struct RangeSolver<'a> {
    func: &'a AmirFunc,
    interner: &'a TypeInterner,
    literal_pool: &'a AmirLiteralPool,
    single_def_rhs: &'a [Option<&'a AmirRvalue>],
    call_summaries: Option<&'a arandu_middle::alias_metadata::ProgramAliasMetadata>,
    join_counts: Vec<u8>,
}

impl RangeSolver<'_> {
    fn type_bounds(&self, ty: TypeId) -> Option<(i128, i128, bool)> {
        let primitive = match self.interner.resolve(ty) {
            ArType::IntLiteral => Primitive::Int,
            ArType::Primitive(Primitive::USize) => return Some((0, i128::from(u32::MAX), false)),
            ArType::Primitive(Primitive::ISize) => {
                return Some((i128::from(i32::MIN), i128::from(i32::MAX), true));
            }
            ArType::Primitive(p) if p.is_integer() => p,
            _ => return None,
        };
        let integer = arandu_middle::ctfe::IntegerType::new(
            primitive,
            crate::layout::DataLayout::ptr_width(4),
        )
        .ok()?;
        let width = u32::from(integer.bit_width());
        if integer.is_signed() {
            let half = 1i128 << (width - 1);
            Some((-half, half - 1, true))
        } else {
            let max = (1i128 << width) - 1;
            Some((0, max, false))
        }
    }

    fn initial_temp_range(&self, temp: TempId) -> RangeLattice {
        let Some(meta) = self.func.temps.get(temp.as_usize()) else {
            return RangeLattice::Top;
        };
        match self.interner.resolve(meta.ty) {
            ArType::Primitive(Primitive::USize) => RangeLattice::Range(IntRange {
                min: 0,
                max: i128::from(u64::MAX),
                non_zero: false,
            }),
            _ => match self.type_bounds(meta.ty) {
                Some((min, max, _)) => RangeLattice::Range(IntRange::from_bounds(min, max)),
                None => RangeLattice::Top,
            },
        }
    }

    fn eval_operand(
        &self,
        op: &AmirOperand,
        env: &RangeEnv,
        ty_hint: Option<TypeId>,
    ) -> RangeLattice {
        match op {
            AmirOperand::Copy(t) | AmirOperand::Move(t) => env
                .values
                .get(t.as_usize())
                .copied()
                .unwrap_or(RangeLattice::Top),
            AmirOperand::Constant(AmirConstant::Pool(id)) => {
                if let AmirLiteralEntry::Int(text) = self.literal_pool.get(*id)
                    && let Some(raw) = parse_int_literal(text)
                {
                    let normalized = match ty_hint.and_then(|ty| self.type_bounds(ty)) {
                        Some((min, max, signed)) if min <= max => {
                            let width = match ty_hint.map(|ty| self.interner.resolve(ty)) {
                                Some(ArType::Primitive(p)) => p,
                                _ => Primitive::Int,
                            };
                            if let Ok(int_ty) = arandu_middle::ctfe::IntegerType::new(
                                width,
                                crate::layout::DataLayout::ptr_width(4),
                            ) {
                                let w = u32::from(int_ty.bit_width());
                                let modulus = 1i128 << w;
                                let bits = raw.rem_euclid(modulus);
                                if signed && bits >= modulus / 2 {
                                    bits - modulus
                                } else {
                                    bits
                                }
                            } else {
                                raw
                            }
                        }
                        _ => raw,
                    };
                    return RangeLattice::Range(IntRange::singleton(normalized));
                }
                RangeLattice::Top
            }
            _ => RangeLattice::Top,
        }
    }

    fn refine_pair(
        &self,
        lhs: TempId,
        op: BinaryOp,
        rhs: &AmirOperand,
        taken: bool,
        env: &mut RangeEnv,
    ) {
        let lhs_ty = self.func.temps.get(lhs.as_usize()).map(|t| t.ty);
        let rhs_range = self.eval_operand(rhs, env, lhs_ty);
        let eff_op = if taken { op } else { invert_cmp(op) };

        let cur = env
            .values
            .get(lhs.as_usize())
            .copied()
            .unwrap_or(RangeLattice::Top);
        let base = match cur {
            RangeLattice::Bottom => return,
            RangeLattice::Range(r) => r,
            RangeLattice::Top => IntRange {
                min: i128::MIN / 4,
                max: i128::MAX / 4,
                non_zero: false,
            },
        };

        let lhs_bounds = lhs_ty.and_then(|t| self.type_bounds(t));
        let refined = match (eff_op, rhs_range) {
            (BinaryOp::Lt, RangeLattice::Range(r)) => {
                let mut upper = r.max.saturating_sub(1);
                if let Some((_, t_max, _)) = lhs_bounds {
                    upper = upper.min(t_max - 1);
                }
                base.intersect(IntRange::from_bounds(base.min, upper))
            }
            (BinaryOp::Lt, RangeLattice::Top) => {
                if let Some((_, t_max, _)) = lhs_bounds {
                    base.intersect(IntRange::from_bounds(base.min, t_max - 1))
                } else {
                    Some(base)
                }
            }
            (BinaryOp::LtEqual, RangeLattice::Range(r)) => {
                base.intersect(IntRange::from_bounds(base.min, r.max))
            }
            (BinaryOp::Gt, RangeLattice::Range(r)) => {
                let mut lower = r.min.saturating_add(1);
                if let Some((t_min, _, _)) = lhs_bounds {
                    lower = lower.max(t_min + 1);
                }
                base.intersect(IntRange::from_bounds(lower, base.max))
            }
            (BinaryOp::Gt, RangeLattice::Top) => {
                if let Some((t_min, _, _)) = lhs_bounds {
                    base.intersect(IntRange::from_bounds(t_min + 1, base.max))
                } else {
                    Some(base)
                }
            }
            (BinaryOp::GtEqual, RangeLattice::Range(r)) => {
                base.intersect(IntRange::from_bounds(r.min, base.max))
            }
            (BinaryOp::Equal, RangeLattice::Range(r)) => base.intersect(r),
            (BinaryOp::NotEqual, RangeLattice::Range(r)) if r.min == 0 && r.max == 0 => {
                Some(IntRange {
                    min: base.min,
                    max: base.max,
                    non_zero: true,
                })
            }
            _ => Some(base),
        };
        if let Some(new_r) = refined
            && let Some(slot) = env.values.get_mut(lhs.as_usize())
        {
            *slot = RangeLattice::Range(new_r);
        }
    }
}

fn invert_cmp(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::GtEqual,
        BinaryOp::LtEqual => BinaryOp::Gt,
        BinaryOp::Gt => BinaryOp::LtEqual,
        BinaryOp::GtEqual => BinaryOp::Lt,
        BinaryOp::Equal => BinaryOp::NotEqual,
        BinaryOp::NotEqual => BinaryOp::Equal,
        other => other,
    }
}

impl ForwardDataflowAnalysis for RangeSolver<'_> {
    type State = RangeEnv;

    fn bottom(&self) -> Self::State {
        RangeEnv {
            values: vec![RangeLattice::Bottom; self.func.temps.len()],
        }
    }

    fn entry_state(&self) -> Self::State {
        let mut values = vec![RangeLattice::Bottom; self.func.temps.len()];
        for (i, slot) in values.iter_mut().enumerate() {
            let tid = TempId::from_usize(i);
            if self.func.params.contains(&tid) {
                *slot = self.initial_temp_range(tid);
            }
        }
        RangeEnv { values }
    }

    fn join(&self, a: &Self::State, b: &Self::State) -> Self::State {
        let values = a
            .values
            .iter()
            .zip(&b.values)
            .map(|(&va, &vb)| va.join(vb))
            .collect();
        RangeEnv { values }
    }

    fn transfer_stmt(&mut self, _block: BlockId, stmt: &AmirStmt, state: &mut Self::State) {
        match stmt {
            AmirStmt::Assign { lhs, rhs } => {
                let ty = self.func.temps.get(lhs.as_usize()).map(|t| t.ty);
                let val = match rhs {
                    AmirRvalue::Use(op) => match op {
                        AmirOperand::Copy(src) | AmirOperand::Move(src) => {
                            let src_ty = self.func.temps.get(src.as_usize()).map(|t| t.ty);
                            if src_ty == ty {
                                self.eval_operand(op, state, ty)
                            } else {
                                // `HirExprKind::Cast` lowers to `AmirRvalue::Use`;
                                // do not carry an un-truncated/reinterpreted range
                                // across a type conversion.
                                self.initial_temp_range(*lhs)
                            }
                        }
                        _ => self.eval_operand(op, state, ty),
                    },
                    AmirRvalue::Len(_) => RangeLattice::Range(IntRange {
                        min: 0,
                        max: i128::from(u64::MAX),
                        non_zero: false,
                    }),
                    AmirRvalue::Unary {
                        op: UnaryOp::Neg,
                        operand,
                    } => match self.eval_operand(operand, state, ty) {
                        RangeLattice::Range(r) => {
                            if let Some((t_min, t_max, true)) = ty.and_then(|t| self.type_bounds(t))
                            {
                                if r.min > t_min {
                                    RangeLattice::Range(IntRange::from_bounds(
                                        (-r.max).clamp(t_min, t_max),
                                        (-r.min).clamp(t_min, t_max),
                                    ))
                                } else {
                                    self.initial_temp_range(*lhs)
                                }
                            } else {
                                self.initial_temp_range(*lhs)
                            }
                        }
                        RangeLattice::Bottom => RangeLattice::Bottom,
                        RangeLattice::Top => self.initial_temp_range(*lhs),
                    },
                    AmirRvalue::Binary { op, left, right } => {
                        let lr = self.eval_operand(left, state, ty);
                        let rr = self.eval_operand(right, state, ty);
                        match (op, lr, rr, ty.and_then(|t| self.type_bounds(t))) {
                            (
                                BinaryOp::Add,
                                RangeLattice::Range(a),
                                RangeLattice::Range(b),
                                Some((t_min, t_max, _)),
                            ) => {
                                let sum_min = a.min.checked_add(b.min);
                                let sum_max = a.max.checked_add(b.max);
                                match (sum_min, sum_max) {
                                    (Some(lo), Some(hi)) if lo >= t_min && hi <= t_max => {
                                        RangeLattice::Range(IntRange::from_bounds(lo, hi))
                                    }
                                    _ => RangeLattice::Range(IntRange::from_bounds(t_min, t_max)),
                                }
                            }
                            (
                                BinaryOp::Sub,
                                RangeLattice::Range(a),
                                RangeLattice::Range(b),
                                Some((t_min, t_max, _)),
                            ) => {
                                let diff_min = a.min.checked_sub(b.max);
                                let diff_max = a.max.checked_sub(b.min);
                                match (diff_min, diff_max) {
                                    (Some(lo), Some(hi)) if lo >= t_min && hi <= t_max => {
                                        RangeLattice::Range(IntRange::from_bounds(lo, hi))
                                    }
                                    _ => RangeLattice::Range(IntRange::from_bounds(t_min, t_max)),
                                }
                            }
                            _ => self.initial_temp_range(*lhs),
                        }
                    }
                    _ => self.initial_temp_range(*lhs),
                };
                if let Some(slot) = state.values.get_mut(lhs.as_usize()) {
                    *slot = val;
                }
            }
            AmirStmt::Call {
                lhs: Some(lhs),
                callee,
                ..
            } => {
                if let Some(slot) = state.values.get_mut(lhs.as_usize()) {
                    let base = self.initial_temp_range(*lhs);
                    let refined = if let AmirOperand::FunctionRef(callee_sym) = callee
                        && let Some((min, max)) = self
                            .call_summaries
                            .and_then(|s| s.for_func(*callee_sym))
                            .and_then(|m| m.memory_attrs.return_range)
                        && min <= max
                    {
                        match base {
                            RangeLattice::Range(b) => b
                                .intersect(IntRange::from_bounds(min, max))
                                .map_or(base, RangeLattice::Range),
                            _ => RangeLattice::Range(IntRange::from_bounds(min, max)),
                        }
                    } else {
                        base
                    };
                    *slot = refined;
                }
            }
            _ => {}
        }
    }

    fn transfer_edge(
        &mut self,
        _from: BlockId,
        to: BlockId,
        edge_args: &[AmirOperand],
        state: &Self::State,
    ) -> Option<Self::State> {
        let target_block = self.func.blocks.get(to.as_usize())?;
        let mut next = state.clone();
        let widen = self.join_counts.get_mut(to.as_usize()).is_some_and(|c| {
            *c = c.saturating_add(1);
            *c > WIDEN_AFTER
        });

        for (param, arg) in self
            .func
            .block_params(target_block.params)
            .iter()
            .zip(edge_args)
        {
            let pid = param.id;
            let ty = Some(param.ty);
            let incoming = self.eval_operand(arg, state, ty);
            if let Some(slot) = next.values.get_mut(pid.as_usize()) {
                let updated = if widen {
                    let existing = *slot;
                    match (existing, incoming) {
                        (RangeLattice::Bottom, x) => x,
                        (RangeLattice::Range(prev), RangeLattice::Range(curr)) if prev != curr => {
                            match self.initial_temp_range(pid) {
                                RangeLattice::Range(tb) => {
                                    let min = if curr.min < prev.min {
                                        tb.min
                                    } else {
                                        prev.min.min(curr.min)
                                    };
                                    let max = if curr.max > prev.max {
                                        tb.max
                                    } else {
                                        prev.max.max(curr.max)
                                    };
                                    RangeLattice::Range(IntRange::from_bounds(min, max))
                                }
                                _ => RangeLattice::Top,
                            }
                        }
                        (x, _) => x,
                    }
                } else {
                    slot.join(incoming)
                };
                *slot = updated;
            }
        }
        Some(next)
    }
}

impl BranchRefiningDataflowAnalysis for RangeSolver<'_> {
    fn refine_branch_edge(
        &mut self,
        _from: BlockId,
        condition: &AmirOperand,
        taken: bool,
        state: &mut Self::State,
    ) {
        let (AmirOperand::Copy(cond_t) | AmirOperand::Move(cond_t)) = condition else {
            return;
        };
        let Some(AmirRvalue::Binary { op, left, right }) = self
            .single_def_rhs
            .get(cond_t.as_usize())
            .copied()
            .flatten()
        else {
            return;
        };

        if let AmirOperand::Copy(lt) | AmirOperand::Move(lt) = left {
            self.refine_pair(*lt, *op, right, taken, state);
        }
        if let AmirOperand::Copy(rt) | AmirOperand::Move(rt) = right {
            let flipped = match op {
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::LtEqual => BinaryOp::GtEqual,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::GtEqual => BinaryOp::LtEqual,
                other => *other,
            };
            self.refine_pair(*rt, flipped, left, taken, state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirStmtTable, AmirTemp, BlockParam, LocalId};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;

    fn mk_temp(id: usize, ty: TypeId) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    #[test]
    fn value_range_refines_signed_non_negative_and_widens_loops_to_fixpoint() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let zero = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let one = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("1")));
        let ten = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("10")));

        // Loop: b0(t0=param x, t1=0) -> b1(header param t2: i32)
        //   b1: t3 = t2 < 10; branch(t3, b2, b3)
        //   b2: t4 = t2 + 1; goto b1(t4)
        //   b3: return
        // Also test signed branch refinement: if t0 >= 0 in b0... wait: use direct branch first:
        // b0: t5 = t0 >= 0; branch(t5, b1(t0), b3)
        let mut stmts = AmirStmtTable::new();
        let mut b0_r = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::GtEqual,
                left: AmirOperand::Copy(TempId::from_usize(0)),
                right: zero,
            },
        });
        crate::amir::program::extend_block_range(&mut b0_r, s0);

        let mut b1_r = DenseRange::empty();
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: ten,
            },
        });
        crate::amir::program::extend_block_range(&mut b1_r, s1);

        let mut b2_r = DenseRange::empty();
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: one,
            },
        });
        crate::amir::program::extend_block_range(&mut b2_r, s2);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: b0_r,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(5)),
                    if_true: BlockId::from_usize(1),
                    true_args: vec![AmirOperand::Copy(TempId::from_usize(0))],
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 1),
                statements: b1_r,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(3)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: b2_r,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(TempId::from_usize(4))],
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
            symbol: SymbolId::new(0, 0),
            return_type: i32_ty,
            receiver: None,
            params: vec![TempId::from_usize(0)],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, i32_ty),
                mk_temp(1, i32_ty),
                mk_temp(2, i32_ty),
                mk_temp(3, bool_ty),
                mk_temp(4, i32_ty),
                mk_temp(5, bool_ty),
            ],
            blocks,
            block_params: vec![BlockParam {
                id: TempId::from_usize(2),
                local: LocalId::from_usize(0),
                ty: i32_ty,
                from: None,
                moved: false,
            }],
            stmts,
            cfg,
        };

        let rpo = crate::amir::reverse_post_order(&func);
        let info = ValueRangeInfo::analyze(&func, &rpo, &interner, &pool);

        // At b0 entry, signed param t0 is unrestricted -> NOT non-negative.
        assert!(!info.is_non_negative(BlockId::from_usize(0), TempId::from_usize(0)));
        // On true edge into b1 (`t0 >= 0`) and loop `t2 + 1`, t2 in b1 and b2 stays >= 0!
        assert!(info.is_non_negative(BlockId::from_usize(1), TempId::from_usize(2)));
        assert!(info.is_non_negative(BlockId::from_usize(2), TempId::from_usize(2)));
        // In b2 (`t2 < 10`), t2 is in [0, 9]!
        assert_eq!(
            info.range_at_entry(BlockId::from_usize(2), TempId::from_usize(2)),
            RangeLattice::Range(IntRange::from_bounds(0, 9))
        );
    }
}
