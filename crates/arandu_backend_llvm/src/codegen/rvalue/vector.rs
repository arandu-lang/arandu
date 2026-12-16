use super::super::{FuncEmitter, ice};
use arandu_middle::Diagnostic;
use arandu_middle::amir::{
    AmirOperand, VectorCompareOp, VectorOp, VectorReduceOp, VectorShiftOp, VectorUnaryOp,
};
use arandu_middle::types::{ArType, VectorType};

impl<'a, 'm> FuncEmitter<'a, 'm> {
    pub(super) fn emit_vector_op(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        op: VectorOp,
        left: &AmirOperand,
        right: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let (_, _, lane) = self.module.vector_info(lhs_ty).ok_or_else(|| {
            ice(format!(
                "vector operation requires a vector, got {lhs_ty:?}"
            ))
        })?;
        let left = self.operand(left, lhs_ty)?;
        let right = self.operand(right, lhs_ty)?;
        let float = lane.is_float();
        let signed = lane.is_signed();
        let instruction = match op {
            VectorOp::Add => {
                if float {
                    "fadd"
                } else {
                    "add"
                }
            }
            VectorOp::Sub => {
                if float {
                    "fsub"
                } else {
                    "sub"
                }
            }
            VectorOp::Mul => {
                if float {
                    "fmul"
                } else {
                    "mul"
                }
            }
            VectorOp::Div => {
                if float {
                    "fdiv"
                } else if signed {
                    "sdiv"
                } else {
                    "udiv"
                }
            }
            VectorOp::BitAnd => "and",
            VectorOp::BitOr => "or",
            VectorOp::BitXor => "xor",
            VectorOp::Min | VectorOp::Max => {
                let is_min = matches!(op, VectorOp::Min);
                let vec_llvm_ty = self.module.llvm_ty(lhs_ty)?;
                let (_, lanes, _) = self.module.vector_info(lhs_ty).ok_or_else(|| {
                    ice(format!("vector min/max requires a vector, got {lhs_ty:?}"))
                })?;
                if float {
                    let pred = if is_min { "olt" } else { "ogt" };
                    let cmp = self.new_value();
                    self.writer.line(format!(
                        "{cmp} = fcmp {pred} {}, {}",
                        left.render(),
                        right.value
                    ));
                    self.writer.line(format!(
                        "{result} = select <{lanes} x i1> {cmp}, {}, {}",
                        left.render(),
                        right.render()
                    ));
                } else {
                    let intr_op = match (signed, is_min) {
                        (true, true) => "smin",
                        (true, false) => "smax",
                        (false, true) => "umin",
                        (false, false) => "umax",
                    };
                    let suffix = llvm_vec_intrinsic_suffix(lhs_ty, lanes, lane);
                    let intr = format!("llvm.{intr_op}.{suffix}");
                    self.module.require_declaration(
                        &intr,
                        format!("declare {vec_llvm_ty} @{intr}({vec_llvm_ty}, {vec_llvm_ty})"),
                    );
                    self.writer.line(format!(
                        "{result} = call {vec_llvm_ty} @{intr}({}, {})",
                        left.render(),
                        right.render()
                    ));
                }
                return Ok(());
            }
        };
        self.writer.line(format!(
            "{} = {instruction} {}, {}",
            result,
            left.render(),
            right.value
        ));
        Ok(())
    }

