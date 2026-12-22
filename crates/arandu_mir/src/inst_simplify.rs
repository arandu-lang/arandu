//! Well-founded typed algebraic canonicalization and bounded acyclic
//! reassociation (`OPT.5`), preserving strict IEEE-754 floating-point semantics.
//!
//! Operates in DomTree preorder so every replacement strictly dominates its
//! target and rules form a strictly decreasing / canonical rewrite order
//! (preventing InstCombine-style infinite rewrite loops).

use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirRvalue, AmirStmt, BlockId, Dominators, InstrId, TempId,
};
use crate::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use crate::ops::{BinaryOp, UnaryOp};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};

/// Applies typed, idempotent algebraic simplifications across `func`,
/// returning the number of rewritten statements.
pub(crate) fn inst_simplify(
    func: &mut AmirFunc,
    pool: &mut AmirLiteralPool,
    interner: Option<&TypeInterner>,
    doms: &Dominators,
) -> usize {
    if func.blocks.is_empty() || func.stmts.is_empty() {
        return 0;
    }

    let n_temps = func.temps.len();
    let mut def_counts = vec![0u32; n_temps];
    let mut single_def: Vec<Option<(BlockId, &AmirRvalue)>> = vec![None; n_temps];

    for &p in &func.params {
        def_counts[p.as_usize()] += 1;
    }
    for bp in &func.block_params {
        def_counts[bp.id.as_usize()] += 1;
    }
    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Assign { lhs, rhs } => {
                    def_counts[lhs.as_usize()] += 1;
                    single_def[lhs.as_usize()] = Some((block.id, rhs));
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => {
                    def_counts[lhs.as_usize()] += 1;
                }
                _ => {}
            }
        }
    }
    for (i, count) in def_counts.iter().enumerate() {
        if *count != 1 {
            single_def[i] = None;
        }
    }

    let children = doms.children();
    let mut order = Vec::with_capacity(func.blocks.len());
    let mut stack = vec![BlockId::from_usize(0)];
    while let Some(bid) = stack.pop() {
        order.push(bid);
        if let Some(kids) = children.get(bid.as_usize()) {
            for &kid in kids.iter().rev() {
                stack.push(kid);
            }
        }
    }

    let mut rewrites: Vec<(InstrId, AmirRvalue)> = Vec::new();
    for bid in order {
        for stmt_id in func.block_stmt_ids(bid) {
            let AmirStmt::Assign { lhs, rhs } = func.stmt(stmt_id) else {
                continue;
            };
            let Some(lhs_meta) = func.temps.get(lhs.as_usize()) else {
                continue;
            };
            if !lhs_meta.is_copy {
                continue;
            }
            if let Some(new_rhs) = simplify_rvalue(
                rhs,
                lhs_meta.ty,
                bid,
                func,
                pool,
                interner,
                doms,
                &single_def,
            ) {
                rewrites.push((stmt_id, new_rhs));
            }
        }
    }

    let count = rewrites.len();
    for (stmt_id, new_rhs) in rewrites {
        if let Some(AmirStmt::Assign { rhs, .. }) = func.stmts.get_mut(stmt_id) {
            *rhs = new_rhs;
        }
    }
    count
}

