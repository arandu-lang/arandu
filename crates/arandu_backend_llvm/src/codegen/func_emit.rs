use std::collections::HashMap;

use arandu_middle::Diagnostic;
use arandu_middle::amir::{
    AmirBasicBlock, AmirFunc, AmirOperand, AmirRvalue, AmirStmt, AmirTerminator, BlockId, TempId,
    reverse_post_order,
};
use arandu_middle::types::ArType;

use super::alias_scopes::FuncAliasScopeMap;
use super::export::lanes_ty;
use super::{
    ExportReturn, FuncEmitter, ModuleEmitter, TypedValue, block_label, ice, local_name, quote_name,
    temp_name,
};
use crate::writer::IrWriter;
use arandu_middle::layout::{ReturnAbi, is_export_aggregate};

impl<'a, 'm> FuncEmitter<'a, 'm> {
    pub(super) fn new(
        module: &'m ModuleEmitter<'a>,
        func: &'a AmirFunc,
    ) -> Result<Self, Diagnostic> {
        let func_name = module.function_name(func.symbol);
        let alias_scopes = module
            .alias_metadata
            .and_then(|meta| meta.for_func(func.symbol))
            .map(|meta| FuncAliasScopeMap::from_metadata(module, &func_name, meta))
            .unwrap_or_default();
        let mut this = Self {
            module,
            func,
            writer: IrWriter::default(),
            entry_allocas: Vec::new(),
            defined: vec![None; func.temps.len()],
            temp_slots: vec![None; func.temps.len()],
            temp_values: vec![None; func.temps.len()],
            pending_assignment: None,
            slot_value: None,
            temp_llvm_ty: vec![None; func.temps.len()],
            next_value: 0,
            current_return: None,
            return_counter: 0,
            current_block: BlockId::from_usize(0),
            current_llvm_label: String::new(),
            terminator_labels: HashMap::new(),
            edge_args: HashMap::new(),
            export_return: None,
            emit_as_tail_call: false,
            current_stmt_id: None,
            alias_scopes,
        };
        for temp in &func.params {
            this.define(*temp, "function parameter")?;
        }
        let block_params = func
            .blocks
            .iter()
            .flat_map(|block| func.block_params(block.params).iter().cloned())
            .collect::<Vec<_>>();
        let assignments = func
            .blocks
            .iter()
            .flat_map(|block| func.block_stmts(block.id))
            .filter_map(|statement| match statement {
                AmirStmt::Assign { lhs, .. } => Some(*lhs),
                AmirStmt::Call { lhs, .. } => *lhs,
                _ => None,
            })
            .collect::<Vec<_>>();
        for param in &block_params {
            if assignments.contains(&param.id) {
                return Err(ice(format!(
                    "AMIR block parameter %t{} is also assigned, which the LLVM backend cannot represent as SSA",
                    param.id.as_usize()
                )));
            }
            this.define(param.id, "block parameter")?;
        }
        let mut counts = vec![0usize; func.temps.len()];
        for temp in &assignments {
            counts[temp.as_usize()] += 1;
        }
        for temp in assignments {
            let ty = module.interner.resolve(func.temps[temp.as_usize()].ty);
            if module.is_void(&ty) {
                if temp.as_usize() != 0 {
                    this.define(temp, "assignment")?;
                }
            } else if (temp.as_usize() != 0 && counts[temp.as_usize()] > 1)
                || (temp.as_usize() == 0 && temp_zero_needs_slot(func))
            {
                this.temp_slots[temp.as_usize()] = Some(String::new());
            } else if temp.as_usize() != 0 {
                this.define(temp, "assignment")?;
            }
        }
        Ok(this)
    }

    pub(super) fn temp_slot(&self, temp: TempId) -> Option<&str> {
        self.temp_slots[temp.as_usize()].as_deref()
    }

    pub(super) fn bind_temp(&mut self, lhs: TempId, value: TypedValue) -> Result<(), Diagnostic> {
        if self.temp_slots[lhs.as_usize()].is_some() {
            return Err(ice(format!(
                "AMIR temp %t{} has a stack slot but was bound as an SSA alias",
                lhs.as_usize()
            )));
        }
        if lhs.as_usize() == 0 {
            self.current_return = Some(value.value.clone());
        }
        self.temp_values[lhs.as_usize()] = Some(value);
        Ok(())
    }

