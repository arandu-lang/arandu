use std::sync::Arc;

use super::bytes::{bytes_to_vector, vector_to_bytes, wrap_int};
use super::{AggregateKind, EvalErrorKind, Frame, Meter, ValueType};
use arandu_middle::amir::*;
use arandu_middle::ctfe::{ConstAggregate, ConstValue, FloatArithmetic};
use arandu_middle::types::VectorType;

impl Frame {
    pub(super) fn rvalue_vector_op<C: FnMut() -> bool>(
        &self,
        op: &VectorOp,
        left: &AmirOperand,
        right: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        if !op.supports(shape) {
            return Err(EvalErrorKind::InvalidIr);
        }
        let a = self.operand(*left, Some(ty.clone()), meter)?;
        let b = self.operand(*right, Some(ty.clone()), meter)?;
        let (ConstValue::Aggregate(agg_a), ConstValue::Aggregate(agg_b)) = (a, b) else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lanes = usize::from(shape.lanes());
        if agg_a.values().len() != lanes || agg_b.values().len() != lanes {
            return Err(EvalErrorKind::TypeMismatch);
        }
        let mut results = Vec::new();
        results
            .try_reserve_exact(lanes)
            .map_err(|_| EvalErrorKind::AllocationFailed)?;
        if shape.lane().is_float() {
            for (va, vb) in agg_a.values().iter().zip(agg_b.values()) {
                meter.step()?;
                let (ConstValue::Float(fa), ConstValue::Float(fb)) = (va, vb) else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                let res = match op {
                    VectorOp::Add => fa
                        .arithmetic(FloatArithmetic::Add, *fb)
                        .map_err(|_| EvalErrorKind::TypeMismatch)?,
                    VectorOp::Sub => fa
                        .arithmetic(FloatArithmetic::Subtract, *fb)
                        .map_err(|_| EvalErrorKind::TypeMismatch)?,
                    VectorOp::Mul => fa
                        .arithmetic(FloatArithmetic::Multiply, *fb)
                        .map_err(|_| EvalErrorKind::TypeMismatch)?,
                    VectorOp::Div => fa
                        .arithmetic(FloatArithmetic::Divide, *fb)
                        .map_err(|_| EvalErrorKind::TypeMismatch)?,
                    VectorOp::Min => {
                        if fa.compare(*fb).map_err(|_| EvalErrorKind::TypeMismatch)?
                            == Some(std::cmp::Ordering::Less)
                        {
                            *fa
                        } else {
                            *fb
                        }
                    }
                    VectorOp::Max => {
                        if fa.compare(*fb).map_err(|_| EvalErrorKind::TypeMismatch)?
                            == Some(std::cmp::Ordering::Greater)
                        {
                            *fa
                        } else {
                            *fb
                        }
                    }
                    _ => return Err(EvalErrorKind::InvalidIr),
                };
                results.push(ConstValue::Float(res));
            }
        } else {
            let unsigned = shape == VectorType::U8x16;
            for (va, vb) in agg_a.values().iter().zip(agg_b.values()) {
                meter.step()?;
                let (ConstValue::Integer(ia), ConstValue::Integer(ib)) = (va, vb) else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                let val_a = ia.value();
                let val_b = ib.value();
                let raw = match op {
                    VectorOp::Add => val_a.wrapping_add(val_b),
                    VectorOp::Sub => val_a.wrapping_sub(val_b),
                    VectorOp::Mul => val_a.wrapping_mul(val_b),
                    VectorOp::Min if unsigned => i128::from((val_a as u8).min(val_b as u8)),
                    VectorOp::Max if unsigned => i128::from((val_a as u8).max(val_b as u8)),
                    VectorOp::Min => val_a.min(val_b),
                    VectorOp::Max => val_a.max(val_b),
                    VectorOp::BitAnd => val_a & val_b,
                    VectorOp::BitOr => val_a | val_b,
                    VectorOp::BitXor => val_a ^ val_b,
                    _ => return Err(EvalErrorKind::InvalidIr),
                };
                results.push(ConstValue::Integer(wrap_int(ia.ty(), raw)?));
            }
        }
        meter.aggregate(&descriptor.shape, lanes)?;
        for v in &results {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(
            ConstAggregate::new(descriptor.shape.clone(), results).map_err(EvalErrorKind::Value)?,
        ))
    }

