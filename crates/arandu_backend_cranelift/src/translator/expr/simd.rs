//! Native fixed-width SIMD lowering; never reinterpret a scalar struct as a vector.
use super::*;
use arandu_middle::amir::{
    VectorCompareOp, VectorOp, VectorReduceOp, VectorShiftOp, VectorUnaryOp,
};
use arandu_middle::types::{ArType, VectorType};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    MemFlagsData,
    types::{I8X16, I32, I64, I64X2},
};

impl<M: cranelift_module::Module> FunctionTranslator<'_, '_, M> {
    pub(super) fn translate_vector(
        &mut self,
        rvalue: &AmirRvalue,
        expected: Option<Type>,
    ) -> Value {
        match rvalue {
            AmirRvalue::VectorSelect {
                mask,
                if_true,
                if_false,
            } => {
                let mask = self.translate_operand(mask, Some(I8X16));
                let yes = self.translate_operand(if_true, expected);
                let ty = self.builder.func.dfg.value_type(yes);
                let no = self.translate_operand(if_false, Some(ty));
                let flags =
                    MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
                let mask = if self.builder.func.dfg.value_type(mask) == ty {
                    mask
                } else {
                    self.builder.ins().bitcast(ty, flags, mask)
                };
                self.builder.ins().bitselect(mask, yes, no)
            }
            AmirRvalue::VectorCompare { op, left, right } => {
                let shape = self.get_operand_ar_type(left);
                let unsigned = shape == ArType::Vector(VectorType::U8x16);
                let left = self.translate_operand(left, None);
                let ty = self.builder.func.dfg.value_type(left);
                let right = self.translate_operand(right, Some(ty));
                let bits = if ty.lane_type().is_float() {
                    let cc = match op {
                        VectorCompareOp::Eq => FloatCC::Equal,
                        VectorCompareOp::Ne => FloatCC::NotEqual,
                        VectorCompareOp::Lt => FloatCC::LessThan,
                        VectorCompareOp::Le => FloatCC::LessThanOrEqual,
                        VectorCompareOp::Gt => FloatCC::GreaterThan,
                        VectorCompareOp::Ge => FloatCC::GreaterThanOrEqual,
                    };
                    self.builder.ins().fcmp(cc, left, right)
                } else {
                    let cc = match (op, unsigned) {
                        (VectorCompareOp::Eq, _) => IntCC::Equal,
                        (VectorCompareOp::Ne, _) => IntCC::NotEqual,
                        (VectorCompareOp::Lt, false) => IntCC::SignedLessThan,
                        (VectorCompareOp::Le, false) => IntCC::SignedLessThanOrEqual,
                        (VectorCompareOp::Gt, false) => IntCC::SignedGreaterThan,
                        (VectorCompareOp::Ge, false) => IntCC::SignedGreaterThanOrEqual,
                        (VectorCompareOp::Lt, true) => IntCC::UnsignedLessThan,
                        (VectorCompareOp::Le, true) => IntCC::UnsignedLessThanOrEqual,
                        (VectorCompareOp::Gt, true) => IntCC::UnsignedGreaterThan,
                        (VectorCompareOp::Ge, true) => IntCC::UnsignedGreaterThanOrEqual,
                    };
                    self.builder.ins().icmp(cc, left, right)
                };
                let flags =
                    MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
                self.builder.ins().bitcast(I8X16, flags, bits)
            }
            AmirRvalue::VectorSplat { value } => {
                let Some(ty) = expected.filter(|ty| ty.is_vector()) else {
                    self.record_ice("vector splat requires a vector result", self.func_span());
                    return self.poison_i32();
                };
                let value = self.translate_operand(value, Some(ty.lane_type()));
                self.builder.ins().splat(ty, value)
            }
            AmirRvalue::VectorOp { op, left, right } => {
                let left = self.translate_operand(left, expected);
                let ty = self.builder.func.dfg.value_type(left);
                let right = self.translate_operand(right, Some(ty));
                match op {
                    VectorOp::Add if ty.lane_type().is_float() => {
                        self.builder.ins().fadd(left, right)
                    }
                    VectorOp::Sub if ty.lane_type().is_float() => {
                        self.builder.ins().fsub(left, right)
                    }
                    VectorOp::Mul if ty.lane_type().is_float() => {
                        self.builder.ins().fmul(left, right)
                    }
                    VectorOp::Div => self.builder.ins().fdiv(left, right),
                    VectorOp::Add => self.builder.ins().iadd(left, right),
                    VectorOp::Sub => self.builder.ins().isub(left, right),
                    VectorOp::Mul => self.builder.ins().imul(left, right),
                    VectorOp::BitAnd => self.builder.ins().band(left, right),
                    VectorOp::BitOr => self.builder.ins().bor(left, right),
                    VectorOp::BitXor => self.builder.ins().bxor(left, right),
                    VectorOp::Min | VectorOp::Max => self.emit_vector_minmax(ty, *op, left, right),
                }
            }
            AmirRvalue::VectorUnary { op, operand } => {
                let arg = self.translate_operand(operand, expected);
                let ty = self.builder.func.dfg.value_type(arg);
                match op {
                    VectorUnaryOp::Abs if ty.lane_type().is_float() => self.builder.ins().fabs(arg),
                    VectorUnaryOp::Abs if ty == I64X2 => {
                        let zero_s = self.builder.ins().iconst(I64, 0);
                        let zero_v = self.builder.ins().splat(I64X2, zero_s);
                        let mask = self.builder.ins().icmp(IntCC::SignedLessThan, arg, zero_v);
                        let neg = self.builder.ins().ineg(arg);
                        self.builder.ins().bitselect(mask, neg, arg)
                    }
                    VectorUnaryOp::Abs => self.builder.ins().iabs(arg),
                    VectorUnaryOp::Neg if ty.lane_type().is_float() => self.builder.ins().fneg(arg),
                    VectorUnaryOp::Neg => self.builder.ins().ineg(arg),
                    VectorUnaryOp::Sqrt => self.builder.ins().sqrt(arg),
                }
            }
            AmirRvalue::VectorShift { op, vector, amount } => {
                let vec = self.translate_operand(vector, expected);
                let ty = self.builder.func.dfg.value_type(vec);
                let amt = self.translate_operand(amount, Some(I32));
                let lane_bits = 128i64 / i64::from(ty.lane_count());
                let masked = self.builder.ins().band_imm_s(amt, lane_bits - 1);
                match op {
                    VectorShiftOp::Shl => self.builder.ins().ishl(vec, masked),
                    VectorShiftOp::Shr if ty == I8X16 => self.builder.ins().ushr(vec, masked),
                    VectorShiftOp::Shr => self.builder.ins().sshr(vec, masked),
                }
            }
            AmirRvalue::VectorFma { a, b, c } => {
                let va = self.translate_operand(a, expected);
                let ty = self.builder.func.dfg.value_type(va);
                let vb = self.translate_operand(b, Some(ty));
                let vc = self.translate_operand(c, Some(ty));
                let has_fma = self.module.isa().name() == "aarch64"
                    || self
                        .module
                        .isa()
                        .isa_flags()
                        .iter()
                        .any(|v| v.name == "has_fma" && v.as_bool() == Some(true));
                if has_fma {
                    self.builder.ins().fma(va, vb, vc)
                } else {
                    let prod = self.builder.ins().fmul(va, vb);
                    self.builder.ins().fadd(prod, vc)
                }
            }
            AmirRvalue::VectorReduce { op, vector } => {
                let mut cur = self.translate_operand(vector, None);
                let ty = self.builder.func.dfg.value_type(cur);
                let lane_bytes = (16u32 / ty.lane_count()) as usize;
                let mut byte_half = 8usize;
                while byte_half >= lane_bytes {
                    let mut mask = [0u8; 16];
                    for (i, slot) in mask.iter_mut().enumerate() {
                        *slot = (i ^ byte_half) as u8;
                    }
                    let peer = self.shuffle_vector_self(cur, ty, mask);
                    cur = match op {
                        VectorReduceOp::Add if ty.lane_type().is_float() => {
                            self.builder.ins().fadd(cur, peer)
                        }
                        VectorReduceOp::Add => self.builder.ins().iadd(cur, peer),
                        VectorReduceOp::Min => {
                            self.emit_vector_minmax(ty, VectorOp::Min, cur, peer)
                        }
                        VectorReduceOp::Max => {
                            self.emit_vector_minmax(ty, VectorOp::Max, cur, peer)
                        }
                    };
                    byte_half /= 2;
                }
                self.builder.ins().extractlane(cur, 0)
            }
            AmirRvalue::VectorExtractLane { vector, lane } => {
                let vector = self.translate_operand(vector, None);
                self.builder.ins().extractlane(vector, *lane)
            }
            AmirRvalue::VectorInsertLane {
                vector,
                lane,
                value,
            } => {
                let vector = self.translate_operand(vector, expected);
                let ty = self.builder.func.dfg.value_type(vector).lane_type();
                let value = self.translate_operand(value, Some(ty));
                self.builder.ins().insertlane(vector, value, *lane)
            }
            AmirRvalue::VectorShuffle { left, right, mask } => {
                let left = self.translate_operand(left, expected);
                let ty = self.builder.func.dfg.value_type(left);
                let right = self.translate_operand(right, Some(ty));
                let flags =
                    MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
                let left = self.builder.ins().bitcast(I8X16, flags, left);
                let right = self.builder.ins().bitcast(I8X16, flags, right);
                let mask = self.builder.func.dfg.immediates.push(mask.to_vec().into());
                let shuffled = self.builder.ins().shuffle(left, right, mask);
                self.builder.ins().bitcast(ty, flags, shuffled)
            }
            AmirRvalue::VectorBitmask { vector } => {
                let v = self.translate_operand(vector, Some(I8X16));
                self.builder
                    .ins()
                    .vhigh_bits(cranelift_codegen::ir::types::I32, v)
            }
            AmirRvalue::VectorLoadUnaligned { source } => {
                let ptr = self.translate_slice_data(source);
                let vec_ty = expected.filter(|ty| ty.is_vector()).unwrap_or(I8X16);
                self.builder
                    .ins()
                    .load(vec_ty, cranelift_codegen::ir::MemFlagsData::new(), ptr, 0)
            }
            _ => {
                self.record_ice("expected a vector operation", self.func_span());
                self.poison_i32()
            }
        }
    }