#[allow(clippy::too_many_arguments)]
fn simplify_rvalue(
    rhs: &AmirRvalue,
    lhs_ty: TypeId,
    block: BlockId,
    func: &AmirFunc,
    pool: &mut AmirLiteralPool,
    interner: Option<&TypeInterner>,
    doms: &Dominators,
    single_def: &[Option<(BlockId, &AmirRvalue)>],
) -> Option<AmirRvalue> {
    match rhs {
        AmirRvalue::Unary { op, operand } => {
            if *op == UnaryOp::Not
                && let Some(t) = copy_temp(operand, func)
                && let Some((
                    def_b,
                    AmirRvalue::Unary {
                        op: UnaryOp::Not,
                        operand: inner,
                    },
                )) = single_def.get(t.as_usize()).copied().flatten()
                && doms.dominates(def_b, block)
                && operand_is_copy(inner, func)
            {
                return Some(AmirRvalue::Use(*inner));
            }
            None
        }
        AmirRvalue::Select {
            condition,
            if_true,
            if_false,
        } => match condition {
            AmirOperand::Constant(AmirConstant::Bool(true)) if operand_is_copy(if_true, func) => {
                Some(AmirRvalue::Use(*if_true))
            }
            AmirOperand::Constant(AmirConstant::Bool(false)) if operand_is_copy(if_false, func) => {
                Some(AmirRvalue::Use(*if_false))
            }
            _ if if_true == if_false && operand_is_copy(if_true, func) => {
                Some(AmirRvalue::Use(*if_true))
            }
            _ => None,
        },
        AmirRvalue::Len(op) => {
            if let Some(t) = any_temp(op)
                && let Some((def_b, def_rhs)) = single_def.get(t.as_usize()).copied().flatten()
                && doms.dominates(def_b, block)
            {
                match def_rhs {
                    AmirRvalue::SliceView { len, .. }
                    | AmirRvalue::SliceSubslice { len, .. }
                    | AmirRvalue::StrSubslice { len, .. }
                        if operand_is_copy(len, func) =>
                    {
                        return Some(AmirRvalue::Use(*len));
                    }
                    AmirRvalue::StrBytes { source } if operand_is_copy(source, func) => {
                        return Some(AmirRvalue::Len(*source));
                    }
                    _ => {}
                }
            }
            None
        }
        AmirRvalue::SliceData(op) => {
            if let Some(t) = any_temp(op)
                && let Some((def_b, AmirRvalue::SliceView { data, .. })) =
                    single_def.get(t.as_usize()).copied().flatten()
                && doms.dominates(def_b, block)
                && operand_is_copy(data, func)
            {
                return Some(AmirRvalue::Use(*data));
            }
            None
        }
        AmirRvalue::Binary { op, left, right } => simplify_binary(
            *op, left, right, lhs_ty, block, func, pool, interner, doms, single_def,
        ),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn simplify_binary(
    op: BinaryOp,
    left: &AmirOperand,
    right: &AmirOperand,
    lhs_ty: TypeId,
    block: BlockId,
    func: &AmirFunc,
    pool: &mut AmirLiteralPool,
    interner: Option<&TypeInterner>,
    doms: &Dominators,
    single_def: &[Option<(BlockId, &AmirRvalue)>],
) -> Option<AmirRvalue> {
    if !operand_is_copy(left, func) || !operand_is_copy(right, func) {
        return None;
    }

    let interner = interner?;

    // Strict guard: never apply integer/boolean identities to floating-point operands.
    if is_float_type(lhs_ty, interner) {
        return None;
    }

    // Equality/Inequality reflexivity only applies when operands are proven integer or bool
    // (never float NaN == NaN).
    if matches!(op, BinaryOp::Equal | BinaryOp::NotEqual) {
        let operand_safe = operand_is_int_or_bool(left, func, pool, interner)
            && operand_is_int_or_bool(right, func, pool, interner);
        if operand_safe && left == right {
            return Some(AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(
                op == BinaryOp::Equal,
            ))));
        }
        if is_commutative(op) && should_swap_commutative(left, right) {
            return Some(AmirRvalue::Binary {
                op,
                left: *right,
                right: *left,
            });
        }
        return None;
    }

    // Integer-only algebraic rules and bounded acyclic reassociation.
    let (width, signed) = fixed_integer_shape(lhs_ty, interner)?;

    // 1. Canonicalize commutative operand order BEFORE pattern matching constants on RHS.
    let (l, r, swapped) = if is_commutative(op) && should_swap_commutative(left, right) {
        (*right, *left, true)
    } else {
        (*left, *right, false)
    };

    // 2. Bounded acyclic reassociation (a-egraph-inspired):
    //    `(x + c1) + c2 -> x + (c1 + c2)` and `(x * c1) * c2 -> x * (c1 * c2)`.
    if matches!(op, BinaryOp::Add | BinaryOp::Mul)
        && let Some(c2) = const_int_norm(&r, pool, width, signed)
        && let Some(lt) = copy_temp(&l, func)
        && let Some((
            def_b,
            AmirRvalue::Binary {
                op: inner_op,
                left: x,
                right: c1_op,
            },
        )) = single_def.get(lt.as_usize()).copied().flatten()
        && *inner_op == op
        && doms.dominates(def_b, block)
        && operand_is_copy(x, func)
        && let Some(c1) = const_int_norm(c1_op, pool, width, signed)
    {
        let combined = match op {
            BinaryOp::Add => wrap_fixed_int(c1.wrapping_add(c2), width, signed),
            BinaryOp::Mul => wrap_fixed_int(c1.wrapping_mul(c2), width, signed),
            _ => unreachable!(),
        };
        if (op == BinaryOp::Add && combined == 0) || (op == BinaryOp::Mul && combined == 1) {
            return Some(AmirRvalue::Use(*x));
        }
        if op == BinaryOp::Mul && combined == 0 {
            return Some(AmirRvalue::Use(int_const(0, pool)));
        }
        return Some(AmirRvalue::Binary {
            op,
            left: *x,
            right: int_const(combined, pool),
        });
    }

    // 3. Same-operand identities (Copy temps or constants).
    if l == r {
        match op {
            BinaryOp::Sub | BinaryOp::BitXor => {
                return Some(AmirRvalue::Use(int_const(0, pool)));
            }
            BinaryOp::BitAnd | BinaryOp::BitOr => {
                return Some(AmirRvalue::Use(l));
            }
            _ => {}
        }
    }

    // 4. Right-hand constant identities, absorptions, and unsigned power-of-2 shifts/masks.
    if let Some(c) = const_int_norm(&r, pool, width, signed) {
        match op {
            BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::BitOr
            | BinaryOp::BitXor
            | BinaryOp::ShiftLeft
            | BinaryOp::ShiftRight
                if c == 0 =>
            {
                return Some(AmirRvalue::Use(l));
            }
            BinaryOp::Mul | BinaryOp::BitAnd if c == 0 => {
                return Some(AmirRvalue::Use(int_const(0, pool)));
            }
            BinaryOp::Mul | BinaryOp::Div if c == 1 => {
                return Some(AmirRvalue::Use(l));
            }
            BinaryOp::Mod if c == 1 => {
                return Some(AmirRvalue::Use(int_const(0, pool)));
            }
            BinaryOp::BitAnd if is_all_ones(c, width, signed) => {
                return Some(AmirRvalue::Use(l));
            }
            // Unsigned power-of-2 strength reduction: safe only on unsigned integers!
            BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod if !signed && c > 1 => {
                if let Ok(uval) = u128::try_from(c)
                    && uval.is_power_of_two()
                {
                    let shift = uval.trailing_zeros();
                    if shift >= 1 && shift < width {
                        return match op {
                            BinaryOp::Mul => Some(AmirRvalue::Binary {
                                op: BinaryOp::ShiftLeft,
                                left: l,
                                right: int_const(i128::from(shift), pool),
                            }),
                            BinaryOp::Div => Some(AmirRvalue::Binary {
                                op: BinaryOp::ShiftRight,
                                left: l,
                                right: int_const(i128::from(shift), pool),
                            }),
                            BinaryOp::Mod => Some(AmirRvalue::Binary {
                                op: BinaryOp::BitAnd,
                                left: l,
                                right: int_const(c - 1, pool),
                            }),
                            _ => None,
                        };
                    }
                }
            }
            _ => {}
        }
    }

    if swapped {
        return Some(AmirRvalue::Binary {
            op,
            left: l,
            right: r,
        });
    }
    None
}

