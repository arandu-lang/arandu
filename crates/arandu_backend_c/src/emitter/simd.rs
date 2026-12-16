//! Native C vectors with an explicitly selectable aligned scalar fallback.
use super::CEmitter;
use arandu_middle::amir::{
    AmirFunc, AmirRvalue, VectorCompareOp, VectorOp, VectorReduceOp, VectorShiftOp, VectorUnaryOp,
};
use arandu_middle::types::{ArType, VectorType};
use std::fmt::Write;

impl CEmitter<'_> {
    pub(super) fn emit_vector_type(&mut self, vector: VectorType) {
        if vector != VectorType::U8x16 {
            self.ensure_type_emitted(&ArType::Vector(VectorType::U8x16));
        }
        let name = format!("ArVector_{}", vector.name());
        let lane = self.format_type(&ArType::Primitive(vector.lane()));
        let lanes = vector.lanes();
        // Unsigned native arithmetic gives wrapping semantics for integer lanes.
        let unsigned = match vector {
            VectorType::I16x8 => "uint16_t",
            VectorType::I32x4 => "uint32_t",
            VectorType::I64x2 => "uint64_t",
            VectorType::U8x16 => "uint8_t",
            VectorType::F32x4 => "float",
            VectorType::F64x2 => "double",
        };
        let _ = writeln!(
            self.output,
            "#if (defined(__GNUC__) || defined(__clang__)) && !defined(ARANDU_SCALAR_SIMD)\ntypedef {unsigned} {name}_native __attribute__((vector_size(16)));\ntypedef union {{ {name}_native native; _Alignas(16) {lane} lane[{lanes}]; }} {name};\n#else\ntypedef struct {{ _Alignas(16) {lane} lane[{lanes}]; }} {name};\n#endif\n_Static_assert(sizeof({name}) == 16 && _Alignof({name}) == 16, \"invalid SIMD layout\");"
        );
        let _ = writeln!(
            self.output,
            "static inline {name} {name}_splat({lane} value) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) r.lane[i]=value; return r; }}"
        );
        for (op, spelling, symbol) in [
            (VectorOp::Add, "add", "+"),
            (VectorOp::Sub, "sub", "-"),
            (VectorOp::Mul, "mul", "*"),
            (VectorOp::Div, "div", "/"),
            (VectorOp::BitAnd, "and", "&"),
            (VectorOp::BitOr, "or", "|"),
            (VectorOp::BitXor, "xor", "^"),
        ] {
            if !op.supports(vector) {
                continue;
            }
            let _ = writeln!(
                self.output,
                "static inline {name} {name}_{spelling}({name} a, {name} b) {{ {name} r;\n#if (defined(__GNUC__) || defined(__clang__)) && !defined(ARANDU_SCALAR_SIMD)\nr.native = a.native {symbol} b.native;\n#else\nfor (unsigned i=0; i<{lanes}; ++i) {{"
            );
            if vector.lane().is_float() {
                let _ = writeln!(self.output, "r.lane[i] = a.lane[i] {symbol} b.lane[i];");
            } else {
                // Promotion to uint64_t avoids signed integer-promotion overflow
                // for u16 products; copying bits back avoids signed casts/alias UB.
                let _ = writeln!(
                    self.output,
                    "{unsigned} x,y,z; memcpy(&x,&a.lane[i],sizeof x); memcpy(&y,&b.lane[i],sizeof y); z=({unsigned})((uint64_t)x {symbol} (uint64_t)y); memcpy(&r.lane[i],&z,sizeof z);"
                );
            }
            let _ = writeln!(self.output, "}}\n#endif\nreturn r; }}");
        }
        let _ = writeln!(
            self.output,
            "static inline {name} {name}_select(ArVector_U8x16 mask, {name} yes, {name} no) {{ {name} r; ArVector_U8x16 a,b,c; memcpy(&a,&yes,16); memcpy(&b,&no,16);\n#if (defined(__GNUC__) || defined(__clang__)) && !defined(ARANDU_SCALAR_SIMD)\nc.native = (mask.native & a.native) | (~mask.native & b.native);\n#else\nfor(unsigned i=0;i<16;++i) c.lane[i]=(uint8_t)((mask.lane[i]&a.lane[i])|((uint8_t)~mask.lane[i]&b.lane[i]));\n#endif\nmemcpy(&r,&c,16); return r; }}"
        );
        for (suffix, comparison) in [
            ("eq", "=="),
            ("ne", "!="),
            ("lt", "<"),
            ("le", "<="),
            ("gt", ">"),
            ("ge", ">="),
        ] {
            let _ = writeln!(
                self.output,
                "static inline ArVector_U8x16 {name}_{suffix}({name} a, {name} b) {{ ArVector_U8x16 r;\n#if (defined(__GNUC__) || defined(__clang__)) && !defined(ARANDU_SCALAR_SIMD)\ntypedef {lane} lane_vector __attribute__((vector_size(16))); lane_vector x,y; memcpy(&x,&a,16); memcpy(&y,&b,16); __typeof__(x {comparison} y) bits = x {comparison} y; memcpy(&r,&bits,16);\n#else\nfor(unsigned i=0;i<{lanes};++i) memset(&r.lane[i*(16/{lanes})],a.lane[i] {comparison} b.lane[i]?255:0,16/{lanes});\n#endif\nreturn r; }}"
            );
        }
        // Shuffle indices are canonical byte indices (Wasm little-endian).
        // Endian conversion keeps byte semantics identical on a big-endian C target.
        let width = 16 / lanes;
        let _ = writeln!(
            self.output,
            "static inline {name} {name}_shuffle({name} a, {name} b, const uint8_t mask[16]) {{ {name} r; uint8_t x[16],y[16],z[16]; memcpy(x,&a,16); memcpy(y,&b,16);\nfor (unsigned i=0; i<16; ++i) {{ unsigned j=mask[i]; const uint16_t endian=1; unsigned dst=i,src=j%16; if (((const uint8_t *)&endian)[0]==0) {{ dst=(i/{width})*{width}+({width}-1-i%{width}); src=((j%16)/{width})*{width}+({width}-1-j%{width}); }}\nz[dst]=j<16?x[src]:y[src]; }} memcpy(&r,z,16); return r; }}"
        );
        if vector == VectorType::U8x16 {
            let _ = writeln!(
                self.output,
                "static inline uint32_t ArVector_U8x16_bitmask(ArVector_U8x16 a) {{ uint32_t m = 0; for (unsigned i = 0; i < 16; ++i) m |= ((uint32_t)(a.lane[i] >> 7)) << i; return m; }}"
            );
        }
        let _ = writeln!(
            self.output,
            "static inline {name} {name}_load_unaligned(const void *p) {{ {name} r; memcpy(&r, p, 16); return r; }}"
        );
        let _ = writeln!(
            self.output,
            "static inline void {name}_store_unaligned(void *p, {name} v) {{ memcpy(p, &v, 16); }}"
        );
        for (op, spelling, cmp_sym) in [(VectorOp::Min, "min", "<"), (VectorOp::Max, "max", ">")] {
            if !op.supports(vector) {
                continue;
            }
            let _ = writeln!(
                self.output,
                "static inline {name} {name}_{spelling}({name} a, {name} b) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) r.lane[i] = (a.lane[i] {cmp_sym} b.lane[i]) ? a.lane[i] : b.lane[i]; return r; }}"
            );
        }
        if VectorUnaryOp::Abs.supports(vector) {
            if vector == VectorType::F32x4 {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_abs({name} a) {{ {name} r; for (unsigned i=0; i<4; ++i) r.lane[i] = fabsf(a.lane[i]); return r; }}"
                );
            } else if vector == VectorType::F64x2 {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_abs({name} a) {{ {name} r; for (unsigned i=0; i<2; ++i) r.lane[i] = fabs(a.lane[i]); return r; }}"
                );
            } else {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_abs({name} a) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) {{ {unsigned} u; memcpy(&u,&a.lane[i],sizeof u); if (a.lane[i]<0) u=({unsigned})((uint64_t)0-(uint64_t)u); memcpy(&r.lane[i],&u,sizeof u); }} return r; }}"
                );
            }
        }
        if VectorUnaryOp::Neg.supports(vector) {
            if vector.lane().is_float() {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_neg({name} a) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) r.lane[i] = -a.lane[i]; return r; }}"
                );
            } else {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_neg({name} a) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) {{ {unsigned} u; memcpy(&u,&a.lane[i],sizeof u); u=({unsigned})((uint64_t)0-(uint64_t)u); memcpy(&r.lane[i],&u,sizeof u); }} return r; }}"
                );
            }
        }
        if VectorUnaryOp::Sqrt.supports(vector) {
            let sqrt_fn = if vector == VectorType::F32x4 {
                "sqrtf"
            } else {
                "sqrt"
            };
            let _ = writeln!(
                self.output,
                "static inline {name} {name}_sqrt({name} a) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) r.lane[i] = {sqrt_fn}(a.lane[i]); return r; }}"
            );
        }
        if !vector.lane().is_float() {
            let lane_bits = 128u32 / u32::from(lanes);
            let mask = lane_bits - 1;
            let _ = writeln!(
                self.output,
                "static inline {name} {name}_shl({name} a, uint32_t amt) {{ {name} r; uint32_t s = amt & {mask}u; for (unsigned i=0; i<{lanes}; ++i) {{ {unsigned} u; memcpy(&u,&a.lane[i],sizeof u); u=({unsigned})((uint64_t)u << s); memcpy(&r.lane[i],&u,sizeof u); }} return r; }}"
            );
            if vector == VectorType::U8x16 {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_shr({name} a, uint32_t amt) {{ {name} r; uint32_t s = amt & 7u; for (unsigned i=0; i<16; ++i) r.lane[i] = (uint8_t)(a.lane[i] >> s); return r; }}"
                );
            } else {
                let _ = writeln!(
                    self.output,
                    "static inline {name} {name}_shr({name} a, uint32_t amt) {{ {name} r; uint32_t s = amt & {mask}u; for (unsigned i=0; i<{lanes}; ++i) {{ {unsigned} u; memcpy(&u,&a.lane[i],sizeof u); uint64_t fill=(s>0u && a.lane[i]<0)?(~0ULL<<({lane_bits}u-s)):0ULL; u=({unsigned})((u>>s)|({unsigned})fill); memcpy(&r.lane[i],&u,sizeof u); }} return r; }}"
                );
            }
        }
        if vector.lane().is_float() {
            let fma_fn = if vector == VectorType::F32x4 {
                "fmaf"
            } else {
                "fma"
            };
            let _ = writeln!(
                self.output,
                "static inline {name} {name}_mul_add({name} a, {name} b, {name} c) {{ {name} r; for (unsigned i=0; i<{lanes}; ++i) r.lane[i] = {fma_fn}(a.lane[i], b.lane[i], c.lane[i]); return r; }}"
            );
        }
        if vector.lane().is_float() {
            let _ = writeln!(
                self.output,
                "static inline {lane} {name}_reduce_add({name} a) {{ {lane} tmp[{lanes}]; for (unsigned i=0;i<{lanes};++i) tmp[i]=a.lane[i]; for (unsigned h={lanes}/2;h>=1;h/=2) for (unsigned i=0;i<h;++i) tmp[i]=tmp[i]+tmp[i+h]; return tmp[0]; }}"
            );
        } else {
            let _ = writeln!(
                self.output,
                "static inline {lane} {name}_reduce_add({name} a) {{ {lane} tmp[{lanes}]; for (unsigned i=0;i<{lanes};++i) tmp[i]=a.lane[i]; for (unsigned h={lanes}/2;h>=1;h/=2) for (unsigned i=0;i<h;++i) {{ {unsigned} x,y,z; memcpy(&x,&tmp[i],sizeof x); memcpy(&y,&tmp[i+h],sizeof y); z=({unsigned})((uint64_t)x+(uint64_t)y); memcpy(&tmp[i],&z,sizeof z); }} return tmp[0]; }}"
            );
        }
        for (suffix, cmp_sym) in [("reduce_min", "<"), ("reduce_max", ">")] {
            let _ = writeln!(
                self.output,
                "static inline {lane} {name}_{suffix}({name} a) {{ {lane} tmp[{lanes}]; for (unsigned i=0;i<{lanes};++i) tmp[i]=a.lane[i]; for (unsigned h={lanes}/2;h>=1;h/=2) for (unsigned i=0;i<h;++i) tmp[i]=(tmp[i]{cmp_sym}tmp[i+h])?tmp[i]:tmp[i+h]; return tmp[0]; }}"
            );
        }
        self.emitted_types.insert(name);
    }

    pub(super) fn emit_vector_rvalue(
        &mut self,
        rhs: &AmirRvalue,
        func: &AmirFunc,
        result: &ArType,
    ) {
        if matches!(
            rhs,
            AmirRvalue::VectorBitmask { .. } | AmirRvalue::VectorLoadUnaligned { .. }
        ) {
            self.ensure_type_emitted(&ArType::Vector(VectorType::U8x16));
        }
        let name = self.format_type(result).into_owned();
        match rhs {
            AmirRvalue::VectorSelect {
                mask,
                if_true,
                if_false,
            } => {
                let mask = self.format_operand(mask, func);
                let yes = self.format_operand(if_true, func);
                let no = self.format_operand(if_false, func);
                let _ = write!(self.output, "{name}_select({mask}, {yes}, {no})");
            }
            AmirRvalue::VectorCompare { op, left, right } => {
                let ty = self.operand_ty(func, left);
                let vector_name = self.format_type(&ty).into_owned();
                let left = self.format_operand(left, func);
                let right = self.format_operand(right, func);
                let suffix = match op {
                    VectorCompareOp::Eq => "eq",
                    VectorCompareOp::Ne => "ne",
                    VectorCompareOp::Lt => "lt",
                    VectorCompareOp::Le => "le",
                    VectorCompareOp::Gt => "gt",
                    VectorCompareOp::Ge => "ge",
                };
                let _ = write!(self.output, "{vector_name}_{suffix}({left}, {right})");
            }
            AmirRvalue::VectorSplat { value } => {
                let value = self.format_operand(value, func);
                let _ = write!(self.output, "{name}_splat({value})");
            }
            AmirRvalue::VectorOp { op, left, right } => {
                let left = self.format_operand(left, func);
                let right = self.format_operand(right, func);
                let suffix = match op {
                    VectorOp::Add => "add",
                    VectorOp::Sub => "sub",
                    VectorOp::Mul => "mul",
                    VectorOp::Div => "div",
                    VectorOp::Min => "min",
                    VectorOp::Max => "max",
                    VectorOp::BitAnd => "and",
                    VectorOp::BitOr => "or",
                    VectorOp::BitXor => "xor",
                };
                let _ = write!(self.output, "{name}_{suffix}({left}, {right})");
            }
            AmirRvalue::VectorExtractLane { vector, lane } => {
                let vector = self.format_operand(vector, func);
                let _ = write!(self.output, "({vector}).lane[{lane}]");
            }
            AmirRvalue::VectorInsertLane {
                vector,
                lane,
                value,
            } => {
                let vector = self.format_operand(vector, func);
                let value = self.format_operand(value, func);
                let _ = write!(
                    self.output,
                    "({{ {name} r = {vector}; r.lane[{lane}] = {value}; r; }})"
                );
            }
            AmirRvalue::VectorShuffle { left, right, mask } => {
                let left = self.format_operand(left, func);
                let right = self.format_operand(right, func);
                let mask = mask.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
                let _ = write!(
                    self.output,
                    "{name}_shuffle({left}, {right}, (const uint8_t[16]){{{mask}}})"
                );
            }
            AmirRvalue::VectorBitmask { vector } => {
                let vector = self.format_operand(vector, func);
                let _ = write!(self.output, "ArVector_U8x16_bitmask({vector})");
            }
            AmirRvalue::VectorLoadUnaligned { source } => {
                let _ = write!(self.output, "{name}_load_unaligned(");
                self.emit_slice_data(source, func, "const void*");
                let _ = write!(self.output, ")");
            }
            AmirRvalue::VectorUnary { op, operand } => {
                let arg = self.format_operand(operand, func);
                let suffix = match op {
                    VectorUnaryOp::Abs => "abs",
                    VectorUnaryOp::Neg => "neg",
                    VectorUnaryOp::Sqrt => "sqrt",
                };
                let _ = write!(self.output, "{name}_{suffix}({arg})");
            }
            AmirRvalue::VectorShift { op, vector, amount } => {
                let vec = self.format_operand(vector, func);
                let amt = self.format_operand(amount, func);
                let suffix = match op {
                    VectorShiftOp::Shl => "shl",
                    VectorShiftOp::Shr => "shr",
                };
                let _ = write!(self.output, "{name}_{suffix}({vec}, {amt})");
            }
            AmirRvalue::VectorFma { a, b, c } => {
                let va = self.format_operand(a, func);
                let vb = self.format_operand(b, func);
                let vc = self.format_operand(c, func);
                let _ = write!(self.output, "{name}_mul_add({va}, {vb}, {vc})");
            }
            AmirRvalue::VectorReduce { op, vector } => {
                let vec_ty = self.operand_ty(func, vector);
                let vec_name = self.format_type(&vec_ty).into_owned();
                let vec = self.format_operand(vector, func);
                let suffix = match op {
                    VectorReduceOp::Add => "reduce_add",
                    VectorReduceOp::Min => "reduce_min",
                    VectorReduceOp::Max => "reduce_max",
                };
                let _ = write!(self.output, "{vec_name}_{suffix}({vec})");
            }
            _ => self.record_codegen_ice(func, "expected a vector operation"),
        }
    }
}
