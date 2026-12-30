//! Runtime function declaration and external import mapping for Cranelift modules.

use arandu_middle::Diagnostic;
use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{Signature, Type};
use cranelift_codegen::isa::CallConv;
use cranelift_module::{FuncId, Linkage, Module};
use rustc_hash::FxHashMap;

use super::isa::codegen_ice;

mod bench_gen;
mod memory;
mod os_path;
mod reactor_socket;
mod task;
mod vec;

#[inline]
fn insert_sym(func_ids: &mut FxHashMap<String, usize>, name: &str, id: usize) {
    func_ids.insert(name.to_string(), id);
}

/// Target signatures without module declarations. Object emission resolves a
/// helper only when lowering emits a call or address, including implicit helpers.
#[derive(Default)]
pub(crate) struct RuntimeImports {
    declarations: Vec<(String, Signature)>,
    aliases: FxHashMap<String, usize>,
}

impl RuntimeImports {
    fn declare_function(
        &mut self,
        name: &str,
        linkage: Linkage,
        signature: &Signature,
    ) -> Result<usize, &'static str> {
        if linkage != Linkage::Import {
            return Err("runtime catalog only accepts imports");
        }
        if let Some(index) = self
            .declarations
            .iter()
            .position(|(entry, _)| entry == name)
        {
            if self.declarations[index].1 != *signature {
                return Err("conflicting runtime import signature");
            }
            return Ok(index);
        }
        let index = self.declarations.len();
        self.declarations.push((name.to_owned(), signature.clone()));
        Ok(index)
    }

    pub(crate) fn insert(&mut self, alias: &str, name: &str, signature: Signature) {
        let index = self.declarations.len();
        self.declarations.push((name.to_owned(), signature));
        self.aliases.insert(alias.to_owned(), index);
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.aliases.contains_key(name) || self.declarations.iter().any(|(entry, _)| entry == name)
    }

    pub(crate) fn alias(&mut self, alias: &str, existing: &str) -> bool {
        let index = self.aliases.get(existing).copied().or_else(|| {
            self.declarations
                .iter()
                .position(|(name, _)| name == existing)
        });
        if let Some(index) = index {
            self.aliases.insert(alias.to_owned(), index);
            true
        } else {
            false
        }
    }

    pub(crate) fn resolve<M: Module>(
        &self,
        module: &mut M,
        alias: &str,
    ) -> Result<Option<FuncId>, Diagnostic> {
        let Some(&index) = self.aliases.get(alias) else {
            return Ok(None);
        };
        let (name, signature) = &self.declarations[index];
        module
            .declare_function(name, Linkage::Import, signature)
            .map(Some)
            .map_err(|error| codegen_ice(format!("declare runtime import {name}: {error:?}")))
    }

    /// The interactive JIT keeps its existing eager symbol lookup contract.
    pub(crate) fn declare_all<M: Module>(
        &self,
        module: &mut M,
        func_ids: &mut FxHashMap<String, FuncId>,
    ) -> Result<(), Diagnostic> {
        let mut ids = Vec::with_capacity(self.declarations.len());
        for (name, signature) in &self.declarations {
            ids.push(
                module
                    .declare_function(name, Linkage::Import, signature)
                    .map_err(|error| {
                        codegen_ice(format!("declare runtime import {name}: {error:?}"))
                    })?,
            );
        }
        for (alias, &index) in &self.aliases {
            func_ids.entry(alias.clone()).or_insert(ids[index]);
        }
        Ok(())
    }
}

