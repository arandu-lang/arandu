//! Memory loads, borrows, slice descriptors, length queries, and allocation.

use arandu_middle::amir::{AmirOperand, AmirPlace};
use arandu_middle::types::{ArType, Primitive};
use cranelift_codegen::ir::{InstBuilder, Type, Value};

use super::super::FunctionTranslator;

impl<M: cranelift_module::Module> FunctionTranslator<'_, '_, M> {
    pub(super) fn translate_slice_view(&mut self, data: &AmirOperand, len: &AmirOperand) -> Value {
        let data = self.translate_operand(data, Some(self.ptr_type));
        let len = self.translate_operand(len, Some(self.ptr_type));
        self.materialize_slice_descriptor(data, len)
    }

    pub(super) fn translate_str_bytes(&mut self, source: &AmirOperand) -> Value {
        let (data, len) = self.translate_str_operand(source);
        self.materialize_slice_descriptor(data, len)
    }

    pub(super) fn translate_str_subslice(
        &mut self,
        source: &AmirOperand,
        start: &AmirOperand,
        len: &AmirOperand,
    ) -> Value {
        let (data, _) = self.translate_str_operand(source);
        let start = self.translate_operand(start, Some(self.ptr_type));
        let sub_data = self.builder.ins().iadd(data, start);
        let len = self.translate_operand(len, Some(self.ptr_type));
        self.materialize_slice_descriptor(sub_data, len)
    }

    pub(super) fn translate_slice_subslice(
        &mut self,
        slice: &AmirOperand,
        start: &AmirOperand,
        len: &AmirOperand,
        expected_ar_type: Option<&ArType>,
    ) -> Value {
        let descriptor = self.translate_operand(slice, Some(self.ptr_type));
        let data = self.builder.ins().load(
            self.ptr_type,
            cranelift_codegen::ir::MemFlagsData::new(),
            descriptor,
            0,
        );
        let start = self.translate_operand(start, Some(self.ptr_type));
        let elem_size = match expected_ar_type {
            Some(ArType::Slice(inner) | ArType::MutSlice(inner)) => {
                let element = self.type_info.type_interner().resolve(*inner);
                self.checked_layout(&element).size
            }
            _ => match self.get_operand_ar_type(slice) {
                ArType::Slice(inner) | ArType::MutSlice(inner) => {
                    let element = self.type_info.type_interner().resolve(inner);
                    self.checked_layout(&element).size
                }
                _ => 1,
            },
        };
        let width = self.builder.ins().iconst(self.ptr_type, elem_size as i64);
        let offset = self.builder.ins().imul(start, width);
        let data = self.builder.ins().iadd(data, offset);
        let len = self.translate_operand(len, Some(self.ptr_type));
        self.materialize_slice_descriptor(data, len)
    }

    pub(in crate::translator) fn translate_slice_data(&mut self, slice: &AmirOperand) -> Value {
        let descriptor = self.translate_operand(slice, Some(self.ptr_type));
        self.builder.ins().load(
            self.ptr_type,
            cranelift_codegen::ir::MemFlagsData::new(),
            descriptor,
            0,
        )
    }

    pub(super) fn translate_load(
        &mut self,
        place: &AmirPlace,
        expected_ty: Option<Type>,
        expected_ar_type: Option<&ArType>,
    ) -> Value {
        if place.projections.is_empty() {
            if matches!(expected_ar_type, Some(ArType::Void))
                || (expected_ty.is_none() && matches!(self.place_ar_ty(place), ArType::Void))
            {
                return self.poison_i32();
            }
            // Address-taken scalar: load from stack home (F2.0).
            if let Some(&slot) = self.local_stack_slots.get(&place.local) {
                let addr = self.builder.ins().stack_addr(self.ptr_type, slot, 0);
                let clif_ty = expected_ty.unwrap_or(self.ptr_type);
                self.builder.ins().load(
                    clif_ty,
                    cranelift_codegen::ir::MemFlagsData::new(),
                    addr,
                    0,
                )
            } else {
                match self.local_map.get(&place.local) {
                    Some(var) => self.builder.use_var(*var),
                    None => {
                        self.record_ice(
                            "use of undeclared AMIR local in codegen",
                            self.local_span(place.local),
                        );
                        self.poison_i32()
                    }
                }
            }
        } else {
            let (base_ptr, offset) = self.translate_place_address_for_load(place);
            let place_ty = expected_ar_type
                .cloned()
                .unwrap_or_else(|| self.place_ar_ty(place));
            if self.is_inline_aggregate_ty(&place_ty) {
                // Projected inline aggregates and slices are stored inline. Their value in
                // the single-slot JIT representation is the address of the sub-aggregate,
                // not the first scalar word.
                return if offset == 0 {
                    base_ptr
                } else {
                    self.builder.ins().iadd_imm_s(base_ptr, i64::from(offset))
                };
            }
            let clif_ty = expected_ty.unwrap_or(self.ptr_type);
            self.builder.ins().load(
                clif_ty,
                cranelift_codegen::ir::MemFlagsData::new(),
                base_ptr,
                offset,
            )
        }
    }

