use rustc_hash::{FxHashMap, FxHashSet};
use wasm_encoder::{
    CodeSection, EntityType, FunctionSection, GlobalSection, GlobalType, ImportSection,
    MemorySection, MemoryType, Module, ValType,
};

use arandu_middle::amir::value::AmirOperand;
use arandu_middle::{Diagnostic, SymbolId};

use crate::canonical::CabiSupport;

use super::{ExportStyle, WasmModuleBuilder};

impl<'a> WasmModuleBuilder<'a> {
    /// Build the core module with a specific export naming style.
    pub(super) fn build_core(self, style: ExportStyle<'a>) -> Result<Vec<u8>, Diagnostic> {
        let mut module = Module::new();

        let imports = self.collect_imports(style);
        for import in &imports {
            if import.field == "ar_rt_thread_park_timeout" {
                let span = self
                    .symbols
                    .try_get(import.symbol)
                    .map_or(arandu_middle::Span::new(0, 0, 0), |s| s.span);
                return Err(Diagnostic::error(
                    arandu_middle::diagnostics::DiagCode::U001FeatureNotSupported,
                    "`parkTimeout` requires target thread support to wake on unpark, which is unavailable on wasm32; use `std.thread.sleep` for a non-interruptible delay",
                    span,
                ));
            }
            if matches!(
                import.field.as_str(),
                "ar_rt_thread_park" | "ar_rt_thread_unpark" | "ar_rt_native_thread_spawn"
            ) {
                let span = self
                    .symbols
                    .try_get(import.symbol)
                    .map_or(arandu_middle::Span::new(0, 0, 0), |s| s.span);
                return Err(Diagnostic::error(
                    arandu_middle::diagnostics::DiagCode::U001FeatureNotSupported,
                    "thread synchronization and spawning are unsupported on single-threaded WebAssembly targets; use cooperative tasks or async execution instead",
                    span,
                ));
            }
        }
        let num_imported_funcs = imports.len() as u32;

        // Helpers follow all program definitions. Translate first so size mode
        // can decide from actual calls, including implicit heap-backed frames.
        // Host imports backed by linear memory route allocations through
        // `cabi_realloc` in both the Node and Wasmtime core-module hosts.
        let requirements = self.functions.iter().fold(
            arandu_middle::runtime_requirements::RuntimeRequirements::default(),
            |acc, func| {
                acc.union(
                    arandu_middle::runtime_requirements::analyze_func_runtime_requirements(
                        func,
                        self.symbols,
                        self.interner,
                    ),
                )
            },
        );
        let cabi_first_func_idx = num_imported_funcs + self.functions.len() as u32;
        let host_needs_realloc = imports.iter().any(|import| {
            matches!(
                import.field.as_str(),
                "ar_vec_malloc"
                    | "ar_vec_realloc"
                    | "ar_vec_buf_free"
                    | "ar_rt_alloc_aligned"
                    | "ar_rt_free_aligned"
                    | "ar_string_push_str"
                    | "ar_env_arg"
            )
        });
        let canonical_abi = !self.optimize_for_size || matches!(style, ExportStyle::Component(_));
        let needs_realloc = canonical_abi || host_needs_realloc;

        // ── 1. Type section ───────────────────────────────────────────────
        let (mut type_section, import_type_indices, func_type_indices, mut next_type_idx) =
            self.build_type_section_raw(&imports, style);

        // ── 2. Import section ─────────────────────────────────────────────
        let mut import_section = ImportSection::new();
        if !imports.is_empty() {
            for (i, import) in imports.iter().enumerate() {
                let type_idx = import_type_indices[i];
                import_section.import(
                    &import.module,
                    &import.field,
                    EntityType::Function(type_idx),
                );
            }
        }

        // ── 3. Function section ───────────────────────────────────────────
        let mut func_section = FunctionSection::new();
        let mut func_index_map: FxHashMap<SymbolId, u32> = FxHashMap::default();

        for (i, import) in imports.iter().enumerate() {
            func_index_map.insert(import.symbol, i as u32);
        }

        for (i, func) in self.functions.iter().enumerate() {
            let type_idx = func_type_indices[i];
            func_section.function(type_idx);
            func_index_map.insert(func.symbol, num_imported_funcs + i as u32);
        }

        // ── 4. Table section ──────────────────────────────────────────────
        // A function value is its function index, so a call through it uses a
        // table that holds every function at its own index (RFC 0032, L2).
        let mut indirect_type_indices: FxHashMap<arandu_middle::types::TypeId, u32> =
            FxHashMap::default();
        for func in &self.functions {
            for block in &func.blocks {
                for stmt in func.block_stmts(block.id) {
                    let arandu_middle::amir::AmirStmt::Call { callee, .. } = stmt else {
                        continue;
                    };
                    let (AmirOperand::Copy(temp) | AmirOperand::Move(temp)) = callee else {
                        continue;
                    };
                    let func_ty = func.temps[temp.as_usize()].ty;
                    if indirect_type_indices.contains_key(&func_ty) {
                        continue;
                    }
                    let Some((params, results)) =
                        super::func_type_wasm_signature(func_ty, self.interner, self.layout)
                    else {
                        continue;
                    };
                    type_section.ty().function(params, results);
                    indirect_type_indices.insert(func_ty, next_type_idx);
                    next_type_idx += 1;
                }
            }
        }
        let table_size = num_imported_funcs + self.functions.len() as u32;
        let indirect_table = (!indirect_type_indices.is_empty()).then(|| {
            let mut tables = wasm_encoder::TableSection::new();
            tables.table(wasm_encoder::TableType {
                element_type: wasm_encoder::RefType::FUNCREF,
                table64: false,
                minimum: u64::from(table_size),
                maximum: Some(u64::from(table_size)),
                shared: false,
            });
            let indices = (0..table_size).collect::<Vec<_>>();
            let mut elements = wasm_encoder::ElementSection::new();
            elements.active(
                None,
                &wasm_encoder::ConstExpr::i32_const(0),
                wasm_encoder::Elements::Functions(std::borrow::Cow::Owned(indices)),
            );
            (tables, elements)
        });

        // ── 5. Memory section ─────────────────────────────────────────────
        let mut used_literals = FxHashSet::default();
        let mut remember = |operand: &AmirOperand| {
            if let AmirOperand::Constant(arandu_middle::amir::AmirConstant::Pool(id)) = operand {
                used_literals.insert(*id);
            }
        };
        for func in &self.functions {
            for block in &func.blocks {
                for stmt in func.block_stmts(block.id) {
                    arandu_middle::amir::visit::for_each_stmt_operand(stmt, &mut remember);
                }
                arandu_middle::amir::visit::for_each_terminator_operand(
                    &block.terminator,
                    &mut remember,
                );
            }
        }
        let mut rodata = crate::memory::RodataTable::from_used_literals(
            &self.program.literal_pool,
            &used_literals,
        );
        let mut static_offsets = FxHashMap::default();
        let mut static_sources: FxHashMap<Vec<u8>, (u32, u32)> = FxHashMap::default();
        for func in &self.functions {
            let mut initializers = arandu_mir::static_data::static_initializers(
                func,
                self.interner,
                self.layout_provider,
                &self.program.literal_pool,
                self.layout,
                true,
            );
            // Statement order, not hash iteration, determines artifact bytes.
            for id in func.stmts.iter_ids() {
                let Some(initializer) = initializers.remove(&id) else {
                    continue;
                };
                // Offsets are relative to RODATA_BASE, so they can honour any
                // power-of-two alignment up to that base's own alignment.
                let base_align = 1u64 << crate::memory::RODATA_BASE.trailing_zeros();
                if !initializer.alignment.is_power_of_two() || initializer.alignment > base_align {
                    continue;
                }
                // Every rodata blob starts on at least a 16-byte boundary.
                let align_mask = usize::try_from(initializer.alignment.max(16))
                    .map_or(usize::MAX, |align| align - 1);
                if let Some(&source) = static_sources.get(&initializer.bytes) {
                    static_offsets.insert((func.symbol, id), source);
                    continue;
                }
                let aligned = rodata
                    .bytes
                    .len()
                    .checked_add(align_mask)
                    .map(|length| length & !align_mask);
                let offset = aligned.and_then(|length| {
                    usize::try_from(crate::memory::RODATA_BASE)
                        .ok()?
                        .checked_add(length)
                });
                let Some((aligned, offset, size)) =
                    aligned.zip(offset).and_then(|(aligned, offset)| {
                        Some((
                            aligned,
                            u32::try_from(offset).ok()?,
                            u32::try_from(initializer.bytes.len()).ok()?,
                        ))
                    })
                else {
                    return Err(Diagnostic::ice(
                        arandu_middle::diagnostics::DiagCode::ICEGEN002,
                        "Wasm static aggregate data exceeds the supported address space",
                        arandu_middle::Span::new(0, 0, 0),
                    ));
                };
                rodata.bytes.resize(aligned, 0);
                rodata.bytes.extend_from_slice(&initializer.bytes);
                static_sources.insert(initializer.bytes, (offset, size));
                static_offsets.insert((func.symbol, id), (offset, size));
            }
        }
        // `static mut` storage: writable bytes of its own, never shared with
        // an equal read-only blob.
        let mut static_addresses = FxHashMap::default();
        for item in &self.program.statics {
            let image = arandu_middle::ctfe::const_value_bytes(
                &item.init,
                item.ty,
                self.interner,
                self.layout_provider,
                self.layout,
                true,
            );
            let base_align = 1u64 << crate::memory::RODATA_BASE.trailing_zeros();
            // Places `bytes` and returns its index in rodata and its address.
            let place =
                |rodata: &mut Vec<u8>, bytes: &[u8], alignment: u64| -> Option<(usize, u32)> {
                    if !alignment.is_power_of_two() || alignment > base_align {
                        return None;
                    }
                    let mask = usize::try_from(alignment.max(16)).ok()? - 1;
                    let aligned = rodata.len().checked_add(mask)? & !mask;
                    let address = u32::try_from(
                        usize::try_from(crate::memory::RODATA_BASE)
                            .ok()?
                            .checked_add(aligned)?,
                    )
                    .ok()?;
                    rodata.resize(aligned, 0);
                    rodata.extend_from_slice(bytes);
                    if bytes.is_empty() {
                        rodata.push(0);
                    }
                    Some((aligned, address))
                };
            // The objects its pointers reach go first; every pointer word is
            // then the absolute address of its target.
            let placed = image.and_then(|image| {
                let mut objects = Vec::with_capacity(image.objects.len());
                for object in &image.objects {
                    objects.push(place(&mut rodata.bytes, &object.bytes, object.alignment)?);
                }
                let root = place(&mut rodata.bytes, &image.bytes, image.alignment)?;
                let patches = std::iter::once((root.0, &image.relocations)).chain(
                    image
                        .objects
                        .iter()
                        .zip(&objects)
                        .map(|(object, &(start, _))| (start, &object.relocations)),
                );
                let mut writes = Vec::new();
                for (start, relocations) in patches {
                    for relocation in relocations {
                        let (_, target) = *objects.get(relocation.target)?;
                        let at = start.checked_add(usize::try_from(relocation.offset).ok()?)?;
                        writes.push((at, target));
                    }
                }
                for (at, target) in writes {
                    rodata
                        .bytes
                        .get_mut(at..at.checked_add(4)?)?
                        .copy_from_slice(&target.to_le_bytes());
                }
                Some(root.1)
            });
            let Some(address) = placed else {
                return Err(Diagnostic::ice(
                    arandu_middle::diagnostics::DiagCode::ICEGEN002,
                    format!("Wasm cannot place `static mut` storage '{}'", item.name),
                    arandu_middle::Span::new(0, 0, 0),
                ));
            };
            static_addresses.insert(item.symbol, address);
        }
        let (heap_base, initial_pages) = rodata.memory_regions().ok_or_else(|| {
            Diagnostic::ice(
                arandu_middle::diagnostics::DiagCode::ICEGEN002,
                "Wasm rodata and shadow stack exceed the supported address space",
                arandu_middle::Span::new(0, 0, 0),
            )
        })?;
        let mut mem_section = MemorySection::new();
        mem_section.memory(MemoryType {
            minimum: initial_pages,
            maximum: crate::memory::MAX_PAGES,
            memory64: false,
            shared: false,
            page_size_log2: None,
        });

        // ── 6. Global section ─────────────────────────────────────────────
        let stack_base = heap_base - crate::memory::TASK_ARENA_AREA;
        let mut global_section = GlobalSection::new();
        // Global 0: __stack_pointer (mutable i32, init = stack_base).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(stack_base),
        );
        // Global 1: __heap_base (immutable i32, init = heap_base).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: false,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(heap_base),
        );
        // Global 2: __heap_ptr (mutable i32, init = heap_base).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(heap_base),
        );
        // Global 3: __stack_base (immutable i32, init = stack_base).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: false,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(stack_base),
        );
        // Global 4: __freelist_head (mutable i32, init = 0 — empty free list).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(0),
        );
        // Global 5: __task_arena_ptr (mutable i32, init = stack_base).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(stack_base),
        );
        // Global 6: __task_arena_end (immutable i32, init = heap_base).
        global_section.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: false,
                shared: false,
            },
            &wasm_encoder::ConstExpr::i32_const(heap_base),
        );

        let needs_task_arena = requirements.task_arena;
        let task_arena_alloc_func_idx = if needs_task_arena {
            cabi_first_func_idx + 2
        } else {
            cabi_first_func_idx
        };
        let float_text_func_idx = if needs_task_arena {
            cabi_first_func_idx + 3
        } else {
            cabi_first_func_idx + 2
        };

        // ── 8. Element section (empty for MVP) ────────────────────────────

        // ── 9. Code section ───────────────────────────────────────────────
        let ctx = crate::translator::TranslationContext {
            functions: &self.program.funcs,
            extern_functions: &self.program.extern_funcs,
            symbols: self.symbols,
            interner: self.interner,
            layout_provider: self.layout_provider,
            data_layout: self.layout,
            literal_pool: &self.program.literal_pool,
            rodata_offsets: &rodata.offsets,
            static_offsets: &static_offsets,
            static_addresses: &static_addresses,
            func_index_map: &func_index_map,
            indirect_type_indices: &indirect_type_indices,
            alloc_func_idx: cabi_first_func_idx,
            free_func_idx: cabi_first_func_idx + 1,
            task_arena_alloc_func_idx,
            // After the allocator (and optional TaskArena helper).
            float_text_func_idx,
            alias_metadata: self.alias_metadata,
        };

        let mut code_section = CodeSection::new();
        let mut needs_allocator =
            needs_realloc || needs_task_arena || requirements.heap || requirements.string_ops;
        let mut needs_float_text = false;
        for func in &self.functions {
            let (wasm_func, uses) = self.translate_func(func, &ctx, style)?;
            needs_allocator |= uses.allocator || uses.float_text;
            needs_float_text |= uses.float_text;
            code_section.function(&wasm_func);
        }
        let mut cabi = CabiSupport::new();
        if needs_allocator {
            cabi.add_allocator();
        }
        if needs_task_arena {
            cabi.add_task_arena_alloc(cabi_first_func_idx);
        }
        if needs_float_text {
            cabi.add_float_text(ctx.float_text_func_idx);
        }
        if needs_realloc {
            cabi.add_realloc(cabi_first_func_idx, cabi_first_func_idx + 1);
        }
        if canonical_abi && let ExportStyle::Component(names) = &style {
            for func in &self.functions {
                if let Some((export_name, sig)) = names.get(&func.symbol)
                    && sig.retptr
                {
                    cabi.add_post_return(export_name, vec![ValType::I32], cabi_first_func_idx + 1);
                }
            }
        }
        let cabi_type_indices = cabi.append_types(&mut type_section, &mut next_type_idx);
        cabi.append_function_section(&mut func_section, &cabi_type_indices);
        cabi.append_code(&mut code_section);
        let export_section =
            self.build_export_section(&func_index_map, &cabi, cabi_first_func_idx, style);

        // Serialize in Wasm section order after all dependencies are known.
        module.section(&type_section);
        if !imports.is_empty() {
            module.section(&import_section);
        }
        module.section(&func_section);
        if let Some((tables, _)) = &indirect_table {
            module.section(tables);
        }
        module.section(&mem_section);
        module.section(&global_section);
        module.section(&export_section);
        if let Some((_, elements)) = &indirect_table {
            module.section(elements);
        }
        module.section(&code_section);

        // ── 10. Data section ──────────────────────────────────────────────
        if !rodata.bytes.is_empty() {
            let mut data_section = wasm_encoder::DataSection::new();
            data_section.segment(wasm_encoder::DataSegment {
                mode: wasm_encoder::DataSegmentMode::Active {
                    memory_index: 0,
                    offset: &wasm_encoder::ConstExpr::i32_const(crate::memory::RODATA_BASE),
                },
                data: rodata.bytes.iter().copied(),
            });
            module.section(&data_section);
        }

        Ok(module.finish())
    }
}
