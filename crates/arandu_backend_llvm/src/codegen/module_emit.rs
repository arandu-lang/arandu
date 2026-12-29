use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use arandu_middle::alias_metadata::ProgramAliasMetadata;
use arandu_middle::amir::{AmirConstant, AmirFunc, AmirOperand, AmirProgram, AmirStmt};
use arandu_middle::intrinsics::IntrinsicKind;
use arandu_middle::layout::{LayoutEngine, ParamAbi, ReturnAbi, is_export_aggregate};
use arandu_middle::type_context::CodegenTypeContext;
use arandu_middle::types::{ArType, Primitive, VectorType};
use arandu_middle::{DiagCode, Diagnostic, SymbolId, SymbolKind, SymbolTable};

use super::export::lanes_ty;
use super::{
    ExportReturn, FuncEmitter, ModuleEmitter, escape_c_string, ice, quote_name, temp_name,
};
use crate::types::{fat_ptr_llvm_ty, llvm_type, ptr_int};

impl<'a> ModuleEmitter<'a> {
    pub(super) fn new(
        program: &'a AmirProgram,
        symbols: &'a SymbolTable,
        info: &'a dyn CodegenTypeContext,
        alias_metadata: Option<&'a ProgramAliasMetadata>,
    ) -> Self {
        let all_indices: Vec<usize> = (0..program.funcs.len()).collect();
        Self::new_for_cgu(
            program,
            symbols,
            info,
            alias_metadata,
            0,
            false,
            all_indices,
            BTreeSet::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_for_cgu(
        program: &'a AmirProgram,
        symbols: &'a SymbolTable,
        info: &'a dyn CodegenTypeContext,
        alias_metadata: Option<&'a ProgramAliasMetadata>,
        cgu_index: usize,
        is_multi_cgu: bool,
        cgu_func_indices: Vec<usize>,
        cross_cgu_symbols: BTreeSet<SymbolId>,
    ) -> Self {
        let mut string_globals = HashMap::new();
        let mut globals = Vec::new();
        for (index, entry) in program.literal_pool.entries.iter().enumerate() {
            let Some(bytes) = entry_string_bytes(entry) else {
                continue;
            };
            let name = format!("@.str.{index}");
            let length = bytes.len();
            if !is_multi_cgu {
                globals.push(format!(
                    "{name} = private unnamed_addr constant [{} x i8] c\"{}\\00\", align 1",
                    length + 1,
                    escape_c_string(bytes)
                ));
            }
            string_globals.insert(index as u32, (name, length));
        }
        // `static mut` storage: in multi-CGU mode, CGU 0 owns external definitions
        // while secondary CGUs emit `external global i8` declarations on demand.
        if !is_multi_cgu || cgu_index == 0 {
            let static_linkage = if is_multi_cgu {
                "global"
            } else {
                "internal global"
            };
            let little = info.target_identity().is_little_endian();
            for item in &program.statics {
                let Some(image) = arandu_middle::ctfe::const_value_bytes(
                    &item.init,
                    item.ty,
                    info.type_interner(),
                    info,
                    info.target_layout(),
                    little,
                ) else {
                    continue;
                };
                let pointer = info.target_layout().pointer.size;
                let object_names: Vec<String> = (0..image.objects.len())
                    .map(|index| quote_name(&format!("{}__{index}", item.name)))
                    .collect();
                // The objects its pointers reach (string bytes, slice elements)
                // are read-only globals of their own.
                for (object, name) in image.objects.iter().zip(&object_names) {
                    globals.push(static_global(
                        name,
                        "internal constant",
                        &object.bytes,
                        object.alignment,
                        &object.relocations,
                        &object_names,
                        pointer,
                    ));
                }
                globals.push(static_global(
                    &quote_name(&item.name),
                    static_linkage,
                    &image.bytes,
                    image.alignment,
                    &image.relocations,
                    &object_names,
                    pointer,
                ));
            }
        }

        let program_funcs_by_symbol = program
            .funcs
            .iter()
            .enumerate()
            .map(|(idx, func)| (func.symbol, idx))
            .collect();
        let cgu_defined_funcs = cgu_func_indices
            .iter()
            .map(|&idx| program.funcs[idx].symbol)
            .collect();

        Self {
            program,
            symbols,
            info,
            interner: info.type_interner(),
            layout: LayoutEngine::from_data_layout(info.target_layout()),
            string_globals,
            emitted_string_globals: RefCell::new(BTreeSet::new()),
            globals,
            declarations: RefCell::new(BTreeMap::new()),
            host_runtime_refs: RefCell::new(BTreeMap::new()),
            metadata_nodes: RefCell::new(Vec::new()),
            attr_groups: RefCell::new(BTreeMap::new()),
            branch_weights_cache: RefCell::new(BTreeMap::new()),
            tbaa_nodes: RefCell::new(BTreeMap::new()),
            trap_helpers: RefCell::new(BTreeMap::new()),
            alias_metadata,
            has_coroutines:
                arandu_middle::runtime_requirements::analyze_program_runtime_requirements(
                    program,
                    symbols,
                    info.type_interner(),
                )
                .coroutine,
            cgu_index,
            is_multi_cgu,
            cgu_func_indices,
            cgu_defined_funcs,
            cross_cgu_symbols,
            program_funcs_by_symbol,
        }
    }

    pub(super) fn string_global(&self, index: u32) -> Result<(String, usize), Diagnostic> {
        let entry = self
            .string_globals
            .get(&index)
            .cloned()
            .ok_or_else(|| ice("string literal has no LLVM global"))?;
        if self.is_multi_cgu {
            self.emitted_string_globals.borrow_mut().insert(index);
        }
        Ok(entry)
    }

    pub(super) fn require_static_declaration(&self, name: &str) {
        let quoted = quote_name(name);
        let key = format!("static:{quoted}");
        self.require_declaration(key.as_str(), format!("@{quoted} = external global i8"));
    }

    pub(super) fn format_func_signature_parts(
        &self,
        func: &AmirFunc,
        include_param_names: bool,
    ) -> Result<FuncSignatureParts, Diagnostic> {
        let return_ty = self.interner.resolve(func.return_type);
        let function_name = self.function_name(func.symbol);
        let is_main = function_name == "main";
        let exported = self.symbols.is_exported(func.symbol);
        let span = self.symbols.get(func.symbol).span;
        let mut return_text = if is_main && self.is_void(&return_ty) {
            "i32".to_owned()
        } else {
            self.llvm_ty(&return_ty)?
        };
        if exported && !is_main {
            return_text = format!(
                "{}{return_text}",
                super::export::scalar_extension(&return_ty)
            );
        }
        let mut sret = None;
        let mut export_return = None;
        if exported && is_export_aggregate(&return_ty) {
            let info = self.classify_export_type(&return_ty, span)?;
            let (aggregate, align) = self.alloca_type(&return_ty)?;
            return_text = match &info.ret {
                ReturnAbi::Void => "void".to_owned(),
                ReturnAbi::Sret => {
                    sret = Some((aggregate.clone(), align));
                    "void".to_owned()
                }
                ReturnAbi::Direct(lanes) => lanes_ty(lanes),
            };
            export_return = Some(ExportReturn {
                info,
                aggregate,
                align,
            });
        }

        let func_meta = self
            .alias_metadata
            .and_then(|meta| meta.for_func(func.symbol));
        let mut params = Vec::new();
        let mut aggregate_params = Vec::new();
        let mut copy_ro_params = Vec::new();
        if let Some((aggregate, align)) = &sret {
            if include_param_names {
                params.push(format!("ptr sret({aggregate}) align {align} %sret"));
            } else {
                params.push(format!("ptr sret({aggregate}) align {align}"));
            }
        }
        for temp in &func.params {
            let ty = self.interner.resolve(func.temps[temp.as_usize()].ty);
            if exported && is_export_aggregate(&ty) {
                let mut info = self.classify_export_type(&ty, span)?;
                if self.is_exported_destructor_receiver(func.symbol, &ty) {
                    info.param = ParamAbi::OwnedPointer;
                }
                let (aggregate, _) = self.alloca_type(&ty)?;
                let rendered = match &info.param {
                    ParamAbi::Ignored => String::new(),
                    ParamAbi::Indirect => {
                        if include_param_names {
                            format!(
                                "ptr byval({aggregate}) align {} %p{}",
                                info.align.max(1),
                                temp.as_usize()
                            )
                        } else {
                            format!("ptr byval({aggregate}) align {}", info.align.max(1))
                        }
                    }
                    ParamAbi::OwnedPointer => {
                        if include_param_names {
                            format!("ptr %p{}", temp.as_usize())
                        } else {
                            "ptr".to_owned()
                        }
                    }
                    ParamAbi::Direct(lanes) => lanes
                        .iter()
                        .enumerate()
                        .map(|(index, lane)| {
                            if include_param_names {
                                format!(
                                    "{} %p{}_{index}",
                                    super::export::part_ty(lane.part),
                                    temp.as_usize()
                                )
                            } else {
                                super::export::part_ty(lane.part)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                };
                if !rendered.is_empty() {
                    params.push(rendered);
                }
                aggregate_params.push((*temp, info, aggregate));
            } else {
                if self.is_void(&ty) {
                    continue;
                }
                let mut attribute = String::new();
                let param_llvm_ty;
                if !exported
                    && func_meta.is_some_and(|m| m.memory_attrs.copy_ro_params.contains(temp))
                    && let Ok(layout) = self.layout.layout_of_type(&ty, self.interner, self.info)
                    && layout.size > 0
                {
                    param_llvm_ty = "ptr".to_owned();
                    attribute.push_str(&format!(
                        "noalias readonly nonnull align {} dereferenceable({}) ",
                        layout.align.max(1),
                        layout.size
                    ));
                    copy_ro_params.push(*temp);
                } else {
                    param_llvm_ty = self.llvm_ty(&ty)?;
                    let computed = match &ty {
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
                                let inner_ar = self.interner.resolve(*inner);
                                if let Ok(layout) =
                                    self.layout
                                        .layout_of_type(&inner_ar, self.interner, self.info)
                                    && layout.size > 0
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
                    attribute.push_str(&computed);
                }
                if include_param_names {
                    params.push(format!("{param_llvm_ty} {attribute}{}", temp_name(*temp)));
                } else {
                    let attr = attribute.trim_end();
                    if attr.is_empty() {
                        params.push(param_llvm_ty);
                    } else {
                        params.push(format!("{param_llvm_ty} {attr}"));
                    }
                }
            }
        }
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
        Ok(FuncSignatureParts {
            return_text,
            nonnull_ret,
            params,
            mem_attr,
            export_return,
            aggregate_params,
            copy_ro_params,
        })
    }

    pub(super) fn finish_module_text(&self, body: &str) -> String {
        let mut output = String::new();
        if self.is_multi_cgu {
            let _ = writeln!(output, "; ModuleID = 'arandu-cgu-{:02}'", self.cgu_index);
            let _ = writeln!(
                output,
                "source_filename = \"arandu-cgu-{:02}\"",
                self.cgu_index
            );
        } else {
            output.push_str("; ModuleID = 'arandu'\n");
            output.push_str("source_filename = \"arandu\"\n");
        }
        if let Some(profile) = arandu_middle::embedded_profile(&self.info.target_identity().triple)
        {
            let _ = write!(
                output,
                "target triple = \"{}\"\ntarget datalayout = \"{}\"\n",
                profile.llvm_triple(),
                profile.llvm_datalayout()
            );
        }
        output.push('\n');
        let mut wrote_global = false;
        if self.is_multi_cgu {
            for &lit_idx in self.emitted_string_globals.borrow().iter() {
                if let Some(entry) = self.program.literal_pool.entries.get(lit_idx as usize)
                    && let Some(bytes) = entry_string_bytes(entry)
                {
                    let name = format!("@.str.{lit_idx}");
                    let _ = writeln!(
                        output,
                        "{name} = private unnamed_addr constant [{} x i8] c\"{}\\00\", align 1",
                        bytes.len() + 1,
                        escape_c_string(bytes)
                    );
                    wrote_global = true;
                }
            }
        }
        for global in &self.globals {
            output.push_str(global);
            output.push('\n');
            wrote_global = true;
        }
        if wrote_global {
            output.push('\n');
        }
        for declaration in self.declarations.borrow().values() {
            output.push_str(declaration);
            output.push('\n');
        }
        output.push('\n');
        output.push_str(body);
        let metadata_nodes = self.metadata_nodes.borrow();
        if !metadata_nodes.is_empty() {
            output.push('\n');
            for (index, body) in metadata_nodes.iter().enumerate() {
                let _ = writeln!(output, "!{index} = {body}");
            }
        }
        let attr_groups = self.attr_groups.borrow();
        if !attr_groups.is_empty() {
            let mut ordered: Vec<(&usize, &String)> =
                attr_groups.iter().map(|(k, v)| (v, k)).collect();
            ordered.sort_by_key(|(id, _)| **id);
            output.push('\n');
            for (id, features) in ordered {
                let _ = writeln!(
                    output,
                    "attributes #{id} = {{ \"target-features\"=\"{features}\" }}"
                );
            }
        }
        output
    }

    pub(super) fn require_internal_func_declaration(
        &self,
        symbol: SymbolId,
    ) -> Result<(), Diagnostic> {
        let Some(&idx) = self.program_funcs_by_symbol.get(&symbol) else {
            return Ok(());
        };
        let func = &self.program.funcs[idx];
        let name = self.function_name(symbol);
        let key = format!("fn:{name}");
        if self.declarations.borrow().contains_key(&key) {
            return Ok(());
        }
        let sig = self.format_func_signature_parts(func, false)?;
        let decl = format!(
            "declare {}{} @{}({}) {}nounwind",
            sig.nonnull_ret,
            sig.return_text,
            quote_name(&name),
            sig.params.join(", "),
            sig.mem_attr,
        );
        self.require_declaration(&key, decl);
        Ok(())
    }

    /// Materialize a declaration the first time emission references it.
    ///
    /// Textual LLVM IR prints every `declare` as a module entity, so unlike a
    /// JIT symbol table an unused declaration is observable output. Emission
    /// sites that write `@name` request the symbol here; [`Self::emit`] prints
    /// only the accumulated set, in deterministic `BTreeMap` order.
    pub(super) fn require_declaration(&self, key: &str, text: impl Into<String>) {
        self.declarations
            .borrow_mut()
            .entry(key.to_owned())
            .or_insert_with(|| text.into());
    }

    /// Interns a `"target-features"="..."` attribute group matching the module's
    /// target architecture and returns its `#N` id (or `None` when the features
    /// target a different architecture or a bare-metal profile without host ISA).
    pub(super) fn require_target_features_attr(&self, features: &[String]) -> Option<usize> {
        if features.is_empty() {
            return None;
        }
        let identity = self.info.target_identity();
        if !identity.triple.is_empty()
            && arandu_middle::embedded_profile(&identity.triple).is_some()
        {
            return None;
        }
        let arch = if !identity.arch.is_empty() {
            identity.arch.as_str()
        } else {
            identity.triple.split('-').next().unwrap_or("")
        };
        let target_arch =
            arandu_middle::target_features::TargetFeatureArch::from_triple_arch(arch)?;
        let mut enabled = Vec::new();
        for name in features {
            if let Some(spec) = arandu_middle::target_features::lookup_target_feature(name)
                && spec.arch == target_arch
            {
                enabled.push(format!("+{}", spec.llvm_name));
            }
        }
        if enabled.is_empty() {
            return None;
        }
        let key = enabled.join(",");
        let mut groups = self.attr_groups.borrow_mut();
        if let Some(&id) = groups.get(&key) {
            return Some(id);
        }
        let id = groups.len();
        groups.insert(key, id);
        Some(id)
    }

    pub(super) fn require_branch_weights(&self, w_true: u32, w_false: u32) -> String {
        if let Some(&id) = self.branch_weights_cache.borrow().get(&(w_true, w_false)) {
            return format!("!{id}");
        }
        let id = self.alloc_metadata_node(|_| {
            format!("!{{!\"branch_weights\", i32 {w_true}, i32 {w_false}}}")
        });
        self.branch_weights_cache
            .borrow_mut()
            .insert((w_true, w_false), id);
        format!("!{id}")
    }

    pub(super) fn require_cold_trap_weights(&self) -> String {
        self.require_branch_weights(1, 1048576)
    }

    pub(super) fn require_llvm_trap(&self) {
        self.require_declaration("llvm.trap", "declare void @llvm.trap()");
    }

    /// The constant holding `panic: <message>\n` for `kind`, its length, and
    /// the POSIX `write` that prints it on the standard error stream.
    pub(super) fn require_trap_message(
        &self,
        kind: arandu_middle::amir::TrapKind,
    ) -> (String, usize, &'static str) {
        let report = kind.report();
        let name = format!("@ar.trap.{kind:?}");
        self.require_declaration(
            &name,
            format!(
                "{name} = private unnamed_addr constant [{} x i8] c\"{}\", align 1",
                report.len(),
                super::escape_c_string(report.as_bytes())
            ),
        );
        let len = self.require_posix_write();
        (name, report.len(), len)
    }

    pub(super) fn require_contract_observe_message(&self) -> (String, usize, &'static str) {
        const MSG: &[u8] = b"contract violation observed\n";
        let name = "@ar.contract.observe".to_owned();
        self.require_declaration(
            &name,
            format!(
                "{name} = private unnamed_addr constant [{} x i8] c\"{}\", align 1",
                MSG.len(),
                super::escape_c_string(MSG)
            ),
        );
        let len = self.require_posix_write();
        (name, MSG.len(), len)
    }

    pub(super) fn require_posix_write(&self) -> &'static str {
        let len = ptr_int(self.layout.pointer_width());
        self.require_declaration(
            "write",
            format!("declare {len} @write(i32, ptr, {len}) nounwind"),
        );
        len
    }

    pub(super) fn require_trap_helper(&self, kind: arandu_middle::amir::TrapKind) -> String {
        let _ = self.require_trap_message(kind);
        self.require_llvm_trap();
        let name = format!("__arandu_trap_{kind:?}");
        self.trap_helpers
            .borrow_mut()
            .entry(name.clone())
            .or_insert(kind);
        name
    }

    pub(super) fn require_raw_malloc(&self) {
        let len = ptr_int(self.layout.pointer_width());
        self.require_declaration(
            "ar_rt_raw_malloc",
            format!("declare noalias ptr @ar_rt_raw_malloc({len}) nounwind allocsize(0)"),
        );
    }

    pub(super) fn require_raw_free(&self) {
        self.require_declaration(
            "ar_rt_raw_free",
            "declare void @ar_rt_raw_free(ptr) nounwind willreturn",
        );
    }

    pub(super) fn require_task_arena_alloc(&self) {
        let len = ptr_int(self.layout.pointer_width());
        self.require_declaration(
            "ar_task_arena_alloc",
            format!("declare noalias ptr @ar_task_arena_alloc({len}, {len}) nounwind allocsize(0)"),
        );
    }

    pub(super) fn require_task_arena_fast_state(&self) {
        // When the module contains coroutines, tasks may migrate threads across
        // suspend points; `memory(inaccessiblemem: read)` prevents LLVM from
        // hoisting or CSEing an inlined sync helper's TLS task-arena state
        // across a suspend/yield while preserving non-aliasing with user memory.
        let mem_attr = if self.has_coroutines {
            "memory(inaccessiblemem: read)"
        } else {
            "memory(none)"
        };
        self.require_declaration(
            "ar_task_arena_fast_state",
            format!("declare ptr @ar_task_arena_fast_state() nounwind willreturn {mem_attr}"),
        );
    }

    pub(super) fn require_task_arena_checkpoint(&self) {
        self.require_declaration(
            "ar_task_arena_checkpoint",
            "declare i64 @ar_task_arena_checkpoint() nounwind willreturn",
        );
    }

    pub(super) fn require_task_arena_rewind(&self) {
        self.require_declaration(
            "ar_task_arena_rewind",
            "declare void @ar_task_arena_rewind(i64) nounwind willreturn",
        );
    }

    pub(super) fn require_memcmp(&self) {
        let len = ptr_int(self.layout.pointer_width());
        self.require_declaration(
            "memcmp",
            format!("declare i32 @memcmp(ptr nocapture readonly, ptr nocapture readonly, {len}) nounwind willreturn memory(argmem: read)"),
        );
    }

    pub(super) fn memset_intrinsic(&self) -> &'static str {
        if self.layout.pointer_width() == 4 {
            "llvm.memset.p0.i32"
        } else {
            "llvm.memset.p0.i64"
        }
    }

    pub(super) fn require_memcpy(&self) {
        let memcpy = self.memcpy_intrinsic();
        let len = ptr_int(self.layout.pointer_width());
        self.require_declaration(
            memcpy,
            format!("declare void @{memcpy}(ptr, ptr, {len}, i1)"),
        );
    }

    pub(super) fn require_memset(&self) {
        let memset = self.memset_intrinsic();
        let len = ptr_int(self.layout.pointer_width());
        self.require_declaration(
            memset,
            format!("declare void @{memset}(ptr, i8, {len}, i1)"),
        );
    }

    /// `ToStr` helpers keep their fixed host signatures: `bool` crosses as
    /// `i8` and `char` as `i32`, independent of the Arandu facade.
    pub(super) fn require_to_str_helper(&self, name: &str) -> Result<(), Diagnostic> {
        let text = match name {
            "ar_jit_i64_to_str" => "declare ptr @ar_jit_i64_to_str(i64, ptr) nounwind",
            "ar_jit_u64_to_str" => "declare ptr @ar_jit_u64_to_str(i64, ptr) nounwind",
            "ar_jit_f64_to_str" => "declare ptr @ar_jit_f64_to_str(double, ptr) nounwind",
            "ar_jit_bool_to_str" => "declare ptr @ar_jit_bool_to_str(i8, ptr) nounwind",
            "ar_jit_char_to_str" => "declare ptr @ar_jit_char_to_str(i32, ptr) nounwind",
            "ar_jit_err_to_str" => "declare ptr @ar_jit_err_to_str(ptr, ptr) nounwind",
            other => return Err(ice(format!("unknown ToStr helper {other}"))),
        };
        self.require_declaration(name, text);
        Ok(())
    }

    pub(super) fn require_gen_helper(&self, name: &str) -> Result<(), Diagnostic> {
        let text = match name {
            "ar_gen_insert_raw" => "declare i64 @ar_gen_insert_raw(ptr, i64, i64, ptr)",
            "ar_gen_get_raw" => "declare i1 @ar_gen_get_raw(i64, ptr, i64, i64)",
            "ar_gen_set_raw" => "declare i1 @ar_gen_set_raw(i64, ptr, i64, i64, ptr)",
            "ar_gen_upsert_raw" => "declare i64 @ar_gen_upsert_raw(i64, ptr, i64, i64, ptr)",
            "ar_gen_remove_raw" => "declare i1 @ar_gen_remove_raw(i64, ptr, i64, i64)",
            other => return Err(ice(format!("unknown GenRef helper {other}"))),
        };
        self.require_declaration(name, text);
        Ok(())
    }

    pub(super) fn require_bit_intrinsic(&self, name: &str) -> Result<(), Diagnostic> {
        let (intrinsic, width) = name
            .rsplit_once(".i")
            .ok_or_else(|| ice(format!("bit intrinsic {name} has no integer width")))?;
        let width: u32 = width
            .parse()
            .map_err(|_| ice(format!("bit intrinsic {name} has an invalid width")))?;
        let text = match intrinsic {
            "llvm.fshl" | "llvm.fshr" => {
                format!("declare i{width} @{name}(i{width}, i{width}, i{width})")
            }
            "llvm.ctpop" | "llvm.bitreverse" | "llvm.bswap" => {
                format!("declare i{width} @{name}(i{width})")
            }
            "llvm.ctlz" | "llvm.cttz" => format!("declare i{width} @{name}(i{width}, i1)"),
            other => return Err(ice(format!("unknown bit intrinsic {other}"))),
        };
        self.require_declaration(name, text);
        Ok(())
    }

    /// Declare an extern callee with the exact signature the call site emits.
    ///
    /// `signature_for` is the single source of truth for extern ABIs, so the
    /// declaration cannot drift from the `call` instruction.
    pub(super) fn require_extern_signature(
        &self,
        name: &str,
        args: &[ArType],
        ret: &ArType,
        is_variadic: bool,
    ) -> Result<(), Diagnostic> {
        let mut flattened = Vec::new();
        for arg in args {
            flattened.extend(self.host_abi_param_llvm_tys(arg)?);
        }
        if is_variadic {
            flattened.push("...".to_owned());
        }
        let ret = self.llvm_ty(ret)?;
        let params = flattened.join(", ");
        let calling_convention = self.runtime_calling_convention(name);
        let (ret_attr, fn_attrs) = runtime_extern_attrs(name);
        self.require_declaration(
            name,
            format!(
                "declare {calling_convention}{ret_attr}{ret} @{}({params}){fn_attrs}",
                quote_name(name)
            ),
        );
        Ok(())
    }

    pub(super) fn emit(self) -> Result<String, Diagnostic> {
        if !self.is_multi_cgu
            && let Some((_, second, name)) = self.symbols.exported_symbol_collision()
        {
            return Err(Diagnostic::error(
                DiagCode::T049InvalidFfiExport,
                format!(
                    "exported symbol '{name}' is claimed by two functions; C has a single namespace, so give one of them a distinct `@Export(\"...\")` name"
                ),
                self.symbols.get(second).span,
            ));
        }
        let mut body = String::new();
        for &func_idx in &self.cgu_func_indices {
            let func = &self.program.funcs[func_idx];
            let function = FuncEmitter::new(&self, func)?;
            body.push_str(&function.emit()?);
            body.push('\n');
        }
        for (helper_name, kind) in self.trap_helpers.borrow().iter() {
            let (msg, msg_len, len_ty) = self.require_trap_message(*kind);
            self.require_llvm_trap();
            let _ = writeln!(
                body,
                "define internal void @{helper_name}() cold noinline noreturn nounwind {{\nentry:\n  %0 = call {len_ty} @write(i32 2, ptr {msg}, {len_ty} {msg_len})\n  call void @llvm.trap()\n  unreachable\n}}\n"
            );
        }

        if !self.is_multi_cgu
            && let Some(profile) =
                arandu_middle::embedded_profile(&self.info.target_identity().triple)
            && let Err(diagnostic) = self.check_freestanding_exports(profile.triple())
        {
            return Err(diagnostic);
        }

        Ok(self.finish_module_text(&body))
    }

    pub(super) fn function_name(&self, symbol: SymbolId) -> String {
        self.symbols.try_get(symbol).map_or_else(
            || format!("sym{}", symbol.local_id.0),
            |symbol| self.symbols.host_func_name(symbol).to_owned(),
        )
    }

    pub(super) fn is_internal(&self, symbol: SymbolId) -> bool {
        self.program_funcs_by_symbol.contains_key(&symbol)
    }

    pub(super) fn is_defined_in_cgu(&self, symbol: SymbolId) -> bool {
        self.cgu_defined_funcs.contains(&symbol)
    }

    /// Linkage prefix for a function definition.
    ///
    /// Only `@Export`, `main`, and symbols referenced from another CGU are
    /// visible to the linker. Every other definition keeps internal linkage.
    pub(super) fn definition_linkage(&self, symbol: SymbolId, name: &str) -> &'static str {
        if name == "main"
            || self.symbols.is_exported(symbol)
            || self.cross_cgu_symbols.contains(&symbol)
        {
            ""
        } else {
            "internal "
        }
    }

    /// Declarations materialized so far, used to attribute to a single
    /// function the extern symbols its body actually references.
    pub(super) fn declaration_snapshot(&self) -> BTreeSet<String> {
        self.declarations.borrow().keys().cloned().collect()
    }

    /// Record the declarations a finished function body added.
    pub(super) fn record_function_declarations(&self, symbol: SymbolId, before: BTreeSet<String>) {
        let added: BTreeSet<String> = self
            .declaration_snapshot()
            .difference(&before)
            .cloned()
            .collect();
        if !added.is_empty() {
            self.host_runtime_refs
                .borrow_mut()
                .entry(symbol)
                .or_default()
                .extend(added);
        }
    }

    /// Reject an `@Export` whose reachable code needs the host runtime.
    ///
    /// A freestanding image has no allocator, fat-string helpers, generator
    /// tables or coroutine scheduler. Emitting such a symbol would only fail at
    /// link time with an undefined reference, so the boundary is validated
    /// here, where the span of the exported function is still available.
    fn check_freestanding_exports(&self, target: &str) -> Result<(), Diagnostic> {
        let mut callees: HashMap<SymbolId, BTreeSet<SymbolId>> = HashMap::new();
        for func in &self.program.funcs {
            let mut edges = BTreeSet::new();
            for block in &func.blocks {
                for statement in func.block_stmts(block.id) {
                    if let AmirStmt::Call {
                        callee: AmirOperand::FunctionRef(callee),
                        ..
                    } = statement
                    {
                        edges.insert(*callee);
                    }
                }
            }
            callees.insert(func.symbol, edges);
        }

        for func in &self.program.funcs {
            if !self.symbols.is_exported(func.symbol) {
                continue;
            }
            let mut visited = BTreeSet::new();
            let mut pending = vec![func.symbol];
            let mut required = BTreeSet::new();
            while let Some(current) = pending.pop() {
                if !visited.insert(current) {
                    continue;
                }
                if let Some(names) = self.host_runtime_refs.borrow().get(&current) {
                    required.extend(
                        names
                            .iter()
                            .filter(|name| is_host_runtime_symbol(name))
                            .cloned(),
                    );
                }
                if required.is_empty()
                    && let Some(target_func) =
                        self.program.funcs.iter().find(|f| f.symbol == current)
                {
                    let req =
                        arandu_middle::runtime_requirements::analyze_func_runtime_requirements(
                            target_func,
                            self.symbols,
                            self.info.type_interner(),
                        );
                    if !req.is_freestanding_compatible() {
                        if req.task_arena {
                            required.insert("task_arena".to_owned());
                        }
                        if req.gen_arena {
                            required.insert("gen_arena".to_owned());
                        }
                        if req.heap {
                            required.insert("heap".to_owned());
                        }
                        if req.coroutine {
                            required.insert("coroutine".to_owned());
                        }
                        if req.threads {
                            required.insert("threads".to_owned());
                        }
                        if req.host_io {
                            required.insert("host_io".to_owned());
                        }
                    }
                }
                if let Some(edges) = callees.get(&current) {
                    pending.extend(edges.iter().copied());
                }
            }
            if required.is_empty() {
                continue;
            }
            let symbol = self.symbols.get(func.symbol);
            let needed: Vec<&str> = required.iter().map(String::as_str).collect();
            return Err(Diagnostic::error(
                DiagCode::T049InvalidFfiExport,
                format!(
                    "exported function '{}' needs the host runtime ({}) which target '{target}' \
                     cannot provide; keep the exported path free of allocation, strings, \
                     generators and coroutines",
                    self.symbols.host_func_name(symbol),
                    needed.join(", ")
                ),
                symbol.span,
            ));
        }
        Ok(())
    }

    /// Runtime fat-string helpers use `extern "sysv64"` on Windows so their
    /// ABI matches Cranelift JIT. LLVM's default convention on Windows is Win64,
    /// so preserve the runtime convention explicitly for these imports.
    pub(super) fn runtime_calling_convention(&self, name: &str) -> &'static str {
        if self.info.target_identity().os == "windows"
            && self.info.target_identity().arch == "x86_64"
            && super::WINDOWS_SYSV_RUNTIME_SYMBOLS.contains(&name)
        {
            "x86_64_sysvcc "
        } else {
            ""
        }
    }

    pub(super) fn intrinsic_kind(&self, symbol: SymbolId) -> Option<IntrinsicKind> {
        let symbol = self.symbols.try_get(symbol)?;
        if symbol.kind != SymbolKind::ExternFunc {
            return None;
        }
        IntrinsicKind::from_declared_name(&symbol.name, symbol.lang_item)
    }

    pub(super) fn signature_for(
        &self,
        symbol: SymbolId,
        call_args: &[AmirOperand],
        caller: &AmirFunc,
    ) -> (Vec<ArType>, ArType) {
        let name = self.function_name(symbol);
        if let Some(signature) = self.host_bridge_signature(&name) {
            return signature;
        }
        if let Some((args, ret)) = self.program.extern_funcs.get(&symbol) {
            return (args.clone(), ret.clone());
        }
        if let Some(ty) = self.info.decl_type_id(symbol)
            && let ArType::Func(args, ret) = self.interner.resolve(ty)
        {
            let args = self
                .interner
                .type_args(args)
                .iter()
                .map(|id| self.interner.resolve(*id))
                .collect();
            return (args, self.interner.resolve(ret));
        }
        if let Some(func) = self.program.funcs.iter().find(|func| func.symbol == symbol) {
            let args = func
                .params
                .iter()
                .map(|temp| self.interner.resolve(func.temps[temp.as_usize()].ty))
                .collect();
            return (args, self.interner.resolve(func.return_type));
        }
        let args = call_args
            .iter()
            .map(|arg| self.operand_type(arg, caller))
            .collect();
        (args, ArType::Void)
    }

    /// Fixed host ABIs that must not follow the Arandu `int` facade.
    fn host_bridge_signature(&self, name: &str) -> Option<(Vec<ArType>, ArType)> {
        let void_ptr = self.void_ptr_ty();
        let i64_ty = ArType::Primitive(Primitive::I64);
        match name {
            "ar_rt_spawn_i64" => Some((vec![void_ptr], i64_ty)),
            "ar_rt_join_i64" => Some((vec![i64_ty.clone()], i64_ty)),
            "ar_rt_block_on_i64" | "ar_co_block_on_i64" => Some((vec![void_ptr], i64_ty)),
            "ar_co_make_ready_i64" => Some((vec![i64_ty], void_ptr)),
            _ => None,
        }
    }

    pub(super) fn operand_type(&self, operand: &AmirOperand, func: &AmirFunc) -> ArType {
        match operand {
            AmirOperand::Copy(temp) | AmirOperand::Move(temp) => {
                self.interner.resolve(func.temps[temp.as_usize()].ty)
            }
            AmirOperand::Constant(constant) => self.constant_type(constant),
            AmirOperand::FunctionRef(symbol) | AmirOperand::GlobalRef(symbol) => {
                if let Some(ty) = self.info.decl_type_id(*symbol) {
                    let ty = self.interner.resolve(ty);
                    if matches!(ty, ArType::Func(..)) {
                        return ty;
                    }
                }
                ArType::Ptr(self.interner.intern(ArType::Void))
            }
        }
    }

    fn constant_type(&self, constant: &AmirConstant) -> ArType {
        match constant {
            AmirConstant::Pool(id) => match self.program.literal_pool.get(*id) {
                arandu_middle::literal_pool::AmirLiteralEntry::Int(_) => {
                    ArType::Primitive(Primitive::Int)
                }
                arandu_middle::literal_pool::AmirLiteralEntry::Float(_) => {
                    ArType::Primitive(Primitive::Float)
                }
                arandu_middle::literal_pool::AmirLiteralEntry::FloatBits(value) => {
                    ArType::Primitive(match value.ty().bit_width() {
                        32 => Primitive::F32,
                        _ => Primitive::F64,
                    })
                }
                // Byte blobs share the `str` fat-pointer ABI (data + length).
                arandu_middle::literal_pool::AmirLiteralEntry::Str(_)
                | arandu_middle::literal_pool::AmirLiteralEntry::Bytes(_) => {
                    ArType::Primitive(Primitive::Str)
                }
                arandu_middle::literal_pool::AmirLiteralEntry::Char(_) => {
                    ArType::Primitive(Primitive::Char)
                }
            },
            AmirConstant::Bool(_) => ArType::Primitive(Primitive::Bool),
            AmirConstant::Nil => ArType::Ptr(self.interner.intern(ArType::Void)),
        }
    }

    pub(super) fn llvm_ty(&self, ty: &ArType) -> Result<String, Diagnostic> {
        if self.is_byte_aggregate(ty) {
            return self.aggregate_ty(ty);
        }
        llvm_type(ty, self.interner, self.layout.pointer_width()).map_err(ice)
    }

    /// Aggregates use the target layout as an opaque byte array. Their AMIR
    /// values are still first-class LLVM values, but fields are addressed by
    /// byte offset instead of relying on LLVM's own struct layout rules.
    fn is_byte_aggregate(&self, ty: &ArType) -> bool {
        matches!(
            ty,
            ArType::Named(..)
                | ArType::Tuple(..)
                | ArType::Array(..)
                | ArType::Option(_)
                | ArType::Result(_, _)
                | ArType::Poll(_)
                | ArType::Range(_)
        )
    }

    fn aggregate_ty(&self, ty: &ArType) -> Result<String, Diagnostic> {
        let layout = self
            .layout
            .layout_of_type(ty, self.interner, self.info)
            .map_err(|error| ice(format!("LLVM layout failed for {ty:?}: {error}")))?;
        let size = layout.size.max(1);
        let align = layout.align.max(1);
        let max_word = self.layout.pointer_width().min(8);
        if max_word >= 8 && align >= 8 && size.is_multiple_of(8) {
            Ok(format!("[{} x i64]", size / 8))
        } else if max_word >= 4 && align >= 4 && size.is_multiple_of(4) {
            Ok(format!("[{} x i32]", size / 4))
        } else if align >= 2 && size.is_multiple_of(2) {
            Ok(format!("[{} x i16]", size / 2))
        } else {
            Ok(format!("[{size} x i8]"))
        }
    }

    pub(super) fn alloca_type(&self, ty: &ArType) -> Result<(String, u64), Diagnostic> {
        let layout = self
            .layout
            .layout_of_type(ty, self.interner, self.info)
            .map_err(|error| ice(format!("LLVM layout failed for {ty:?}: {error}")))?;
        let size = layout.size;
        let align = layout.align.max(1);
        if size == 0 {
            return Ok(("[1 x i8]".to_owned(), align));
        }
        let text = match self.llvm_ty(ty) {
            Ok(text) if text != "void" => text,
            _ => format!("[{size} x i8]"),
        };
        Ok((text, align))
    }

    pub(super) fn align_of(&self, ty: &ArType) -> u64 {
        self.layout
            .layout_of_type(ty, self.interner, self.info)
            .map_or(1, |layout| layout.align.max(1))
    }

    pub(super) fn pointer_align(&self) -> u64 {
        self.layout.data_layout.pointer_align().max(1)
    }

    /// LLVM integer for pointer-sized lengths and indices. Bytes, not bits.
    pub(super) fn ptr_int_ty(&self) -> &'static str {
        ptr_int(self.layout.pointer_width())
    }

    pub(super) fn fat_ptr_llvm_ty(&self) -> String {
        fat_ptr_llvm_ty(self.layout.pointer_width())
    }

    pub(super) fn memcpy_intrinsic(&self) -> &'static str {
        if self.layout.pointer_width() == 4 {
            "llvm.memcpy.p0.p0.i32"
        } else {
            "llvm.memcpy.p0.p0.i64"
        }
    }

