use arandu_middle::amir::local::TempId;
use arandu_middle::amir::value::AmirOperand;
use arandu_middle::intrinsics::IntrinsicKind;
use arandu_middle::types::{ArType, Primitive};
use wasm_encoder::{BlockType, Instruction};

use super::FuncTranslator;
use crate::types::{self, Shape};

impl<'a> FuncTranslator<'a> {
    /// Emit a call instruction.
    pub(super) fn emit_call(
        &mut self,
        lhs: Option<TempId>,
        callee: &AmirOperand,
        args: &[AmirOperand],
    ) {
        if let AmirOperand::FunctionRef(sym) = callee {
            if let Some(sym_def) = self.symbols.try_get(*sym) {
                if sym_def.name == "ar_rt_cpu_has_feature" {
                    if let Some(tag_arg) = args.first() {
                        let u32_ty = self.interner.intern(ArType::Primitive(Primitive::U32));
                        self.emit_operand(tag_arg, u32_ty);
                        self.code.push(Instruction::Drop);
                    }
                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        self.code.push(Instruction::I32Const(0));
                        self.code.push(Instruction::LocalSet(local));
                    }
                    return;
                }
                if sym_def.name == "ar_rt_alloc_aligned" {
                    if let Some(size_arg) = args.first() {
                        let usize_ty = self.interner.intern(ArType::Primitive(Primitive::USize));
                        // Cells guarantee CELL_ALIGNMENT. A larger request
                        // reports allocation failure (null), like the C
                        // runtime's invalid-layout path, instead of returning
                        // a silently under-aligned pointer.
                        if let Some(align_arg) = args.get(1) {
                            self.emit_operand(align_arg, usize_ty);
                            self.code
                                .push(Instruction::I32Const(crate::memory::CELL_ALIGNMENT));
                            self.code.push(Instruction::I32GtU);
                            self.code.push(Instruction::If(BlockType::Result(
                                wasm_encoder::ValType::I32,
                            )));
                            self.code.push(Instruction::I32Const(0));
                            self.code.push(Instruction::Else);
                            self.emit_operand(size_arg, usize_ty);
                            self.code.push(Instruction::Call(self.alloc_func_idx));
                            self.code.push(Instruction::End);
                        } else {
                            self.emit_operand(size_arg, usize_ty);
                            self.code.push(Instruction::Call(self.alloc_func_idx));
                        }
                        if let Some(temp) = lhs {
                            let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                            self.code.push(Instruction::LocalSet(local));
                        } else {
                            self.code.push(Instruction::Drop);
                        }
                    }
                    return;
                }
                if sym_def.name == "ar_rt_free_aligned" {
                    if let Some(ptr_arg) = args.first() {
                        let ptr_ty = self.interner.intern(ArType::Primitive(Primitive::USize));
                        self.emit_operand(ptr_arg, ptr_ty);
                        self.code.push(Instruction::Call(self.free_func_idx));
                    }
                    return;
                }
                if sym_def.name == "ar_rt_realloc_aligned" {
                    if let (Some(ptr_arg), Some(old_arg), Some(new_arg), Some(align_arg)) =
                        (args.first(), args.get(1), args.get(2), args.get(3))
                    {
                        let usize_ty = self.interner.intern(ArType::Primitive(Primitive::USize));
                        self.emit_operand(ptr_arg, usize_ty);
                        self.code.push(Instruction::LocalSet(self.scratch));
                        self.emit_operand(old_arg, usize_ty);
                        self.code.push(Instruction::LocalSet(self.scratch_b));
                        self.emit_operand(new_arg, usize_ty);
                        self.code.push(Instruction::LocalSet(self.scratch_c));
                        self.emit_operand(align_arg, usize_ty);
                        self.code.push(Instruction::LocalSet(self.scratch_d));

                        // Reject zero, non-power-of-two, or > CELL_ALIGNMENT requests.
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::I32Eqz);
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code
                            .push(Instruction::I32Const(crate::memory::CELL_ALIGNMENT));
                        self.code.push(Instruction::I32GtU);
                        self.code.push(Instruction::I32Or);
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::I32Const(1));
                        self.code.push(Instruction::I32Sub);
                        self.code.push(Instruction::I32And);
                        self.code.push(Instruction::I32Or);
                        self.code.push(Instruction::If(BlockType::Result(
                            wasm_encoder::ValType::I32,
                        )));
                        self.code.push(Instruction::I32Const(0));
                        self.code.push(Instruction::Else);
                        self.code.push(Instruction::LocalGet(self.scratch_c));
                        self.code.push(Instruction::I32Eqz);
                        self.code.push(Instruction::If(BlockType::Result(
                            wasm_encoder::ValType::I32,
                        )));
                        self.code.push(Instruction::LocalGet(self.scratch));
                        self.code.push(Instruction::Call(self.free_func_idx));
                        self.code.push(Instruction::I32Const(0));
                        self.code.push(Instruction::Else);
                        // Reuse scratch_d to hold new_ptr after alignment check.
                        self.code.push(Instruction::LocalGet(self.scratch_c));
                        self.code.push(Instruction::Call(self.alloc_func_idx));
                        self.code.push(Instruction::LocalSet(self.scratch_d));
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::If(BlockType::Empty));
                        self.code.push(Instruction::LocalGet(self.scratch));
                        self.code.push(Instruction::I32Const(0));
                        self.code.push(Instruction::I32Ne);
                        self.code.push(Instruction::LocalGet(self.scratch_b));
                        self.code.push(Instruction::I32Const(0));
                        self.code.push(Instruction::I32GtU);
                        self.code.push(Instruction::I32And);
                        self.code.push(Instruction::If(BlockType::Empty));
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::LocalGet(self.scratch));
                        // copy_len = min(old_size, new_size)
                        self.code.push(Instruction::LocalGet(self.scratch_b));
                        self.code.push(Instruction::LocalGet(self.scratch_c));
                        self.code.push(Instruction::I32LtU);
                        self.code.push(Instruction::If(BlockType::Result(
                            wasm_encoder::ValType::I32,
                        )));
                        self.code.push(Instruction::LocalGet(self.scratch_b));
                        self.code.push(Instruction::Else);
                        self.code.push(Instruction::LocalGet(self.scratch_c));
                        self.code.push(Instruction::End);
                        self.code.push(Instruction::MemoryCopy {
                            src_mem: 0,
                            dst_mem: 0,
                        });
                        self.code.push(Instruction::LocalGet(self.scratch));
                        self.code.push(Instruction::Call(self.free_func_idx));
                        self.code.push(Instruction::End);
                        self.code.push(Instruction::End);
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::End);
                        self.code.push(Instruction::End);
                        if let Some(temp) = lhs {
                            let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                            self.code.push(Instruction::LocalSet(local));
                        } else {
                            self.code.push(Instruction::Drop);
                        }
                    }
                    return;
                }
                if let Some(kind) =
                    IntrinsicKind::from_declared_name(&sym_def.name, sym_def.lang_item)
                    && self.emit_intrinsic_call(
                        kind,
                        sym_def.name == "fma"
                            || sym_def.name == "sqrt"
                            || sym_def.name.ends_with("64"),
                        lhs,
                        args,
                    )
                {
                    return;
                }
            }
            if let Some(&func_idx) = self.func_index_map.get(sym) {
                let callee = self
                    .functions
                    .iter()
                    .find(|function| function.symbol == *sym);
                for (index, arg) in args.iter().enumerate() {
                    // Nil can stand for either unit or a nullable value. Its
                    // ABI shape comes from the declared parameter, not Nil.
                    let arg_ty = callee
                        .and_then(|function| {
                            function
                                .params
                                .get(index)
                                .map(|temp| function.temps[temp.as_usize()].ty)
                        })
                        .or_else(|| {
                            self.extern_functions
                                .get(sym)
                                .and_then(|(params, _)| params.get(index))
                                .map(|ty| self.interner.intern(ty.clone()))
                        })
                        .unwrap_or_else(|| self.operand_arity_ty(arg));
                    if types::shape(arg_ty, self.interner, self.layout_engine.data_layout)
                        == Shape::Empty
                    {
                        continue;
                    }
                    self.emit_operand(arg, arg_ty);
                }
                self.code.push(Instruction::Call(func_idx));
                self.store_call_result(lhs);
                return;
            }
        }
        if let AmirOperand::Copy(temp) | AmirOperand::Move(temp) = callee {
            let func_ty = self.func.temps[temp.as_usize()].ty;
            if let (ArType::Func(params, _), Some(&type_index)) = (
                self.interner.resolve(func_ty),
                self.indirect_type_indices.get(&func_ty),
            ) {
                let params = self.interner.type_args(params);
                for (arg, &arg_ty) in args.iter().zip(&params) {
                    if types::shape(arg_ty, self.interner, self.layout_engine.data_layout)
                        == Shape::Empty
                    {
                        continue;
                    }
                    self.emit_operand(arg, arg_ty);
                }
                // The value is the target's index in the function table.
                self.emit_operand(callee, func_ty);
                self.code.push(Instruction::CallIndirect {
                    type_index,
                    table_index: 0,
                });
                self.store_call_result(lhs);
                return;
            }
        }
        self.code.push(Instruction::Unreachable);
    }

    fn store_call_result(&mut self, lhs: Option<TempId>) {
        let Some(temp) = lhs else {
            return;
        };
        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
        let shape = types::shape(
            self.func.temps[temp.as_usize()].ty,
            self.interner,
            self.layout_engine.data_layout,
        );
        match shape {
            Shape::Scalar => {
                self.code.push(Instruction::LocalSet(local));
                if let Some(slot) = self.current_returned_home {
                    self.adopt_returned_home(slot, local);
                }
            }
            Shape::Fat => {
                self.code.push(Instruction::LocalSet(local + 1));
                self.code.push(Instruction::LocalSet(local));
            }
            Shape::Empty => {}
        }
    }

    /// Emit an intrinsic function call inline.
    fn emit_intrinsic_call(
        &mut self,
        kind: IntrinsicKind,
        wide: bool,
        lhs: Option<TempId>,
        args: &[AmirOperand],
    ) -> bool {
        match kind {
            IntrinsicKind::Atomic(..)
            | IntrinsicKind::AtomicFence(..)
            | IntrinsicKind::AtomicCompilerFence(..) => self.emit_atomic_intrinsic(kind, lhs, args),
            IntrinsicKind::RotateLeft | IntrinsicKind::RotateRight | IntrinsicKind::SwapBytes => {
                let Some(argument) = args.first() else {
                    return true;
                };
                let value_ty = self.interner.intern(ArType::Primitive(if wide {
                    Primitive::U64
                } else {
                    Primitive::U32
                }));
                self.emit_operand(argument, value_ty);
                if kind == IntrinsicKind::SwapBytes {
                    // wasm has no byte swap: exchange adjacent bytes (and, for
                    // 64-bit, adjacent half-words), then rotate the halves.
                    let scratch = if wide { self.scratch_i64 } else { self.scratch };
                    let stages: &[(u32, u64)] = if wide {
                        &[(8, 0x00ff_00ff_00ff_00ff), (16, 0x0000_ffff_0000_ffff)]
                    } else {
                        &[(8, 0x00ff_00ff)]
                    };
                    for &(shift, mask) in stages {
                        self.code.push(Instruction::LocalSet(scratch));
                        self.code.push(Instruction::LocalGet(scratch));
                        if wide {
                            let mask = i64::from_ne_bytes(mask.to_ne_bytes());
                            self.code.push(Instruction::I64Const(i64::from(shift)));
                            self.code.push(Instruction::I64ShrU);
                            self.code.push(Instruction::I64Const(mask));
                            self.code.push(Instruction::I64And);
                            self.code.push(Instruction::LocalGet(scratch));
                            self.code.push(Instruction::I64Const(mask));
                            self.code.push(Instruction::I64And);
                            self.code.push(Instruction::I64Const(i64::from(shift)));
                            self.code.push(Instruction::I64Shl);
                            self.code.push(Instruction::I64Or);
                        } else {
                            let bytes = mask.to_le_bytes();
                            let mask = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                            let shift = i32::try_from(shift).unwrap_or(0);
                            self.code.push(Instruction::I32Const(shift));
                            self.code.push(Instruction::I32ShrU);
                            self.code.push(Instruction::I32Const(mask));
                            self.code.push(Instruction::I32And);
                            self.code.push(Instruction::LocalGet(scratch));
                            self.code.push(Instruction::I32Const(mask));
                            self.code.push(Instruction::I32And);
                            self.code.push(Instruction::I32Const(shift));
                            self.code.push(Instruction::I32Shl);
                            self.code.push(Instruction::I32Or);
                        }
                    }
                    if wide {
                        self.code.push(Instruction::I64Const(32));
                        self.code.push(Instruction::I64Rotl);
                    } else {
                        self.code.push(Instruction::I32Const(16));
                        self.code.push(Instruction::I32Rotl);
                    }
                } else {
                    // wasm rotations take the amount modulo the width.
                    let amount_ty = self.interner.intern(ArType::Primitive(Primitive::U32));
                    if let Some(amount) = args.get(1) {
                        self.emit_operand(amount, amount_ty);
                    } else {
                        self.code.push(Instruction::I32Const(0));
                    }
                    let left = kind == IntrinsicKind::RotateLeft;
                    if wide {
                        self.code.push(Instruction::I64ExtendI32U);
                        self.code.push(if left {
                            Instruction::I64Rotl
                        } else {
                            Instruction::I64Rotr
                        });
                    } else {
                        self.code.push(if left {
                            Instruction::I32Rotl
                        } else {
                            Instruction::I32Rotr
                        });
                    }
                }
                if let Some(destination) = lhs {
                    let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                    self.code.push(Instruction::LocalSet(local));
                } else {
                    self.code.push(Instruction::Drop);
                }
                true
            }
            IntrinsicKind::Fma => {
                if args.len() == 3 {
                    let float_ty = self.interner.intern(ArType::Primitive(if wide {
                        Primitive::F64
                    } else {
                        Primitive::F32
                    }));
                    self.emit_operand(&args[0], float_ty);
                    self.emit_operand(&args[1], float_ty);
                    self.code.push(if wide {
                        Instruction::F64Mul
                    } else {
                        Instruction::F32Mul
                    });
                    self.emit_operand(&args[2], float_ty);
                    self.code.push(if wide {
                        Instruction::F64Add
                    } else {
                        Instruction::F32Add
                    });
                    if let Some(destination) = lhs {
                        let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::Sqrt => {
                if let Some(argument) = args.first() {
                    let float_ty = self.interner.intern(ArType::Primitive(if wide {
                        Primitive::F64
                    } else {
                        Primitive::F32
                    }));
                    self.emit_operand(argument, float_ty);
                    self.code.push(if wide {
                        Instruction::F64Sqrt
                    } else {
                        Instruction::F32Sqrt
                    });
                    if let Some(destination) = lhs {
                        let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::SpinLoopHint => {
                // Wasm MVP has no pause instruction; emit a safe no-op.
                true
            }
            IntrinsicKind::FloatToBits(width) => {
                if let Some(argument) = args.first() {
                    let (arg_ty, inst) = match width {
                        arandu_middle::intrinsics::FloatWidth::F64 => (
                            self.interner.intern(ArType::Primitive(Primitive::F64)),
                            Instruction::I64ReinterpretF64,
                        ),
                        arandu_middle::intrinsics::FloatWidth::F32 => (
                            self.interner.intern(ArType::Primitive(Primitive::F32)),
                            Instruction::I32ReinterpretF32,
                        ),
                    };
                    self.emit_operand(argument, arg_ty);
                    self.code.push(inst);
                    if let Some(destination) = lhs {
                        let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::FloatFromBits(width) => {
                if let Some(argument) = args.first() {
                    let (arg_ty, inst) = match width {
                        arandu_middle::intrinsics::FloatWidth::F64 => (
                            self.interner.intern(ArType::Primitive(Primitive::U64)),
                            Instruction::F64ReinterpretI64,
                        ),
                        arandu_middle::intrinsics::FloatWidth::F32 => (
                            self.interner.intern(ArType::Primitive(Primitive::U32)),
                            Instruction::F32ReinterpretI32,
                        ),
                    };
                    self.emit_operand(argument, arg_ty);
                    self.code.push(inst);
                    if let Some(destination) = lhs {
                        let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::Likely | IntrinsicKind::Unlikely => {
                if let (Some(argument), Some(destination)) = (args.first(), lhs) {
                    let bool_ty = self.interner.intern(ArType::Primitive(Primitive::Bool));
                    self.emit_operand(argument, bool_ty);
                    let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                    self.code.push(Instruction::LocalSet(local));
                }
                true
            }
            IntrinsicKind::OverflowArithmetic(op, arith_int) => {
                if args.len() == 2 {
                    self.emit_overflow_arithmetic_intrinsic(op, arith_int, lhs, args);
                }
                true
            }
            IntrinsicKind::SaturatingArithmetic(op, arith_int) => {
                if args.len() == 2 {
                    self.emit_saturating_arithmetic_intrinsic(op, arith_int, lhs, args);
                }
                true
            }
            IntrinsicKind::CountOnes
            | IntrinsicKind::LeadingZeros
            | IntrinsicKind::TrailingZeros
            | IntrinsicKind::ReverseBits => {
                if let Some(argument) = args.first() {
                    let input_ty = self.interner.intern(ArType::Primitive(if wide {
                        Primitive::U64
                    } else {
                        Primitive::U32
                    }));
                    self.emit_operand(argument, input_ty);
                    if kind == IntrinsicKind::ReverseBits {
                        let scratch = if wide { self.scratch_i64 } else { self.scratch };
                        for (shift, mask) in [
                            (1i32, 0x5555_5555_5555_5555u64),
                            (2, 0x3333_3333_3333_3333),
                            (4, 0x0f0f_0f0f_0f0f_0f0f),
                            (8, 0x00ff_00ff_00ff_00ff),
                            (16, 0x0000_ffff_0000_ffff),
                            (32, 0x0000_0000_ffff_ffff),
                        ]
                        .into_iter()
                        .take(if wide { 6 } else { 5 })
                        {
                            self.code.push(Instruction::LocalSet(scratch));
                            self.code.push(Instruction::LocalGet(scratch));
                            if wide {
                                self.code.push(Instruction::I64Const(i64::from(shift)));
                                self.code.push(Instruction::I64ShrU);
                                self.code.push(Instruction::I64Const(i64::from_ne_bytes(
                                    mask.to_ne_bytes(),
                                )));
                                self.code.push(Instruction::I64And);
                            } else {
                                self.code.push(Instruction::I32Const(shift));
                                self.code.push(Instruction::I32ShrU);
                                let bytes = mask.to_le_bytes();
                                self.code.push(Instruction::I32Const(i32::from_le_bytes([
                                    bytes[0], bytes[1], bytes[2], bytes[3],
                                ])));
                                self.code.push(Instruction::I32And);
                            }
                            self.code.push(Instruction::LocalGet(scratch));
                            if wide {
                                self.code.push(Instruction::I64Const(i64::from_ne_bytes(
                                    mask.to_ne_bytes(),
                                )));
                                self.code.push(Instruction::I64And);
                                self.code.push(Instruction::I64Const(i64::from(shift)));
                                self.code.push(Instruction::I64Shl);
                                self.code.push(Instruction::I64Or);
                            } else {
                                let bytes = mask.to_le_bytes();
                                self.code.push(Instruction::I32Const(i32::from_le_bytes([
                                    bytes[0], bytes[1], bytes[2], bytes[3],
                                ])));
                                self.code.push(Instruction::I32And);
                                self.code.push(Instruction::I32Const(shift));
                                self.code.push(Instruction::I32Shl);
                                self.code.push(Instruction::I32Or);
                            }
                        }
                    } else {
                        self.code.push(match (wide, kind) {
                            (true, IntrinsicKind::CountOnes) => Instruction::I64Popcnt,
                            (true, IntrinsicKind::LeadingZeros) => Instruction::I64Clz,
                            (true, _) => Instruction::I64Ctz,
                            (false, IntrinsicKind::CountOnes) => Instruction::I32Popcnt,
                            (false, IntrinsicKind::LeadingZeros) => Instruction::I32Clz,
                            (false, _) => Instruction::I32Ctz,
                        });
                        if wide {
                            self.code.push(Instruction::I32WrapI64);
                        }
                    }
                    if let Some(destination) = lhs {
                        let local = self.temp_local.get(&destination).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::Abort | IntrinsicKind::AbortWithMessage => {
                self.code.push(Instruction::Unreachable);
                true
            }
            IntrinsicKind::BlackBox => {
                if let Some(arg) = args.first() {
                    let arg_ty = self.operand_arity_ty(arg);
                    self.emit_black_box_value(arg, arg_ty);
                    let shape = types::shape(arg_ty, self.interner, self.layout_engine.data_layout);
                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        match shape {
                            Shape::Scalar => self.code.push(Instruction::LocalSet(local)),
                            Shape::Fat => {
                                self.code.push(Instruction::LocalSet(local + 1));
                                self.code.push(Instruction::LocalSet(local));
                            }
                            Shape::Empty => {}
                        }
                    } else {
                        match shape {
                            Shape::Scalar => self.code.push(Instruction::Drop),
                            Shape::Fat => {
                                self.code.push(Instruction::Drop);
                                self.code.push(Instruction::Drop);
                            }
                            Shape::Empty => {}
                        }
                    }
                }
                true
            }
            IntrinsicKind::AddressOf => {
                if let Some(arg) = args.first()
                    && let Some(temp) = lhs
                {
                    let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                    let arg_ty = self.operand_arity_ty(arg);
                    self.emit_operand_to_local(arg, arg_ty, local);
                }
                true
            }
            IntrinsicKind::PtrRead => {
                if let Some(arg) = args.first() {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    self.emit_operand(arg, int_ty);
                    if let Some(temp) = lhs {
                        let temp_ty = self.func.temps[temp.as_usize()].ty;
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        if self.is_owned_aggregate(temp_ty) {
                            let size = self.layout_of_id(temp_ty).size as i32;
                            self.code.push(Instruction::LocalSet(self.scratch_c));
                            self.alloc_cell(size);
                            self.code.push(Instruction::LocalGet(self.scratch));
                            self.code.push(Instruction::LocalSet(self.scratch_b));
                            self.code.push(Instruction::LocalGet(self.scratch_b));
                            self.code.push(Instruction::LocalGet(self.scratch_c));
                            self.code.push(Instruction::I32Const(size));
                            self.code.push(Instruction::MemoryCopy {
                                src_mem: 0,
                                dst_mem: 0,
                            });
                            self.code.push(Instruction::LocalGet(self.scratch_b));
                        } else {
                            self.emit_load_value_at(temp_ty, 0);
                        }
                        let shape =
                            types::shape(temp_ty, self.interner, self.layout_engine.data_layout);
                        match shape {
                            Shape::Scalar => {
                                self.code.push(Instruction::LocalSet(local));
                            }
                            Shape::Fat => {
                                self.code.push(Instruction::LocalSet(local + 1));
                                self.code.push(Instruction::LocalSet(local));
                            }
                            Shape::Empty => {}
                        }
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::PtrWrite => {
                if args.len() >= 2 {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    let base_ty = self.operand_arity_ty(&args[0]);
                    let val_ty = self
                        .strip_ref(base_ty)
                        .unwrap_or_else(|| self.operand_arity_ty(&args[1]));
                    if matches!(self.interner.resolve(val_ty), ArType::Void | ArType::Never)
                        || self.layout_of_id(val_ty).size == 0
                    {
                        return true;
                    }
                    self.emit_operand(&args[0], int_ty);
                    if self.is_owned_aggregate(val_ty) {
                        let size = self.layout_of_id(val_ty).size as i32;
                        self.code.push(Instruction::LocalSet(self.scratch_b));
                        self.emit_operand(&args[1], val_ty);
                        self.code.push(Instruction::LocalSet(self.scratch));
                        self.code.push(Instruction::LocalGet(self.scratch_b));
                        self.code.push(Instruction::LocalGet(self.scratch));
                        self.code.push(Instruction::I32Const(size));
                        self.code.push(Instruction::MemoryCopy {
                            src_mem: 0,
                            dst_mem: 0,
                        });
                    } else {
                        self.emit_operand(&args[1], val_ty);
                        self.emit_store_value_at(val_ty, 0);
                    }
                }
                true
            }
            IntrinsicKind::CopyNonOverlapping => {
                if args.len() >= 3 {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    let base_ty = self.operand_arity_ty(&args[0]);
                    let pointee_ty = self.strip_ref(base_ty).unwrap_or(int_ty);
                    let elem_size = self.layout_of_id(pointee_ty).size as i32;
                    if elem_size == 0 {
                        return true;
                    }
                    self.emit_operand(&args[0], int_ty);
                    self.emit_operand(&args[1], int_ty);
                    self.emit_operand(&args[2], int_ty);
                    if elem_size != 1 {
                        self.code.push(Instruction::I32Const(elem_size));
                        self.code.push(Instruction::I32Mul);
                    }
                    self.code.push(Instruction::MemoryCopy {
                        src_mem: 0,
                        dst_mem: 0,
                    });
                }
                true
            }
            IntrinsicKind::WriteBytes => {
                if args.len() >= 3 {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    let u8_ty = self.interner.intern(ArType::Primitive(Primitive::U8));
                    let base_ty = self.operand_arity_ty(&args[0]);
                    let pointee_ty = self.strip_ref(base_ty).unwrap_or(u8_ty);
                    let elem_size = self.layout_of_id(pointee_ty).size as i32;
                    if elem_size == 0 {
                        return true;
                    }
                    self.emit_operand(&args[0], int_ty);
                    self.emit_operand(&args[1], u8_ty);
                    self.emit_operand(&args[2], int_ty);
                    if elem_size != 1 {
                        self.code.push(Instruction::I32Const(elem_size));
                        self.code.push(Instruction::I32Mul);
                    }
                    self.code.push(Instruction::MemoryFill(0));
                }
                true
            }
            IntrinsicKind::PtrOffset => {
                if args.len() >= 2 {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    self.emit_operand(&args[0], int_ty);
                    self.emit_operand(&args[1], int_ty);

                    let base_ty = self.operand_arity_ty(&args[0]);
                    let pointee_ty = self.strip_ref(base_ty).unwrap_or(int_ty);
                    let elem_size = self.layout_of_id(pointee_ty).size.max(1) as i32;

                    self.code.push(Instruction::I32Const(elem_size));
                    self.code.push(Instruction::I32Mul);
                    self.code.push(Instruction::I32Add);

                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::SizeOf | IntrinsicKind::AlignOf => {
                // Residual only — the AMIR fold normally resolves this. The
                // intrinsic operates on the host `int`, so its size and
                // alignment are the target pointer width (wasm32: 4).
                let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                let layout = self.layout_of_id(int_ty);
                let val = if kind == IntrinsicKind::SizeOf {
                    layout.size
                } else {
                    layout.align
                } as i32;
                if let Some(temp) = lhs {
                    let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                    self.code.push(Instruction::I32Const(val));
                    self.code.push(Instruction::LocalSet(local));
                }
                true
            }
            IntrinsicKind::SliceFromRaw => {
                if args.len() >= 2 {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    if let Some(temp) = lhs {
                        let (data_arg, len_arg) = if args.len() >= 3 {
                            (&args[1], &args[2])
                        } else {
                            (&args[0], &args[1])
                        };
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        self.emit_operand(data_arg, int_ty);
                        self.code.push(Instruction::LocalSet(local));
                        self.emit_operand(len_arg, int_ty);
                        self.code.push(Instruction::LocalSet(local + 1));
                    }
                }
                true
            }
            IntrinsicKind::SliceLen => {
                if let Some(arg) = args.first() {
                    match arg {
                        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                            let base = self.temp_local.get(t).copied().unwrap_or(0);
                            self.code.push(Instruction::LocalGet(base + 1));
                        }
                        _ => {
                            self.code.push(Instruction::I32Const(0));
                        }
                    }
                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::SliceData => {
                if let Some(arg) = args.first() {
                    match arg {
                        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                            let base = self.temp_local.get(t).copied().unwrap_or(0);
                            self.code.push(Instruction::LocalGet(base));
                        }
                        _ => {
                            self.code.push(Instruction::I32Const(0));
                        }
                    }
                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        self.code.push(Instruction::LocalSet(local));
                    } else {
                        self.code.push(Instruction::Drop);
                    }
                }
                true
            }
            IntrinsicKind::SliceSubslice | IntrinsicKind::StrSubslice => {
                if args.len() >= 3 {
                    let int_ty = self.interner.intern(ArType::Primitive(Primitive::Int));
                    let slice_ty = self.operand_arity_ty(&args[0]);
                    let elem_ty = match self.interner.resolve(slice_ty) {
                        ArType::Slice(inner) | ArType::MutSlice(inner) => inner,
                        ArType::Ref(inner) | ArType::RefMut(inner) => {
                            match self.interner.resolve(inner) {
                                ArType::Slice(elem) | ArType::MutSlice(elem) => elem,
                                _ => slice_ty,
                            }
                        }
                        _ => slice_ty,
                    };
                    let elem_size = if matches!(kind, IntrinsicKind::StrSubslice) {
                        1
                    } else {
                        self.layout_of(&self.interner.resolve(elem_ty)).size.max(1) as i32
                    };

                    let (slice_ptr_local, slice_len_local) = match &args[0] {
                        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                            let base = self.temp_local.get(t).copied().unwrap_or(0);
                            (base, base + 1)
                        }
                        _ => {
                            self.emit_operand(&args[0], slice_ty);
                            self.code.push(Instruction::LocalSet(self.scratch_c));
                            self.code.push(Instruction::LocalSet(self.scratch_b));
                            (self.scratch_b, self.scratch_c)
                        }
                    };

                    // Evaluate start into scratch
                    self.emit_operand(&args[1], int_ty);
                    self.code.push(Instruction::LocalSet(self.scratch));

                    // Evaluate len into scratch_d
                    self.emit_operand(&args[2], int_ty);
                    self.code.push(Instruction::LocalSet(self.scratch_d));

                    // Bounds check: (start + len) > slice_len ? trap
                    self.code.push(Instruction::LocalGet(self.scratch));
                    self.code.push(Instruction::LocalGet(self.scratch_d));
                    self.code.push(Instruction::I32Add);
                    self.code.push(Instruction::LocalGet(slice_len_local));
                    self.code.push(Instruction::I32GtU);
                    self.code.push(Instruction::If(BlockType::Empty));
                    self.code.push(Instruction::Unreachable);
                    self.code.push(Instruction::End);

                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        // new_ptr = slice_ptr + start * elem_size
                        self.code.push(Instruction::LocalGet(slice_ptr_local));
                        self.code.push(Instruction::LocalGet(self.scratch));
                        self.code.push(Instruction::I32Const(elem_size));
                        self.code.push(Instruction::I32Mul);
                        self.code.push(Instruction::I32Add);
                        self.code.push(Instruction::LocalSet(local));

                        // new_len = len
                        self.code.push(Instruction::LocalGet(self.scratch_d));
                        self.code.push(Instruction::LocalSet(local + 1));
                    }
                }
                true
            }
            IntrinsicKind::StrBytes => {
                if let Some(arg) = args.first() {
                    let str_ty = self.operand_arity_ty(arg);
                    if let Some(temp) = lhs {
                        let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                        self.emit_operand_to_local(arg, str_ty, local);
                    }
                }
                true
            }
            IntrinsicKind::StrView => {
                if let Some(arg) = args.first()
                    && let Some(temp) = lhs
                {
                    let local = self.temp_local.get(&temp).copied().unwrap_or(0);
                    let str_ty = self.operand_arity_ty(arg);
                    // Owned strings begin with their borrowed `(data, len)`
                    // descriptor, so a reference to the owner also points
                    // at the corresponding `str` view.
                    self.emit_operand_to_local(arg, str_ty, local);
                }
                true
            }
            // Built as a value when AMIR is lowered; no call remains.
            IntrinsicKind::NeedsDrop
            | IntrinsicKind::DropInPlace
            | IntrinsicKind::Forget
            | IntrinsicKind::TypeInfo => false,
        }
    }

    fn emit_overflow_arithmetic_pair(
        &mut self,
        op: arandu_middle::intrinsics::OverflowOp,
        arith_int: arandu_middle::intrinsics::ArithmeticInt,
        args: &[AmirOperand],
    ) {
        use arandu_middle::intrinsics::OverflowOp;
        let input_ty = self
            .interner
            .intern(ArType::Primitive(arith_int.primitive()));
        let signed = arith_int.is_signed();
        if !arith_int.is_64_bit() {
            self.emit_operand(&args[0], input_ty);
            self.code.push(if signed {
                Instruction::I64ExtendI32S
            } else {
                Instruction::I64ExtendI32U
            });
            self.emit_operand(&args[1], input_ty);
            self.code.push(if signed {
                Instruction::I64ExtendI32S
            } else {
                Instruction::I64ExtendI32U
            });
            self.code.push(match op {
                OverflowOp::Add => Instruction::I64Add,
                OverflowOp::Sub => Instruction::I64Sub,
                OverflowOp::Mul => Instruction::I64Mul,
            });
            self.code.push(Instruction::LocalSet(self.scratch_i64));
            self.code.push(Instruction::LocalGet(self.scratch_i64));
            self.code.push(Instruction::I32WrapI64);
            self.code.push(Instruction::LocalSet(self.scratch_c));
            self.code.push(Instruction::LocalGet(self.scratch_c));
            self.code.push(if signed {
                Instruction::I64ExtendI32S
            } else {
                Instruction::I64ExtendI32U
            });
            self.code.push(Instruction::LocalGet(self.scratch_i64));
            self.code.push(Instruction::I64Ne);
            self.code.push(Instruction::LocalSet(self.scratch_d));
            return;
        }
        self.emit_operand(&args[0], input_ty);
        self.code.push(Instruction::LocalSet(self.scratch_i64));
        self.emit_operand(&args[1], input_ty);
        self.code.push(Instruction::LocalSet(self.scratch_i64b));
        match (op, signed) {
            (OverflowOp::Add, false) => {
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Add);
                self.code.push(Instruction::LocalSet(self.scratch_i64b));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64LtU);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::LocalSet(self.scratch_i64));
            }
            (OverflowOp::Sub, false) => {
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64LtU);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Sub);
                self.code.push(Instruction::LocalSet(self.scratch_i64));
            }
            (OverflowOp::Mul, false) => {
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Eqz);
                self.code.push(Instruction::If(BlockType::Result(
                    wasm_encoder::ValType::I32,
                )));
                self.code.push(Instruction::I32Const(0));
                self.code.push(Instruction::Else);
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Mul);
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64DivU);
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64Ne);
                self.code.push(Instruction::End);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Mul);
                self.code.push(Instruction::LocalSet(self.scratch_i64));
            }
            (OverflowOp::Add, true) => {
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Xor);
                self.code.push(Instruction::I64Const(0));
                self.code.push(Instruction::I64GeS);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Add);
                self.code.push(Instruction::LocalSet(self.scratch_i64b));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64Xor);
                self.code.push(Instruction::I64Const(0));
                self.code.push(Instruction::I64LtS);
                self.code.push(Instruction::LocalGet(self.scratch_d));
                self.code.push(Instruction::I32And);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::LocalSet(self.scratch_i64));
            }
            (OverflowOp::Sub, true) => {
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Xor);
                self.code.push(Instruction::I64Const(0));
                self.code.push(Instruction::I64LtS);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Sub);
                self.code.push(Instruction::LocalSet(self.scratch_i64b));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64Xor);
                self.code.push(Instruction::I64Const(0));
                self.code.push(Instruction::I64LtS);
                self.code.push(Instruction::LocalGet(self.scratch_d));
                self.code.push(Instruction::I32And);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::LocalSet(self.scratch_i64));
            }
            (OverflowOp::Mul, true) => {
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64Eqz);
                self.code.push(Instruction::If(BlockType::Result(
                    wasm_encoder::ValType::I32,
                )));
                self.code.push(Instruction::I32Const(0));
                self.code.push(Instruction::Else);
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64Const(-1));
                self.code.push(Instruction::I64Eq);
                self.code.push(Instruction::If(BlockType::Result(
                    wasm_encoder::ValType::I32,
                )));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Const(i64::MIN));
                self.code.push(Instruction::I64Eq);
                self.code.push(Instruction::Else);
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Const(-1));
                self.code.push(Instruction::I64Eq);
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64Const(i64::MIN));
                self.code.push(Instruction::I64Eq);
                self.code.push(Instruction::I32And);
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Mul);
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::I64DivS);
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Ne);
                self.code.push(Instruction::I32Or);
                self.code.push(Instruction::End);
                self.code.push(Instruction::End);
                self.code.push(Instruction::LocalSet(self.scratch_d));
                self.code.push(Instruction::LocalGet(self.scratch_i64));
                self.code.push(Instruction::LocalGet(self.scratch_i64b));
                self.code.push(Instruction::I64Mul);
                self.code.push(Instruction::LocalSet(self.scratch_i64));
            }
        }
    }

    fn emit_overflow_arithmetic_intrinsic(
        &mut self,
        op: arandu_middle::intrinsics::OverflowOp,
        arith_int: arandu_middle::intrinsics::ArithmeticInt,
        lhs: Option<TempId>,
        args: &[AmirOperand],
    ) {
        self.emit_overflow_arithmetic_pair(op, arith_int, args);
        let Some(destination) = lhs else {
            return;
        };
        let tuple_ty = self.func.temps[destination.as_usize()].ty;
        let layout = self.layout_of_id(tuple_ty);
        self.alloc_cell(layout.size as i32);
        self.code.push(Instruction::LocalGet(self.scratch));
        self.code.push(Instruction::LocalSet(self.scratch_b));

        let val_ty = self
            .interner
            .intern(ArType::Primitive(arith_int.primitive()));
        let bool_ty = self.interner.intern(ArType::Primitive(Primitive::Bool));
        let off0 = layout.field_offsets.first().copied().unwrap_or(0);
        let off1 = layout.field_offsets.get(1).copied().unwrap_or(0);

        self.push_cell_addr();
        self.code
            .push(Instruction::LocalGet(if arith_int.is_64_bit() {
                self.scratch_i64
            } else {
                self.scratch_c
            }));
        self.emit_store_value_at(val_ty, off0);

        self.push_cell_addr();
        self.code.push(Instruction::LocalGet(self.scratch_d));
        self.emit_store_value_at(bool_ty, off1);

        let dest_local = self.temp_local.get(&destination).copied().unwrap_or(0);
        self.push_cell_addr();
        self.code.push(Instruction::LocalSet(dest_local));
    }

    fn emit_saturating_arithmetic_intrinsic(
        &mut self,
        op: arandu_middle::intrinsics::SaturatingOp,
        arith_int: arandu_middle::intrinsics::ArithmeticInt,
        lhs: Option<TempId>,
        args: &[AmirOperand],
    ) {
        use arandu_middle::intrinsics::{OverflowOp, SaturatingOp};
        let overflow_op = match op {
            SaturatingOp::Add => OverflowOp::Add,
            SaturatingOp::Sub => OverflowOp::Sub,
        };
        self.emit_overflow_arithmetic_pair(overflow_op, arith_int, args);
        let Some(destination) = lhs else {
            return;
        };
        let dest_local = self.temp_local.get(&destination).copied().unwrap_or(0);
        let is_64 = arith_int.is_64_bit();
        let res_local = if is_64 {
            self.scratch_i64
        } else {
            self.scratch_c
        };
        self.code.push(Instruction::LocalGet(self.scratch_d));
        self.code.push(Instruction::If(BlockType::Result(if is_64 {
            wasm_encoder::ValType::I64
        } else {
            wasm_encoder::ValType::I32
        })));
        match (arith_int.is_signed(), is_64) {
            (true, true) => {
                self.code.push(Instruction::LocalGet(res_local));
                self.code.push(Instruction::I64Const(0));
                self.code.push(Instruction::I64LtS);
                self.code.push(Instruction::If(BlockType::Result(
                    wasm_encoder::ValType::I64,
                )));
                self.code.push(Instruction::I64Const(i64::MAX));
                self.code.push(Instruction::Else);
                self.code.push(Instruction::I64Const(i64::MIN));
                self.code.push(Instruction::End);
            }
            (true, false) => {
                self.code.push(Instruction::LocalGet(res_local));
                self.code.push(Instruction::I32Const(0));
                self.code.push(Instruction::I32LtS);
                self.code.push(Instruction::If(BlockType::Result(
                    wasm_encoder::ValType::I32,
                )));
                self.code.push(Instruction::I32Const(i32::MAX));
                self.code.push(Instruction::Else);
                self.code.push(Instruction::I32Const(i32::MIN));
                self.code.push(Instruction::End);
            }
            (false, true) => {
                self.code.push(Instruction::I64Const(match op {
                    SaturatingOp::Add => -1_i64,
                    SaturatingOp::Sub => 0,
                }));
            }
            (false, false) => {
                self.code.push(Instruction::I32Const(match op {
                    SaturatingOp::Add => -1_i32,
                    SaturatingOp::Sub => 0,
                }));
            }
        }
        self.code.push(Instruction::Else);
        self.code.push(Instruction::LocalGet(res_local));
        self.code.push(Instruction::End);
        self.code.push(Instruction::LocalSet(dest_local));
    }
}