    pub(super) fn destination(&mut self, lhs: TempId) -> String {
        self.pending_assignment = Some(lhs);
        if self.temp_slots[lhs.as_usize()].is_some() {
            let name = self.new_value();
            if lhs.as_usize() == 0 {
                self.current_return = Some(name.clone());
            }
            return name;
        }
        if lhs.as_usize() == 0 {
            let name = format!("%ret{}", self.return_counter);
            self.return_counter += 1;
            self.current_return = Some(name.clone());
            name
        } else {
            temp_name(lhs)
        }
    }

    pub(super) fn return_value(&self) -> Option<String> {
        self.current_return.clone()
    }

    fn define(&mut self, temp: TempId, source: &'static str) -> Result<(), Diagnostic> {
        if let Some(previous) = self.defined[temp.as_usize()] {
            return Err(ice(format!(
                "AMIR temp %t{} is defined twice ({previous} and {source})",
                temp.as_usize()
            )));
        }
        self.defined[temp.as_usize()] = Some(source);
        Ok(())
    }

    pub(super) fn ensure_defined(&self, temp: TempId) -> Result<(), Diagnostic> {
        if self.defined[temp.as_usize()].is_none() && self.temp_slots[temp.as_usize()].is_none() {
            return Err(ice(format!(
                "AMIR temp %t{} is used without a definition",
                temp.as_usize()
            )));
        }
        Ok(())
    }

    pub(super) fn temp_type(&self, temp: TempId) -> ArType {
        self.module
            .interner
            .resolve(self.func.temps[temp.as_usize()].ty)
    }

