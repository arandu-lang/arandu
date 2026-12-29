//! Integration tests for the Wasm backend.
//!
//! These tests verify that:
//! 1. An empty program produces a valid Wasm binary (magic + version header).
//! 2. A simple function compiles without panic.
//! 3. The emitted bytes pass wasmparser validation.
//! 4. The WasmEmitBackend roundtrips.

use arandu_backend_wasm::emit::{WasmModuleBuilder, validate_magic};
use arandu_middle::SymbolTable;
use arandu_middle::amir::block::{AmirBasicBlock, BlockId};
use arandu_middle::amir::local::AmirTemp;
use arandu_middle::amir::stmt::{AmirStmtTable, AmirTerminator};
use arandu_middle::amir::{AmirFunc, AmirProgram};
use arandu_middle::cfg::ControlFlowGraph;
use arandu_middle::layout::{DataLayout, DenseRange};
use arandu_middle::literal_pool::AmirLiteralPool;
use arandu_middle::symbol_table::{Symbol, SymbolId, SymbolKind};
use arandu_middle::types::{ArType, Primitive, TypeInterner};

fn wasm32_layout() -> DataLayout {
    DataLayout::ptr_width(4)
}

/// An empty layout provider (no structs/enums) for hand-built programs.
fn empty_provider() -> arandu_typeck::TypeInfo {
    arandu_typeck::TypeInfo::default()
}

/// A SymbolId in a foreign file (file_id != SymbolTable's file_id) so
/// that `SymbolTable::get()` looks it up via `imported_symbols` (which is pub).
fn foreign_sym(local_id: u32) -> SymbolId {
    SymbolId::new(999, local_id)
}

fn register_imported_sym(symbols: &mut SymbolTable, id: SymbolId, name: &str) {
    symbols.imported_symbols_mut().insert(
        id,
        Symbol {
            id,
            name: name.into(),
            kind: SymbolKind::Func,
            span: arandu_base::Span::new(0, 0, 0),
            scope: arandu_middle::symbol_table::ScopeId(0),
            visibility: arandu_middle::Visibility::Public,
            lang_item: None,
        },
    );
}

fn make_empty_program() -> (AmirProgram, SymbolTable, TypeInterner) {
    let interner = TypeInterner::new();
    let program = AmirProgram {
        funcs: vec![],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let symbols = SymbolTable::new(0);
    (program, symbols, interner)
}

fn bb_return(id: usize) -> AmirBasicBlock {
    AmirBasicBlock {
        id: BlockId::from_usize(id),
        params: DenseRange::empty(),
        statements: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    }
}

fn make_void_func(interner: &TypeInterner) -> AmirFunc {
    let mut cfg = ControlFlowGraph::default();
    cfg.successors.push(vec![]);
    cfg.predecessors.push(vec![]);
    AmirFunc {
        symbol: foreign_sym(1),
        return_type: interner.intern(ArType::Void),
        receiver: None,
        params: vec![],
        locals: vec![],
        temps: vec![],
        blocks: vec![bb_return(0)],
        block_params: vec![],
        stmts: AmirStmtTable::new(),
        cfg,
    }
}

#[test]
fn empty_program_produces_valid_wasm_magic() {
    let (program, symbols, interner) = make_empty_program();
    let provider = empty_provider();
    let builder = WasmModuleBuilder::new(&program, &symbols, &interner, &provider, wasm32_layout());
    let bytes = builder
        .build()
        .expect("empty program must emit successfully");
    assert!(
        validate_magic(&bytes),
        "emitted bytes must start with Wasm magic+version"
    );
}

#[test]
fn empty_program_minimum_size() {
    let (program, symbols, interner) = make_empty_program();
    let provider = empty_provider();
    let builder = WasmModuleBuilder::new(&program, &symbols, &interner, &provider, wasm32_layout());
    let bytes = builder
        .build()
        .expect("empty program must emit successfully");
    assert!(
        bytes.len() >= 8,
        "wasm module too small: {} bytes",
        bytes.len()
    );
}

#[test]
fn single_void_func_produces_valid_wasm() {
    let interner = TypeInterner::new();
    let func = make_void_func(&interner);

    let mut symbols = SymbolTable::new(0);
    register_imported_sym(&mut symbols, func.symbol, "main");

    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let provider = empty_provider();
    let builder = WasmModuleBuilder::new(&program, &symbols, &interner, &provider, wasm32_layout());
    let bytes = builder.build().expect("single func must emit successfully");
    assert!(
        validate_magic(&bytes),
        "single-func wasm must have valid magic"
    );
    assert!(bytes.len() > 8);
}

#[test]
fn single_void_func_passes_wasmparser() {
    let interner = TypeInterner::new();
    let func = make_void_func(&interner);

    let mut symbols = SymbolTable::new(0);
    register_imported_sym(&mut symbols, func.symbol, "main");

    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let provider = empty_provider();
    let builder = WasmModuleBuilder::new(&program, &symbols, &interner, &provider, wasm32_layout());
    let bytes = builder.build().expect("emit must succeed");

    let mut validator =
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::default());
    validator
        .validate_all(&bytes)
        .expect("wasmparser must validate the emitted module");
}