    fn emit_vector_minmax(&mut self, ty: Type, op: VectorOp, left: Value, right: Value) -> Value {
        let is_min = matches!(op, VectorOp::Min);
        if ty.lane_type().is_float() {
            let cc = if is_min {
                FloatCC::LessThan
            } else {
                FloatCC::GreaterThan
            };
            let mask = self.builder.ins().fcmp(cc, left, right);
            let flags =
                MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
            let mask = self.builder.ins().bitcast(ty, flags, mask);
            return self.builder.ins().bitselect(mask, left, right);
        }
        if ty == I64X2 {
            let cc = if is_min {
                IntCC::SignedLessThan
            } else {
                IntCC::SignedGreaterThan
            };
            let mask = self.builder.ins().icmp(cc, left, right);
            return self.builder.ins().bitselect(mask, left, right);
        }
        match (ty == I8X16, is_min) {
            (true, true) => self.builder.ins().umin(left, right),
            (true, false) => self.builder.ins().umax(left, right),
            (false, true) => self.builder.ins().smin(left, right),
            (false, false) => self.builder.ins().smax(left, right),
        }
    }

    fn shuffle_vector_self(&mut self, v: Value, ty: Type, mask: [u8; 16]) -> Value {
        let flags = MemFlagsData::new().with_endianness(cranelift_codegen::ir::Endianness::Little);
        let bytes = self.builder.ins().bitcast(I8X16, flags, v);
        let mask_imm = self.builder.func.dfg.immediates.push(mask.to_vec().into());
        let shuffled = self.builder.ins().shuffle(bytes, bytes, mask_imm);
        self.builder.ins().bitcast(ty, flags, shuffled)
    }
}