    pub(super) fn usize_ty(&self) -> ArType {
        ArType::Primitive(Primitive::USize)
    }

    pub(super) fn i64_ty(&self) -> ArType {
        ArType::Primitive(Primitive::I64)
    }

    pub(super) fn void_ptr_ty(&self) -> ArType {
        ArType::Ptr(self.interner.intern(ArType::Void))
    }

    pub(super) fn is_signed(&self, ty: &ArType) -> bool {
        match ty {
            ArType::IntLiteral => true,
            ArType::Primitive(primitive) => primitive.is_signed(),
            ArType::Vector(vector) => vector.lane().is_signed(),
            _ => false,
        }
    }

    pub(super) fn integer_width(&self, ty: &ArType) -> Option<u64> {
        match ty {
            // `llvm_type` represents an unconstrained integer literal as i32;
            // keep coercion's width model aligned with that ABI choice.
            ArType::IntLiteral => Some(32),
            ArType::Primitive(primitive) => Some(match primitive {
                Primitive::Bool => 1,
                Primitive::Int | Primitive::Uint | Primitive::I32 | Primitive::U32 => 32,
                // `DataLayout::pointer_width` is bytes; LLVM integer widths are bits.
                Primitive::ISize | Primitive::USize => self.layout.pointer_width() * 8,
                Primitive::I8 | Primitive::U8 | Primitive::Byte => 8,
                Primitive::I16 | Primitive::U16 => 16,
                Primitive::I64 | Primitive::U64 => 64,
                Primitive::Char => 32,
                _ => return None,
            }),
            _ => None,
        }
    }

