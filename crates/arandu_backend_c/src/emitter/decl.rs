//! C top-level type definitions, string literal constants, drop shims, and function declarations.

use std::fmt::Write;

use arandu_middle::SymbolId;
use arandu_middle::amir::{AmirFunc, AmirRvalue, AmirStmt};
use arandu_middle::literal_pool::AmirLiteralEntry;
use arandu_middle::types::ArType;

use super::CEmitter;

impl<'a> CEmitter<'a> {
    pub(super) fn gen_drop_glue(
        &self,
        ty_id: arandu_middle::types::TypeId,
        ty: &ArType,
    ) -> Option<(String, SymbolId)> {
        let ArType::Named(_, _) = ty else {
            return None;
        };
        let destructor = self.provider.destructor_for_type(ty_id)?;
        Some((
            format!("__ar_drop_{}_{}", destructor.file_id, destructor.local_id.0),
            destructor,
        ))
    }

    pub(super) fn emit_gen_drop_glues(&mut self) {
        let mut payloads = std::collections::BTreeMap::<String, (ArType, SymbolId)>::new();
        for func in &self.program.funcs {
            if !self.live_functions.contains(&func.symbol) {
                continue;
            }
            for stmt in func.stmts.payloads.iter() {
                let AmirStmt::Assign { rhs, .. } = stmt else {
                    continue;
                };
                let payload_ty = match rhs {
                    AmirRvalue::GenInsert { payload_ty, .. }
                    | AmirRvalue::GenSet { payload_ty, .. }
                    | AmirRvalue::GenUpsert { payload_ty, .. } => *payload_ty,
                    _ => continue,
                };
                let ty = self.interner.resolve(payload_ty);
                if let Some((name, destructor)) = self.gen_drop_glue(payload_ty, &ty) {
                    payloads.entry(name).or_insert((ty, destructor));
                }
            }
        }
        for (glue, (ty, destructor)) in payloads {
            let payload_c = self.format_type(&ty);
            let destructor_c = self.c_function_name(destructor);
            let _ = writeln!(
                &mut self.output,
                "static void {glue}(void *raw) {{ {destructor_c}(*({payload_c} *)raw); }}"
            );
        }
    }

    /// C linkage name for a function's return type (`main` is always `int`).
    pub(super) fn c_func_return_type(&self, func: &AmirFunc) -> String {
        let sym = self.symbols.get(func.symbol);
        if self.symbols.host_func_name(sym) == "main" {
            return "int".to_string();
        }
        let ret = self.interner.resolve(func.return_type);
        self.format_type(&ret).into_owned()
    }

    pub(super) fn emit_str_literals(&mut self) {
        for (i, entry) in self.program.literal_pool.entries.iter().enumerate() {
            // `str` and non-UTF-8 `b"..."` blobs are both static byte arrays.
            let bytes = match entry {
                AmirLiteralEntry::Str(s) => s.as_bytes(),
                AmirLiteralEntry::Bytes(b) => b,
                _ => continue,
            };
            {
                // emit global array
                let _ = write!(&mut self.output, "static const uint8_t STR_{}[] = {{", i);
                for b in bytes {
                    let _ = write!(&mut self.output, "{},", b);
                }
                let _ = writeln!(&mut self.output, "0}};"); // null terminator for safety

                // ArStr fat-pointer constant matching LayoutEngine (ptr + len)
                let _ = writeln!(
                    &mut self.output,
                    "static const ArStr AR_STR_{} = {{ .ptr = STR_{}, .len = {} }};",
                    i,
                    i,
                    bytes.len()
                );
            }
        }
    }