    pub(super) fn rvalue_vector_compare<C: FnMut() -> bool>(
        &self,
        op: &VectorCompareOp,
        left: &AmirOperand,
        right: &AmirOperand,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let operand_ty = self.operand_type(*left)?.or(self.operand_type(*right)?);
        let Some(ValueType::Aggregate(left_desc)) = operand_ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = left_desc.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let a = self.operand(
            *left,
            Some(ValueType::Aggregate(Arc::clone(&left_desc))),
            meter,
        )?;
        let b = self.operand(
            *right,
            Some(ValueType::Aggregate(Arc::clone(&left_desc))),
            meter,
        )?;
        let (ConstValue::Aggregate(agg_a), ConstValue::Aggregate(agg_b)) = (a, b) else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lanes = usize::from(shape.lanes());
        let bytes_per_lane = 16 / lanes;
        let mut out_bytes = [0u8; 16];
        if shape.lane().is_float() {
            for (l, (va, vb)) in agg_a.values().iter().zip(agg_b.values()).enumerate() {
                meter.step()?;
                let (ConstValue::Float(fa), ConstValue::Float(fb)) = (va, vb) else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                let ord = fa.compare(*fb).map_err(|_| EvalErrorKind::TypeMismatch)?;
                let cond = match op {
                    VectorCompareOp::Eq => ord == Some(std::cmp::Ordering::Equal),
                    VectorCompareOp::Ne => ord != Some(std::cmp::Ordering::Equal),
                    VectorCompareOp::Lt => ord == Some(std::cmp::Ordering::Less),
                    VectorCompareOp::Le => {
                        matches!(
                            ord,
                            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                        )
                    }
                    VectorCompareOp::Gt => ord == Some(std::cmp::Ordering::Greater),
                    VectorCompareOp::Ge => {
                        matches!(
                            ord,
                            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                        )
                    }
                };
                let byte_val = if cond { 0xff } else { 0x00 };
                for b in 0..bytes_per_lane {
                    out_bytes[l * bytes_per_lane + b] = byte_val;
                }
            }
        } else {
            let unsigned = shape == VectorType::U8x16;
            for (l, (va, vb)) in agg_a.values().iter().zip(agg_b.values()).enumerate() {
                meter.step()?;
                let (ConstValue::Integer(ia), ConstValue::Integer(ib)) = (va, vb) else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                let cond = if unsigned {
                    let (ua, ub) = (ia.value() as u8, ib.value() as u8);
                    match op {
                        VectorCompareOp::Eq => ua == ub,
                        VectorCompareOp::Ne => ua != ub,
                        VectorCompareOp::Lt => ua < ub,
                        VectorCompareOp::Le => ua <= ub,
                        VectorCompareOp::Gt => ua > ub,
                        VectorCompareOp::Ge => ua >= ub,
                    }
                } else {
                    let (sa, sb) = (ia.value(), ib.value());
                    match op {
                        VectorCompareOp::Eq => sa == sb,
                        VectorCompareOp::Ne => sa != sb,
                        VectorCompareOp::Lt => sa < sb,
                        VectorCompareOp::Le => sa <= sb,
                        VectorCompareOp::Gt => sa > sb,
                        VectorCompareOp::Ge => sa >= sb,
                    }
                };
                let byte_val = if cond { 0xff } else { 0x00 };
                for b in 0..bytes_per_lane {
                    out_bytes[l * bytes_per_lane + b] = byte_val;
                }
            }
        }
        let agg = bytes_to_vector(VectorType::U8x16, &out_bytes, self.unit.layout)?;
        meter.aggregate(agg.shape(), 16)?;
        for v in agg.values() {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(agg))
    }