    pub(super) fn is_pointer(&self, ty: &ArType) -> bool {
        matches!(
            ty,
            ArType::Ptr(_)
                | ArType::Ref(_)
                | ArType::RefMut(_)
                | ArType::GenRef
                | ArType::Coroutine(_)
                | ArType::Err
                | ArType::Func(..)
        )
    }

    pub(super) fn is_fat_pointer(&self, ty: &ArType) -> bool {
        matches!(
            ty,
            ArType::Primitive(Primitive::Str) | ArType::Slice(_) | ArType::MutSlice(_)
        )
    }

    /// LLVM types for one logical parameter at the host/C ABI boundary.
    ///
    /// Fat `str` and slices become two scalar slots (`ptr`, pointer integer),
    /// matching Cranelift and runtime helpers such as `ar_fs_read_all`.
    /// Void parameters contribute no slots. Internal Arandu→Arandu calls keep
    /// the first-class fat value ABI from [`Self::fat_ptr_llvm_ty`].
    pub(super) fn host_abi_param_llvm_tys(&self, ty: &ArType) -> Result<Vec<String>, Diagnostic> {
        if self.is_void(ty) {
            return Ok(Vec::new());
        }
        if self.is_fat_pointer(ty) {
            return Ok(vec!["ptr".to_owned(), self.ptr_int_ty().to_owned()]);
        }
        Ok(vec![self.llvm_ty(ty)?])
    }

