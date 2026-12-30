//! Emission of a translated function body: statements, block arguments, and
//! the function epilogue.
//!
//! The stackifier has already resolved loops, blocks, and branch depths, so
//! this module only lowers the `Op` payloads and AMIR statements into
//! instructions. See `translator::mod` for the `Op` dispatch loop that drives
//! it.

use arandu_middle::amir::BlockId;
use arandu_middle::amir::local::TempId;
use arandu_middle::amir::stmt::AmirStmt;
use arandu_middle::amir::value::AmirOperand;
use wasm_encoder::{Instruction, ValType};

use super::FuncTranslator;
use crate::types::{self, Shape};

impl FuncTranslator<'_> {
    /// Emit the statements of a basic block.
    pub(super) fn emit_block_content(&mut self, block: BlockId) {
        // Block params were materialized by `emit_block_args` right before the
        // jump/branch that targets this block (see `ArgStore`/`Br`/`BrIf`).
        let block_data = &self.func.blocks[block.as_usize()];

        // Emit statements.
        for stmt_id in block_data
            .statements
            .iter_ids::<arandu_middle::amir::stmt::InstrId>()
        {
            if let Some(stmt) = self.func.stmts.get(stmt_id) {
                if self.static_initializer_temps.contains(&stmt_id)
                    && let AmirStmt::Assign { lhs, .. } = stmt
                    && let Some(&(offset, _)) =
                        self.static_offsets.get(&(self.func.symbol, stmt_id))
                    && let Ok(offset) = i32::try_from(offset)
                    && let Some(&local) = self.temp_local.get(lhs)
                {
                    self.code.push(Instruction::I32Const(offset));
                    self.code.push(Instruction::LocalSet(local));
                    continue;
                }
                self.current_cell_home = self.frame_homes.get(&stmt_id).copied();
                self.current_initializer = Some(stmt_id);
                self.current_returned_home = self.returned_homes.get(&stmt_id).copied();
                self.current_heap_home = self.heap_homes.get(&stmt_id).copied();
                self.emit_stmt(stmt);
                self.current_cell_home = None;
                self.current_heap_home = None;
                self.current_initializer = None;
                self.current_returned_home = None;
            }
        }
    }

    /// Emit a single statement.
    fn emit_stmt(&mut self, stmt: &AmirStmt) {
        match stmt {
            AmirStmt::Assign { lhs, rhs } => {
                self.emit_assign(*lhs, rhs);
            }
            AmirStmt::Store { lhs, rhs } => {
                self.emit_store(lhs, rhs);
            }
            AmirStmt::Call {
                lhs, callee, args, ..
            } => {
                self.emit_call(*lhs, callee, args);
            }
            AmirStmt::Free(op) => {
                self.emit_free(op);
            }
            AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) => {}
            AmirStmt::Destroy(place) => {
                self.emit_destroy(place);
            }
            AmirStmt::ArenaRewind(op) => {
                let i64_ty = self
                    .interner
                    .intern(arandu_middle::types::ArType::Primitive(
                        arandu_middle::types::Primitive::I64,
                    ));
                self.emit_operand(op, i64_ty);
                self.code.push(Instruction::I32WrapI64);
                self.code
                    .push(Instruction::GlobalSet(crate::memory::GLOBAL_TASK_ARENA_PTR));
            }
            AmirStmt::Assert { .. } | AmirStmt::Assume(_) | AmirStmt::ObserveContractViolation => {}
            AmirStmt::VectorStoreUnaligned { dest, value } => {
                let value_ty = self.operand_arity_ty(value);
                let lane = match self.interner.resolve(value_ty) {
                    arandu_middle::types::ArType::Vector(shape) => shape.lane(),
                    _ => arandu_middle::types::Primitive::U8,
                };
                let elem_ty = self
                    .interner
                    .intern(arandu_middle::types::ArType::Primitive(lane));
                let slice_ty = self
                    .interner
                    .intern(arandu_middle::types::ArType::MutSlice(elem_ty));
                self.emit_operand(dest, slice_ty);
                self.code.push(wasm_encoder::Instruction::Drop);
                self.emit_operand(value, value_ty);
                self.code
                    .push(wasm_encoder::Instruction::V128Store(wasm_encoder::MemArg {
                        offset: 0,
                        align: 0,
                        target: wasm_encoder::MemArgTarget::Memory(0),
                        ordering: None,
                    }));
            }
            AmirStmt::Nop => {}
        }
    }

    /// Consume a condition and copy edge arguments only on the taken edge.
    /// Phi destinations can share colored locals with values still live on
    /// the fallthrough path, so an unconditional copy before br_if is invalid.
    pub(super) fn emit_conditional_branch(
        &mut self,
        depth: u32,
        target: BlockId,
        args: &[AmirOperand],
    ) {
        if args.is_empty() {
            self.code.push(Instruction::BrIf(depth));
            return;
        }
        let Some(nested_depth) = depth.checked_add(1) else {
            self.code.push(Instruction::Unreachable);
            return;
        };
        self.code
            .push(Instruction::If(wasm_encoder::BlockType::Empty));
        self.emit_block_args(target, args);
        self.code.push(Instruction::Br(nested_depth));
        self.code.push(Instruction::End);
    }

    /// Materialize block arguments before a branch.
    pub(super) fn emit_block_args(&mut self, target: BlockId, args: &[AmirOperand]) {
        if args.is_empty() {
            return;
        }
        let target_block = &self.func.blocks[target.as_usize()];
        let block_params = self.func.block_params(target_block.params);
        // A back-edge can permute the destination parameters themselves.
        // Keep every incoming value on the operand stack before writing any
        // local, then consume the values in reverse order (parallel SSA copy).
        for (arg, param) in args.iter().zip(block_params) {
            if self.temp_local.contains_key(&param.id) {
                self.emit_operand(arg, param.ty);
            }
        }
        for param in block_params.iter().take(args.len()).rev() {
            if let Some(&local) = self.temp_local.get(&param.id) {
                match types::shape(param.ty, self.interner, self.layout_engine.data_layout) {
                    Shape::Empty => {}
                    Shape::Scalar => self.code.push(Instruction::LocalSet(local)),
                    Shape::Fat => {
                        self.code.push(Instruction::LocalSet(local + 1));
                        self.code.push(Instruction::LocalSet(local));
                    }
                }
            }
        }
    }

    /// Emit the return value and return instruction.
    pub(super) fn emit_return(&mut self) {
        let ret_ty = self.func.return_type;
        let shape = types::shape(ret_ty, self.interner, self.layout_engine.data_layout);
        let ret_temp = TempId::from_usize(0);
        if self.transfer_owned_result {
            let Some(&source) = self.temp_local.get(&ret_temp) else {
                self.code.push(Instruction::Unreachable);
                return;
            };
            let Ok(size) = i32::try_from(self.layout_of_id(ret_ty).size) else {
                self.code.push(Instruction::Unreachable);
                return;
            };
            self.alloc_cell(size.max(1));
            self.code.extend([
                Instruction::LocalGet(self.scratch),
                Instruction::LocalGet(source),
                Instruction::I32Const(size),
                Instruction::MemoryCopy {
                    src_mem: 0,
                    dst_mem: 0,
                },
                Instruction::LocalGet(self.scratch),
            ]);
            return;
        }
        match shape {
            Shape::Empty => {}
            Shape::Fat if self.retptr_return => {
                // Canonical ABI (MAX_FLAT_RESULTS = 1): a fat result is returned
                // as a single `i32` pointer to a 8-byte `(ptr, len)` pair stored
                // in guest memory. The host lifts by reading the pair at the
                // returned address, so only the pair buffer is materialized and
                // the payload stays wherever it lives (e.g. rodata).
                if let Some(&base) = self.temp_local.get(&ret_temp) {
                    self.alloc_cell(8);
                    self.code.push(Instruction::LocalGet(self.scratch));
                    self.code.push(Instruction::LocalSet(self.scratch_b));
                    self.code.push(Instruction::LocalGet(self.scratch_b));
                    self.code.push(Instruction::LocalGet(base));
                    self.code
                        .push(Instruction::I32Store(crate::memory::noffset_memarg()));
                    self.code.push(Instruction::LocalGet(self.scratch_b));
                    self.code.push(Instruction::LocalGet(base + 1));
                    self.code.push(Instruction::I32Store(wasm_encoder::MemArg {
                        offset: 4,
                        align: crate::memory::MEM_ALIGN,
                        target: wasm_encoder::MemArgTarget::Memory(0),
                        ordering: None,
                    }));
                    self.code.push(Instruction::LocalGet(self.scratch_b));
                } else {
                    // Degenerate fat return without a materialized temp: emit an
                    // empty `(0, 0)` pair so validation can never observe a
                    // garbage pointer.
                    self.alloc_cell(8);
                    self.code.push(Instruction::LocalGet(self.scratch));
                    self.code.push(Instruction::LocalSet(self.scratch_b));
                    self.code.push(Instruction::LocalGet(self.scratch_b));
                    self.code.push(Instruction::I32Const(0));
                    self.code
                        .push(Instruction::I32Store(crate::memory::noffset_memarg()));
                    self.code.push(Instruction::LocalGet(self.scratch_b));
                    self.code.push(Instruction::I32Const(0));
                    self.code.push(Instruction::I32Store(wasm_encoder::MemArg {
                        offset: 4,
                        align: crate::memory::MEM_ALIGN,
                        target: wasm_encoder::MemArgTarget::Memory(0),
                        ordering: None,
                    }));
                    self.code.push(Instruction::LocalGet(self.scratch_b));
                }
            }
            Shape::Fat => {
                // Return (ptr, len) — two i32 values.
                if let Some(&base) = self.temp_local.get(&ret_temp) {
                    self.code.push(Instruction::LocalGet(base));
                    self.code.push(Instruction::LocalGet(base + 1));
                } else {
                    self.code.push(Instruction::I32Const(0));
                    self.code.push(Instruction::I32Const(0));
                }
            }
            Shape::Scalar => {
                if let Some(&local) = self.temp_local.get(&ret_temp) {
                    if let Some(sig) = self.component_sig
                        && !sig.retptr
                        && !sig.results.is_empty()
                        && matches!(
                            self.interner.resolve(ret_ty),
                            arandu_middle::types::ArType::Named(..)
                        )
                    {
                        // 1-field record returning unflattened scalar: load the field at offset 0
                        self.code.push(Instruction::LocalGet(local));
                        let vt = crate::emit::wasm_type_to_valtype(sig.results[0]);
                        match vt {
                            ValType::I32 => self
                                .code
                                .push(Instruction::I32Load(crate::memory::noffset_memarg())),
                            ValType::I64 => {
                                self.code.push(Instruction::I64Load(wasm_encoder::MemArg {
                                    offset: 0,
                                    align: 3,
                                    target: wasm_encoder::MemArgTarget::Memory(0),
                                    ordering: None,
                                }))
                            }
                            ValType::F32 => {
                                self.code.push(Instruction::F32Load(wasm_encoder::MemArg {
                                    offset: 0,
                                    align: 2,
                                    target: wasm_encoder::MemArgTarget::Memory(0),
                                    ordering: None,
                                }))
                            }
                            ValType::F64 => {
                                self.code.push(Instruction::F64Load(wasm_encoder::MemArg {
                                    offset: 0,
                                    align: 3,
                                    target: wasm_encoder::MemArgTarget::Memory(0),
                                    ordering: None,
                                }))
                            }
                            _ => self
                                .code
                                .push(Instruction::I32Load(crate::memory::noffset_memarg())),
                        }
                    } else {
                        self.code.push(Instruction::LocalGet(local));
                    }
                } else {
                    self.emit_zero(ret_ty);
                }
            }
        }
    }
}