    pub(super) fn emit(mut self) -> Result<String, Diagnostic> {
        let declarations_before = self.module.declaration_snapshot();
        let return_ty = self.module.interner.resolve(self.func.return_type);
        let function_name = self.module.function_name(self.func.symbol);
        let is_main = function_name == "main";
        let exported = self.module.symbols.is_exported(self.func.symbol);
        let span = self.module.symbols.get(self.func.symbol).span;
        let mut return_text = if is_main && self.module.is_void(&return_ty) {
            "i32".to_owned()
        } else {
            self.module.llvm_ty(&return_ty)?
        };
        if exported && !is_main {
            return_text = format!(
                "{}{return_text}",
                super::export::scalar_extension(&return_ty)
            );
        }
        let mut sret = None;
        if exported && is_export_aggregate(&return_ty) {
            let info = self.module.classify_export_type(&return_ty, span)?;
            let (aggregate, align) = self.module.alloca_type(&return_ty)?;
            return_text = match &info.ret {
                ReturnAbi::Void => "void".to_owned(),
                ReturnAbi::Sret => {
                    sret = Some((aggregate.clone(), align));
                    "void".to_owned()
                }
                ReturnAbi::Direct(lanes) => lanes_ty(lanes),
            };
            self.export_return = Some(ExportReturn {
                info,
                aggregate,
                align,
            });
        }

        let func_meta = self
            .module
            .alias_metadata
            .and_then(|meta| meta.for_func(self.func.symbol));
        let mut params = Vec::new();
        let mut aggregate_params = Vec::new();
        if let Some((aggregate, align)) = &sret {
            params.push(format!("ptr sret({aggregate}) align {align} %sret"));
        }
        for temp in &self.func.params {
            let ty = self.temp_type(*temp);
            if exported && is_export_aggregate(&ty) {
                let mut info = self.module.classify_export_type(&ty, span)?;
                // A consuming `@Destructor` receiver is a handle, not a
                // by-value aggregate: C holds `T *`, so no `byval` applies.
                if self
                    .module
                    .is_exported_destructor_receiver(self.func.symbol, &ty)
                {
                    info.param = arandu_middle::layout::ParamAbi::OwnedPointer;
                }
                let (aggregate, _) = self.module.alloca_type(&ty)?;
                let rendered = self.emit_export_param(*temp, &info, &aggregate)?;
                if !rendered.is_empty() {
                    params.push(rendered);
                }
                aggregate_params.push((*temp, info, aggregate));
            } else {
                if self.module.is_void(&ty) {
                    continue;
                }
                let param_llvm_ty = self.module.llvm_ty(&ty)?;
                let attribute = match &ty {
                    ArType::Ref(inner) | ArType::RefMut(inner) if param_llvm_ty == "ptr" => {
                        if let Some(meta) = func_meta {
                            let mut attr = String::new();
                            if meta.memory_attrs.no_alias_params.contains(temp) {
                                attr.push_str("noalias ");
                            }
                            if meta.memory_attrs.read_only_params.contains(temp) {
                                attr.push_str("readonly ");
                            }
                            attr.push_str("nonnull ");
                            let inner_ar = self.module.interner.resolve(*inner);
                            if let Ok(layout) = self.module.layout.layout_of_type(
                                &inner_ar,
                                self.module.interner,
                                self.module.info,
                            ) && layout.size > 0
                            {
                                attr.push_str(&format!(
                                    "align {} dereferenceable({}) ",
                                    layout.align.max(1),
                                    layout.size
                                ));
                            }
                            attr
                        } else {
                            "nonnull ".to_owned()
                        }
                    }
                    ArType::Ref(_) | ArType::RefMut(_) => "nonnull ".to_owned(),
                    _ if exported => super::export::scalar_extension(&ty).to_owned(),
                    _ => String::new(),
                };
                params.push(format!("{param_llvm_ty} {attribute}{}", temp_name(*temp)));
            }
        }

        let linkage = self
            .module
            .definition_linkage(self.func.symbol, &function_name);
        let cold_attr = if self.module.info.is_cold_function(self.func.symbol)
            || self.module.symbols.is_cold(self.func.symbol)
        {
            "cold noinline "
        } else {
            ""
        };
        let target_features = {
            let from_sym = self.module.symbols.target_features(self.func.symbol);
            if !from_sym.is_empty() {
                from_sym
            } else {
                self.module.info.target_features(self.func.symbol)
            }
        };
        let tf_noinline = if !target_features.is_empty() && cold_attr.is_empty() {
            "noinline "
        } else {
            ""
        };
        let tf_attr_ref = self
            .module
            .require_target_features_attr(target_features)
            .map_or_else(String::new, |id| format!("#{id} "));
        let mem_attr = if let Some(meta) = func_meta {
            if meta.memory_attrs.read_none {
                "memory(none) "
            } else if meta.memory_attrs.arg_mem_read_only {
                "memory(argmem: read) "
            } else if meta.memory_attrs.read_only {
                "memory(read) "
            } else if meta.memory_attrs.arg_mem_read_write {
                "memory(argmem: readwrite) "
            } else {
                ""
            }
        } else {
            ""
        };
        let nonnull_ret = if func_meta.is_some_and(|meta| meta.memory_attrs.returns_non_null)
            && return_text == "ptr"
        {
            "nonnull "
        } else {
            ""
        };
        self.writer.line(format!(
            "define {linkage}{nonnull_ret}{return_text} @{}({}) {cold_attr}{tf_noinline}{mem_attr}nounwind {tf_attr_ref}{{",
            quote_name(&function_name),
            params.join(", ")
        ));

        let Some(entry) = self.func.blocks.first() else {
            return Err(ice("AMIR function has no basic blocks"));
        };
        let entry_id = entry.id;
        if !self.func.block_params(entry.params).is_empty() {
            return Err(ice("AMIR entry block must not have block parameters"));
        }
        self.writer.line(format!("{}:", block_label(entry_id)));
        // Aggregate parameters are ABI lanes; the body consumes one aggregate
        // value, so the entry block spills or loads them once.
        for (temp, info, aggregate) in aggregate_params {
            self.bind_export_param(temp, &info, &aggregate);
        }

        // AMIR pruning removes load/store traffic for locals that never have
        // their address taken, leaving them as metadata only (symbol/span for
        // diagnostics). Allocate a stack home exclusively for locals that are
        // genuinely memory-backed, matching the Cranelift backend's rule.
        for local in self.func.locals.iter().filter(|local| local.is_memory) {
            let ty = self.module.interner.resolve(local.ty);
            let (alloca, align) = self.module.alloca_type(&ty)?;
            self.writer.line(format!(
                "{} = alloca {alloca}, align {align}",
                local_name(local.id)
            ));
        }
        for temp in 0..self.func.temps.len() {
            if self.temp_slots[temp].is_some() {
                let ty = self.module.interner.resolve(self.func.temps[temp].ty);
                let (alloca, align) = self.module.alloca_type(&ty)?;
                let slot = self.new_value();
                self.writer
                    .line(format!("{slot} = alloca {alloca}, align {align}"));
                self.temp_slots[temp] = Some(slot);
            }
        }

        // Pass 1: lower each block body + terminator into a private buffer so
        // edge arguments are materialized in predecessors before any successor
        // PHI is written (LLVM requires phis to be grouped at the block top).
        // Lower in reverse post-order: SSA aliases are bound when their
        // defining block is lowered, so every dominating definition must be
        // lowered before the blocks that use it, whatever the block numbering
        // (inlining can number a dominating join after its users).
        let blocks = self.func.blocks.clone();
        let mut order = reverse_post_order(self.func);
        let mut ordered = vec![false; blocks.len()];
        for id in &order {
            if let Some(seen) = ordered.get_mut(id.as_usize()) {
                *seen = true;
            }
        }
        order.extend(
            blocks
                .iter()
                .map(|block| block.id)
                .filter(|id| !ordered.get(id.as_usize()).copied().unwrap_or(false)),
        );
        let index_of: HashMap<BlockId, usize> = blocks
            .iter()
            .enumerate()
            .map(|(index, block)| (block.id, index))
            .collect();
        let mut bodies = vec![String::new(); blocks.len()];
        for id in order {
            let Some(&index) = index_of.get(&id) else {
                return Err(ice(format!(
                    "AMIR CFG references unknown block {}",
                    id.as_usize()
                )));
            };
            let block = &blocks[index];
            self.current_block = block.id;
            self.current_llvm_label = block_label(block.id);
            self.current_return = None;
            let mut body = IrWriter::default();
            std::mem::swap(&mut self.writer, &mut body);
            let stmt_ids = self.func.block_stmt_ids(block.id).collect::<Vec<_>>();
            let statements = stmt_ids
                .iter()
                .map(|&id| self.func.stmt(id).clone())
                .collect::<Vec<_>>();
            for (stmt_idx, (&stmt_id, statement)) in stmt_ids.iter().zip(&statements).enumerate() {
                self.emit_noalias_decl_if_window(stmt_id);
                self.current_stmt_id = Some(stmt_id);
                self.emit_as_tail_call = self.can_emit_tail_call(block, &statements, stmt_idx);
                let res = self.emit_statement(statement);
                self.current_stmt_id = None;
                self.emit_as_tail_call = false;
                res?;
            }
            let terminator = block.terminator.clone();
            self.terminator_labels
                .insert(block.id, self.current_llvm_label.clone());
            self.emit_terminator(&terminator)?;
            std::mem::swap(&mut self.writer, &mut body);
            bodies[index] = body.finish();
        }

        // Pass 2: emit labels, PHI nodes from recorded edge args, then bodies.
        for (block, body) in blocks.iter().zip(bodies) {
            if block.id != entry_id {
                self.writer.blank();
                self.writer.line(format!("{}:", block_label(block.id)));
            } else {
                for alloca_line in &self.entry_allocas {
                    self.writer.line(alloca_line);
                }
            }
            self.emit_block_phis(block)?;
            self.writer.append_raw(&body);
        }

        self.writer.line("}");
        self.module
            .record_function_declarations(self.func.symbol, declarations_before);
        Ok(self.writer.finish())
    }