#[test]
fn wasm_emit_backend_roundtrip() {
    use arandu_backend_wasm::WasmEmitBackend;
    use arandu_codegen::CodegenBackend;

    let interner = TypeInterner::new();
    let func = make_void_func(&interner);

    let mut symbols = SymbolTable::new(0);
    register_imported_sym(&mut symbols, func.symbol, "hello");

    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let type_info = arandu_typeck::TypeInfo::new();
    let backend = WasmEmitBackend::new();
    let result = backend.compile(&program, &symbols, &type_info);
    assert!(
        result.is_ok(),
        "WasmEmitBackend::compile failed: {:?}",
        result.err()
    );
    let module = result.expect("compile succeeded");
    assert!(validate_magic(module.bytes()));
}

#[test]
fn func_with_i32_param_passes_wasmparser() {
    let interner = TypeInterner::new();
    let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));

    let param_temp = AmirTemp {
        id: arandu_middle::amir::local::TempId::from_usize(0),
        ty: i32_ty,
        is_copy: true,
        is_nullable: false,
        span: arandu_base::Span::new(0, 0, 0),
    };

    let mut cfg = ControlFlowGraph::default();
    cfg.successors.push(vec![]);
    cfg.predecessors.push(vec![]);

    let func = AmirFunc {
        symbol: foreign_sym(1),
        return_type: interner.intern(ArType::Void),
        receiver: None,
        params: vec![arandu_middle::amir::local::TempId::from_usize(0)],
        locals: vec![],
        temps: vec![param_temp],
        blocks: vec![bb_return(0)],
        block_params: vec![],
        stmts: AmirStmtTable::new(),
        cfg,
    };

    let mut symbols = SymbolTable::new(0);
    register_imported_sym(&mut symbols, func.symbol, "add_one");

    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let provider = empty_provider();
    let builder = WasmModuleBuilder::new(&program, &symbols, &interner, &provider, wasm32_layout());
    let bytes = builder.build().expect("emit must succeed");
    assert!(validate_magic(&bytes));

    let mut validator =
        wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::default());
    validator
        .validate_all(&bytes)
        .expect("wasmparser must validate");
}

