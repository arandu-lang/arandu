//! Scoped DomTree Global Value Numbering (GVN) pass for AMIR (`OPT.5`).
//!
//! Traverses the dominator tree in preorder using a lexical scoped expression
//! table (`ScopedExprTable`) so leader availability holds by construction without
//! quadratic per-block dominance scanning.

use rustc_hash::FxHashMap;

use crate::SymbolId;
use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirRvalue, AmirStmt, BlockId, Dominators, InstrId,
    TempId, VectorOp,
};
use crate::ops::{BinaryOp, UnaryOp};
use crate::types::TypeId;

use crate::literal_pool::LiteralId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CanonOperand {
    Temp(TempId),
    Const(AmirConstant),
    Func(SymbolId),
    Global(SymbolId),
}

impl CanonOperand {
    fn sort_key(self) -> (u8, usize, usize) {
        match self {
            Self::Temp(t) => (0, t.as_usize(), 0),
            Self::Const(AmirConstant::Bool(b)) => (1, usize::from(b), 0),
            Self::Const(AmirConstant::Nil) => (2, 0, 0),
            Self::Const(AmirConstant::Pool(LiteralId(id))) => (3, id as usize, 0),
            Self::Func(s) => (4, s.file_id as usize, s.local_id.0 as usize),
            Self::Global(s) => (5, s.file_id as usize, s.local_id.0 as usize),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ValueExpr {
    Unary(UnaryOp, CanonOperand, TypeId),
    Binary(BinaryOp, CanonOperand, CanonOperand, TypeId),
    Select(CanonOperand, CanonOperand, CanonOperand, TypeId),
    FieldAccess(CanonOperand, usize, TypeId),
    Len(CanonOperand, TypeId),
    SliceData(CanonOperand, TypeId),
    Discriminant(CanonOperand, TypeId),
    VectorOp(VectorOp, CanonOperand, CanonOperand, TypeId),
    VectorCompare(
        crate::amir::VectorCompareOp,
        CanonOperand,
        CanonOperand,
        TypeId,
    ),
    VectorSplat(CanonOperand, TypeId),
    VectorBitmask(CanonOperand, TypeId),
    VectorExtractLane(CanonOperand, u8, TypeId),
}

struct ScopedExprTable {
    map: FxHashMap<ValueExpr, TempId>,
    undo: Vec<(ValueExpr, Option<TempId>)>,
}

impl ScopedExprTable {
    fn new() -> Self {
        Self {
            map: FxHashMap::default(),
            undo: Vec::new(),
        }
    }

    fn checkpoint(&self) -> usize {
        self.undo.len()
    }

    fn get(&self, expr: &ValueExpr) -> Option<TempId> {
        self.map.get(expr).copied()
    }

    fn insert(&mut self, expr: ValueExpr, leader: TempId) {
        let prev = self.map.insert(expr.clone(), leader);
        self.undo.push((expr, prev));
    }

    fn rollback(&mut self, mark: usize) {
        while self.undo.len() > mark {
            if let Some((expr, prev)) = self.undo.pop() {
                match prev {
                    Some(old) => {
                        self.map.insert(expr, old);
                    }
                    None => {
                        self.map.remove(&expr);
                    }
                }
            }
        }
    }
}

/// Applies Global Value Numbering to `func`.
///
/// Returns `true` if any instruction was rewritten.
#[cfg_attr(not(test), allow(dead_code))]
pub fn gvn(func: &mut AmirFunc) -> bool {
    if func.blocks.is_empty() || func.stmts.is_empty() {
        return false;
    }
    let doms = Dominators::new(func);
    gvn_with_dominators_counted(func, &doms) > 0
}

/// Applies Global Value Numbering over `doms` preorder using a lexical scoped
/// expression table, returning how many redundant computations were eliminated.
pub(crate) fn gvn_with_dominators_counted(func: &mut AmirFunc, doms: &Dominators) -> usize {
    let n_blocks = func.blocks.len();
    let n_temps = func.temps.len();
    if n_blocks == 0 || func.stmts.is_empty() || n_temps == 0 {
        return 0;
    }

    // Only single-definition Copy temporaries are safe to track as GVN leaders
    // across dominating subtrees (AMIR branch-join temps can have multiple defs).
    let mut def_counts = vec![0u32; n_temps];
    for &p in &func.params {
        def_counts[p.as_usize()] += 1;
    }
    for bp in &func.block_params {
        def_counts[bp.id.as_usize()] += 1;
    }
    for stmt in func.stmts.payloads.iter() {
        match stmt {
            AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } => {
                def_counts[lhs.as_usize()] += 1;
            }
            _ => {}
        }
    }

    let mut temp_leader: Vec<TempId> = (0..n_temps).map(TempId::from_usize).collect();
    let mut table = ScopedExprTable::new();
    let mut replacements: Vec<(InstrId, TempId)> = Vec::new();
    let children = doms.children();

    enum Frame {
        Enter(BlockId),
        Leave(usize),
    }

    let mut stack = vec![Frame::Enter(BlockId::from_usize(0))];
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Leave(mark) => table.rollback(mark),
            Frame::Enter(bid) => {
                let mark = table.checkpoint();
                stack.push(Frame::Leave(mark));

                for stmt_id in func.block_stmt_ids(bid) {
                    let AmirStmt::Assign { lhs, rhs } = func.stmt(stmt_id) else {
                        continue;
                    };
                    let lhs = *lhs;
                    let Some(lhs_meta) = func.temps.get(lhs.as_usize()) else {
                        continue;
                    };
                    if !lhs_meta.is_copy || def_counts[lhs.as_usize()] != 1 {
                        continue;
                    }
                    let result_ty = lhs_meta.ty;

                    if let AmirRvalue::Use(op) = rhs
                        && let Some(t) = canonicalize_temp_only(op, func, &temp_leader, &def_counts)
                    {
                        temp_leader[lhs.as_usize()] = t;
                        continue;
                    }

                    let Some(expr) = to_value_expr(rhs, func, &temp_leader, &def_counts, result_ty)
                    else {
                        continue;
                    };

                    if let Some(leader) = table.get(&expr) {
                        if leader != lhs {
                            replacements.push((stmt_id, leader));
                            temp_leader[lhs.as_usize()] = leader;
                        }
                    } else {
                        table.insert(expr, lhs);
                    }
                }

                if let Some(kids) = children.get(bid.as_usize()) {
                    for &kid in kids.iter().rev() {
                        stack.push(Frame::Enter(kid));
                    }
                }
            }
        }
    }

