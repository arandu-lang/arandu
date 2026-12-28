//! End-to-end execution test for the disjoint Dual-Locus `TaskArena` and
//! `ArenaRewind` on WebAssembly (RFC 0043).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use arandu_backend_wasm::emit_wasm;
use arandu_middle::amir::AmirProgram;
use arandu_middle::amir::block::{AmirBasicBlock, BlockId};
use arandu_middle::amir::local::{AmirTemp, TempId};
use arandu_middle::amir::program::AmirFunc;
use arandu_middle::amir::stmt::{AmirStmt, AmirStmtTable, AmirTerminator};
use arandu_middle::amir::value::{AmirConstant, AmirOperand, AmirRvalue};
use arandu_middle::cfg::compute_cfg_edges;
use arandu_middle::layout::{DataLayout, DenseRange};
use arandu_middle::literal_pool::AmirLiteralPool;
use arandu_middle::ops::BinaryOp;
use arandu_middle::symbol_table::{Symbol, SymbolId, SymbolKind};
use arandu_middle::types::{ArType, Primitive, TypeId, TypeInterner};
use arandu_semantics::SymbolTable;

fn temp(id: usize, ty: TypeId) -> AmirTemp {
    AmirTemp {
        id: TempId::from_usize(id),
        ty,
        is_copy: true,
        is_nullable: false,
        span: arandu_base::Span::new(0, 0, 0),
    }
}