    pub(in crate::codegen) fn emit_entry_alloca(&mut self, slot: &str, ty: &str, align: u64) {
        self.entry_allocas
            .push(format!("{slot} = alloca {ty}, align {align}"));
    }

    fn is_scalar_non_str(ty: &arandu_middle::types::ArType) -> bool {
        matches!(
            ty,
            arandu_middle::types::ArType::Primitive(p)
                if !matches!(p, arandu_middle::types::Primitive::Str)
        )
    }

    fn function_has_stack_escapes(&self) -> bool {
        if self.module.info.is_variadic_function(self.func.symbol) {
            return true;
        }
        if self.temp_slots.iter().enumerate().any(|(idx, slot)| {
            slot.is_some()
                && !Self::is_scalar_non_str(&self.module.interner.resolve(self.func.temps[idx].ty))
        }) {
            return true;
        }
        self.func.stmts.payloads.iter().any(|stmt| {
            matches!(
                stmt,
                AmirStmt::Destroy(_) | AmirStmt::Free(_) | AmirStmt::ArenaRewind(_)
            ) || matches!(
                stmt,
                AmirStmt::Assign {
                    rhs: AmirRvalue::Borrow(_)
                        | AmirRvalue::BorrowMut(_)
                        | AmirRvalue::RelativeBorrow { .. },
                    ..
                }
            )
        })
    }