/// Main's cleanup policy is a property of the complete reachable program,
/// including public/tooling roots, callback addresses and implicit destructors.
/// Unknown foreign code or indirect calls conservatively retain cleanup.
pub(crate) fn gen_shutdown_required(
    program: &arandu_middle::amir::AmirProgram,
    symbols: &arandu_middle::SymbolTable,
    type_info: &dyn arandu_middle::type_context::CodegenTypeContext,
) -> bool {
    use arandu_middle::amir::{AmirOperand, AmirStmt};

    let live = arandu_mir::reachability::live_functions(
        program,
        symbols,
        type_info.type_interner(),
        type_info,
    );
    // Only names are inspected here; signatures used in lowering are always
    // rebuilt with the actual target ABI and pointer width.
    let Ok(catalog) = runtime_imports(CallConv::SystemV, I64) else {
        return true;
    };
    for &symbol in program
        .extern_funcs
        .keys()
        .filter(|symbol| live.contains(symbol))
    {
        let Some(symbol) = symbols.try_get(symbol) else {
            return true;
        };
        let name = symbol.name.rsplit('.').next().unwrap_or(&symbol.name);
        if name.starts_with("ar_gen_") || !catalog.contains(name) {
            return true;
        }
    }
    program
        .funcs
        .iter()
        .filter(|func| live.contains(&func.symbol))
        .any(|func| {
            if func.temps.iter().any(|temp| {
                type_info.resolve_type_id(temp.ty) == arandu_middle::types::ArType::GenRef
            }) {
                return true;
            }
            if arandu_middle::runtime_requirements::analyze_func_runtime_requirements(
                func,
                symbols,
                type_info.type_interner(),
            )
            .gen_arena
            {
                return true;
            }
            func.stmts.payloads.iter().any(|stmt| match stmt {
                AmirStmt::Call { callee, .. } => !matches!(callee, AmirOperand::FunctionRef(_)),
                AmirStmt::Assign { .. }
                | AmirStmt::Store { .. }
                | AmirStmt::Free(_)
                | AmirStmt::StorageLive(_)
                | AmirStmt::StorageDead(_)
                | AmirStmt::Destroy(_)
                | AmirStmt::ArenaRewind(_)
                | AmirStmt::VectorStoreUnaligned { .. }
                | AmirStmt::Assert { .. }
                | AmirStmt::Assume(_)
                | AmirStmt::ObserveContractViolation
                | AmirStmt::Nop => false,
            })
        })
}