    pub(super) fn is_float(&self, ty: &ArType) -> bool {
        matches!(ty, ArType::FloatLiteral) || matches!(ty, ArType::Primitive(p) if p.is_float())
    }

    pub(super) fn is_void(&self, ty: &ArType) -> bool {
        matches!(ty, ArType::Void | ArType::Never)
    }

    pub(super) fn vector_info(&self, ty: &ArType) -> Option<(VectorType, u64, Primitive)> {
        let ArType::Vector(vector) = ty else {
            return None;
        };
        let lanes = match vector {
            VectorType::F32x4 => 4,
            VectorType::F64x2 => 2,
            VectorType::I32x4 => 4,
            VectorType::I16x8 => 8,
            VectorType::U8x16 => 16,
            VectorType::I64x2 => 2,
        };
        Some((*vector, lanes, vector.lane()))
    }
}

/// Return-value and function attributes for known runtime allocator/free symbols.
fn runtime_extern_attrs(name: &str) -> (&'static str, &'static str) {
    match name {
        "ar_rt_raw_malloc" | "ar_vec_malloc" | "ar_rt_alloc_aligned" | "ar_task_arena_alloc" => {
            ("noalias ", " nounwind allocsize(0)")
        }
        "ar_vec_realloc" | "ar_rt_realloc_aligned" => ("noalias ", " nounwind"),
        "ar_rt_raw_free" | "ar_vec_buf_free" | "ar_rt_free_aligned" => ("", " nounwind willreturn"),
        "ar_rt_cpu_has_feature" => ("", " nounwind willreturn"),
        "memcmp" => ("", " nounwind willreturn memory(argmem: read)"),
        _ => ("", ""),
    }
}