    fn can_emit_tail_call(
        &self,
        block: &AmirBasicBlock,
        statements: &[AmirStmt],
        idx: usize,
    ) -> bool {
        if !matches!(block.terminator, AmirTerminator::Return) || self.function_has_stack_escapes()
        {
            return false;
        }
        let AmirStmt::Call {
            lhs,
            callee: AmirOperand::FunctionRef(callee),
            args,
            ..
        } = &statements[idx]
        else {
            return false;
        };
        if !args
            .iter()
            .all(|arg| Self::is_scalar_non_str(&self.module.operand_type(arg, self.func)))
        {
            return false;
        }
        if self.module.intrinsic_kind(*callee).is_some()
            || self.module.info.is_variadic_function(*callee)
            || !self.module.is_internal(*callee)
        {
            return false;
        }
        let trailing: Vec<&AmirStmt> = statements[idx + 1..]
            .iter()
            .filter(|stmt| !matches!(stmt, AmirStmt::Nop | AmirStmt::StorageDead(_)))
            .collect();
        let ret_ty = self.module.interner.resolve(self.func.return_type);
        match (lhs, trailing.as_slice()) {
            (None, []) => self.module.is_void(&ret_ty),
            (Some(dest), []) => *dest == TempId::from_usize(0),
            (
                Some(dest),
                [
                    AmirStmt::Assign {
                        lhs: ret_lhs,
                        rhs: AmirRvalue::Use(AmirOperand::Copy(src)),
                    },
                ],
            ) => {
                *ret_lhs == TempId::from_usize(0)
                    && src == dest
                    && self.module.llvm_ty(&self.temp_type(*ret_lhs)).ok()
                        == self.module.llvm_ty(&self.temp_type(*src)).ok()
            }
            _ => false,
        }
    }
}

fn temp_zero_needs_slot(func: &AmirFunc) -> bool {
    let mut needs_slot = false;
    for block in &func.blocks {
        let mut writes_t0 = false;
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Assign { lhs, rhs } if lhs.as_usize() == 0 => {
                    writes_t0 = true;
                    if matches!(rhs, AmirRvalue::FieldAccess { .. }) {
                        return true;
                    }
                }
                AmirStmt::Call { lhs: Some(lhs), .. } if lhs.as_usize() == 0 => {
                    writes_t0 = true;
                }
                _ => {}
            }
            arandu_middle::amir::visit::for_each_stmt_operand(stmt, |op| {
                if matches!(
                    op,
                    AmirOperand::Copy(t) | AmirOperand::Move(t) if t.as_usize() == 0
                ) {
                    needs_slot = true;
                }
            });
            if needs_slot {
                return true;
            }
        }
        arandu_middle::amir::visit::for_each_terminator_operand(&block.terminator, |op| {
            if matches!(
                op,
                AmirOperand::Copy(t) | AmirOperand::Move(t) if t.as_usize() == 0
            ) {
                needs_slot = true;
            }
        });
        if needs_slot || (matches!(block.terminator, AmirTerminator::Return) && !writes_t0) {
            return true;
        }
    }
    false
}