#[test]
fn task_arena_rewind_reclaims_disjoint_region_without_leaking_in_loop() {
    let interner = TypeInterner::new();
    let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
    let i64_ty = interner.intern(ArType::Primitive(Primitive::I64));
    let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
    let ptr_ty = interner.intern(ArType::Ptr(i32_ty));

    let main_sym = SymbolId::new(999, 1);
    let mut symbols = SymbolTable::new(0);
    symbols.imported_symbols_mut().insert(
        main_sym,
        Symbol {
            id: main_sym,
            name: "main".into(),
            kind: SymbolKind::Func,
            span: arandu_base::Span::new(0, 0, 0),
            scope: arandu_middle::symbol_table::ScopeId(0),
            visibility: arandu_middle::Visibility::Public,
            lang_item: None,
        },
    );

    // Build a loop executing 10_000 iterations:
    //   bb0:
    //     t0 = 0 (first arena ptr)
    //     t1 = 0 (last arena ptr)
    //     t2 = Alloc(16) (general heap allocation — must stay disjoint)
    //     goto bb1(0, 0, 0)
    //   bb1(t3=i, t4=first, t5=last):
    //     t6 = i < 10_000
    //     branch t6 ? bb2 : bb3
    //   bb2:
    //     t7 = ArenaCheckpoint()
    //     t8 = ArenaAlloc(size=64, align=8)
    //     ArenaRewind(t7)
    //     t9 = i + 1
    //     t10 = (t4 == 0) ? t8 : t4
    //     goto bb1(t9, t10, t8)
    //   bb3:
    //     t11 = (t4 == t5) && (t4 != t2)
    //     t0 = select(t11, 1, 0)
    //     return
    let mut pool = AmirLiteralPool::default();
    let c0 = pool.intern_int("0");
    let c1 = pool.intern_int("1");
    let c16 = pool.intern_int("16");
    let c10k = pool.intern_int("10000");

    let mut stmts = AmirStmtTable::default();
    let push = |table: &mut AmirStmtTable, list: Vec<AmirStmt>| {
        let start = table.len();
        for s in list {
            table.push(s);
        }
        DenseRange::new(start, table.len() - start)
    };

    let b0_range = push(
        &mut stmts,
        vec![AmirStmt::Assign {
            lhs: TempId(2),
            rhs: AmirRvalue::Alloc(AmirOperand::Constant(AmirConstant::Pool(c16))),
        }],
    );
    let b1_range = push(
        &mut stmts,
        vec![AmirStmt::Assign {
            lhs: TempId(6),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId(3)),
                right: AmirOperand::Constant(AmirConstant::Pool(c10k)),
            },
        }],
    );
    let b2_range = push(
        &mut stmts,
        vec![
            AmirStmt::Assign {
                lhs: TempId(7),
                rhs: AmirRvalue::ArenaCheckpoint,
            },
            AmirStmt::Assign {
                lhs: TempId(8),
                rhs: AmirRvalue::ArenaAlloc {
                    size: 64,
                    align: 8,
                    payload_ty: i32_ty,
                },
            },
            AmirStmt::ArenaRewind(AmirOperand::Copy(TempId(7))),
            AmirStmt::Assign {
                lhs: TempId(9),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId(3)),
                    right: AmirOperand::Constant(AmirConstant::Pool(c1)),
                },
            },
            AmirStmt::Assign {
                lhs: TempId(12),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Equal,
                    left: AmirOperand::Copy(TempId(4)),
                    right: AmirOperand::Constant(AmirConstant::Pool(c0)),
                },
            },
            AmirStmt::Assign {
                lhs: TempId(10),
                rhs: AmirRvalue::Select {
                    condition: AmirOperand::Copy(TempId(12)),
                    if_true: AmirOperand::Copy(TempId(8)),
                    if_false: AmirOperand::Copy(TempId(4)),
                },
            },
        ],
    );
    let b3_range = push(
        &mut stmts,
        vec![
            AmirStmt::Assign {
                lhs: TempId(13),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Equal,
                    left: AmirOperand::Copy(TempId(4)),
                    right: AmirOperand::Copy(TempId(5)),
                },
            },
            AmirStmt::Assign {
                lhs: TempId(14),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::NotEqual,
                    left: AmirOperand::Copy(TempId(4)),
                    right: AmirOperand::Copy(TempId(2)),
                },
            },
            AmirStmt::Assign {
                lhs: TempId(11),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::And,
                    left: AmirOperand::Copy(TempId(13)),
                    right: AmirOperand::Copy(TempId(14)),
                },
            },
            AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::Select {
                    condition: AmirOperand::Copy(TempId(11)),
                    if_true: AmirOperand::Constant(AmirConstant::Pool(c1)),
                    if_false: AmirOperand::Constant(AmirConstant::Pool(c0)),
                },
            },
        ],
    );

    let blocks = vec![
        AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: b0_range,
            terminator: AmirTerminator::Goto {
                target: BlockId(1),
                args: vec![
                    AmirOperand::Constant(AmirConstant::Pool(c0)),
                    AmirOperand::Constant(AmirConstant::Pool(c0)),
                    AmirOperand::Constant(AmirConstant::Pool(c0)),
                ],
            },
        },
        AmirBasicBlock {
            id: BlockId(1),
            params: DenseRange::new(0, 3),
            statements: b1_range,
            terminator: AmirTerminator::Branch {
                condition: AmirOperand::Copy(TempId(6)),
                if_true: BlockId(2),
                true_args: Vec::new(),
                if_false: BlockId(3),
                false_args: Vec::new(),
            },
        },
        AmirBasicBlock {
            id: BlockId(2),
            params: DenseRange::empty(),
            statements: b2_range,
            terminator: AmirTerminator::Goto {
                target: BlockId(1),
                args: vec![
                    AmirOperand::Copy(TempId(9)),
                    AmirOperand::Copy(TempId(10)),
                    AmirOperand::Copy(TempId(8)),
                ],
            },
        },
        AmirBasicBlock {
            id: BlockId(3),
            params: DenseRange::empty(),
            statements: b3_range,
            terminator: AmirTerminator::Return,
        },
    ];
    let cfg = compute_cfg_edges(&blocks);
    let func = AmirFunc {
        symbol: main_sym,
        return_type: i32_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: vec![
            temp(0, i32_ty),
            temp(1, i32_ty),
            temp(2, ptr_ty),
            temp(3, i32_ty),
            temp(4, i32_ty),
            temp(5, i32_ty),
            temp(6, bool_ty),
            temp(7, i64_ty),
            temp(8, i32_ty),
            temp(9, i32_ty),
            temp(10, i32_ty),
            temp(11, bool_ty),
            temp(12, bool_ty),
            temp(13, bool_ty),
            temp(14, bool_ty),
        ],
        blocks,
        block_params: vec![
            arandu_middle::amir::block::BlockParam {
                id: TempId(3),
                local: arandu_middle::amir::LocalId(0),
                ty: i32_ty,
                from: None,
                moved: false,
            },
            arandu_middle::amir::block::BlockParam {
                id: TempId(4),
                local: arandu_middle::amir::LocalId(1),
                ty: i32_ty,
                from: None,
                moved: false,
            },
            arandu_middle::amir::block::BlockParam {
                id: TempId(5),
                local: arandu_middle::amir::LocalId(2),
                ty: i32_ty,
                from: None,
                moved: false,
            },
        ],
        stmts,
        cfg,
    };

    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: pool,
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let bytes = emit_wasm(
        &program,
        &symbols,
        &interner,
        &arandu_semantics::TypeInfo::default(),
        DataLayout::ptr_width(4),
    )
    .expect("task arena loop module must emit");

    wasmparser::Validator::new()
        .validate_all(&bytes)
        .expect("emitted wasm module must validate");

    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::new(&engine, &bytes).expect("module must compile");
    let mut store = wasmtime::Store::new(&engine, ());
    let instance =
        wasmtime::Instance::new(&mut store, &module, &[]).expect("module must instantiate");
    let main = instance
        .get_typed_func::<(), i32>(&mut store, "main")
        .expect("main must be () -> i32");
    let result = main.call(&mut store, ()).expect("main must execute");
    assert_eq!(
        result, 1,
        "10_000 ArenaAlloc+ArenaRewind iterations must reuse the exact same disjoint TaskArena address without touching heap"
    );
}