/// Symbols provided by the packaged host runtime, never by a freestanding
/// image. Extern C functions declared by the user are not in this set.
fn is_host_runtime_symbol(name: &str) -> bool {
    name.starts_with("ar_rt_")
        || name.starts_with("ar_jit_")
        || name.starts_with("ar_gen_")
        || name.starts_with("ar_co_")
        || name.starts_with("ar_task_arena_")
        || name == "ar_str_concat"
        || name == "memcmp"
}

/// Bytes behind a pooled string-like literal.
///
/// `Str` holds UTF-8 text; `Bytes` holds a frozen blob that may contain
/// non-UTF-8 bytes. Both share the `str` fat-pointer ABI (data + length), so
/// they share the same rodata global and only the backing storage differs.
pub(super) struct FuncSignatureParts {
    pub(super) return_text: String,
    pub(super) nonnull_ret: &'static str,
    pub(super) params: Vec<String>,
    pub(super) mem_attr: &'static str,
    pub(super) export_return: Option<super::ExportReturn>,
    pub(super) aggregate_params: Vec<(
        arandu_middle::amir::TempId,
        arandu_middle::layout::ExportAbiInfo,
        String,
    )>,
    pub(super) copy_ro_params: Vec<arandu_middle::amir::TempId>,
}

pub(super) fn emit_partitioned_cgus(
    program: &AmirProgram,
    symbols: &SymbolTable,
    info: &dyn CodegenTypeContext,
    alias_metadata: Option<&ProgramAliasMetadata>,
    num_cgus: usize,
) -> Result<Vec<super::LlvmCgu>, Diagnostic> {
    use std::cmp::Reverse;
    let k = num_cgus.clamp(1, program.funcs.len());

    // Group functions by file_id to preserve module locality (editing 1 file
    // invalidates at most 1 CGU and intra-module calls remain in the same CGU).
    let mut by_file: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, func) in program.funcs.iter().enumerate() {
        by_file.entry(func.symbol.file_id).or_default().push(idx);
    }

    let mut buckets: Vec<(usize, Vec<usize>)> = (0..k).map(|_| (0usize, Vec::new())).collect();
    if by_file.len() >= k {
        // Assign files deterministically by `file_id` order so editing statements
        // in one file never reshuffles untouched files across CGU indices.
        for (order_idx, (_, idxs)) in by_file.into_iter().enumerate() {
            buckets[order_idx % k].1.extend(idxs);
        }
    } else {
        let mut items: Vec<(usize, u32, u32, usize)> = program
            .funcs
            .iter()
            .enumerate()
            .map(|(idx, func)| {
                let weight = func.stmts.payloads.len().saturating_add(1);
                (weight, func.symbol.file_id, func.symbol.local_id.0, idx)
            })
            .collect();
        items.sort_by_key(|(weight, file_id, local_id, _)| (Reverse(*weight), *file_id, *local_id));
        for (weight, _, _, idx) in items {
            let Some((best, _)) = buckets
                .iter()
                .enumerate()
                .min_by_key(|(bi, (bw, _))| (*bw, *bi))
            else {
                break;
            };
            buckets[best].0 = buckets[best].0.saturating_add(weight);
            buckets[best].1.push(idx);
        }
    }

    let mut partitions: Vec<Vec<usize>> = buckets
        .into_iter()
        .map(|(_, mut idxs)| {
            idxs.sort_unstable();
            idxs
        })
        .filter(|idxs| !idxs.is_empty())
        .collect();
    if partitions.is_empty() {
        partitions.push((0..program.funcs.len()).collect());
    }

    let mut cgu_of: HashMap<SymbolId, usize> = HashMap::with_capacity(program.funcs.len());
    for (ci, idxs) in partitions.iter().enumerate() {
        for &idx in idxs {
            cgu_of.insert(program.funcs[idx].symbol, ci);
        }
    }

    let mut cross_cgu_symbols: BTreeSet<SymbolId> = BTreeSet::new();
    for func in &program.funcs {
        let Some(&owner_cgu) = cgu_of.get(&func.symbol) else {
            continue;
        };
        let mut check_op = |op: &AmirOperand| {
            if let AmirOperand::FunctionRef(sym) | AmirOperand::GlobalRef(sym) = op
                && let Some(&target_cgu) = cgu_of.get(sym)
                && target_cgu != owner_cgu
            {
                cross_cgu_symbols.insert(*sym);
            }
        };
        for block in &func.blocks {
            for stmt in func.block_stmts(block.id) {
                arandu_middle::amir::visit::for_each_stmt_operand(stmt, &mut check_op);
            }
            arandu_middle::amir::visit::for_each_terminator_operand(
                &block.terminator,
                &mut check_op,
            );
        }
    }
    if partitions.len() > 1 {
        for func in &program.funcs {
            if info.is_destructor_instance(func.symbol) {
                cross_cgu_symbols.insert(func.symbol);
            }
        }
    }

    let mut merged_host_refs: BTreeMap<SymbolId, BTreeSet<String>> = BTreeMap::new();
    let mut result = Vec::with_capacity(partitions.len());
    for (index, idxs) in partitions.into_iter().enumerate() {
        let emitter = ModuleEmitter::new_for_cgu(
            program,
            symbols,
            info,
            alias_metadata,
            index,
            true,
            idxs,
            cross_cgu_symbols.clone(),
        );
        let ir = {
            let mut body = String::new();
            for &func_idx in &emitter.cgu_func_indices {
                let func = &emitter.program.funcs[func_idx];
                let function = FuncEmitter::new(&emitter, func)?;
                body.push_str(&function.emit()?);
                body.push('\n');
            }
            for (helper_name, kind) in emitter.trap_helpers.borrow().iter() {
                let (msg, msg_len, len_ty) = emitter.require_trap_message(*kind);
                emitter.require_llvm_trap();
                let _ = writeln!(
                    body,
                    "define internal void @{helper_name}() cold noinline noreturn nounwind {{\nentry:\n  %0 = call {len_ty} @write(i32 2, ptr {msg}, {len_ty} {msg_len})\n  call void @llvm.trap()\n  unreachable\n}}\n"
                );
            }
            for (sym, refs) in emitter.host_runtime_refs.borrow().iter() {
                merged_host_refs
                    .entry(*sym)
                    .or_default()
                    .extend(refs.iter().cloned());
            }
            emitter.finish_module_text(&body)
        };
        result.push(super::LlvmCgu {
            index,
            name: format!("cgu-{index:02}"),
            ir,
        });
    }

    if let Some(profile) = arandu_middle::embedded_profile(&info.target_identity().triple) {
        let checker = ModuleEmitter::new(program, symbols, info, alias_metadata);
        *checker.host_runtime_refs.borrow_mut() = merged_host_refs;
        checker.check_freestanding_exports(profile.triple())?;
    }

    Ok(result)
}