#[test]
fn copy_ro_param_skips_defensive_memory_copy_in_wasm() {
    use arandu_middle::alias_metadata::{FuncAliasMetadata, FuncMemoryAttrs, ProgramAliasMetadata};
    use arandu_middle::amir::local::{LocalId, TempId};
    use arandu_middle::amir::{AmirLocal, AmirOperand, AmirPlace, AmirStmt};
    use arandu_middle::layout::{StructFieldInfo, StructFields};
    use wasmparser::{Operator, Parser, Payload};

    let mut type_info = arandu_typeck::TypeInfo::new();
    let i64_ty = type_info
        .type_interner
        .intern(ArType::Primitive(Primitive::I64));
    let mut symbols = SymbolTable::new(0);
    let big_sym = symbols
        .define(
            symbols.global_scope(),
            "Big",
            arandu_middle::SymbolKind::Struct,
            arandu_base::Span::new(0, 0, 3),
        )
        .expect("struct sym");
    let fn_sym = symbols
        .define(
            symbols.global_scope(),
            "read_first",
            arandu_middle::SymbolKind::Func,
            arandu_base::Span::new(0, 4, 14),
        )
        .expect("func sym");
    symbols.exported_functions.insert(fn_sym);

    type_info.struct_fields.insert(
        big_sym,
        std::sync::Arc::new(StructFields::from_entries([
            StructFieldInfo {
                name: "a".into(),
                symbol: None,
                ty: i64_ty,
                index: 0,
            },
            StructFieldInfo {
                name: "b".into(),
                symbol: None,
                ty: i64_ty,
                index: 1,
            },
            StructFieldInfo {
                name: "c".into(),
                symbol: None,
                ty: i64_ty,
                index: 2,
            },
            StructFieldInfo {
                name: "d".into(),
                symbol: None,
                ty: i64_ty,
                index: 3,
            },
        ])),
    );

    let void_ty = type_info.type_interner.intern(ArType::Void);
    let big_ty =
        type_info
            .type_interner
            .intern(ArType::named(big_sym, &[], &type_info.type_interner));

    let ret_temp = TempId::from_usize(0);
    let param_temp = TempId::from_usize(1);
    let span = arandu_base::Span::new(0, 0, 0);

    let mut stmts = AmirStmtTable::new();
    let _store_id = stmts.push(AmirStmt::Store {
        lhs: AmirPlace {
            local: LocalId::from_usize(0),
            projections: Default::default(),
        },
        rhs: AmirOperand::Copy(param_temp),
    });
    let range = DenseRange::new(0, 1);

    let mut cfg = ControlFlowGraph::default();
    cfg.successors.push(vec![]);
    cfg.predecessors.push(vec![]);

    let func = AmirFunc {
        symbol: fn_sym,
        return_type: void_ty,
        receiver: None,
        params: vec![param_temp],
        locals: vec![AmirLocal {
            id: LocalId::from_usize(0),
            symbol: None,
            ty: big_ty,
            is_memory: false,
            span,
            use_span: Some(span),
        }],
        temps: vec![
            AmirTemp {
                id: ret_temp,
                ty: void_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
            AmirTemp {
                id: param_temp,
                ty: big_ty,
                is_copy: true,
                is_nullable: false,
                span,
            },
        ],
        blocks: vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: range,
            terminator: AmirTerminator::Return,
        }],
        block_params: vec![],
        stmts,
        cfg,
    };

    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let count_first_func_memcopies = |bytes: &[u8]| -> usize {
        for payload in Parser::new(0).parse_all(bytes) {
            if let Ok(Payload::CodeSectionEntry(body)) = payload {
                let mut reader = body.get_operators_reader().expect("operators");
                let mut copies = 0;
                while !reader.eof() {
                    if matches!(reader.read().expect("op"), Operator::MemoryCopy { .. }) {
                        copies += 1;
                    }
                }
                return copies;
            }
        }
        panic!("expected at least one code section entry");
    };

    let baseline = arandu_backend_wasm::emit_wasm_with_alias_metadata(
        &program,
        &symbols,
        &type_info.type_interner,
        &type_info,
        wasm32_layout(),
        None,
    )
    .expect("baseline emit must succeed");
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::default())
        .validate_all(&baseline)
        .expect("baseline wasm must validate");
    assert!(
        count_first_func_memcopies(&baseline) >= 1,
        "without copy_ro_params, copying a large Copy param into a local emits memory.copy"
    );

    let mut alias_meta = ProgramAliasMetadata::default();
    alias_meta.funcs.insert(
        fn_sym,
        FuncAliasMetadata {
            memory_attrs: FuncMemoryAttrs {
                copy_ro_params: vec![param_temp],
                ..FuncMemoryAttrs::default()
            },
            ..FuncAliasMetadata::default()
        },
    );
    let optimized = arandu_backend_wasm::emit_wasm_with_alias_metadata(
        &program,
        &symbols,
        &type_info.type_interner,
        &type_info,
        wasm32_layout(),
        Some(&alias_meta),
    )
    .expect("copy_ro emit must succeed");
    wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::default())
        .validate_all(&optimized)
        .expect("copy_ro wasm must validate");
    assert_eq!(
        count_first_func_memcopies(&optimized),
        0,
        "with copy_ro_params, defensive memory.copy must be elided"
    );
}
