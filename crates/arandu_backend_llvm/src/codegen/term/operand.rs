use arandu_middle::Diagnostic;
use arandu_middle::amir::{AmirConstant, AmirOperand};
use arandu_middle::literal_pool::LiteralId;
use arandu_middle::types::ArType;

use super::super::{
    FuncEmitter, TypedValue, ensure_float_decimal, ice, parse_char_literal, quote_name, temp_name,
};

impl<'a, 'm> FuncEmitter<'a, 'm> {
    pub(in crate::codegen) fn operand(
        &mut self,
        operand: &AmirOperand,
        expected: &ArType,
    ) -> Result<TypedValue, Diagnostic> {
        match operand {
            AmirOperand::Constant(constant) => {
                let value = self.constant(constant, expected)?;
                self.coerce(value, expected)
            }
            AmirOperand::Copy(temp) | AmirOperand::Move(temp) => {
                let actual_ty = self.temp_type(*temp);
                if self.module.is_void(&actual_ty) {
                    return self
                        .coerce(TypedValue::new("void".to_owned(), String::new()), expected);
                }
                let override_ty = self.temp_llvm_ty[temp.as_usize()].clone();
                if let Some(slot) = self.temp_slot(*temp).map(str::to_owned) {
                    let ty_text = override_ty
                        .clone()
                        .map_or_else(|| self.module.llvm_ty(&actual_ty), Ok)?;
                    let align = self.module.align_of(&actual_ty);
                    let loaded = self.new_value();
                    self.writer.line(format!(
                        "{loaded} = load {ty_text}, ptr {slot}, align {align}"
                    ));
                    let mut loaded_value = TypedValue::new(ty_text, loaded);
                    if self.module.integer_width(&actual_ty).is_some() {
                        loaded_value =
                            loaded_value.with_source_signed(self.module.is_signed(&actual_ty));
                    }
                    return self.coerce(loaded_value, expected);
                }
                let value = if let Some(mut alias) = self.temp_values[temp.as_usize()].clone() {
                    // The alias carries the defining value's LLVM type; its
                    // signedness is this temp's AMIR type.
                    if self.module.integer_width(&actual_ty).is_some() {
                        alias = alias.with_source_signed(self.module.is_signed(&actual_ty));
                    }
                    return self.coerce(alias, expected);
                } else if temp.as_usize() == 0 {
                    self.return_value()
                        .ok_or_else(|| ice("return register is read before it is assigned"))?
                } else {
                    self.ensure_defined(*temp)?;
                    temp_name(*temp)
                };
                let llvm_ty = override_ty.map_or_else(|| self.module.llvm_ty(&actual_ty), Ok)?;
                let mut actual = TypedValue::new(llvm_ty, value);
                // Prefer AMIR temp signedness: `u8 as u32` must zext, not sext.
                if self.module.integer_width(&actual_ty).is_some() {
                    actual = actual.with_source_signed(self.module.is_signed(&actual_ty));
                }
                self.coerce(actual, expected)
            }
            AmirOperand::FunctionRef(symbol) | AmirOperand::GlobalRef(symbol) => {
                if self.module.is_internal(*symbol) && !self.module.is_defined_in_cgu(*symbol) {
                    self.module.require_internal_func_declaration(*symbol)?;
                }
                let value = TypedValue::new(
                    "ptr".to_owned(),
                    format!("@{}", quote_name(&self.module.function_name(*symbol))),
                );
                self.coerce(value, expected)
            }
        }
    }

    pub(super) fn constant(
        &self,
        constant: &AmirConstant,
        expected: &ArType,
    ) -> Result<TypedValue, Diagnostic> {
        let expected_text = self.module.llvm_ty(expected)?;
        if expected_text == "void" || self.module.is_void(expected) {
            return Ok(TypedValue::new("void".to_owned(), String::new()));
        }
        match constant {
            AmirConstant::Bool(value) => {
                // `true`/`false` are i1 tokens; integer projections (ToStr →
                // `ar_jit_bool_to_str(i8, ...)`) need numeric 0/1 literals.
                let literal = if expected_text == "i1" {
                    if *value { "true" } else { "false" }
                } else if *value {
                    "1"
                } else {
                    "0"
                };
                Ok(TypedValue::new(expected_text, literal.to_owned()))
            }
            AmirConstant::Nil => {
                if expected_text == "ptr" {
                    Ok(TypedValue::new("ptr".to_owned(), "null".to_owned()))
                } else if self.module.integer_width(expected).is_some() {
                    Ok(TypedValue::new(expected_text, "0".to_owned()))
                } else {
                    // An unwrapped `nil` only reaches a value type on a path
                    // the program never takes; any value of the type will do.
                    Ok(TypedValue::new(expected_text, "zeroinitializer".to_owned()))
                }
            }
            AmirConstant::Pool(id) => self.literal(*id, expected, &expected_text),
        }
    }