fn entry_string_bytes(entry: &arandu_middle::literal_pool::AmirLiteralEntry) -> Option<&[u8]> {
    match entry {
        arandu_middle::literal_pool::AmirLiteralEntry::Str(value) => Some(value.as_bytes()),
        arandu_middle::literal_pool::AmirLiteralEntry::Bytes(value) => Some(value.as_ref()),
        _ => None,
    }
}

/// A global holding `bytes`. With relocations it is a packed struct whose
/// pointer-sized words at those offsets hold the addresses of `objects`;
/// code reaches it through an opaque pointer, so its own type is free.
fn static_global(
    name: &str,
    kind: &str,
    bytes: &[u8],
    alignment: u64,
    relocations: &[arandu_middle::ctfe::StaticRelocation],
    objects: &[String],
    pointer: u64,
) -> String {
    let align = alignment.max(1);
    if relocations.is_empty() {
        let mut bytes = bytes.to_vec();
        if bytes.is_empty() {
            bytes.push(0);
        }
        return format!(
            "@{name} = {kind} [{} x i8] c\"{}\", align {align}",
            bytes.len(),
            escape_c_string(&bytes)
        );
    }
    let mut sorted = relocations.to_vec();
    sorted.sort_by_key(|relocation| relocation.offset);
    let mut types = Vec::new();
    let mut values = Vec::new();
    let mut cursor = 0usize;
    let pointer = usize::try_from(pointer).unwrap_or(8);
    let push_bytes = |types: &mut Vec<String>, values: &mut Vec<String>, chunk: &[u8]| {
        if !chunk.is_empty() {
            types.push(format!("[{} x i8]", chunk.len()));
            values.push(format!(
                "[{} x i8] c\"{}\"",
                chunk.len(),
                escape_c_string(chunk)
            ));
        }
    };
    for relocation in &sorted {
        let offset = usize::try_from(relocation.offset).unwrap_or(usize::MAX);
        let Some(target) = objects.get(relocation.target) else {
            continue;
        };
        if offset < cursor || offset.saturating_add(pointer) > bytes.len() {
            continue;
        }
        push_bytes(&mut types, &mut values, &bytes[cursor..offset]);
        types.push("ptr".to_owned());
        values.push(format!("ptr @{target}"));
        cursor = offset + pointer;
    }
    push_bytes(&mut types, &mut values, &bytes[cursor..]);
    format!(
        "@{name} = {kind} <{{ {} }}> <{{ {} }}>, align {align}",
        types.join(", "),
        values.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::ModuleEmitter;
    use arandu_middle::amir::AmirProgram;

    #[test]
    fn windows_runtime_fat_string_helpers_use_sysv_calling_convention() {
        let program = AmirProgram {
            funcs: Vec::new(),
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        let symbols = arandu_middle::SymbolTable::default();
        let mut info = arandu_typeck::TypeInfo::new();
        info.target_identity =
            arandu_middle::db::TargetIdentity::from_triple("x86_64-pc-windows-msvc")
                .expect("canonical Windows triple");
        info.target_layout = arandu_middle::DataLayout::ptr_width(8);
        let module = ModuleEmitter::new(&program, &symbols, &info, None);

        assert_eq!(
            module.runtime_calling_convention("ar_env_arg"),
            "x86_64_sysvcc "
        );
        assert_eq!(module.runtime_calling_convention("ar_jit_i64_to_str"), "");
        module
            .require_extern_signature(
                "ar_str_concat",
                &[
                    arandu_middle::types::ArType::Primitive(arandu_middle::types::Primitive::Str),
                    arandu_middle::types::ArType::Primitive(arandu_middle::types::Primitive::Str),
                ],
                &arandu_middle::types::ArType::Primitive(arandu_middle::types::Primitive::Str),
                false,
            )
            .expect("ar_str_concat declaration");
        let ir = module.emit().expect("empty Windows module");
        assert!(
            ir.contains("declare x86_64_sysvcc { ptr, i64 } @ar_str_concat(ptr, i64, ptr, i64)")
        );
    }
}