fn is_commutative(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add
            | BinaryOp::Mul
            | BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitXor
    )
}

fn operand_rank(op: &AmirOperand) -> (u8, usize) {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => (0, t.as_usize()),
        AmirOperand::FunctionRef(s) => (1, ((s.file_id as usize) << 20) ^ s.local_id.0 as usize),
        AmirOperand::GlobalRef(s) => (2, ((s.file_id as usize) << 20) ^ s.local_id.0 as usize),
        AmirOperand::Constant(_) => (3, 0),
    }
}

fn should_swap_commutative(left: &AmirOperand, right: &AmirOperand) -> bool {
    operand_rank(left) > operand_rank(right)
}

fn any_temp(op: &AmirOperand) -> Option<TempId> {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => Some(*t),
        _ => None,
    }
}

fn copy_temp(op: &AmirOperand, func: &AmirFunc) -> Option<TempId> {
    match op {
        AmirOperand::Copy(t) => Some(*t),
        AmirOperand::Move(t) if func.temps.get(t.as_usize()).is_some_and(|m| m.is_copy) => Some(*t),
        _ => None,
    }
}

fn operand_is_copy(op: &AmirOperand, func: &AmirFunc) -> bool {
    match op {
        AmirOperand::Move(t) => func.temps.get(t.as_usize()).is_some_and(|m| m.is_copy),
        AmirOperand::Copy(_)
        | AmirOperand::Constant(_)
        | AmirOperand::FunctionRef(_)
        | AmirOperand::GlobalRef(_) => true,
    }
}