    pub(super) fn literal(
        &self,
        id: LiteralId,
        expected: &ArType,
        expected_text: &str,
    ) -> Result<TypedValue, Diagnostic> {
        use arandu_middle::literal_pool::AmirLiteralEntry;
        match self.module.program.literal_pool.get(id) {
            AmirLiteralEntry::Int(text) => {
                let value = arandu_middle::literal_pool::parse_int_literal(text)
                    .ok_or_else(|| ice(format!("invalid integer literal {text:?}")))?;
                let width = self
                    .module
                    .integer_width(expected)
                    .or_else(|| {
                        if expected_text == "ptr" {
                            Some(self.module.layout.pointer_width())
                        } else {
                            None
                        }
                    })
                    .unwrap_or(32);
                let masked = if width >= 128 {
                    value as u128
                } else {
                    (value as u128) & ((1u128 << width) - 1)
                };
                let rendered = if expected_text == "float" || expected_text == "double" {
                    format!("{masked}.0")
                } else {
                    masked.to_string()
                };
                // Record the literal's AMIR signedness like temps do: a `u64`
                // literal cast to float must use uitofp, not the i64 default.
                Ok(self.typed_from_ar(expected_text.to_owned(), rendered, expected))
            }
            AmirLiteralEntry::Float(text) => {
                let value = arandu_middle::literal_pool::parse_float_literal(text)
                    .ok_or_else(|| ice(format!("invalid float literal {text:?}")))?;
                // Keep the literal's true LLVM floating-point type so callers
                // (e.g. `real as u8` forwarded to a constant) run `coerce`
                // instead of emitting a float literal with an integer type.
                // LLVM IR rejects decimal literals for `float` (f32) that are
                // not exact in single precision; hex `0x<f64 bits>` of the
                // promoted f32 value is always exact and accepted by LLVM.
                let is_f32 = expected_text == "float";
                let float_ty = if is_f32 { "float" } else { "double" };
                let rendered = if is_f32 {
                    format!("0x{:016X}", f64::from(value as f32).to_bits())
                } else if !value.is_finite() {
                    format!("0x{:016X}", value.to_bits())
                } else {
                    ensure_float_decimal(&format!("{value:?}"))
                };
                Ok(TypedValue::new(float_ty.to_owned(), rendered))
            }
            AmirLiteralEntry::FloatBits(value) => {
                let is_f32 = expected_text == "float" || value.ty().bit_width() == 32;
                let float_ty = if is_f32 { "float" } else { "double" };
                let rendered = if is_f32 {
                    let f = if value.ty().bit_width() == 32 {
                        f32::from_bits(value.bits() as u32)
                    } else {
                        f64::from_bits(value.bits()) as f32
                    };
                    format!("0x{:016X}", f64::from(f).to_bits())
                } else {
                    let d = f64::from_bits(value.bits());
                    if !d.is_finite() {
                        format!("0x{:016X}", d.to_bits())
                    } else {
                        ensure_float_decimal(&format!("{d:?}"))
                    }
                };
                Ok(TypedValue::new(float_ty.to_owned(), rendered))
            }
            AmirLiteralEntry::Char(text) => {
                let ch = parse_char_literal(text)
                    .ok_or_else(|| ice(format!("invalid char literal {text:?}")))?;
                Ok(TypedValue::new(
                    expected_text.to_owned(),
                    u32::from(ch).to_string(),
                ))
            }
            AmirLiteralEntry::Str(_) | AmirLiteralEntry::Bytes(_) => {
                let index = id.0;
                let (name, length) = self.module.string_global(index)?;
                if expected_text == "ptr" {
                    Ok(TypedValue::new(
                        "ptr",
                        format!(
                            "getelementptr inbounds ([{} x i8], ptr {name}, i64 0, i64 0)",
                            length + 1
                        ),
                    ))
                } else if expected_text == self.module.fat_ptr_llvm_ty() {
                    let len_ty = self.module.ptr_int_ty();
                    Ok(TypedValue::new(
                        expected_text.to_owned(),
                        format!("{{ ptr {name}, {len_ty} {length} }}"),
                    ))
                } else if self.module.is_pointer(expected) {
                    Ok(TypedValue::new(
                        "ptr",
                        format!(
                            "getelementptr inbounds ([{} x i8], ptr {name}, i64 0, i64 0)",
                            length + 1
                        ),
                    ))
                } else {
                    Err(ice(format!(
                        "LLVM backend cannot use a string literal as {expected:?}"
                    )))
                }
            }
        }
    }
}