    pub(super) fn emit_vector_compare(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        op: VectorCompareOp,
        left: &AmirOperand,
        right: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let ty = self.module.operand_type(left, self.func);
        let (_, lanes, lane) = self
            .module
            .vector_info(&ty)
            .ok_or_else(|| ice(format!("vector comparison requires a vector, got {ty:?}")))?;
        let left = self.operand(left, &ty)?;
        let right = self.operand(right, &ty)?;
        let lane_ty = ArType::Primitive(lane);
        let lane_text = self.module.llvm_ty(&lane_ty)?;
        let predicate = if lane.is_float() {
            match op {
                VectorCompareOp::Eq => "oeq",
                VectorCompareOp::Ne => "une",
                VectorCompareOp::Lt => "olt",
                VectorCompareOp::Le => "ole",
                VectorCompareOp::Gt => "ogt",
                VectorCompareOp::Ge => "oge",
            }
        } else {
            match op {
                VectorCompareOp::Eq => "eq",
                VectorCompareOp::Ne => "ne",
                VectorCompareOp::Lt => {
                    if lane.is_signed() {
                        "slt"
                    } else {
                        "ult"
                    }
                }
                VectorCompareOp::Le => {
                    if lane.is_signed() {
                        "sle"
                    } else {
                        "ule"
                    }
                }
                VectorCompareOp::Gt => {
                    if lane.is_signed() {
                        "sgt"
                    } else {
                        "ugt"
                    }
                }
                VectorCompareOp::Ge => {
                    if lane.is_signed() {
                        "sge"
                    } else {
                        "uge"
                    }
                }
            }
        };
        let instruction = if lane.is_float() { "fcmp" } else { "icmp" };
        let mask = self.new_value();
        self.writer.line(format!(
            "{mask} = {instruction} {predicate} {}, {}",
            left.render(),
            right.value
        ));
        let mask_lane_text = match lane_text.as_str() {
            "float" => "i32",
            "double" => "i64",
            other => other,
        };
        let extended = self.new_value();
        self.writer.line(format!(
            "{extended} = sext <{lanes} x i1> {mask} to <{lanes} x {mask_lane_text}>"
        ));
        let result_ty = self.module.llvm_ty(lhs_ty)?;
        self.writer.line(format!(
            "{result} = bitcast <{lanes} x {mask_lane_text}> {extended} to {result_ty}"
        ));
        Ok(())
    }

    pub(super) fn emit_vector_select(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        mask: &AmirOperand,
        if_true: &AmirOperand,
        if_false: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let mask_ty = ArType::Vector(VectorType::U8x16);
        let mask = self.operand(mask, &mask_ty)?;
        let if_true = self.operand(if_true, lhs_ty)?;
        let if_false = self.operand(if_false, lhs_ty)?;
        let mask_bytes = mask.value;
        let true_bytes = self.new_value();
        self.writer.line(format!(
            "{true_bytes} = bitcast {} to <16 x i8>",
            if_true.render()
        ));
        let false_bytes = self.new_value();
        self.writer.line(format!(
            "{false_bytes} = bitcast {} to <16 x i8>",
            if_false.render()
        ));
        let inverse = self.new_value();
        self.writer.line(format!(
            "{inverse} = xor <16 x i8> {mask_bytes}, <i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1, i8 -1>"
        ));
        let selected_true = self.new_value();
        self.writer.line(format!(
            "{selected_true} = and <16 x i8> {mask_bytes}, {true_bytes}"
        ));
        let selected_false = self.new_value();
        self.writer.line(format!(
            "{selected_false} = and <16 x i8> {inverse}, {false_bytes}"
        ));
        let combined = self.new_value();
        self.writer.line(format!(
            "{combined} = or <16 x i8> {selected_true}, {selected_false}"
        ));
        let result_ty = self.module.llvm_ty(lhs_ty)?;
        self.writer.line(format!(
            "{result} = bitcast <16 x i8> {combined} to {result_ty}"
        ));
        Ok(())
    }

    pub(super) fn emit_vector_splat(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        value: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let (_, lanes, lane) = self
            .module
            .vector_info(lhs_ty)
            .ok_or_else(|| ice(format!("vector splat requires a vector, got {lhs_ty:?}")))?;
        let lane_ty = ArType::Primitive(lane);
        let value = self.operand(value, &lane_ty)?;
        let vector = self.module.llvm_ty(lhs_ty)?;
        let inserted = self.new_value();
        self.writer.line(format!(
            "{inserted} = insertelement {vector} undef, {}, i32 0",
            value.render()
        ));
        self.writer.line(format!(
            "{} = shufflevector {vector} {inserted}, {vector} undef, <{lanes} x i32> zeroinitializer",
            result
        ));
        Ok(())
    }