fn is_float_type(ty: TypeId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(ty),
        ArType::FloatLiteral
            | ArType::Primitive(Primitive::Float | Primitive::F32 | Primitive::F64)
    )
}

fn operand_is_int_or_bool(
    op: &AmirOperand,
    func: &AmirFunc,
    pool: &AmirLiteralPool,
    interner: &TypeInterner,
) -> bool {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
            func.temps
                .get(t.as_usize())
                .is_some_and(|m| match interner.resolve(m.ty) {
                    ArType::IntLiteral => true,
                    ArType::Primitive(p) => p == Primitive::Bool || p.is_integer(),
                    _ => false,
                })
        }
        AmirOperand::Constant(AmirConstant::Bool(_)) => true,
        AmirOperand::Constant(AmirConstant::Pool(id)) => {
            matches!(
                pool.entries.get(id.0 as usize),
                Some(AmirLiteralEntry::Int(_))
            )
        }
        _ => false,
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

fn wrap_fixed_int(val: i128, width: u32, signed: bool) -> i128 {
    let modulus = 1i128 << width;
    let bits = val.rem_euclid(modulus);
    if signed && bits >= modulus / 2 {
        bits - modulus
    } else {
        bits
    }
}

fn const_int_norm(
    op: &AmirOperand,
    pool: &AmirLiteralPool,
    width: u32,
    signed: bool,
) -> Option<i128> {
    let AmirOperand::Constant(AmirConstant::Pool(id)) = op else {
        return None;
    };
    let AmirLiteralEntry::Int(text) = pool.get(*id) else {
        return None;
    };
    let raw = parse_int_literal(text)?;
    Some(wrap_fixed_int(raw, width, signed))
}

fn is_all_ones(c: i128, width: u32, signed: bool) -> bool {
    if signed {
        c == -1
    } else {
        c == (1i128 << width) - 1
    }
}