    pub(super) fn translate_borrow(&mut self, place: &AmirPlace) -> Value {
        let ty = self.local_ar_ty(place.local);
        let borrowed_ty = self.place_ar_ty(place);
        let local_is_memory = self.current_func.locals[place.local.as_usize()].is_memory;
        let has_stack_home = self.local_stack_slots.contains_key(&place.local);
        // BC.4a: Deref means base local already holds a materialised pointer
        // (heap/`ptr`/`&T`); address = use_var, never stack_addr of the slot.
        let through_ptr = place
            .projections
            .iter()
            .any(|p| matches!(p, arandu_middle::amir::AmirProjection::Deref));
        let is_memory_backed = through_ptr
            || has_stack_home
            || local_is_memory
            || !place.projections.is_empty()
            || matches!(
                ty,
                ArType::Tuple(_)
                    | ArType::Array(_, _)
                    | ArType::Slice(_)
                    | ArType::MutSlice(_)
                    | ArType::Primitive(Primitive::Str)
                    | ArType::Ref(_)
                    | ArType::RefMut(_)
                    | ArType::Ptr(_)
            )
            || matches!(
                ty,
                ArType::Named(sym_id, _) if matches!(
                    self.symbol_table.get(sym_id).kind,
                    arandu_middle::SymbolKind::Struct | arandu_middle::SymbolKind::Enum
                )
            );

        if is_memory_backed {
            // Aggregates are represented by a pointer value in the JIT. Their stack
            // home stores that pointer, so `&aggregate` must pass the stored value —
            // not the address of the stack slot containing it. The latter adds an
            // unintended level of indirection and corrupts field/index projection.
            if place.projections.is_empty()
                && matches!(
                    borrowed_ty,
                    ArType::Named(_, _)
                        | ArType::Array(_, _)
                        | ArType::Tuple(_)
                        | ArType::Slice(_)
                        | ArType::MutSlice(_)
                )
            {
                if let Some(&slot) = self.local_stack_slots.get(&place.local) {
                    let slot_addr = self.builder.ins().stack_addr(self.ptr_type, slot, 0);
                    return self.builder.ins().load(
                        self.ptr_type,
                        cranelift_codegen::ir::MemFlagsData::new(),
                        slot_addr,
                        0,
                    );
                }
                if let Some(&var) = self.local_map.get(&place.local) {
                    return self.builder.use_var(var);
                }
            }
            let (base_ptr, offset) = self.translate_place_address_for_load(place);
            if offset == 0 {
                base_ptr
            } else {
                let offset_val = self.builder.ins().iconst(self.ptr_type, offset as i64);
                self.builder.ins().iadd(base_ptr, offset_val)
            }
        } else {
            self.record_error(
                arandu_middle::DiagCode::U001FeatureNotSupported,
                "borrow of non-memory local without address_taken (F2.0 should mark is_memory)",
                self.local_span(place.local),
            );
            self.poison_i32()
        }
    }