    pub(super) fn emit_vector_shuffle(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        left: &AmirOperand,
        right: &AmirOperand,
        mask: &[u8; 16],
    ) -> Result<(), Diagnostic> {
        let ty = self.module.operand_type(left, self.func);
        let left = self.operand(left, &ty)?;
        let right = self.operand(right, &ty)?;
        let left_bytes = self.new_value();
        self.writer.line(format!(
            "{left_bytes} = bitcast {} to <16 x i8>",
            left.render()
        ));
        let right_bytes = self.new_value();
        self.writer.line(format!(
            "{right_bytes} = bitcast {} to <16 x i8>",
            right.render()
        ));
        let mask = mask
            .iter()
            .map(|index| format!("i32 {index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let shuffled = self.new_value();
        self.writer.line(format!(
            "{shuffled} = shufflevector <16 x i8> {left_bytes}, <16 x i8> {right_bytes}, <16 x i32> <{mask}>"
        ));
        let result_ty = self.module.llvm_ty(lhs_ty)?;
        self.writer.line(format!(
            "{result} = bitcast <16 x i8> {shuffled} to {result_ty}"
        ));
        Ok(())
    }

    pub(super) fn emit_vector_bitmask(
        &mut self,
        result: &str,
        vector: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let vec_ty = ArType::Vector(VectorType::U8x16);
        let vec = self.operand(vector, &vec_ty)?;
        let cmp = self.new_value();
        self.writer.line(format!(
            "{cmp} = icmp slt <16 x i8> {}, zeroinitializer",
            vec.value
        ));
        let bits = self.new_value();
        self.writer
            .line(format!("{bits} = bitcast <16 x i1> {cmp} to i16"));
        self.writer
            .line(format!("{result} = zext i16 {bits} to i32"));
        Ok(())
    }

    pub(super) fn emit_vector_load_unaligned(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        source: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let (_, _, lane) = self.module.vector_info(lhs_ty).ok_or_else(|| {
            ice(format!(
                "vector load requires a vector result, got {lhs_ty:?}"
            ))
        })?;
        let vec_llvm_ty = self.module.llvm_ty(lhs_ty)?;
        let align = self.module.align_of(&ArType::Primitive(lane));
        let slice_ty = self.module.operand_type(source, self.func);
        let slice = self.operand(source, &slice_ty)?;
        let ptr = self.new_value();
        self.writer.line(format!(
            "{ptr} = extractvalue {} {}, 0",
            slice.ty, slice.value
        ));
        let suffix = self.mem_alias_suffix();
        self.writer.line(format!(
            "{result} = load {vec_llvm_ty}, ptr {ptr}, align {align}{suffix}"
        ));
        Ok(())
    }

    pub(in crate::codegen) fn emit_vector_store_unaligned(
        &mut self,
        dest: &AmirOperand,
        value: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let val_ty = self.module.operand_type(value, self.func);
        let (_, _, lane) = self.module.vector_info(&val_ty).ok_or_else(|| {
            ice(format!(
                "vector store requires a vector value, got {val_ty:?}"
            ))
        })?;
        let align = self.module.align_of(&ArType::Primitive(lane));
        let dest_ty = self.module.operand_type(dest, self.func);
        let slice = self.operand(dest, &dest_ty)?;
        let vec_val = self.operand(value, &val_ty)?;
        let ptr = self.new_value();
        self.writer.line(format!(
            "{ptr} = extractvalue {} {}, 0",
            slice.ty, slice.value
        ));
        let suffix = self.mem_alias_suffix();
        self.writer.line(format!(
            "store {}, ptr {ptr}, align {align}{suffix}",
            vec_val.render()
        ));
        Ok(())
    }

    pub(super) fn emit_vector_unary(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        op: VectorUnaryOp,
        operand: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let (_, lanes, lane) = self
            .module
            .vector_info(lhs_ty)
            .ok_or_else(|| ice(format!("vector unary requires a vector, got {lhs_ty:?}")))?;
        let vec_llvm_ty = self.module.llvm_ty(lhs_ty)?;
        let arg = self.operand(operand, lhs_ty)?;
        let suffix = llvm_vec_intrinsic_suffix(lhs_ty, lanes, lane);
        match (op, lane.is_float()) {
            (VectorUnaryOp::Abs, true) => {
                let intr = format!("llvm.fabs.{suffix}");
                self.module.require_declaration(
                    &intr,
                    format!("declare {vec_llvm_ty} @{intr}({vec_llvm_ty})"),
                );
                self.writer.line(format!(
                    "{result} = call {vec_llvm_ty} @{intr}({})",
                    arg.render()
                ));
            }
            (VectorUnaryOp::Abs, false) => {
                let intr = format!("llvm.abs.{suffix}");
                self.module.require_declaration(
                    &intr,
                    format!("declare {vec_llvm_ty} @{intr}({vec_llvm_ty}, i1)"),
                );
                self.writer.line(format!(
                    "{result} = call {vec_llvm_ty} @{intr}({}, i1 false)",
                    arg.render()
                ));
            }
            (VectorUnaryOp::Neg, true) => {
                self.writer
                    .line(format!("{result} = fneg {}", arg.render()));
            }
            (VectorUnaryOp::Neg, false) => {
                self.writer.line(format!(
                    "{result} = sub {vec_llvm_ty} zeroinitializer, {}",
                    arg.value
                ));
            }
            (VectorUnaryOp::Sqrt, true) => {
                let intr = format!("llvm.sqrt.{suffix}");
                self.module.require_declaration(
                    &intr,
                    format!("declare {vec_llvm_ty} @{intr}({vec_llvm_ty})"),
                );
                self.writer.line(format!(
                    "{result} = call {vec_llvm_ty} @{intr}({})",
                    arg.render()
                ));
            }
            (VectorUnaryOp::Sqrt, false) => {
                return Err(ice(format!(
                    "sqrt unsupported on integer vector {lhs_ty:?}"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn emit_vector_shift(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        op: VectorShiftOp,
        vector: &AmirOperand,
        amount: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let (_, lanes, lane) = self
            .module
            .vector_info(lhs_ty)
            .ok_or_else(|| ice(format!("vector shift requires a vector, got {lhs_ty:?}")))?;
        let vec_llvm_ty = self.module.llvm_ty(lhs_ty)?;
        let lane_llvm_ty = self.module.llvm_ty(&ArType::Primitive(lane))?;
        let vec = self.operand(vector, lhs_ty)?;
        let u32_ty = ArType::Primitive(arandu_middle::types::Primitive::U32);
        let amt = self.operand(amount, &u32_ty)?;
        let lane_bits = 128u32 / (lanes as u32);
        let masked = self.new_value();
        self.writer.line(format!(
            "{masked} = and i32 {}, {}",
            amt.value,
            lane_bits - 1
        ));
        let lane_amt = match lane_bits {
            8 | 16 => {
                let v = self.new_value();
                self.writer
                    .line(format!("{v} = trunc i32 {masked} to {lane_llvm_ty}"));
                v
            }
            32 => masked,
            64 => {
                let v = self.new_value();
                self.writer
                    .line(format!("{v} = zext i32 {masked} to {lane_llvm_ty}"));
                v
            }
            _ => return Err(ice(format!("invalid vector lane bits {lane_bits}"))),
        };
        let inserted = self.new_value();
        self.writer.line(format!(
            "{inserted} = insertelement {vec_llvm_ty} poison, {lane_llvm_ty} {lane_amt}, i32 0"
        ));
        let splat = self.new_value();
        self.writer.line(format!(
            "{splat} = shufflevector {vec_llvm_ty} {inserted}, {vec_llvm_ty} poison, <{lanes} x i32> zeroinitializer"
        ));
        let inst = match (op, lane.is_signed()) {
            (VectorShiftOp::Shl, _) => "shl",
            (VectorShiftOp::Shr, true) => "ashr",
            (VectorShiftOp::Shr, false) => "lshr",
        };
        self.writer
            .line(format!("{result} = {inst} {}, {splat}", vec.render()));
        Ok(())
    }

    pub(super) fn emit_vector_fma(
        &mut self,
        result: &str,
        lhs_ty: &ArType,
        a: &AmirOperand,
        b: &AmirOperand,
        c: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let (_, lanes, lane) = self
            .module
            .vector_info(lhs_ty)
            .ok_or_else(|| ice(format!("vector fma requires a vector, got {lhs_ty:?}")))?;
        let vec_llvm_ty = self.module.llvm_ty(lhs_ty)?;
        let va = self.operand(a, lhs_ty)?;
        let vb = self.operand(b, lhs_ty)?;
        let vc = self.operand(c, lhs_ty)?;
        let suffix = llvm_vec_intrinsic_suffix(lhs_ty, lanes, lane);
        let intr = format!("llvm.fmuladd.{suffix}");
        self.module.require_declaration(
            &intr,
            format!("declare {vec_llvm_ty} @{intr}({vec_llvm_ty}, {vec_llvm_ty}, {vec_llvm_ty})"),
        );
        self.writer.line(format!(
            "{result} = call {vec_llvm_ty} @{intr}({}, {}, {})",
            va.render(),
            vb.render(),
            vc.render()
        ));
        Ok(())
    }

    pub(super) fn emit_vector_reduce(
        &mut self,
        result: &str,
        op: VectorReduceOp,
        vector: &AmirOperand,
    ) -> Result<(), Diagnostic> {
        let vec_ty = self.module.operand_type(vector, self.func);
        let (_, lanes, lane) = self
            .module
            .vector_info(&vec_ty)
            .ok_or_else(|| ice(format!("vector reduce requires a vector, got {vec_ty:?}")))?;
        let vec_llvm_ty = self.module.llvm_ty(&vec_ty)?;
        let lane_llvm_ty = self.module.llvm_ty(&ArType::Primitive(lane))?;
        let arg = self.operand(vector, &vec_ty)?;
        if lane.is_float() {
            let mut cur = arg.value;
            let combine_pair = |this: &mut Self, lhs: &str, rhs: &str| -> String {
                match op {
                    VectorReduceOp::Add => {
                        let out = this.new_value();
                        this.writer
                            .line(format!("{out} = fadd {vec_llvm_ty} {lhs}, {rhs}"));
                        out
                    }
                    VectorReduceOp::Min | VectorReduceOp::Max => {
                        let pred = if matches!(op, VectorReduceOp::Min) {
                            "olt"
                        } else {
                            "ogt"
                        };
                        let cmp = this.new_value();
                        this.writer
                            .line(format!("{cmp} = fcmp {pred} {vec_llvm_ty} {lhs}, {rhs}"));
                        let out = this.new_value();
                        this.writer.line(format!(
                            "{out} = select <{lanes} x i1> {cmp}, {vec_llvm_ty} {lhs}, {vec_llvm_ty} {rhs}"
                        ));
                        out
                    }
                }
            };
            if lanes == 4 {
                let s1 = self.new_value();
                self.writer.line(format!(
                    "{s1} = shufflevector {vec_llvm_ty} {cur}, {vec_llvm_ty} poison, <4 x i32> <i32 2, i32 3, i32 0, i32 1>"
                ));
                let p1 = combine_pair(self, &cur, &s1);
                let s2 = self.new_value();
                self.writer.line(format!(
                    "{s2} = shufflevector {vec_llvm_ty} {p1}, {vec_llvm_ty} poison, <4 x i32> <i32 1, i32 0, i32 3, i32 2>"
                ));
                cur = combine_pair(self, &p1, &s2);
            } else {
                let s1 = self.new_value();
                self.writer.line(format!(
                    "{s1} = shufflevector {vec_llvm_ty} {cur}, {vec_llvm_ty} poison, <2 x i32> <i32 1, i32 0>"
                ));
                cur = combine_pair(self, &cur, &s1);
            }
            self.writer.line(format!(
                "{result} = extractelement {vec_llvm_ty} {cur}, i32 0"
            ));
            return Ok(());
        }
        let reduce_kind = match (op, lane.is_signed()) {
            (VectorReduceOp::Add, _) => "add",
            (VectorReduceOp::Min, true) => "smin",
            (VectorReduceOp::Min, false) => "umin",
            (VectorReduceOp::Max, true) => "smax",
            (VectorReduceOp::Max, false) => "umax",
        };
        let suffix = llvm_vec_intrinsic_suffix(&vec_ty, lanes, lane);
        let intr = format!("llvm.vector.reduce.{reduce_kind}.{suffix}");
        self.module.require_declaration(
            &intr,
            format!("declare {lane_llvm_ty} @{intr}({vec_llvm_ty})"),
        );
        self.writer.line(format!(
            "{result} = call {lane_llvm_ty} @{intr}({})",
            arg.render()
        ));
        Ok(())
    }
}

fn llvm_vec_intrinsic_suffix(
    ty: &ArType,
    lanes: u64,
    lane: arandu_middle::types::Primitive,
) -> String {
    let _ = ty;
    let lane_bits = 128u64 / lanes;
    if lane.is_float() {
        format!("v{lanes}f{lane_bits}")
    } else {
        format!("v{lanes}i{lane_bits}")
    }
}
