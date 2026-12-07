//! Bounds-check elimination from dominating guards and Value-Range Analysis (`OPT.4`).
//!
//! The design follows Go's `prove` pass and LLVM's `ConstraintElimination`: a
//! fact `a < b` holds in every block dominated by the edge of a branch that
//! tested it. An index access `s[i]` is proven when such a fact says
//! `i < len(s)` for the very same SSA values, and either `i` is unsigned OR
//! [`crate::dataflow::ValueRangeInfo`] proves `i >= 0` at the access block.
//!
//! Both Go and LLVM had to retract proofs built from arithmetic: `+`, `-`
//! and `*` wrap in Arandu, so `pos + n <= len` says nothing about `pos + k`.
//! This pass therefore derives no relational guard fact through wrapping
//! arithmetic and only discharges signed indices when non-negativity is
//! independently proven by range analysis without overflow.

use std::collections::HashMap;

use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirProjection, AmirRvalue, AmirStmt, AmirTerminator,
    BlockId, Dominators, LocalId, TempId,
};
use crate::dataflow::ValueRangeInfo;
use crate::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use crate::ops::BinaryOp;
use crate::types::{ArType, TypeInterner};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardFact {
    Lt(TempId, TempId),
    Le(TempId, TempId),
    Eq(TempId, TempId),
    LtConst(TempId, u64),
    GeConst(TempId, u64),
}

#[derive(Clone, Copy, Debug)]
enum AccessTarget {
    Slice(Option<TempId>),
    Array(u64),
}

fn unwrap_ref_ty(mut ty_id: crate::types::TypeId, interner: &TypeInterner) -> ArType {
    for _ in 0..8 {
        match interner.resolve(ty_id) {
            ArType::Ref(inner) | ArType::RefMut(inner) => ty_id = inner,
            other => return other,
        }
    }
    interner.resolve(ty_id)
}

fn scan_place_for_signed_index(
    func: &AmirFunc,
    interner: &TypeInterner,
    place: &crate::amir::AmirPlace,
) -> bool {
    let mut cur_ty_id = func.locals[place.local.as_usize()].ty;
    for proj in &place.projections {
        match proj {
            AmirProjection::Deref => match interner.resolve(cur_ty_id) {
                ArType::Ref(inner) | ArType::RefMut(inner) | ArType::Ptr(inner) => {
                    cur_ty_id = inner;
                }
                _ => break,
            },
            AmirProjection::Index {
                index,
                in_bounds: false,
            } => {
                if matches!(index, AmirOperand::Copy(t) | AmirOperand::Move(t) if is_signed_integer(func, *t, interner))
                {
                    return true;
                }
                match unwrap_ref_ty(cur_ty_id, interner) {
                    ArType::Slice(elem)
                    | ArType::MutSlice(elem)
                    | ArType::Array(_, elem)
                    | ArType::ConstArray(_, elem) => cur_ty_id = elem,
                    _ => break,
                }
            }
            AmirProjection::Index { .. } | AmirProjection::IndexConstant(_) => {
                match unwrap_ref_ty(cur_ty_id, interner) {
                    ArType::Slice(elem)
                    | ArType::MutSlice(elem)
                    | ArType::Array(_, elem)
                    | ArType::ConstArray(_, elem) => cur_ty_id = elem,
                    _ => break,
                }
            }
            _ => break,
        }
    }
    false
}