    pub(super) fn ensure_type_emitted(&mut self, ty: &ArType) {
        if let ArType::Ptr(inner) | ArType::Ref(inner) | ArType::RefMut(inner) = ty {
            let inner_ty = self.interner.resolve(*inner);
            self.ensure_type_emitted(&inner_ty);
            return;
        }
        let name = self.format_type(ty);
        // Never redefine C/stdlib primitive types as blob structs (e.g. `double`).
        if self.emitted_types.contains(name.as_ref())
            || matches!(
                name.as_ref(),
                "void"
                    | "bool"
                    | "float"
                    | "double"
                    | "void*"
                    | "int8_t"
                    | "int16_t"
                    | "int32_t"
                    | "int64_t"
                    | "uint8_t"
                    | "uint16_t"
                    | "uint32_t"
                    | "uint64_t"
                    | "ArStr"
            )
        {
            return;
        }

        if let ArType::Func(params, ret) = ty {
            let ret_ty = self.interner.resolve(*ret);
            self.ensure_type_emitted(&ret_ty);
            let mut params_c_tys = Vec::new();
            for &p in self.interner.type_args(*params).iter() {
                let p_ty = self.interner.resolve(p);
                if matches!(p_ty, ArType::Void | ArType::Never) {
                    continue;
                }
                self.ensure_type_emitted(&p_ty);
                params_c_tys.push(self.format_type(&p_ty));
            }
            let ret_c_ty = self.format_type(&ret_ty);
            let params_str = if params_c_tys.is_empty() {
                "void".to_string()
            } else {
                params_c_tys.join(", ")
            };
            let _ = writeln!(
                &mut self.output,
                "typedef {} (*{})({});",
                ret_c_ty, name, params_str
            );
            self.emitted_types.insert(name.into_owned());
            return;
        }

        if let ArType::Array(len, inner) = ty {
            let inner_ty = self.interner.resolve(*inner);
            self.ensure_type_emitted(&inner_ty);
            if self.emitted_types.contains(name.as_ref()) {
                return;
            }
            let layout = self.checked_layout(ty);
            // Zero-sized elements still occupy a byte each in C, and the
            // emitter indexes them as `T[len]`, so the storage must exist.
            if *len > 0 {
                let elem_c_ty = self.format_type(&inner_ty);
                let _ = writeln!(
                    &mut self.output,
                    "typedef struct AR_MAY_ALIAS {{ _Alignas({}) {} data[{}]; }} {};",
                    layout.align.max(1),
                    elem_c_ty,
                    len,
                    name
                );
            } else {
                let _ = writeln!(
                    &mut self.output,
                    "typedef struct AR_MAY_ALIAS {{ uint8_t empty; }} {};",
                    name
                );
            }
            self.emitted_types.insert(name.into_owned());
            return;
        }

        if let ArType::Vector(vector) = ty {
            self.emit_vector_type(*vector);
            return;
        }
        let layout = self.checked_layout(ty);
        if layout.size > 0 {
            let _ = writeln!(
                &mut self.output,
                "typedef struct AR_MAY_ALIAS {{ _Alignas({}) uint8_t memory[{}]; }} {};",
                layout.align, layout.size, name
            );
        } else {
            let _ = writeln!(
                &mut self.output,
                "typedef struct AR_MAY_ALIAS {{ uint8_t empty; }} {};",
                name
            ); // C doesn't like zero sized structs sometimes
        }
        self.emitted_types.insert(name.into_owned());

        match ty {
            ArType::Tuple(tys) => {
                for &t in self.interner.type_args(*tys).iter() {
                    let field_ty = self.interner.resolve(t);
                    self.ensure_type_emitted(&field_ty);
                }
            }
            ArType::Option(inner) | ArType::Slice(inner) | ArType::MutSlice(inner) => {
                let inner_ty = self.interner.resolve(*inner);
                self.ensure_type_emitted(&inner_ty);
            }
            ArType::Result(ok, err) => {
                let ok_ty = self.interner.resolve(*ok);
                let err_ty = self.interner.resolve(*err);
                self.ensure_type_emitted(&ok_ty);
                self.ensure_type_emitted(&err_ty);
            }
            ArType::Named(_, _) => {
                let field_names: Vec<_> = self
                    .provider
                    .get_struct_fields_for_type(ty, self.interner)
                    .map(|fields| fields.fields.iter().map(|f| f.name.clone()).collect())
                    .unwrap_or_default();
                for field_name in field_names {
                    let field_ty = self.instantiated_field_ty(ty, &field_name);
                    if !matches!(field_ty, ArType::Error)
                        && self
                            .layout
                            .layout_of_type(&field_ty, self.interner, self.provider)
                            .is_ok()
                    {
                        self.ensure_type_emitted(&field_ty);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn c_function_cold_prefix(&self, symbol: arandu_middle::SymbolId) -> &'static str {
        if self.symbols.is_cold(symbol)
            || self
                .type_context
                .is_some_and(|ctx| ctx.is_cold_function(symbol))
        {
            "AR_COLD "
        } else {
            ""
        }
    }

    pub(super) fn c_function_target_feature_attr(&self, symbol: arandu_middle::SymbolId) -> String {
        let from_sym = self.symbols.target_features(symbol);
        let features = if !from_sym.is_empty() {
            from_sym
        } else if let Some(ctx) = self.type_context {
            ctx.target_features(symbol)
        } else {
            &[]
        };
        if features.is_empty() {
            return String::new();
        }
        let mut arch_guard = None;
        let mut flags = Vec::with_capacity(features.len());
        for name in features {
            if let Some(spec) = arandu_middle::target_features::lookup_target_feature(name) {
                arch_guard = Some(spec.arch);
                flags.push(spec.clang_flag);
            }
        }
        if flags.is_empty() {
            return String::new();
        }
        let joined = flags.join(",");
        let guard = match arch_guard {
            Some(arandu_middle::target_features::TargetFeatureArch::X86_64) => {
                "defined(__x86_64__)"
            }
            Some(arandu_middle::target_features::TargetFeatureArch::Aarch64) => {
                "defined(__aarch64__)"
            }
            None => "0",
        };
        format!(
            "#if (defined(__GNUC__) || defined(__clang__)) && {guard}\n__attribute__((noinline, target(\"{joined}\")))\n#else\nAR_BENCH_NOINLINE\n#endif\n"
        )
    }

    pub(super) fn c_function_memory_prefix(&self, func: &AmirFunc, ret_ty: &str) -> &'static str {
        if ret_ty == "void" || self.symbols.is_exported(func.symbol) {
            return "";
        }
        if self
            .symbols
            .try_get(func.symbol)
            .is_some_and(|sym| self.symbols.host_func_name(sym) == "main")
        {
            return "";
        }
        let Some(meta) = self.alias_metadata.and_then(|m| m.for_func(func.symbol)) else {
            return "";
        };
        if meta.memory_attrs.read_none {
            "AR_CONST "
        } else if meta.memory_attrs.read_only || meta.memory_attrs.arg_mem_read_only {
            "AR_PURE "
        } else {
            ""
        }
    }

    pub(super) fn emit_func_decl(&mut self, func: &AmirFunc) {
        let name = self.c_function_name(func.symbol);
        let linkage = self.c_function_linkage(func.symbol);
        let cold = self.c_function_cold_prefix(func.symbol);
        let tf = self.c_function_target_feature_attr(func.symbol);
        let ret_ty = self.c_func_return_type(func);
        let mem = self.c_function_memory_prefix(func, &ret_ty);
        let _ = write!(
            &mut self.output,
            "{tf}{linkage}{cold}{mem}{} {}(",
            ret_ty, name
        );
        self.emit_func_parameters(func);
        let _ = writeln!(&mut self.output, ");");
    }

    pub(super) fn is_copy_ro_param(
        &self,
        func: &AmirFunc,
        param: arandu_middle::amir::TempId,
    ) -> bool {
        !self.symbols.is_exported(func.symbol)
            && self
                .alias_metadata
                .and_then(|m| m.for_func(func.symbol))
                .is_some_and(|m| m.memory_attrs.copy_ro_params.contains(&param))
    }

    pub(super) fn emit_func_parameters(&mut self, func: &AmirFunc) {
        let no_alias_params = if self.symbols.is_exported(func.symbol) {
            None
        } else {
            self.alias_metadata
                .and_then(|m| m.for_func(func.symbol))
                .map(|m| m.memory_attrs.no_alias_params.as_slice())
        };
        let mut emitted = false;
        for param in &func.params {
            let ty = self.temp_ty(func, *param);
            if matches!(ty, ArType::Void | ArType::Never) {
                continue;
            }
            if emitted {
                let _ = write!(&mut self.output, ", ");
            }
            let ty_str = self.format_type(&ty);
            if self.is_copy_ro_param(func, *param) {
                let _ = write!(
                    &mut self.output,
                    "const {ty_str} * AR_RESTRICT p{}",
                    param.as_usize()
                );
                emitted = true;
                continue;
            }
            let restrict = if ty_str.ends_with('*')
                && no_alias_params.is_some_and(|list| list.contains(param))
            {
                " AR_RESTRICT"
            } else {
                ""
            };
            let _ = write!(
                &mut self.output,
                "{}{} p{}",
                ty_str,
                restrict,
                param.as_usize()
            );
            emitted = true;
        }
        if !emitted {
            let _ = write!(&mut self.output, "void");
        }
    }
}

#[cfg(test)]
mod alias_attr_tests {
    use super::*;
    use arandu_middle::alias_metadata::{FuncAliasMetadata, FuncMemoryAttrs, ProgramAliasMetadata};
    use arandu_middle::amir::{
        AmirBasicBlock, AmirProgram, AmirStmtTable, AmirTemp, AmirTerminator, BlockId, TempId,
    };
    use arandu_middle::cfg::compute_cfg_edges;
    use arandu_middle::layout::{DataLayout, DenseRange, LayoutEngine};
    use arandu_middle::symbol_table::{ScopeId, Symbol, SymbolId, SymbolKind};
    use arandu_middle::types::{Primitive, TypeInterner};

    struct EmptyProvider;
    impl arandu_middle::layout::StructLayoutProvider for EmptyProvider {
        fn get_struct_fields(&self, _: SymbolId) -> Option<&arandu_middle::layout::StructFields> {
            None
        }
        fn get_generic_params(&self, _: SymbolId) -> Option<&[SymbolId]> {
            None
        }
        fn get_enum_variants(
            &self,
            _: SymbolId,
        ) -> Option<Vec<arandu_middle::layout::EnumPayloadShape>> {
            None
        }
    }

    #[test]
    fn emits_ar_const_ar_pure_and_ar_restrict_and_skips_void_and_main() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let mut_ref_ty = interner.intern(ArType::RefMut(int_ty));
        let void_ty = interner.intern(ArType::Void);

        let mut symbols = arandu_middle::SymbolTable::new(0);
        let mk_sym = |id: u32, name: &str| Symbol {
            id: SymbolId::new(999, id),
            name: name.into(),
            kind: SymbolKind::Func,
            span: arandu_middle::Span::new(0, 0, 0),
            scope: ScopeId(0),
            visibility: arandu_middle::Visibility::Public,
            lang_item: None,
        };
        let s_const = SymbolId::new(999, 1);
        let s_restrict = SymbolId::new(999, 2);
        let s_void = SymbolId::new(999, 3);
        let s_main = SymbolId::new(999, 4);
        symbols
            .imported_symbols_mut()
            .insert(s_const, mk_sym(1, "pure_add"));
        symbols
            .imported_symbols_mut()
            .insert(s_restrict, mk_sym(2, "bump_ref"));
        symbols
            .imported_symbols_mut()
            .insert(s_void, mk_sym(3, "noop_void"));
        symbols
            .imported_symbols_mut()
            .insert(s_main, mk_sym(4, "main"));

        let mk_fn = |sym, ret_ty, params: Vec<TempId>, temps: Vec<AmirTemp>| {
            let blocks = vec![AmirBasicBlock {
                id: BlockId(0),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            }];
            let cfg = compute_cfg_edges(&blocks);
            AmirFunc {
                symbol: sym,
                return_type: ret_ty,
                receiver: None,
                params,
                locals: Vec::new(),
                temps,
                blocks,
                block_params: Vec::new(),
                stmts: AmirStmtTable::default(),
                cfg,
            }
        };

        let p0 = TempId(0);
        let program = AmirProgram {
            funcs: vec![
                mk_fn(s_const, int_ty, vec![], vec![]),
                mk_fn(
                    s_restrict,
                    int_ty,
                    vec![p0],
                    vec![AmirTemp {
                        id: p0,
                        ty: mut_ref_ty,
                        is_copy: true,
                        is_nullable: false,
                        span: arandu_middle::Span::new(0, 0, 0),
                    }],
                ),
                mk_fn(s_void, void_ty, vec![], vec![]),
                mk_fn(s_main, int_ty, vec![], vec![]),
            ],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };

        let mut meta = ProgramAliasMetadata::default();
        meta.funcs.insert(
            s_const,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    read_none: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        meta.funcs.insert(
            s_restrict,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    arg_mem_read_only: true,
                    no_alias_params: vec![p0],
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        meta.funcs.insert(
            s_void,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    read_none: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        meta.funcs.insert(
            s_main,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    read_none: true,
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );

        let engine = LayoutEngine::from_data_layout(DataLayout::host());
        let provider = EmptyProvider;
        let c = CEmitter::new(&program, &symbols, &engine, &provider, &interner)
            .with_alias_metadata(&meta)
            .emit()
            .expect("emit C with alias metadata");
        assert!(c.contains("AR_CONST int32_t pure_add("), "{c}");
        assert!(
            c.contains("AR_PURE int32_t bump_ref(int32_t* AR_RESTRICT p0)"),
            "{c}"
        );
        assert!(!c.contains("AR_CONST void noop_void"), "{c}");
        assert!(!c.contains("AR_CONST int32_t main("), "{c}");
    }

    #[test]
    fn emits_const_restrict_pointer_for_copy_ro_params() {
        use arandu_middle::{Span, SymbolTable, amir::AmirOperand};
        let interner = TypeInterner::new();
        let i64_ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::I64));
        let pair_ty = interner.intern(ArType::Array(4, i64_ty));
        let mut symbols = SymbolTable::new(1);
        let root = symbols.global_scope();
        let s_sum = symbols
            .define(root, "sum_big", SymbolKind::Func, Span::new(0, 0, 0))
            .unwrap();
        let s_main = symbols
            .define(root, "main", SymbolKind::Func, Span::new(0, 0, 0))
            .unwrap();
        let p0 = TempId::from_usize(1);
        let mk_temp = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: Span::new(0, 0, 0),
        };
        let sum_blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let sum_cfg = compute_cfg_edges(&sum_blocks);
        let f_sum = AmirFunc {
            symbol: s_sum,
            return_type: i64_ty,
            receiver: None,
            params: vec![p0],
            locals: Vec::new(),
            temps: vec![mk_temp(0, i64_ty), mk_temp(1, pair_ty)],
            blocks: sum_blocks,
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg: sum_cfg,
        };
        let mut main_stmts = AmirStmtTable::new();
        let call_id = main_stmts.push(AmirStmt::Call {
            lhs: Some(TempId::from_usize(0)),
            callee: AmirOperand::FunctionRef(s_sum),
            args: std::iter::once(AmirOperand::Copy(TempId::from_usize(1))).collect(),
            return_borrow: None,
        });
        let mut main_range = DenseRange::empty();
        arandu_middle::amir::program::extend_block_range(&mut main_range, call_id);
        let i32_ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::Int));
        let main_blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: main_range,
            terminator: AmirTerminator::Return,
        }];
        let main_cfg = compute_cfg_edges(&main_blocks);
        let f_main = AmirFunc {
            symbol: s_main,
            return_type: i32_ty,
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![mk_temp(0, i32_ty), mk_temp(1, pair_ty)],
            blocks: main_blocks,
            block_params: Vec::new(),
            stmts: main_stmts,
            cfg: main_cfg,
        };
        let program = AmirProgram {
            funcs: vec![f_sum, f_main],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        let mut meta = ProgramAliasMetadata::default();
        meta.funcs.insert(
            s_sum,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    read_none: true,
                    copy_ro_params: vec![p0],
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        let engine = LayoutEngine::from_data_layout(DataLayout::host());
        let provider = EmptyProvider;
        let c = CEmitter::new(&program, &symbols, &engine, &provider, &interner)
            .with_alias_metadata(&meta)
            .emit()
            .expect("emit C with copy_ro_params");
        assert!(c.contains("* AR_RESTRICT p1)"), "{c}");
        assert!(c.contains("const "), "{c}");
        assert!(c.contains("t1 = *p1;"), "{c}");
        assert!(c.contains("(&t1)"), "{c}");
    }
}