    pub(super) fn translate_len(&mut self, op: &AmirOperand, expected_ty: Option<Type>) -> Value {
        let op_ty = self.get_operand_ar_type(op);
        let i64_ty = cranelift_codegen::ir::types::I64;
        let result_ty = expected_ty.unwrap_or(self.ptr_type);

        match op_ty {
            ArType::Array(len, _) => {
                let v = self.builder.ins().iconst(i64_ty, len as i64);
                self.cast_int_width(v, result_ty)
            }
            ArType::Primitive(Primitive::Str) => {
                // Dual-value Str ABI: reuse the str operand path for temps + literals.
                let (_, len_val) = self.translate_str_operand(op);
                self.cast_int_width(len_val, result_ty)
            }
            _ if op_ty
                .slice_abi_element(self.type_info.type_interner())
                .is_some() =>
            {
                // Slice fat pointer in memory: {ptr @0, len @pointer_width}.
                let base = self.translate_operand(op, Some(self.ptr_type));
                let len_off = self.ptr_type.bytes() as i32;
                let len_val = self.builder.ins().load(
                    self.ptr_type,
                    cranelift_codegen::ir::MemFlagsData::new(),
                    base,
                    len_off,
                );
                self.cast_int_width(len_val, result_ty)
            }
            _ => {
                self.record_ice(
                    format!("Len not supported for type {op_ty:?}"),
                    self.func_span(),
                );
                self.poison_i32()
            }
        }
    }

    /// Byte-count heap allocation via `malloc` (RC-RVALUE-GAPS).
    pub(super) fn translate_alloc(&mut self, op: &AmirOperand) -> Value {
        let size_val = self.translate_operand(op, Some(self.ptr_type));
        let Some(malloc_id) = self.malloc_func_id() else {
            return self.poison_i32();
        };
        let malloc_ref = self
            .module
            .declare_func_in_func(malloc_id, self.builder.func);
        let call = self.builder.ins().call(malloc_ref, &[size_val]);
        let ptr = self.builder.inst_results(call)[0];
        self.trap_if_null_for_nonzero_size(ptr, size_val);
        ptr
    }

    /// Dual-Locus linear TaskArena allocation (`ar_task_arena_alloc`, RFC 0043).
    pub(super) fn translate_arena_alloc(&mut self, size: u32, align: u32) -> Value {
        let Some(alloc_id) = self.resolve_function("ar_task_arena_alloc") else {
            self.record_ice(
                "missing ar_task_arena_alloc runtime import",
                self.func_span(),
            );
            return self.poison_i32();
        };
        let alloc_ref = self
            .module
            .declare_func_in_func(alloc_id, self.builder.func);
        let size_val = self
            .builder
            .ins()
            .iconst(self.ptr_type, i64::from(size.max(1)));
        let align_val = self
            .builder
            .ins()
            .iconst(self.ptr_type, i64::from(align.max(1)));
        let call = self.builder.ins().call(alloc_ref, &[size_val, align_val]);
        let ptr = self.builder.inst_results(call)[0];
        self.trap_if_null(ptr);
        ptr
    }

    /// Capture the current linear TaskArena checkpoint (`ar_task_arena_checkpoint`, RFC 0043).
    /// Address of `static mut` storage, defined once by the statics unit.
    pub(super) fn translate_static_addr(&mut self, symbol: arandu_middle::SymbolId) -> Value {
        let Some(name) = self
            .symbol_table
            .try_get(symbol)
            .map(|declaration| self.symbol_table.host_func_name(declaration).to_owned())
        else {
            self.record_ice("`static mut` symbol is missing", self.func_span());
            return self.poison_i32();
        };
        let data_id =
            match self
                .module
                .declare_data(&name, cranelift_module::Linkage::Import, true, false)
            {
                Ok(id) => id,
                Err(error) => {
                    self.record_ice(
                        format!("failed to declare `static mut` storage '{name}': {error}"),
                        self.func_span(),
                    );
                    return self.poison_i32();
                }
            };
        let local = self.module.declare_data_in_func(data_id, self.builder.func);
        self.builder.ins().symbol_value(self.ptr_type, local)
    }

    pub(super) fn translate_arena_checkpoint(&mut self) -> Value {
        let Some(checkpoint_id) = self.resolve_function("ar_task_arena_checkpoint") else {
            self.record_ice(
                "missing ar_task_arena_checkpoint runtime import",
                self.func_span(),
            );
            return self.poison_i32();
        };
        let checkpoint_ref = self
            .module
            .declare_func_in_func(checkpoint_id, self.builder.func);
        let call = self.builder.ins().call(checkpoint_ref, &[]);
        self.builder.inst_results(call)[0]
    }
}