/// Marks every slice or fixed-array index access proven in bounds, reusing cached
/// analyses and returning how many bounds checks were discharged.
pub(crate) fn eliminate_bounds_checks_with_analyses(
    func: &mut AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    analyses: &mut crate::pass_manager::AnalysisManager,
) -> usize {
    let values = Values::new(func, interner);
    let guards = guard_facts(func, &values, literal_pool, interner);

    let (dominators, rpo, _loops) = analyses.cfg_analyses(func);
    let mut needs_signed_vra = false;
    for block in &func.blocks {
        for stmt_id in func.block_stmt_ids(block.id) {
            match func.stmt(stmt_id) {
                AmirStmt::Assign {
                    rhs:
                        AmirRvalue::IndexAccess {
                            index: AmirOperand::Copy(index) | AmirOperand::Move(index),
                            in_bounds: false,
                            ..
                        },
                    ..
                } if is_signed_integer(func, *index, interner) => {
                    needs_signed_vra = true;
                    break;
                }
                AmirStmt::Store { lhs: place, .. }
                | AmirStmt::Assign {
                    rhs:
                        AmirRvalue::Load(place)
                        | AmirRvalue::Borrow(place)
                        | AmirRvalue::BorrowMut(place),
                    ..
                } if scan_place_for_signed_index(func, interner, place) => {
                    needs_signed_vra = true;
                    break;
                }
                _ => {}
            }
        }
        if needs_signed_vra {
            break;
        }
    }

    let vra = needs_signed_vra.then(|| ValueRangeInfo::analyze(func, rpo, interner, literal_pool));

    let mut proven = Vec::new();
    let mut proven_places: Vec<(crate::amir::InstrId, usize)> = Vec::new();
    for block in &func.blocks {
        let facts = dominating_facts(block.id, dominators, &guards);
        for stmt_id in func.block_stmt_ids(block.id) {
            match func.stmt(stmt_id) {
                AmirStmt::Assign {
                    rhs:
                        AmirRvalue::IndexAccess {
                            base: AmirOperand::Copy(base) | AmirOperand::Move(base),
                            index,
                            in_bounds: false,
                        },
                    ..
                } => {
                    let target = match unwrap_ref_ty(func.temps[base.as_usize()].ty, interner) {
                        ArType::Slice(_) | ArType::MutSlice(_) => {
                            AccessTarget::Slice(values.root(*base))
                        }
                        ArType::Array(len, _) => AccessTarget::Array(len),
                        _ => continue,
                    };
                    if operand_proven_in_bounds(
                        func,
                        interner,
                        literal_pool,
                        &values,
                        &vra,
                        &facts,
                        block.id,
                        target,
                        *index,
                    ) {
                        proven.push(stmt_id);
                    }
                }
                AmirStmt::Store { lhs: place, .. }
                | AmirStmt::Assign {
                    rhs:
                        AmirRvalue::Load(place)
                        | AmirRvalue::Borrow(place)
                        | AmirRvalue::BorrowMut(place),
                    ..
                } => {
                    let mut cur_ty_id = func.locals[place.local.as_usize()].ty;
                    for (proj_idx, proj) in place.projections.iter().enumerate() {
                        match proj {
                            AmirProjection::Deref => match interner.resolve(cur_ty_id) {
                                ArType::Ref(inner) | ArType::RefMut(inner) | ArType::Ptr(inner) => {
                                    cur_ty_id = inner;
                                }
                                _ => break,
                            },
                            AmirProjection::Index {
                                index,
                                in_bounds: false,
                            } => {
                                let target = match unwrap_ref_ty(cur_ty_id, interner) {
                                    ArType::Slice(_) | ArType::MutSlice(_) if proj_idx == 0 => {
                                        AccessTarget::Slice(values.local_root(place.local))
                                    }
                                    ArType::Array(len, _) => AccessTarget::Array(len),
                                    _ => break,
                                };
                                if operand_proven_in_bounds(
                                    func,
                                    interner,
                                    literal_pool,
                                    &values,
                                    &vra,
                                    &facts,
                                    block.id,
                                    target,
                                    *index,
                                ) {
                                    proven_places.push((stmt_id, proj_idx));
                                }
                                break;
                            }
                            AmirProjection::Index { .. } | AmirProjection::IndexConstant(_) => {
                                match unwrap_ref_ty(cur_ty_id, interner) {
                                    ArType::Slice(elem)
                                    | ArType::MutSlice(elem)
                                    | ArType::Array(_, elem)
                                    | ArType::ConstArray(_, elem) => cur_ty_id = elem,
                                    _ => break,
                                }
                            }
                            _ => break,
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for stmt_id in &proven {
        if let AmirStmt::Assign {
            rhs: AmirRvalue::IndexAccess { in_bounds, .. },
            ..
        } = func.stmt_mut(*stmt_id)
        {
            *in_bounds = true;
        }
    }
    for &(stmt_id, proj_idx) in &proven_places {
        match func.stmt_mut(stmt_id) {
            AmirStmt::Store { lhs: place, .. }
            | AmirStmt::Assign {
                rhs:
                    AmirRvalue::Load(place) | AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place),
                ..
            } => {
                if let Some(AmirProjection::Index { in_bounds, .. }) =
                    place.projections.get_mut(proj_idx)
                {
                    *in_bounds = true;
                }
            }
            _ => {}
        }
    }
    proven.len() + proven_places.len()
}

#[allow(clippy::too_many_arguments)]
fn operand_proven_in_bounds(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    values: &Values<'_>,
    vra: &Option<ValueRangeInfo>,
    facts: &[GuardFact],
    block_id: BlockId,
    target: AccessTarget,
    index_op: AmirOperand,
) -> bool {
    if let Some(k) = const_nonneg_int(&index_op, values, literal_pool) {
        match target {
            AccessTarget::Array(arr_len) => {
                if k < arr_len {
                    return true;
                }
            }
            AccessTarget::Slice(Some(slice)) => {
                if facts.iter().any(|f| {
                    matches!(
                        *f,
                        GuardFact::GeConst(len_t, min_len)
                            if min_len > k && values.len_of(len_t) == Some(slice)
                    )
                }) {
                    return true;
                }
            }
            AccessTarget::Slice(None) => return false,
        }
    }
    match index_op {
        AmirOperand::Copy(index_temp) | AmirOperand::Move(index_temp) => index_proven_in_bounds(
            func,
            interner,
            literal_pool,
            values,
            vra,
            facts,
            block_id,
            target,
            index_temp,
        ),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn index_proven_in_bounds(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    values: &Values<'_>,
    vra: &Option<ValueRangeInfo>,
    facts: &[GuardFact],
    block_id: BlockId,
    target: AccessTarget,
    index_temp: TempId,
) -> bool {
    if matches!(target, AccessTarget::Slice(None)) {
        return false;
    }
    let Some(index) = values.root(index_temp) else {
        return false;
    };

    // Reverse-loop non-underflow: `index = k - 1` where `k >= 1` holds on dominating path.
    let reverse_pred = if values.single[index.as_usize()]
        && let Some(AmirRvalue::Binary {
            op: BinaryOp::Sub,
            left: AmirOperand::Copy(k_t) | AmirOperand::Move(k_t),
            right,
        }) = values.definition[index.as_usize()]
        && const_nonneg_int(right, values, literal_pool) == Some(1)
        && let Some(k) = values.root(*k_t)
        && facts
            .iter()
            .any(|f| matches!(*f, GuardFact::GeConst(t, min_k) if t == k && min_k >= 1))
    {
        Some(k)
    } else {
        None
    };

    let nonneg_bitand = matches!(
        values.definition[index.as_usize()],
        Some(AmirRvalue::Binary {
            op: BinaryOp::BitAnd,
            ..
        })
    ) && facts.iter().any(|f| {
        matches!(
            *f,
            GuardFact::LtConst(t, limit) if t == index && limit <= i64::MAX as u64
        )
    });
    let non_negative = is_unsigned(func, index_temp, interner)
        || reverse_pred.is_some()
        || nonneg_bitand
        || (is_signed_integer(func, index_temp, interner)
            && vra.as_ref().is_some_and(|info| {
                info.is_non_negative(block_id, index_temp)
                    || values
                        .root(index_temp)
                        .is_some_and(|root| info.is_non_negative(block_id, root))
            }));
    if !non_negative {
        return false;
    }

    let check_hit = |curr: TempId, is_strict: bool| -> bool {
        if !is_strict {
            return false;
        }
        match target {
            AccessTarget::Slice(Some(slice)) => values.len_of(curr) == Some(slice),
            _ => false,
        }
    };

    // Bounded 4-hop closure over dominating Lt / Le / Eq / LtConst facts.
    // `best_strict[t]` tracks whether we reached `index < t` (true) or `index <= t` (false).
    let mut best_strict: HashMap<TempId, bool> = HashMap::new();
    best_strict.insert(index, false);
    let mut frontier: Vec<(TempId, bool)> = vec![(index, false)];
    if let Some(k) = reverse_pred {
        if check_hit(k, true) {
            return true;
        }
        best_strict.insert(k, true);
        frontier.push((k, true));
    }

    for _hop in 0..4 {
        let mut next_frontier: Vec<(TempId, bool)> = Vec::new();
        for (curr, is_strict) in frontier {
            for &fact in facts {
                match fact {
                    GuardFact::Eq(a, b) => {
                        let peer = if curr == a {
                            Some(b)
                        } else if curr == b {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(p) = peer {
                            if check_hit(p, is_strict) {
                                return true;
                            }
                            let prev = best_strict.get(&p).copied();
                            if prev.is_none() || (is_strict && prev == Some(false)) {
                                best_strict.insert(p, is_strict);
                                next_frontier.push((p, is_strict));
                            }
                        }
                    }
                    GuardFact::Le(a, b) if curr == a => {
                        if check_hit(b, is_strict) {
                            return true;
                        }
                        let prev = best_strict.get(&b).copied();
                        if prev.is_none() || (is_strict && prev == Some(false)) {
                            best_strict.insert(b, is_strict);
                            next_frontier.push((b, is_strict));
                        }
                    }
                    GuardFact::Lt(a, b) if curr == a => {
                        if check_hit(b, true) {
                            return true;
                        }
                        let prev = best_strict.get(&b).copied();
                        if prev.is_none() || prev == Some(false) {
                            best_strict.insert(b, true);
                            next_frontier.push((b, true));
                        }
                    }
                    GuardFact::LtConst(a, limit) if curr == a => {
                        if let AccessTarget::Array(arr_len) = target
                            && limit <= arr_len
                        {
                            return true;
                        }
                        if let AccessTarget::Slice(Some(slice)) = target
                            && facts.iter().any(|gf| {
                                matches!(
                                    *gf,
                                    GuardFact::GeConst(len_t, min_len)
                                        if limit <= min_len && values.len_of(len_t) == Some(slice)
                                )
                            })
                        {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }

    false
}

/// Definitions of each temp; only single-definition temps carry facts.
struct Values<'f> {
    func: &'f AmirFunc,
    interner: &'f TypeInterner,
    definition: Vec<Option<&'f AmirRvalue>>,
    single: Vec<bool>,
    local_def: Vec<Option<AmirOperand>>,
    local_single: Vec<bool>,
}

fn int_cast_preserves_order(
    src_ty: crate::types::TypeId,
    dst_ty: crate::types::TypeId,
    interner: &TypeInterner,
) -> bool {
    if src_ty == dst_ty {
        return true;
    }
    use crate::types::Primitive as P;
    match (interner.resolve(src_ty), interner.resolve(dst_ty)) {
        (ArType::Primitive(s), ArType::Primitive(d)) => match s {
            P::U8 | P::Byte => matches!(
                d,
                P::U8 | P::Byte | P::U16 | P::U32 | P::Uint | P::U64 | P::USize
            ),
            P::U16 => matches!(d, P::U16 | P::U32 | P::Uint | P::U64 | P::USize),
            P::U32 | P::Uint => matches!(d, P::U32 | P::Uint | P::U64 | P::USize),
            P::U64 => matches!(d, P::U64),
            P::I8 => matches!(d, P::I8 | P::I16 | P::I32 | P::Int | P::I64 | P::ISize),
            P::I16 => matches!(d, P::I16 | P::I32 | P::Int | P::I64 | P::ISize),
            P::I32 => matches!(d, P::I32 | P::Int | P::I64 | P::ISize),
            P::Int => matches!(d, P::Int | P::I64 | P::ISize),
            P::I64 => matches!(d, P::I64),
            _ => false,
        },
        _ => false,
    }
}

impl<'f> Values<'f> {
    fn new(func: &'f AmirFunc, interner: &'f TypeInterner) -> Self {
        let mut count = vec![0u32; func.temps.len()];
        let mut definition = vec![None; func.temps.len()];
        let mut local_count = vec![0u32; func.locals.len()];
        let mut local_def = vec![None; func.locals.len()];
        for &param in &func.params {
            count[param.as_usize()] += 1;
        }
        for param in &func.block_params {
            count[param.id.as_usize()] += 1;
        }
        for stmt in func.stmts.payloads.iter() {
            match stmt {
                AmirStmt::Assign { lhs, rhs } => {
                    count[lhs.as_usize()] += 1;
                    definition[lhs.as_usize()] = Some(rhs);
                    if let AmirRvalue::BorrowMut(place) = rhs
                        && place.projections.is_empty()
                    {
                        local_count[place.local.as_usize()] += 1;
                    }
                    if let AmirRvalue::RelativeBorrow {
                        local,
                        mutable: true,
                    } = rhs
                    {
                        local_count[local.as_usize()] += 1;
                    }
                }
                AmirStmt::Store { lhs, rhs } => {
                    if lhs.projections.is_empty() {
                        local_count[lhs.local.as_usize()] += 1;
                        local_def[lhs.local.as_usize()] = Some(*rhs);
                    }
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => count[lhs.as_usize()] += 1,
                _ => {}
            }
        }
        let single = count.iter().map(|&defs| defs == 1).collect();
        let local_single = local_count.iter().map(|&defs| defs == 1).collect();
        Self {
            func,
            interner,
            definition,
            single,
            local_def,
            local_single,
        }
    }

    fn local_root(&self, local: LocalId) -> Option<TempId> {
        if !*self.local_single.get(local.as_usize())? {
            return None;
        }
        match self.local_def.get(local.as_usize()).copied().flatten()? {
            AmirOperand::Copy(source) | AmirOperand::Move(source) => self.root(source),
            _ => None,
        }
    }

    /// The value a temp holds, following single-definition copies, widening same-signedness
    /// casts, and immutable local stores.
    fn root(&self, temp: TempId) -> Option<TempId> {
        let mut current = temp;
        for _ in 0..=self.func.temps.len() {
            if !self.single[current.as_usize()] {
                return None;
            }
            match self.definition[current.as_usize()] {
                Some(AmirRvalue::Use(AmirOperand::Copy(source) | AmirOperand::Move(source))) => {
                    let cur_ty = self.func.temps[current.as_usize()].ty;
                    let src_ty = self.func.temps[source.as_usize()].ty;
                    if int_cast_preserves_order(src_ty, cur_ty, self.interner)
                        || !is_integer(self.func, current, self.interner)
                    {
                        current = *source;
                    } else {
                        return Some(current);
                    }
                }
                Some(AmirRvalue::Load(place)) if place.projections.is_empty() => {
                    if !*self.local_single.get(place.local.as_usize())? {
                        return None;
                    }
                    match self.local_def[place.local.as_usize()] {
                        Some(AmirOperand::Copy(source) | AmirOperand::Move(source)) => {
                            let cur_ty = self.func.temps[current.as_usize()].ty;
                            let src_ty = self.func.temps[source.as_usize()].ty;
                            if int_cast_preserves_order(src_ty, cur_ty, self.interner)
                                || !is_integer(self.func, current, self.interner)
                            {
                                current = source;
                            } else {
                                return Some(current);
                            }
                        }
                        _ => return None,
                    }
                }
                _ => return Some(current),
            }
        }
        None
    }

    /// The slice whose length `temp` holds.
    fn len_of(&self, temp: TempId) -> Option<TempId> {
        match self.definition[temp.as_usize()] {
            Some(AmirRvalue::Len(AmirOperand::Copy(slice) | AmirOperand::Move(slice))) => {
                self.root(*slice)
            }
            _ => None,
        }
    }
}

fn const_nonneg_int(op: &AmirOperand, values: &Values<'_>, pool: &AmirLiteralPool) -> Option<u64> {
    let mut cur = *op;
    for _ in 0..8 {
        match cur {
            AmirOperand::Constant(AmirConstant::Pool(id)) => {
                let AmirLiteralEntry::Int(text) = pool.get(id) else {
                    return None;
                };
                let raw = parse_int_literal(text)?;
                return u64::try_from(raw).ok();
            }
            AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                if !values.single[t.as_usize()] {
                    return None;
                }
                if let Some(AmirRvalue::Use(inner)) = values.definition[t.as_usize()] {
                    cur = *inner;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

/// Relational facts established on entry to dominated blocks (and at `Select` / `BitAnd` definitions).
fn guard_facts(
    func: &AmirFunc,
    values: &Values<'_>,
    pool: &AmirLiteralPool,
    interner: &TypeInterner,
) -> Vec<Vec<GuardFact>> {
    let mut facts = vec![Vec::new(); func.blocks.len()];
    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            if let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::Binary {
                        op: BinaryOp::BitAnd,
                        left,
                        right,
                    },
            } = stmt
                && values.single[lhs.as_usize()]
                && is_integer(func, *lhs, interner)
            {
                let mask = const_nonneg_int(right, values, pool)
                    .or_else(|| const_nonneg_int(left, values, pool));
                if let Some(mask) = mask
                    && let Some(limit) = mask.checked_add(1)
                {
                    let fits_nonneg = is_unsigned(func, *lhs, interner) || mask <= i32::MAX as u64;
                    if fits_nonneg {
                        facts[block.id.as_usize()].push(GuardFact::LtConst(*lhs, limit));
                        if let Some(root) = values.root(*lhs)
                            && root != *lhs
                        {
                            facts[block.id.as_usize()].push(GuardFact::LtConst(root, limit));
                        }
                    }
                }
            }

            // Derive `min` upper bounds from pure `Select` expressions defined in this block.
            let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::Select {
                        condition: AmirOperand::Copy(cond) | AmirOperand::Move(cond),
                        if_true: AmirOperand::Copy(t_op) | AmirOperand::Move(t_op),
                        if_false: AmirOperand::Copy(f_op) | AmirOperand::Move(f_op),
                    },
            } = stmt
            else {
                continue;
            };
            if !values.single[lhs.as_usize()] || !values.single[cond.as_usize()] {
                continue;
            }
            let Some(AmirRvalue::Binary {
                op,
                left: AmirOperand::Copy(left) | AmirOperand::Move(left),
                right: AmirOperand::Copy(right) | AmirOperand::Move(right),
            }) = values.definition[cond.as_usize()]
            else {
                continue;
            };
            if !is_integer(func, *left, interner) || !is_integer(func, *right, interner) {
                continue;
            }
            let (Some(res), Some(l), Some(r), Some(tv), Some(fv)) = (
                values.root(*lhs),
                values.root(*left),
                values.root(*right),
                values.root(*t_op),
                values.root(*f_op),
            ) else {
                continue;
            };
            let is_min = (tv == l && fv == r && matches!(op, BinaryOp::Lt | BinaryOp::LtEqual))
                || (tv == r && fv == l && matches!(op, BinaryOp::Gt | BinaryOp::GtEqual));
            if is_min {
                facts[block.id.as_usize()].push(GuardFact::Le(res, l));
                facts[block.id.as_usize()].push(GuardFact::Le(res, r));
            }
        }

        let AmirTerminator::Branch {
            condition: AmirOperand::Copy(condition) | AmirOperand::Move(condition),
            if_true,
            if_false,
            ..
        } = &block.terminator
        else {
            continue;
        };
        if if_true == if_false || !values.single[condition.as_usize()] {
            continue;
        }
        let Some(AmirRvalue::Binary { op, left, right }) = values.definition[condition.as_usize()]
        else {
            continue;
        };

        let left_temp = match left {
            AmirOperand::Copy(t) | AmirOperand::Move(t) if is_integer(func, *t, interner) => {
                values.root(*t)
            }
            _ => None,
        };
        let right_temp = match right {
            AmirOperand::Copy(t) | AmirOperand::Move(t) if is_integer(func, *t, interner) => {
                values.root(*t)
            }
            _ => None,
        };
        let left_const = const_nonneg_int(left, values, pool);
        let right_const = const_nonneg_int(right, values, pool);

        let push_pair = |facts: &mut Vec<Vec<GuardFact>>, target: BlockId, fact: GuardFact| {
            if only_predecessor(func, target) == Some(block.id) {
                facts[target.as_usize()].push(fact);
            }
        };

        if let (Some(l), Some(c)) = (left_temp, right_const) {
            match op {
                BinaryOp::Lt => {
                    push_pair(&mut facts, *if_true, GuardFact::LtConst(l, c));
                    push_pair(&mut facts, *if_false, GuardFact::GeConst(l, c));
                }
                BinaryOp::LtEqual => {
                    if let Some(u) = c.checked_add(1) {
                        push_pair(&mut facts, *if_true, GuardFact::LtConst(l, u));
                        push_pair(&mut facts, *if_false, GuardFact::GeConst(l, u));
                    }
                }
                BinaryOp::GtEqual => {
                    push_pair(&mut facts, *if_true, GuardFact::GeConst(l, c));
                    push_pair(&mut facts, *if_false, GuardFact::LtConst(l, c));
                }
                BinaryOp::Gt => {
                    if let Some(u) = c.checked_add(1) {
                        push_pair(&mut facts, *if_true, GuardFact::GeConst(l, u));
                        push_pair(&mut facts, *if_false, GuardFact::LtConst(l, u));
                    }
                }
                BinaryOp::NotEqual if c == 0 && is_unsigned(func, l, interner) => {
                    push_pair(&mut facts, *if_true, GuardFact::GeConst(l, 1));
                }
                BinaryOp::Equal if c == 0 && is_unsigned(func, l, interner) => {
                    push_pair(&mut facts, *if_false, GuardFact::GeConst(l, 1));
                }
                _ => {}
            }
            continue;
        } else if let (Some(c), Some(r)) = (left_const, right_temp) {
            match op {
                BinaryOp::Gt => {
                    push_pair(&mut facts, *if_true, GuardFact::LtConst(r, c));
                    push_pair(&mut facts, *if_false, GuardFact::GeConst(r, c));
                }
                BinaryOp::GtEqual => {
                    if let Some(u) = c.checked_add(1) {
                        push_pair(&mut facts, *if_true, GuardFact::LtConst(r, u));
                        push_pair(&mut facts, *if_false, GuardFact::GeConst(r, u));
                    }
                }
                BinaryOp::LtEqual => {
                    push_pair(&mut facts, *if_true, GuardFact::GeConst(r, c));
                    push_pair(&mut facts, *if_false, GuardFact::LtConst(r, c));
                }
                BinaryOp::Lt => {
                    if let Some(u) = c.checked_add(1) {
                        push_pair(&mut facts, *if_true, GuardFact::GeConst(r, u));
                        push_pair(&mut facts, *if_false, GuardFact::LtConst(r, u));
                    }
                }
                BinaryOp::NotEqual if c == 0 && is_unsigned(func, r, interner) => {
                    push_pair(&mut facts, *if_true, GuardFact::GeConst(r, 1));
                }
                BinaryOp::Equal if c == 0 && is_unsigned(func, r, interner) => {
                    push_pair(&mut facts, *if_false, GuardFact::GeConst(r, 1));
                }
                _ => {}
            }
            continue;
        }

        if let (Some(l), Some(r)) = (left_temp, right_temp) {
            match op {
                BinaryOp::Lt => {
                    push_pair(&mut facts, *if_true, GuardFact::Lt(l, r));
                    push_pair(&mut facts, *if_false, GuardFact::Le(r, l));
                }
                BinaryOp::Gt => {
                    push_pair(&mut facts, *if_true, GuardFact::Lt(r, l));
                    push_pair(&mut facts, *if_false, GuardFact::Le(l, r));
                }
                BinaryOp::LtEqual => {
                    push_pair(&mut facts, *if_true, GuardFact::Le(l, r));
                    push_pair(&mut facts, *if_false, GuardFact::Lt(r, l));
                }
                BinaryOp::GtEqual => {
                    push_pair(&mut facts, *if_true, GuardFact::Le(r, l));
                    push_pair(&mut facts, *if_false, GuardFact::Lt(l, r));
                }
                BinaryOp::Equal => {
                    push_pair(&mut facts, *if_true, GuardFact::Eq(l, r));
                }
                BinaryOp::NotEqual => {
                    push_pair(&mut facts, *if_false, GuardFact::Eq(l, r));
                }
                _ => {}
            }
        }
    }
    facts
}

fn only_predecessor(func: &AmirFunc, block: BlockId) -> Option<BlockId> {
    match func.cfg.predecessors.get(block.as_usize())?.as_slice() {
        [predecessor] => Some(*predecessor),
        _ => None,
    }
}

fn dominating_facts(
    block: BlockId,
    dominators: &Dominators,
    guards: &[Vec<GuardFact>],
) -> Vec<GuardFact> {
    let mut facts = Vec::new();
    let mut current = block;
    for _ in 0..guards.len() {
        facts.extend_from_slice(&guards[current.as_usize()]);
        match dominators.immediate_dominator(current) {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    facts
}

fn is_integer(func: &AmirFunc, temp: TempId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(func.temps[temp.as_usize()].ty),
        ArType::Primitive(primitive) if primitive.is_integer()
    )
}

fn is_unsigned(func: &AmirFunc, temp: TempId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(func.temps[temp.as_usize()].ty),
        ArType::Primitive(primitive) if primitive.is_integer() && !primitive.is_signed()
    )
}

fn is_signed_integer(func: &AmirFunc, temp: TempId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(func.temps[temp.as_usize()].ty),
        ArType::Primitive(primitive) if primitive.is_integer() && primitive.is_signed()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirConstant, AmirStmtTable, AmirTemp};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::Primitive;

    fn mk_temp(id: usize, ty: crate::types::TypeId) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    #[test]
    fn signed_index_requires_non_negative_range_before_discharging() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let zero = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));

        // Build CFG:
        // b0: t2 = i >= 0; branch(t2, b1, b3)
        // b1: t3 = len(s); t4 = i < t3; branch(t4, b2, b3)
        // b2: t5 = s[i]  -> MUST be discharged (`in_bounds = true`)!
        // b3: return
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::GtEqual,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: zero,
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s0);

        let mut r1 = DenseRange::empty();
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: AmirOperand::Copy(TempId::from_usize(3)),
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s1);
        crate::amir::program::extend_block_range(&mut r1, s2);

        let mut r2 = DenseRange::empty();
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(1)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r2, s3);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(2)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(4)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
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
            symbol: SymbolId::new(0, 0),
            return_type: u8_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, slice_ty),
                mk_temp(1, i32_ty),
                mk_temp(2, bool_ty),
                mk_temp(3, i32_ty),
                mk_temp(4, bool_ty),
                mk_temp(5, u8_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 1);

        // If the non-negativity guard is removed (b0 jumps unconditionally to b1),
        // negative `i < len(s)` MUST NOT be discharged!
        func.blocks[0].terminator = AmirTerminator::Goto {
            target: BlockId::from_usize(1),
            args: Vec::new(),
        };
        if let AmirStmt::Assign {
            rhs: AmirRvalue::IndexAccess { in_bounds, .. },
            ..
        } = func.stmt_mut(s3)
        {
            *in_bounds = false;
        }
        func.cfg = compute_cfg_edges(&func.blocks);
        am.invalidate(crate::pass_manager::PreservedAnalyses::none());
        let discharged_unguarded =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged_unguarded, 0);
    }

    #[test]
    fn store_projection_index_discharged_when_guarded() {
        use crate::amir::{AmirLocal, AmirPlace};
        let interner = TypeInterner::new();
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let mut_slice_ty = interner.intern(ArType::MutSlice(u8_ty));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let val_lit = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("7")));

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // Store param t0 into local l0 (`let mut y`), compute len(l0), test i < len
        let s0 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(0)),
        });
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: AmirOperand::Copy(TempId::from_usize(2)),
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s1);
        crate::amir::program::extend_block_range(&mut r0, s2);

        let mut r1 = DenseRange::empty();
        let s3 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Copy(TempId::from_usize(1)),
                    in_bounds: false,
                }],
            },
            rhs: val_lit,
        });
        crate::amir::program::extend_block_range(&mut r1, s3);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(3)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: u8_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                symbol: Some(SymbolId::new(0, 2)),
                ty: mut_slice_ty,
                is_memory: true,
                span: crate::Span::new(0, 0, 0),
                use_span: None,
            }],
            temps: vec![
                mk_temp(0, mut_slice_ty),
                mk_temp(1, usize_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, bool_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 1);
        match func.stmt(s3) {
            AmirStmt::Store { lhs, .. } => match lhs.projections.first() {
                Some(AmirProjection::Index { in_bounds, .. }) => assert!(*in_bounds),
                other => panic!("expected Index projection, got {other:?}"),
            },
            other => panic!("expected Store, got {other:?}"),
        }
    }

    #[test]
    fn discharges_multi_slice_min_select_and_equality_and_fixed_array() {
        let interner = TypeInterner::new();
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let arr_ty = interner.intern(ArType::Array(4, u8_ty));
        let mut pool = AmirLiteralPool::default();
        let c4 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("4")));

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // t3 = len(a), t4 = len(b), t5 = t3 < t4, t6 = select(t5, t3, t4), t7 = i < t6
        // AND len(b) == len(c) checked on true branch -> indexing a[i], b[i], c[i], arr[i_arr] (where i_arr < 4).
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
        });
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(1))),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(6),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(4)),
                right: AmirOperand::Copy(TempId::from_usize(5)),
            },
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(7),
            rhs: AmirRvalue::Select {
                condition: AmirOperand::Copy(TempId::from_usize(6)),
                if_true: AmirOperand::Copy(TempId::from_usize(4)),
                if_false: AmirOperand::Copy(TempId::from_usize(5)),
            },
        });
        let s4 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(8),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: AmirOperand::Copy(TempId::from_usize(7)),
            },
        });
        for s in [s0, s1, s2, s3, s4] {
            crate::amir::program::extend_block_range(&mut r0, s);
        }

        let mut r1 = DenseRange::empty();
        let s5 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: c4,
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s5);

        let mut r2 = DenseRange::empty();
        let idx_a = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(10),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        let idx_b = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        let idx_arr = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(12),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(3)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        for s in [idx_a, idx_b, idx_arr] {
            crate::amir::program::extend_block_range(&mut r2, s);
        }

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(8)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(9)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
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
            symbol: SymbolId::new(0, 2),
            return_type: u8_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
                TempId::from_usize(3),
            ],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, slice_ty),
                mk_temp(1, slice_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, arr_ty),
                mk_temp(4, usize_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, bool_ty),
                mk_temp(7, usize_ty),
                mk_temp(8, bool_ty),
                mk_temp(9, bool_ty),
                mk_temp(10, u8_ty),
                mk_temp(11, u8_ty),
                mk_temp(12, u8_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 3);
        for sid in [idx_a, idx_b, idx_arr] {
            match func.stmt(sid) {
                AmirStmt::Assign {
                    rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                    ..
                } => assert!(*in_bounds),
                other => panic!("expected IndexAccess, got {other:?}"),
            }
        }
    }

    #[test]
    fn discharges_constant_array_guarded_slice_const_bitmask_and_reverse_loop_and_rejects_unsafe() {
        let interner = TypeInterner::new();
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let arr_ty = interner.intern(ArType::Array(4, u8_ty));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let mut pool = AmirLiteralPool::default();
        let c0 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c1 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("1")));
        let c3 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("3")));
        let c4 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("4")));

        // bb0:
        //   t4 = arr[3]                    (const index on [4]u8 -> IN BOUNDS)
        //   t5 = raw & 3
        //   t6 = arr[t5]                   (bitmask & 3 on [4]u8 -> IN BOUNDS)
        //   t7 = k - 1                     (unguarded k - 1 -> MUST STAY in_bounds = false)
        //   t8 = slice[t7]
        //   t9 = len(slice)
        //   t10 = t9 >= 4
        //   branch(t10, bb1, bb3)
        // bb1:
        //   t11 = slice[3]                 (const 3 under len >= 4 -> IN BOUNDS)
        //   t12 = k > 0
        //   branch(t12, bb2, bb3)
        // bb2:
        //   t13 = k <= t9
        //   branch(t13, bb4, bb3)
        // bb4:
        //   t14 = k - 1
        //   t15 = slice[t14]               (k > 0 && k <= len -> IN BOUNDS)
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s_const_arr = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: c3,
                in_bounds: false,
            },
        });
        let s_mask_def = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::BitAnd,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: c3,
            },
        });
        let s_mask_idx = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(6),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(5)),
                in_bounds: false,
            },
        });
        let s_unguarded_sub = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(7),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Sub,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: c1,
            },
        });
        let s_unguarded_idx = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(8),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(7)),
                in_bounds: false,
            },
        });
        let s_len = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(1))),
        });
        let s_ge4 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(10),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::GtEqual,
                left: AmirOperand::Copy(TempId::from_usize(9)),
                right: c4,
            },
        });
        for s in [
            s_const_arr,
            s_mask_def,
            s_mask_idx,
            s_unguarded_sub,
            s_unguarded_idx,
            s_len,
            s_ge4,
        ] {
            crate::amir::program::extend_block_range(&mut r0, s);
        }

        let mut r1 = DenseRange::empty();
        let s_const_slice = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: c3,
                in_bounds: false,
            },
        });
        let s_k_gt0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(12),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Gt,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: c0,
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s_const_slice);
        crate::amir::program::extend_block_range(&mut r1, s_k_gt0);

        let mut r2 = DenseRange::empty();
        let s_k_le_len = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(13),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::LtEqual,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: AmirOperand::Copy(TempId::from_usize(9)),
            },
        });
        crate::amir::program::extend_block_range(&mut r2, s_k_le_len);

        let mut r4 = DenseRange::empty();
        let s_rev_sub = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(14),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Sub,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: c1,
            },
        });
        let s_rev_idx = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(15),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(14)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r4, s_rev_sub);
        crate::amir::program::extend_block_range(&mut r4, s_rev_idx);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(10)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(12)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(13)),
                    if_true: BlockId::from_usize(4),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(4),
                params: DenseRange::empty(),
                statements: r4,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 3),
            return_type: u8_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
                TempId::from_usize(3),
            ],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, arr_ty),
                mk_temp(1, slice_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, usize_ty),
                mk_temp(4, u8_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, u8_ty),
                mk_temp(7, usize_ty),
                mk_temp(8, u8_ty),
                mk_temp(9, usize_ty),
                mk_temp(10, bool_ty),
                mk_temp(11, u8_ty),
                mk_temp(12, bool_ty),
                mk_temp(13, bool_ty),
                mk_temp(14, usize_ty),
                mk_temp(15, u8_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 4);
        let is_ib = |sid| match func.stmt(sid) {
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                ..
            } => *in_bounds,
            other => panic!("expected IndexAccess, got {other:?}"),
        };
        assert!(is_ib(s_const_arr));
        assert!(is_ib(s_mask_idx));
        assert!(!is_ib(s_unguarded_idx));
        assert!(is_ib(s_const_slice));
        assert!(is_ib(s_rev_idx));
    }
}