    let eliminated = replacements.len();
    for (stmt_id, leader) in replacements {
        if let Some(target) = func.stmts.get_mut(stmt_id)
            && let AmirStmt::Assign { lhs, .. } = target
        {
            *target = AmirStmt::Assign {
                lhs: *lhs,
                rhs: AmirRvalue::Use(AmirOperand::Copy(leader)),
            };
        }
    }

    eliminated
}

fn canonicalize_temp_only(
    op: &AmirOperand,
    func: &AmirFunc,
    temp_leader: &[TempId],
    def_counts: &[u32],
) -> Option<TempId> {
    let t = match op {
        AmirOperand::Copy(t) => *t,
        AmirOperand::Move(t) if func.temps.get(t.as_usize()).is_some_and(|m| m.is_copy) => *t,
        _ => return None,
    };
    if def_counts.get(t.as_usize()).copied().unwrap_or(u32::MAX) > 1 {
        return None;
    }
    Some(temp_leader.get(t.as_usize()).copied().unwrap_or(t))
}

fn canonicalize_operand(
    op: &AmirOperand,
    func: &AmirFunc,
    temp_leader: &[TempId],
    def_counts: &[u32],
) -> Option<CanonOperand> {
    match op {
        AmirOperand::Copy(t) => {
            if def_counts.get(t.as_usize()).copied().unwrap_or(u32::MAX) <= 1 {
                let leader = temp_leader.get(t.as_usize()).copied().unwrap_or(*t);
                Some(CanonOperand::Temp(leader))
            } else {
                None
            }
        }
        AmirOperand::Move(t) if func.temps.get(t.as_usize()).is_some_and(|m| m.is_copy) => {
            if def_counts.get(t.as_usize()).copied().unwrap_or(u32::MAX) <= 1 {
                let leader = temp_leader.get(t.as_usize()).copied().unwrap_or(*t);
                Some(CanonOperand::Temp(leader))
            } else {
                None
            }
        }
        AmirOperand::Move(_) => None,
        AmirOperand::Constant(c) => Some(CanonOperand::Const(*c)),
        AmirOperand::FunctionRef(s) => Some(CanonOperand::Func(*s)),
        AmirOperand::GlobalRef(s) => Some(CanonOperand::Global(*s)),
    }
}