    pub(super) fn rvalue_vector_select<C: FnMut() -> bool>(
        &self,
        mask: &AmirOperand,
        if_true: &AmirOperand,
        if_false: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let mask_val = self.operand(*mask, None, meter)?;
        let true_val = self.operand(*if_true, Some(ty.clone()), meter)?;
        let false_val = self.operand(*if_false, Some(ty.clone()), meter)?;
        let (
            ConstValue::Aggregate(mask_agg),
            ConstValue::Aggregate(true_agg),
            ConstValue::Aggregate(false_agg),
        ) = (mask_val, true_val, false_val)
        else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let mask_bytes = vector_to_bytes(VectorType::U8x16, &mask_agg)?;
        let true_bytes = vector_to_bytes(shape, &true_agg)?;
        let false_bytes = vector_to_bytes(shape, &false_agg)?;
        let mut out_bytes = [0u8; 16];
        for (out, ((t, f), m)) in out_bytes
            .iter_mut()
            .zip(true_bytes.iter().zip(&false_bytes).zip(&mask_bytes))
        {
            meter.step()?;
            *out = (t & m) | (f & !m);
        }
        let agg = bytes_to_vector(shape, &out_bytes, self.unit.layout)?;
        meter.aggregate(&descriptor.shape, usize::from(shape.lanes()))?;
        for v in agg.values() {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(agg))
    }

    pub(super) fn rvalue_vector_shuffle<C: FnMut() -> bool>(
        &self,
        left: &AmirOperand,
        right: &AmirOperand,
        mask: &[u8; 16],
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let a = self.operand(*left, Some(ty.clone()), meter)?;
        let b = self.operand(*right, Some(ty.clone()), meter)?;
        let (ConstValue::Aggregate(agg_a), ConstValue::Aggregate(agg_b)) = (a, b) else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let left_bytes = vector_to_bytes(shape, &agg_a)?;
        let right_bytes = vector_to_bytes(shape, &agg_b)?;
        let mut concat = [0u8; 32];
        concat[..16].copy_from_slice(&left_bytes);
        concat[16..].copy_from_slice(&right_bytes);
        let mut out_bytes = [0u8; 16];
        for (i, &idx) in mask.iter().enumerate() {
            meter.step()?;
            let index = usize::from(idx);
            if index >= 32 {
                return Err(EvalErrorKind::InvalidIr);
            }
            out_bytes[i] = concat[index];
        }
        let agg = bytes_to_vector(shape, &out_bytes, self.unit.layout)?;
        meter.aggregate(&descriptor.shape, usize::from(shape.lanes()))?;
        for v in agg.values() {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(agg))
    }