fn int_const(val: i128, pool: &mut AmirLiteralPool) -> AmirOperand {
    AmirOperand::Constant(AmirConstant::Pool(pool.intern_int(val.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirStmtTable, AmirTemp, AmirTerminator};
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

    fn single_block_func(stmts_vec: Vec<AmirStmt>, temps: Vec<AmirTemp>, ret: TypeId) -> AmirFunc {
        let mut stmts = AmirStmtTable::new();
        let mut range = DenseRange::empty();
        for s in stmts_vec {
            let id = stmts.push(s);
            crate::amir::program::extend_block_range(&mut range, id);
        }
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: range,
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: ret,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: Vec::new(),
            temps,
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        }
    }

    #[test]
    fn reassociates_chained_adds_and_reduces_unsigned_power_of_two() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let u32_ty = interner.intern(ArType::Primitive(Primitive::U32));
        let mut pool = AmirLiteralPool::default();
        let c3 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("3")));
        let c4 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("4")));
        let c8 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("8")));

        // t2 = t1 + 3; t3 = t2 + 4 -> t3 = t1 + 7
        // t4 = t0 / 8 (u32) -> t0 >> 3
        // t5 = t0 % 8 (u32) -> t0 & 7
        let mut func = single_block_func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(2),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: c3,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(3),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(TempId::from_usize(2)),
                        right: c4,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(4),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Div,
                        left: AmirOperand::Copy(TempId::from_usize(0)),
                        right: c8,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(5),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Mod,
                        left: AmirOperand::Copy(TempId::from_usize(0)),
                        right: c8,
                    },
                },
            ],
            vec![
                mk_temp(0, u32_ty),
                mk_temp(1, i32_ty),
                mk_temp(2, i32_ty),
                mk_temp(3, i32_ty),
                mk_temp(4, u32_ty),
                mk_temp(5, u32_ty),
            ],
            i32_ty,
        );

        let doms = Dominators::new(&func);
        let rewritten = inst_simplify(&mut func, &mut pool, Some(&interner), &doms);
        assert_eq!(rewritten, 3);

        assert!(matches!(
            func.stmt(InstrId::from_usize(1)),
            AmirStmt::Assign {
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId(1)),
                    right: AmirOperand::Constant(AmirConstant::Pool(id)),
                },
                ..
            } if matches!(pool.get(*id), AmirLiteralEntry::Int(s) if s == "7")
        ));
        assert!(matches!(
            func.stmt(InstrId::from_usize(2)),
            AmirStmt::Assign {
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::ShiftRight,
                    left: AmirOperand::Copy(TempId(0)),
                    right: AmirOperand::Constant(AmirConstant::Pool(id)),
                },
                ..
            } if matches!(pool.get(*id), AmirLiteralEntry::Int(s) if s == "3")
        ));
        assert!(matches!(
            func.stmt(InstrId::from_usize(3)),
            AmirStmt::Assign {
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::BitAnd,
                    left: AmirOperand::Copy(TempId(0)),
                    right: AmirOperand::Constant(AmirConstant::Pool(id)),
                },
                ..
            } if matches!(pool.get(*id), AmirLiteralEntry::Int(s) if s == "7")
        ));
    }

    #[test]
    fn refuses_ieee754_float_identities_and_nan_reflexivity() {
        let interner = TypeInterner::new();
        let f64_ty = interner.intern(ArType::Primitive(Primitive::F64));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let f_zero = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("0.0")));

        // f2 = f1 + 0.0 (must NOT fold because -0.0 + 0.0 == +0.0)
        // f3 = f1 * 0.0 (must NOT fold because NaN * 0.0 == NaN)
        // f4 = f1 - f1  (must NOT fold because Inf - Inf == NaN)
        // b5 = f1 == f1 (must NOT fold because NaN == NaN is false)
        let mut func = single_block_func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(2),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Add,
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: f_zero,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(3),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Mul,
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: f_zero,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(4),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Sub,
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: AmirOperand::Copy(TempId::from_usize(1)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(5),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Equal,
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: AmirOperand::Copy(TempId::from_usize(1)),
                    },
                },
            ],
            vec![
                mk_temp(0, f64_ty),
                mk_temp(1, f64_ty),
                mk_temp(2, f64_ty),
                mk_temp(3, f64_ty),
                mk_temp(4, f64_ty),
                mk_temp(5, bool_ty),
            ],
            f64_ty,
        );

        let doms = Dominators::new(&func);
        assert_eq!(
            inst_simplify(&mut func, &mut pool, Some(&interner), &doms),
            0
        );
    }

    #[test]
    fn inst_simplify_does_not_fold_pooled_float_nan_equality() {
        let interner = TypeInterner::new();
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let float_ty = arandu_middle::ctfe::FloatType::new(
            Primitive::Float,
            crate::layout::DataLayout::ptr_width(8),
        )
        .expect("float type");
        let nan_bits = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float_bits(
            arandu_middle::ctfe::ConstFloat::new(float_ty, f64::NAN.to_bits()).expect("nan float"),
        )));
        let nan_lex = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("NaN")));

        let mut func = single_block_func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(2),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::Equal,
                        left: nan_bits,
                        right: nan_bits,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(3),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::NotEqual,
                        left: nan_lex,
                        right: nan_lex,
                    },
                },
            ],
            vec![
                mk_temp(0, bool_ty),
                mk_temp(1, bool_ty),
                mk_temp(2, bool_ty),
                mk_temp(3, bool_ty),
            ],
            bool_ty,
        );

        let doms = Dominators::new(&func);
        assert_eq!(
            inst_simplify(&mut func, &mut pool, Some(&interner), &doms),
            0
        );
    }

    #[test]
    fn folds_len_and_slice_data_of_fat_descriptors() {
        let interner = TypeInterner::new();
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let ptr_u8 = interner.intern(ArType::Ptr(u8_ty));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let str_ty = interner.intern(ArType::Primitive(Primitive::Str));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let mut pool = AmirLiteralPool::default();

        let mut func = single_block_func(
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(4),
                    rhs: AmirRvalue::SliceView {
                        owner: AmirOperand::Copy(TempId::from_usize(1)),
                        data: AmirOperand::Copy(TempId::from_usize(1)),
                        len: AmirOperand::Copy(TempId::from_usize(2)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(5),
                    rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(4))),
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(6),
                    rhs: AmirRvalue::SliceData(AmirOperand::Copy(TempId::from_usize(4))),
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(7),
                    rhs: AmirRvalue::StrSubslice {
                        source: AmirOperand::Copy(TempId::from_usize(3)),
                        start: AmirOperand::Copy(TempId::from_usize(2)),
                        len: AmirOperand::Copy(TempId::from_usize(2)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(8),
                    rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(7))),
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(9),
                    rhs: AmirRvalue::StrBytes {
                        source: AmirOperand::Copy(TempId::from_usize(3)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(10),
                    rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(9))),
                },
            ],
            vec![
                mk_temp(0, usize_ty),
                mk_temp(1, ptr_u8),
                mk_temp(2, usize_ty),
                mk_temp(3, str_ty),
                mk_temp(4, slice_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, ptr_u8),
                mk_temp(7, str_ty),
                mk_temp(8, usize_ty),
                mk_temp(9, slice_ty),
                mk_temp(10, usize_ty),
            ],
            usize_ty,
        );
        func.params = vec![
            TempId::from_usize(1),
            TempId::from_usize(2),
            TempId::from_usize(3),
        ];

        let doms = Dominators::new(&func);
        assert_eq!(
            inst_simplify(&mut func, &mut pool, Some(&interner), &doms),
            4
        );
        let folded: Vec<_> = func.stmts.payloads.iter().collect();
        assert!(matches!(
            folded[1],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(t)),
                ..
            } if *t == TempId::from_usize(2)
        ));
        assert!(matches!(
            folded[2],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(t)),
                ..
            } if *t == TempId::from_usize(1)
        ));
        assert!(matches!(
            folded[4],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(t)),
                ..
            } if *t == TempId::from_usize(2)
        ));
        assert!(matches!(
            folded[6],
            AmirStmt::Assign {
                rhs: AmirRvalue::Len(AmirOperand::Copy(t)),
                ..
            } if *t == TempId::from_usize(3)
        ));
    }
}