fn to_value_expr(
    rvalue: &AmirRvalue,
    func: &AmirFunc,
    temp_leader: &[TempId],
    def_counts: &[u32],
    result_ty: TypeId,
) -> Option<ValueExpr> {
    match rvalue {
        AmirRvalue::Unary { op, operand } => {
            if matches!(op, UnaryOp::Neg | UnaryOp::Not | UnaryOp::BitNot) {
                let c = canonicalize_operand(operand, func, temp_leader, def_counts)?;
                Some(ValueExpr::Unary(*op, c, result_ty))
            } else {
                None
            }
        }
        AmirRvalue::Binary { op, left, right } => {
            if matches!(
                op,
                BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Mod
                    | BinaryOp::Equal
                    | BinaryOp::NotEqual
                    | BinaryOp::Lt
                    | BinaryOp::LtEqual
                    | BinaryOp::Gt
                    | BinaryOp::GtEqual
                    | BinaryOp::BitAnd
                    | BinaryOp::BitOr
                    | BinaryOp::BitXor
                    | BinaryOp::ShiftLeft
                    | BinaryOp::ShiftRight
            ) {
                let mut c_left = canonicalize_operand(left, func, temp_leader, def_counts)?;
                let mut c_right = canonicalize_operand(right, func, temp_leader, def_counts)?;

                if matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Mul
                        | BinaryOp::Equal
                        | BinaryOp::NotEqual
                        | BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                ) && c_left.sort_key() > c_right.sort_key()
                {
                    std::mem::swap(&mut c_left, &mut c_right);
                }

                Some(ValueExpr::Binary(*op, c_left, c_right, result_ty))
            } else {
                None
            }
        }
        AmirRvalue::FieldAccess { base, field } => {
            let c = canonicalize_operand(base, func, temp_leader, def_counts)?;
            Some(ValueExpr::FieldAccess(c, *field, result_ty))
        }
        AmirRvalue::Len(base) => {
            let c = canonicalize_operand(base, func, temp_leader, def_counts)?;
            Some(ValueExpr::Len(c, result_ty))
        }
        AmirRvalue::SliceData(base) => {
            let c = canonicalize_operand(base, func, temp_leader, def_counts)?;
            Some(ValueExpr::SliceData(c, result_ty))
        }
        AmirRvalue::Discriminant { value } => {
            let c = canonicalize_operand(value, func, temp_leader, def_counts)?;
            Some(ValueExpr::Discriminant(c, result_ty))
        }
        AmirRvalue::Select {
            condition,
            if_true,
            if_false,
        } => {
            let cc = canonicalize_operand(condition, func, temp_leader, def_counts)?;
            let ct = canonicalize_operand(if_true, func, temp_leader, def_counts)?;
            let cf = canonicalize_operand(if_false, func, temp_leader, def_counts)?;
            Some(ValueExpr::Select(cc, ct, cf, result_ty))
        }
        AmirRvalue::VectorOp { op, left, right } if !matches!(op, VectorOp::Div) => {
            let mut cl = canonicalize_operand(left, func, temp_leader, def_counts)?;
            let mut cr = canonicalize_operand(right, func, temp_leader, def_counts)?;
            if matches!(
                op,
                VectorOp::Add
                    | VectorOp::Mul
                    | VectorOp::BitAnd
                    | VectorOp::BitOr
                    | VectorOp::BitXor
            ) && cl.sort_key() > cr.sort_key()
            {
                std::mem::swap(&mut cl, &mut cr);
            }
            Some(ValueExpr::VectorOp(*op, cl, cr, result_ty))
        }
        AmirRvalue::VectorCompare { op, left, right } => {
            let cl = canonicalize_operand(left, func, temp_leader, def_counts)?;
            let cr = canonicalize_operand(right, func, temp_leader, def_counts)?;
            Some(ValueExpr::VectorCompare(*op, cl, cr, result_ty))
        }
        AmirRvalue::VectorSplat { value } => {
            let c = canonicalize_operand(value, func, temp_leader, def_counts)?;
            Some(ValueExpr::VectorSplat(c, result_ty))
        }
        AmirRvalue::VectorBitmask { vector } => {
            let c = canonicalize_operand(vector, func, temp_leader, def_counts)?;
            Some(ValueExpr::VectorBitmask(c, result_ty))
        }
        AmirRvalue::VectorExtractLane { vector, lane } => {
            let c = canonicalize_operand(vector, func, temp_leader, def_counts)?;
            Some(ValueExpr::VectorExtractLane(c, *lane, result_ty))
        }
        _ => None,
    }
}