    pub(super) fn rvalue_vector_bitmask<C: FnMut() -> bool>(
        &self,
        vector: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let ValueType::Integer(int_ty) = ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let ConstValue::Aggregate(agg) = self.operand(*vector, None, meter)? else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let bytes = vector_to_bytes(VectorType::U8x16, &agg)?;
        let mut mask: u32 = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            meter.step()?;
            if (byte & 0x80) != 0 {
                mask |= 1u32 << i;
            }
        }
        arandu_middle::ctfe::ConstInt::new(int_ty, i128::from(mask))
            .map(ConstValue::Integer)
            .map_err(EvalErrorKind::Value)
    }

    pub(super) fn rvalue_vector_load_unaligned<C: FnMut() -> bool>(
        &self,
        source: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lanes = usize::from(shape.lanes());
        let val = self.operand(*source, None, meter)?;
        let agg = match (shape, val) {
            (VectorType::U8x16, ConstValue::Bytes(bytes)) => {
                let raw = bytes.as_bytes();
                if raw.len() < 16 {
                    return Err(EvalErrorKind::InvalidIr);
                }
                let mut out_bytes = [0u8; 16];
                for (dst, &src) in out_bytes.iter_mut().zip(&raw[..16]) {
                    meter.step()?;
                    *dst = src;
                }
                bytes_to_vector(VectorType::U8x16, &out_bytes, self.unit.layout)?
            }
            (VectorType::U8x16, ConstValue::Aggregate(slice_agg)) => {
                if slice_agg.values().len() < 16 {
                    return Err(EvalErrorKind::InvalidIr);
                }
                let mut out_bytes = [0u8; 16];
                for (dst, item) in out_bytes.iter_mut().zip(slice_agg.values().iter().take(16)) {
                    meter.step()?;
                    let ConstValue::Integer(byte) = item else {
                        return Err(EvalErrorKind::TypeMismatch);
                    };
                    *dst = byte.value() as u8;
                }
                bytes_to_vector(VectorType::U8x16, &out_bytes, self.unit.layout)?
            }
            (_, ConstValue::Aggregate(slice_agg)) => {
                if slice_agg.values().len() < lanes {
                    return Err(EvalErrorKind::InvalidIr);
                }
                let mut values = Vec::new();
                values
                    .try_reserve_exact(lanes)
                    .map_err(|_| EvalErrorKind::AllocationFailed)?;
                let expect_float = shape.lane().is_float();
                for item in slice_agg.values().iter().take(lanes) {
                    meter.step()?;
                    match (expect_float, item) {
                        (true, ConstValue::Float(_)) | (false, ConstValue::Integer(_)) => {
                            values.push(item.clone());
                        }
                        _ => return Err(EvalErrorKind::TypeMismatch),
                    }
                }
                ConstAggregate::new(descriptor.shape.clone(), values)
                    .map_err(EvalErrorKind::Value)?
            }
            _ => return Err(EvalErrorKind::TypeMismatch),
        };
        meter.aggregate(&descriptor.shape, lanes)?;
        for v in agg.values() {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(agg))
    }

    pub(super) fn rvalue_vector_unary<C: FnMut() -> bool>(
        &self,
        op: &VectorUnaryOp,
        operand: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        use arandu_middle::ctfe::ConstFloat;
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        if !op.supports(shape) {
            return Err(EvalErrorKind::InvalidIr);
        }
        let ConstValue::Aggregate(agg) = self.operand(*operand, Some(ty.clone()), meter)? else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lanes = usize::from(shape.lanes());
        if agg.values().len() != lanes {
            return Err(EvalErrorKind::TypeMismatch);
        }
        let mut results = Vec::new();
        results
            .try_reserve_exact(lanes)
            .map_err(|_| EvalErrorKind::AllocationFailed)?;
        if shape.lane().is_float() {
            for item in agg.values() {
                meter.step()?;
                let ConstValue::Float(f) = item else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                let res = match op {
                    VectorUnaryOp::Abs => {
                        let bits = if shape == VectorType::F32x4 {
                            f.bits() & u64::from(0x7fff_ffff_u32)
                        } else {
                            f.bits() & 0x7fff_ffff_ffff_ffff_u64
                        };
                        ConstFloat::new(f.ty(), bits).map_err(|_| EvalErrorKind::TypeMismatch)?
                    }
                    VectorUnaryOp::Neg => f.negated(),
                    VectorUnaryOp::Sqrt => {
                        let bits = if shape == VectorType::F32x4 {
                            u64::from(f32::from_bits(f.bits() as u32).sqrt().to_bits())
                        } else {
                            f64::from_bits(f.bits()).sqrt().to_bits()
                        };
                        ConstFloat::new(f.ty(), bits).map_err(|_| EvalErrorKind::TypeMismatch)?
                    }
                };
                results.push(ConstValue::Float(res));
            }
        } else {
            for item in agg.values() {
                meter.step()?;
                let ConstValue::Integer(int) = item else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                let val = int.value();
                let raw = match op {
                    VectorUnaryOp::Abs => val.wrapping_abs(),
                    VectorUnaryOp::Neg => val.wrapping_neg(),
                    VectorUnaryOp::Sqrt => return Err(EvalErrorKind::InvalidIr),
                };
                results.push(ConstValue::Integer(wrap_int(int.ty(), raw)?));
            }
        }
        meter.aggregate(&descriptor.shape, lanes)?;
        for v in &results {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(
            ConstAggregate::new(descriptor.shape.clone(), results).map_err(EvalErrorKind::Value)?,
        ))
    }

    pub(super) fn rvalue_vector_shift<C: FnMut() -> bool>(
        &self,
        op: &VectorShiftOp,
        vector: &AmirOperand,
        amount: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        if !op.supports(shape) {
            return Err(EvalErrorKind::InvalidIr);
        }
        let ConstValue::Aggregate(agg) = self.operand(*vector, Some(ty.clone()), meter)? else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let ConstValue::Integer(amt_int) = self.operand(*amount, None, meter)? else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lane_bits = u32::from(128u16 / u16::from(shape.lanes()));
        let shift = (amt_int.value() as u32) & (lane_bits - 1);
        let unsigned = shape == VectorType::U8x16;
        let lanes = usize::from(shape.lanes());
        if agg.values().len() != lanes {
            return Err(EvalErrorKind::TypeMismatch);
        }
        let mut results = Vec::new();
        results
            .try_reserve_exact(lanes)
            .map_err(|_| EvalErrorKind::AllocationFailed)?;
        for item in agg.values() {
            meter.step()?;
            let ConstValue::Integer(int) = item else {
                return Err(EvalErrorKind::TypeMismatch);
            };
            let raw = match op {
                VectorShiftOp::Shl => int.value().wrapping_shl(shift),
                VectorShiftOp::Shr if unsigned => i128::from((int.value() as u8) >> shift),
                VectorShiftOp::Shr => int.value() >> shift,
            };
            results.push(ConstValue::Integer(wrap_int(int.ty(), raw)?));
        }
        meter.aggregate(&descriptor.shape, lanes)?;
        for v in &results {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(
            ConstAggregate::new(descriptor.shape.clone(), results).map_err(EvalErrorKind::Value)?,
        ))
    }

    pub(super) fn rvalue_vector_fma<C: FnMut() -> bool>(
        &self,
        a: &AmirOperand,
        b: &AmirOperand,
        c: &AmirOperand,
        ty: ValueType,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        use arandu_middle::ctfe::ConstFloat;
        let ValueType::Aggregate(descriptor) = &ty else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        if !shape.lane().is_float() {
            return Err(EvalErrorKind::InvalidIr);
        }
        let va = self.operand(*a, Some(ty.clone()), meter)?;
        let vb = self.operand(*b, Some(ty.clone()), meter)?;
        let vc = self.operand(*c, Some(ty.clone()), meter)?;
        let (
            ConstValue::Aggregate(agg_a),
            ConstValue::Aggregate(agg_b),
            ConstValue::Aggregate(agg_c),
        ) = (va, vb, vc)
        else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lanes = usize::from(shape.lanes());
        if agg_a.values().len() != lanes
            || agg_b.values().len() != lanes
            || agg_c.values().len() != lanes
        {
            return Err(EvalErrorKind::TypeMismatch);
        }
        let mut results = Vec::new();
        results
            .try_reserve_exact(lanes)
            .map_err(|_| EvalErrorKind::AllocationFailed)?;
        for ((ia, ib), ic) in agg_a
            .values()
            .iter()
            .zip(agg_b.values())
            .zip(agg_c.values())
        {
            meter.step()?;
            let (ConstValue::Float(fa), ConstValue::Float(fb), ConstValue::Float(fc)) =
                (ia, ib, ic)
            else {
                return Err(EvalErrorKind::TypeMismatch);
            };
            let bits = if shape == VectorType::F32x4 {
                let x = f32::from_bits(fa.bits() as u32);
                let y = f32::from_bits(fb.bits() as u32);
                let z = f32::from_bits(fc.bits() as u32);
                u64::from(x.mul_add(y, z).to_bits())
            } else {
                let x = f64::from_bits(fa.bits());
                let y = f64::from_bits(fb.bits());
                let z = f64::from_bits(fc.bits());
                x.mul_add(y, z).to_bits()
            };
            results.push(ConstValue::Float(
                ConstFloat::new(fa.ty(), bits).map_err(|_| EvalErrorKind::TypeMismatch)?,
            ));
        }
        meter.aggregate(&descriptor.shape, lanes)?;
        for v in &results {
            meter.frozen(v)?;
        }
        Ok(ConstValue::Aggregate(
            ConstAggregate::new(descriptor.shape.clone(), results).map_err(EvalErrorKind::Value)?,
        ))
    }

    pub(super) fn rvalue_vector_reduce<C: FnMut() -> bool>(
        &self,
        op: &VectorReduceOp,
        vector: &AmirOperand,
        meter: &mut Meter<'_, C>,
    ) -> Result<ConstValue, EvalErrorKind> {
        let Some(ValueType::Aggregate(descriptor)) = self.operand_type(*vector)? else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let AggregateKind::Vector(shape) = descriptor.kind else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let ConstValue::Aggregate(agg) =
            self.operand(*vector, Some(ValueType::Aggregate(descriptor)), meter)?
        else {
            return Err(EvalErrorKind::TypeMismatch);
        };
        let lanes = usize::from(shape.lanes());
        if agg.values().len() != lanes {
            return Err(EvalErrorKind::TypeMismatch);
        }
        if shape.lane().is_float() {
            let mut vals: Vec<arandu_middle::ctfe::ConstFloat> = Vec::with_capacity(lanes);
            for item in agg.values() {
                let ConstValue::Float(f) = item else {
                    return Err(EvalErrorKind::TypeMismatch);
                };
                vals.push(*f);
            }
            let combine = |a: arandu_middle::ctfe::ConstFloat,
                           b: arandu_middle::ctfe::ConstFloat|
             -> Result<arandu_middle::ctfe::ConstFloat, EvalErrorKind> {
                match op {
                    VectorReduceOp::Add => a
                        .arithmetic(FloatArithmetic::Add, b)
                        .map_err(|_| EvalErrorKind::TypeMismatch),
                    VectorReduceOp::Min => {
                        if a.compare(b).map_err(|_| EvalErrorKind::TypeMismatch)?
                            == Some(std::cmp::Ordering::Less)
                        {
                            Ok(a)
                        } else {
                            Ok(b)
                        }
                    }
                    VectorReduceOp::Max => {
                        if a.compare(b).map_err(|_| EvalErrorKind::TypeMismatch)?
                            == Some(std::cmp::Ordering::Greater)
                        {
                            Ok(a)
                        } else {
                            Ok(b)
                        }
                    }
                }
            };
            while vals.len() > 1 {
                meter.step()?;
                let half = vals.len() / 2;
                let mut next = Vec::with_capacity(half);
                for i in 0..half {
                    next.push(combine(vals[i], vals[i + half])?);
                }
                vals = next;
            }
            return Ok(ConstValue::Float(vals[0]));
        }
        let unsigned = shape == VectorType::U8x16;
        let mut vals: Vec<i128> = Vec::with_capacity(lanes);
        let mut int_ty = None;
        for item in agg.values() {
            let ConstValue::Integer(int) = item else {
                return Err(EvalErrorKind::TypeMismatch);
            };
            int_ty.get_or_insert(int.ty());
            vals.push(if unsigned {
                i128::from(int.value() as u8)
            } else {
                int.value()
            });
        }
        let Some(int_ty) = int_ty else {
            return Err(EvalErrorKind::InvalidIr);
        };
        while vals.len() > 1 {
            meter.step()?;
            let half = vals.len() / 2;
            let mut next = Vec::with_capacity(half);
            for i in 0..half {
                let (a, b) = (vals[i], vals[i + half]);
                let combined = match op {
                    VectorReduceOp::Add => a.wrapping_add(b),
                    VectorReduceOp::Min => a.min(b),
                    VectorReduceOp::Max => a.max(b),
                };
                next.push(combined);
            }
            vals = next;
        }
        Ok(ConstValue::Integer(wrap_int(int_ty, vals[0])?))
    }
}