pub(crate) fn runtime_imports(
    default_call_conv: CallConv,
    ptr_type: Type,
) -> Result<RuntimeImports, Diagnostic> {
    let mut catalog = RuntimeImports::default();
    let mut aliases = FxHashMap::default();
    memory::declare_memory_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    bench_gen::declare_bench_gen_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    task::declare_coroutine_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    os_path::declare_os_path_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    vec::declare_vec_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    reactor_socket::declare_reactor_imports(
        &mut catalog,
        &mut aliases,
        default_call_conv,
        ptr_type,
    )?;
    memory::declare_libc_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    os_path::declare_text_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    os_path::declare_fs_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    task::declare_task_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    reactor_socket::declare_net_imports(&mut catalog, &mut aliases, default_call_conv, ptr_type)?;
    catalog.aliases = aliases;
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::gen_shutdown_required;
    use arandu_middle::SymbolTable;
    use arandu_middle::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirOperand, AmirProgram, AmirRvalue, AmirStmt,
        AmirStmtTable, AmirTemp, AmirTerminator, BlockId, GenArenaDomain, TempId,
    };
    use arandu_middle::cfg::compute_cfg_edges;
    use arandu_middle::db::TargetIdentity;
    use arandu_middle::effects::EffectFlags;
    use arandu_middle::layout::{
        DataLayout, DenseRange, EnumPayloadShape, StructFields, StructLayoutProvider,
    };
    use arandu_middle::symbol_table::{ScopeId, Symbol, SymbolId, SymbolKind};
    use arandu_middle::type_context::{AmirTypeContext, CodegenTypeContext, EnumVariantPayload};
    use arandu_middle::types::{
        ArType, BorrowKind, BorrowPath, BorrowShapeError, Primitive, ReturnBorrowSummary, TypeId,
        TypeInterner,
    };
    use rustc_hash::FxHashMap;

    struct TestTypeCtx {
        interner: TypeInterner,
        target: TargetIdentity,
        summaries: FxHashMap<SymbolId, ReturnBorrowSummary>,
    }

    impl StructLayoutProvider for TestTypeCtx {
        fn get_struct_fields(&self, _sym: SymbolId) -> Option<&StructFields> {
            None
        }
        fn get_generic_params(&self, _sym: SymbolId) -> Option<&[SymbolId]> {
            None
        }
        fn get_enum_variants(&self, _sym: SymbolId) -> Option<Vec<EnumPayloadShape>> {
            None
        }
    }

    impl AmirTypeContext for TestTypeCtx {
        fn type_interner(&self) -> &TypeInterner {
            &self.interner
        }
        fn enum_variant_payloads(
            &self,
            _owner: SymbolId,
            _args: &[TypeId],
        ) -> Vec<EnumVariantPayload<'_>> {
            Vec::new()
        }
        fn borrow_paths(
            &self,
            _ty: TypeId,
        ) -> Result<Vec<(BorrowPath, BorrowKind)>, BorrowShapeError> {
            Ok(Vec::new())
        }
        fn enum_variant_tag(&self, _variant: SymbolId) -> Option<usize> {
            None
        }
        fn return_borrow_summaries(&self) -> &FxHashMap<SymbolId, ReturnBorrowSummary> {
            &self.summaries
        }
        fn contains_explicit_reference(&self, _ty: TypeId) -> bool {
            false
        }
        fn is_destructor_instance(&self, _function: SymbolId) -> bool {
            false
        }
    }

    impl CodegenTypeContext for TestTypeCtx {
        fn target_identity(&self) -> &TargetIdentity {
            &self.target
        }
        fn target_layout(&self) -> DataLayout {
            DataLayout::ptr_width(8)
        }
        fn decl_type_id(&self, _sym: SymbolId) -> Option<TypeId> {
            None
        }
        fn function_effects(&self, _function: SymbolId) -> EffectFlags {
            EffectFlags::NONE
        }
        fn destructor_method(&self, _receiver: SymbolId) -> Option<SymbolId> {
            None
        }
        fn fields_for(&self, _owner: SymbolId, _args: &[TypeId]) -> Option<&StructFields> {
            None
        }
    }

    fn make_func(
        symbol: SymbolId,
        ret: TypeId,
        stmts_list: Vec<AmirStmt>,
        temps: Vec<AmirTemp>,
    ) -> AmirFunc {
        let mut stmts = AmirStmtTable::default();
        let len = stmts_list.len();
        for s in stmts_list {
            stmts.push(s);
        }
        let blocks = vec![AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(0, len),
            terminator: AmirTerminator::Return,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol,
            return_type: ret,
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps,
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        }
    }

    #[test]
    fn gen_shutdown_required_uses_runtime_requirements_and_live_funcs() {
        let mut symbols = SymbolTable::new(0);
        let main_sym = SymbolId::new(999, 1);
        let dead_sym = SymbolId::new(999, 2);
        for (sym, name, visibility) in [
            (main_sym, "main", arandu_middle::Visibility::Public),
            (dead_sym, "dead_gen", arandu_middle::Visibility::Private),
        ] {
            symbols.imported_symbols_mut().insert(
                sym,
                Symbol {
                    id: sym,
                    name: name.into(),
                    kind: SymbolKind::Func,
                    span: arandu_base::Span::new(0, 0, 0),
                    scope: ScopeId(0),
                    visibility,
                    lang_item: None,
                },
            );
        }
        let ctx = TestTypeCtx {
            interner: TypeInterner::new(),
            target: TargetIdentity::default(),
            summaries: FxHashMap::default(),
        };
        let void_ty = ctx.interner.intern(ArType::Void);
        let i64_ty = ctx.interner.intern(ArType::Primitive(Primitive::I64));
        let pure_main = make_func(main_sym, void_ty, Vec::new(), Vec::new());
        let gen_stmt = AmirStmt::Assign {
            lhs: TempId(0),
            rhs: AmirRvalue::GenInsert {
                value: AmirOperand::Constant(AmirConstant::Nil),
                payload_ty: i64_ty,
                arena: GenArenaDomain::CompilerManaged,
                origin: arandu_base::Span::new(0, 0, 0),
            },
        };
        let temp = AmirTemp {
            id: TempId(0),
            ty: i64_ty,
            is_copy: true,
            is_nullable: false,
            span: arandu_base::Span::new(0, 0, 0),
        };
        let dead_gen = make_func(
            dead_sym,
            void_ty,
            vec![gen_stmt.clone()],
            vec![temp.clone()],
        );

        let prog_pure = AmirProgram {
            funcs: vec![pure_main, dead_gen],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        assert!(!gen_shutdown_required(&prog_pure, &symbols, &ctx));

        let live_gen = make_func(main_sym, void_ty, vec![gen_stmt], vec![temp]);
        let prog_gen = AmirProgram {
            funcs: vec![live_gen],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        assert!(gen_shutdown_required(&prog_gen, &symbols, &ctx));
    }
}
