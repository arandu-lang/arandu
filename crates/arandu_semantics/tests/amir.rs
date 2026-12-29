#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use arandu_lexer::Span;
use arandu_middle::DenseRange;
use arandu_middle::amir::{
    AmirBasicBlock, AmirConstant, AmirFunc, AmirLocal, AmirOperand, AmirPlace, AmirProjection,
    AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp, AmirTerminator, BlockId, BlockParam, Dominators,
    GenArenaDomain, LocalId, TempId, reachable_blocks_dense,
};
use arandu_middle::literal_pool::AmirLiteralPool;
use arandu_middle::{DiagCode, SymbolId, SymbolKind, validate_amir_program};
use arandu_resolve::resolve_for_test;
use arandu_semantics::passes::liveness::analyze_local_liveness;
use arandu_semantics::passes::optimize::optimize_amir_func;
use arandu_semantics::passes::type_checker::types::ArType;
use arandu_semantics::{lower_to_amir, lower_to_hir};
use arandu_typeck::type_check;

#[test]
fn test_amir_golden_files() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let root_dir = std::path::Path::new(&manifest_dir)
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let fixtures_dir = root_dir.join("tests").join("codegen");

    if !fixtures_dir.exists() {
        // No fixtures directory = nothing to test
        return;
    }

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&fixtures_dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "aru") {
            entries.push(path);
        }
    }

    entries.sort();

    for path in entries {
        let name = path.file_stem().unwrap().to_str().unwrap();
        let src = std::fs::read_to_string(&path).unwrap();

        let program = arandu_parser::parse(&src).unwrap_or_else(|err| {
            panic!("failed to parse {name}: {err:?}");
        });
        let resolution = resolve_for_test(0, &program);
        let mut tc = type_check(
            resolution,
            &program,
            arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
        );
        let errors: Vec<_> = tc
            .diagnostics
            .iter()
            .filter(|d| d.severity == arandu_middle::Severity::Error)
            .collect();
        assert!(
            errors.is_empty(),
            "type check failed for {name}: {errors:?}"
        );
        let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
        hir.validate_invariants(&hir.pool, &tc.symbols)
            .unwrap_or_else(|err| panic!("HIR invariant validation failed for {name}: {err:?}"));
        let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering failed");
        let amir_issues = validate_amir_program(&amir, &tc.symbols, &tc.type_info.type_interner);
        assert!(
            amir_issues.is_empty(),
            "AMIR validation failed for {name}: {amir_issues:?}"
        );
        let pretty = amir.pretty_print(&tc.symbols, &tc.type_info.type_interner);

        arandu_test_support::assert_golden_text("codegen", name, "amir", &pretty);
    }
}

#[test]
fn field_projection_uses_field_symbol_id() {
    let src = r#"
struct Point {
    x: int
    y: int
}

func main() {
    let mut p: Point = Point { x: 1, y: 2 }
    p.x = 3
}
"#;
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let x_symbol = tc
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::Field && symbol.name == "x")
        .map(|symbol| symbol.id)
        .expect("missing field symbol");
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering failed");

    let func = &amir.funcs[0];
    let has_symbol_projection = func.blocks.iter().any(|block| {
        func.block_stmts(block.id).any(|stmt| match stmt {
            AmirStmt::Store { lhs, .. } => lhs
                .projections
                .iter()
                .any(|projection| matches!(projection, AmirProjection::Field(symbol) if *symbol == x_symbol)),
            _ => false,
        })
    });
    assert!(
        has_symbol_projection,
        "expected p.x store to use field SymbolId"
    );
}

#[test]
fn destructor_drop_is_elaborated_once_at_normal_return() {
    let src = r#"
struct Resource { handle: ptr[u8] }

@Destructor
func Resource.close(own self): void {}

func main() {
    let resource = Resource { handle: nil }
}
"#;
    let program = arandu_parser::parse(src).expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    let hir = lower_to_hir(&mut tc, &program).expect("HIR");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR");

    let destructor = tc.type_info.destructors.values().copied().next().unwrap();
    for func in &amir.funcs {
        let destroys = func
            .blocks
            .iter()
            .flat_map(|block| func.block_stmts(block.id))
            .filter(|stmt| matches!(stmt, AmirStmt::Destroy(_)))
            .count();
        if func.symbol == destructor {
            assert_eq!(destroys, 0, "destructor must not recursively drop own self");
        } else if tc.symbols.get(func.symbol).name == "main" {
            assert_eq!(destroys, 1, "live resource must be destroyed exactly once");
        }
    }
}

#[test]
fn nested_composite_struct_elaborates_recursive_drop_glue() {
    let src = r#"
struct ResourceA { handle: ptr[u8] }
@Destructor
func ResourceA.close(own self): void {}

struct ResourceB { handle: ptr[u8] }
@Destructor
func ResourceB.close(own self): void {}

struct Container {
    a: ResourceA
    b: ResourceB
}

func main() {
    let c = Container {
        a: ResourceA { handle: nil },
        b: ResourceB { handle: nil },
    }
}
"#;
    let program = arandu_parser::parse(src).expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    let hir = lower_to_hir(&mut tc, &program).expect("HIR");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR");

    for func in &amir.funcs {
        if tc.symbols.get(func.symbol).name == "main" {
            let destroys: Vec<_> = func
                .blocks
                .iter()
                .flat_map(|block| func.block_stmts(block.id))
                .filter_map(|stmt| match stmt {
                    AmirStmt::Destroy(p) => Some(p),
                    _ => None,
                })
                .collect();
            // Both fields of Container (b and a in reverse order) must be
            // destroyed, then the container's own storage is released.
            assert_eq!(
                destroys.len(),
                3,
                "composite without explicit destructor must destroy its 2 fields and its own storage"
            );
            assert_eq!(destroys[0].projections.len(), 1);
            assert_eq!(destroys[1].projections.len(), 1);
            assert!(
                destroys[2].projections.is_empty(),
                "the composite's own cell must be released last"
            );
        }
    }
}

#[test]
fn partial_field_move_drops_only_the_remaining_field() {
    let src = r#"
struct ResourceA { handle: ptr[u8] }
@Destructor
func ResourceA.close(own self): void {}

struct ResourceB { handle: ptr[u8] }
@Destructor
func ResourceB.close(own self): void {}

struct Container { a: ResourceA b: ResourceB }
func consume(own value: ResourceA): void {}

func main() {
    let c = Container {
        a: ResourceA { handle: nil },
        b: ResourceB { handle: nil },
    }
    consume(c.a)
}
"#;
    let program = arandu_parser::parse(src).expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    let hir = lower_to_hir(&mut tc, &program).expect("HIR");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR");

    let main = amir
        .funcs
        .iter()
        .find(|func| tc.symbols.get(func.symbol).name == "main")
        .expect("main");
    let destroys: Vec<_> = main
        .blocks
        .iter()
        .flat_map(|block| main.block_stmts(block.id))
        .filter_map(|stmt| match stmt {
            AmirStmt::Destroy(place) => Some(place),
            _ => None,
        })
        .collect();
    assert_eq!(
        destroys.len(),
        2,
        "the live sibling and the composite's own storage need drop glue"
    );
    let AmirProjection::Field(field) = destroys[0].projections[0] else {
        panic!("remaining drop must target a named field")
    };
    assert_eq!(tc.symbols.get(field).name, "b");
    assert!(
        destroys[1].projections.is_empty(),
        "the partially-moved composite's own cell must still be released"
    );
}

#[test]
fn partial_move_from_explicit_destructor_type_is_rejected() {
    let src = r#"
struct Payload { handle: ptr[u8] }
struct Resource { payload: Payload }
@Destructor
func Resource.close(own self): void {}
func consume(own payload: Payload): void {}

func main() {
    let resource = Resource { payload: Payload { handle: nil } }
    consume(resource.payload)
}
"#;
    let program = arandu_parser::parse(src).expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    let hir = lower_to_hir(&mut tc, &program).expect("HIR");
    let diagnostics = lower_to_amir(&tc, &hir, 8).expect_err("partial move must be rejected");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagCode::O018MoveOutOfDestructor),
        "expected O018 for a partial move from a destructor type: {diagnostics:?}"
    );
}

#[test]
fn move_non_copy_struct_without_destructor_out_of_index_is_rejected() {
    let src = r#"
struct Handle {
    ptr_val: ptr[u8],
    tag: int,
}

func main(): int {
    let arr = [Handle { ptr_val: nil, tag: 1 }, Handle { ptr_val: nil, tag: 2 }]
    let h = arr[0]
    return h.tag
}
"#;
    let program = arandu_parser::parse(src).expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    let hir = lower_to_hir(&mut tc, &program).expect("HIR");
    let diagnostics = lower_to_amir(&tc, &hir, 8).expect_err("non-Copy index move must fail");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagCode::O015MoveOutOfIndex),
        "expected O015 for moving non-Copy value out of array index: {diagnostics:?}"
    );
}

#[test]
fn non_copy_local_use_after_move_fails_during_amir_analysis() {
    let src = r#"
struct Boxed {
    handle: ptr[u8]
}

func main() {
    let a: Boxed = Boxed { handle: nil }
    let b: Boxed = a
    let c: Boxed = a
}
"#;
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let diagnostics = lower_to_amir(&tc, &hir, 8).expect_err("expected use after move diagnostic");

    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagCode::O001UseAfterMove),
        "expected O001 use-after-move diagnostic, got {diagnostics:?}"
    );
}

#[test]
fn copy_local_can_be_reused_during_amir_lowering() {
    let src = r#"
func main() {
    let a: int = 1
    let b: int = a
    let c: int = a
}
"#;
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering failed");
    let pretty = amir.pretty_print(&tc.symbols, &tc.type_info.type_interner);
    assert!(
        !pretty.contains("move _"),
        "copy types must not emit move operands"
    );
}

#[test]
fn branch_move_mismatch_reports_o007() {
    let src = r#"
struct Boxed {
    handle: ptr[u8]
}

func main(cond: bool) {
    let a: Boxed = Boxed { handle: nil }
    if cond {
        let b: Boxed = a
    }
    let c: Boxed = a
}
"#;
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let diagnostics = lower_to_amir(&tc, &hir, 8).expect_err("expected branch move diagnostic");

    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagCode::O001UseAfterMove),
        "expected O001 use-after-move diagnostic for conditional move, got {diagnostics:?}"
    );
}

#[test]
fn loop_ssa_simplification_converges() {
    let src = r#"
func main(cond: bool) {
    let mut acc: int = 0
    let mut i: int = 0
    while i < 10 {
        acc = acc + i
        i = i + 1
    }
}
"#;
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let amir = lower_to_amir(&tc, &hir, 8).expect("OSSA lowering failed");

    assert!(!amir.funcs.is_empty());
    let func = &amir.funcs[0];

    // 1. None of the simple Load/Store statements should survive the pruning pass.
    use arandu_middle::amir::{AmirRvalue, AmirStmt};
    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Store { lhs, .. } => {
                    assert!(
                        !lhs.projections.is_empty(),
                        "Store virtual não podado de variável simples: {:?}",
                        stmt
                    );
                }
                AmirStmt::Assign {
                    rhs: AmirRvalue::Load(place),
                    ..
                } => {
                    assert!(
                        !place.projections.is_empty(),
                        "Load virtual não podado de variável simples: {:?}",
                        stmt
                    );
                }
                _ => {}
            }
        }
    }

    // 2. The loop header block must have exactly 2 block-params (acc, i) after trivial phi elimination.
    let loop_header = func
        .blocks
        .iter()
        .find(|b| func.predecessors(b.id).len() > 1)
        .expect("loop header not found");

    assert_eq!(
        func.block_params(loop_header.params).len(),
        2,
        "esperado exatamente 2 block-params (acc, i) no header do loop, achou {}",
        func.block_params(loop_header.params).len()
    );
}

fn empty_block(id: usize, _predecessors: &[usize], successors: &[usize]) -> AmirBasicBlock {
    let term = match successors {
        [] => AmirTerminator::Unreachable,
        &[s] => AmirTerminator::Goto {
            target: BlockId::from_usize(s),
            args: Vec::new(),
        },
        &[t, f] => AmirTerminator::Branch {
            condition: AmirOperand::Constant(AmirConstant::Bool(true)),
            if_true: BlockId::from_usize(t),
            true_args: Vec::new(),
            if_false: BlockId::from_usize(f),
            false_args: Vec::new(),
        },
        _ => panic!("too many successors in test"),
    };
    AmirBasicBlock {
        id: BlockId::from_usize(id),
        statements: DenseRange::empty(),
        params: DenseRange::empty(),
        terminator: term,
    }
}

fn temp(id: usize) -> TempId {
    TempId::from_usize(id)
}

fn local(id: usize) -> LocalId {
    LocalId::from_usize(id)
}

fn place(id: usize) -> AmirPlace {
    AmirPlace {
        local: local(id),
        projections: Default::default(),
    }
}

fn symbol(id: u32) -> SymbolId {
    SymbolId::new(0, id)
}

fn dummy_span() -> Span {
    Span::new(0, 0, 0)
}

fn intern_ty(ty: ArType) -> arandu_middle::types::TypeId {
    arandu_middle::types::TypeInterner::new().intern(ty)
}

fn test_local(id: usize, symbol_id: u32) -> AmirLocal {
    AmirLocal {
        id: local(id),
        symbol: Some(symbol(symbol_id)),
        ty: intern_ty(ArType::Void),
        is_memory: false,
        span: dummy_span(),
        use_span: None,
    }
}

fn test_temp(id: usize) -> AmirTemp {
    AmirTemp {
        id: temp(id),
        ty: intern_ty(ArType::Void),
        is_copy: true,
        is_nullable: false,
        span: dummy_span(),
    }
}

fn test_func(
    locals: Vec<AmirLocal>,
    temps: Vec<AmirTemp>,
    blocks: Vec<AmirBasicBlock>,
    stmts: AmirStmtTable,
) -> AmirFunc {
    let cfg = arandu_middle::cfg::compute_cfg_edges(&blocks);
    AmirFunc {
        symbol: symbol(0),
        return_type: intern_ty(ArType::Void),
        receiver: None,
        params: Vec::new(),
        locals,
        temps,
        blocks,
        block_params: Vec::new(),
        stmts,
        cfg,
    }
}

#[test]
fn dense_reachability_tracks_cfg_without_hash_sets() {
    let mut func = test_func(
        Vec::new(),
        Vec::new(),
        vec![
            empty_block(0, &[], &[1]),
            empty_block(1, &[0], &[2]),
            empty_block(2, &[1], &[]),
            empty_block(3, &[], &[]),
        ],
        AmirStmtTable::new(),
    );
    func.blocks[0].terminator = AmirTerminator::Goto {
        target: BlockId::from_usize(1),
        args: Vec::new(),
    };
    func.blocks[1].terminator = AmirTerminator::Goto {
        target: BlockId::from_usize(2),
        args: Vec::new(),
    };
    func.blocks[2].terminator = AmirTerminator::Return;

    let reachable = reachable_blocks_dense(&func);

    assert!(reachable.contains(BlockId::from_usize(0)));
    assert!(reachable.contains(BlockId::from_usize(1)));
    assert!(reachable.contains(BlockId::from_usize(2)));
    assert!(!reachable.contains(BlockId::from_usize(3)));
}

#[test]
fn dominance_frontiers_are_represented_as_dense_bit_matrix() {
    let func = test_func(
        Vec::new(),
        Vec::new(),
        vec![
            empty_block(0, &[], &[1, 2]),
            empty_block(1, &[0], &[3]),
            empty_block(2, &[0], &[3]),
            empty_block(3, &[1, 2], &[]),
        ],
        AmirStmtTable::new(),
    );
    let doms = Dominators::new(&func);
    let frontiers = doms.frontiers(&func);

    assert!(frontiers.contains(BlockId::from_usize(1), BlockId::from_usize(3)));
    assert!(frontiers.contains(BlockId::from_usize(2), BlockId::from_usize(3)));
    assert!(!frontiers.contains(BlockId::from_usize(0), BlockId::from_usize(3)));
}

#[test]
fn local_liveness_uses_dense_bitsets() {
    let mut stmts = AmirStmtTable::new();
    let first = stmts.push(AmirStmt::Assign {
        lhs: temp(0),
        rhs: AmirRvalue::Load(place(0)),
    });
    let second = stmts.push(AmirStmt::Store {
        lhs: place(1),
        rhs: AmirOperand::Copy(temp(0)),
    });
    let func = test_func(
        vec![test_local(0, 1), test_local(1, 2)],
        vec![test_temp(0)],
        vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: DenseRange::new(first.as_usize(), second.as_usize() - first.as_usize() + 1),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }],
        stmts,
    );

    let liveness = analyze_local_liveness(&func);

    assert!(liveness.live_in(BlockId::from_usize(0)).contains(local(0)));
    assert!(!liveness.live_in(BlockId::from_usize(0)).contains(local(1)));
}

#[test]
fn dce_tracks_used_temps_with_dense_bitsets() {
    let mut stmts = AmirStmtTable::new();
    let first = stmts.push(AmirStmt::Assign {
        lhs: temp(0),
        rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
    });
    stmts.push(AmirStmt::Assign {
        lhs: temp(1),
        rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(false))),
    });
    let func_block = AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::new(first.as_usize(), 2),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    };
    let mut func = test_func(
        Vec::new(),
        vec![test_temp(0), test_temp(1)],
        vec![func_block],
        stmts,
    );
    let mut literal_pool = AmirLiteralPool::default();

    optimize_amir_func(&mut func, &mut literal_pool).unwrap();

    let remaining: Vec<_> = func.block_stmt_ids(BlockId::from_usize(0)).collect();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0], first);
}

#[test]
fn validate_amir_rejects_poison_temp_with_icegen002() {
    use arandu_middle::DiagCode;

    let func_block = AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::new(0, 0),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    };
    // TYP-1: poison Error type must ICE when validated with the interner.
    let interner = arandu_middle::types::TypeInterner::new();
    let mut poison_temp = test_temp(0);
    poison_temp.ty = interner.error_type_id();
    let func = test_func(
        Vec::new(),
        vec![poison_temp],
        vec![func_block],
        AmirStmtTable::new(),
    );
    let mut symbols = arandu_middle::SymbolTable::new(0);
    symbols
        .define(
            symbols.global_scope(),
            "test_fn",
            SymbolKind::Func,
            dummy_span(),
        )
        .unwrap();
    let issues = arandu_middle::amir_validate::validate_amir_func(&func, &symbols, &interner);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, DiagCode::ICEGEN002);
}

fn validation_symbols() -> arandu_middle::SymbolTable {
    let mut symbols = arandu_middle::SymbolTable::new(0);
    symbols
        .define(
            symbols.global_scope(),
            "test_fn",
            SymbolKind::Func,
            dummy_span(),
        )
        .unwrap();
    symbols
}

#[test]
fn validate_amir_rejects_edge_argument_count_mismatch() {
    let interner = arandu_middle::types::TypeInterner::new();
    let ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::Int));
    let blocks = vec![
        AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Goto {
                target: BlockId::from_usize(1),
                args: Vec::new(),
            },
        },
        AmirBasicBlock {
            id: BlockId::from_usize(1),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        },
    ];
    let mut func = test_func(
        vec![test_local(0, 1)],
        vec![AmirTemp { ty, ..test_temp(0) }],
        blocks,
        AmirStmtTable::new(),
    );
    func.block_params = vec![BlockParam {
        id: temp(0),
        local: local(0),
        ty,
        from: None,
        moved: false,
    }];
    func.blocks[1].params = DenseRange::new(0, 1);

    let issues =
        arandu_middle::amir_validate::validate_amir_func(&func, &validation_symbols(), &interner);
    assert!(
        issues.iter().any(|issue| {
            issue.code == DiagCode::ICEGEN002 && issue.message.contains("SSA-EDGE")
        })
    );
}

#[test]
fn validate_amir_rejects_edge_argument_type_mismatch() {
    let interner = arandu_middle::types::TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::Bool));
    let blocks = vec![
        AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Goto {
                target: BlockId::from_usize(1),
                args: vec![AmirOperand::Copy(temp(0))],
            },
        },
        AmirBasicBlock {
            id: BlockId::from_usize(1),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        },
    ];
    let mut func = test_func(
        vec![test_local(0, 1)],
        vec![
            AmirTemp {
                ty: int_ty,
                ..test_temp(0)
            },
            AmirTemp {
                ty: bool_ty,
                ..test_temp(1)
            },
        ],
        blocks,
        AmirStmtTable::new(),
    );
    func.block_params = vec![BlockParam {
        id: temp(1),
        local: local(0),
        ty: bool_ty,
        from: None,
        moved: false,
    }];
    func.blocks[1].params = DenseRange::new(0, 1);

    let issues =
        arandu_middle::amir_validate::validate_amir_func(&func, &validation_symbols(), &interner);
    assert!(
        issues.iter().any(|issue| {
            issue.code == DiagCode::ICEGEN002 && issue.message.contains("SSA-TYPE")
        }),
        "edge operands must have the exact type declared by the destination parameter: {issues:?}"
    );
}

#[test]
fn validate_amir_rejects_block_parameter_temp_type_mismatch() {
    let interner = arandu_middle::types::TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(arandu_middle::types::Primitive::Bool));
    let blocks = vec![AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::empty(),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    }];
    let mut func = test_func(
        vec![test_local(0, 1)],
        vec![AmirTemp {
            ty: int_ty,
            ..test_temp(0)
        }],
        blocks,
        AmirStmtTable::new(),
    );
    func.block_params = vec![BlockParam {
        id: temp(0),
        local: local(0),
        ty: bool_ty,
        from: None,
        moved: false,
    }];
    func.blocks[0].params = DenseRange::new(0, 1);

    let issues =
        arandu_middle::amir_validate::validate_amir_func(&func, &validation_symbols(), &interner);
    assert!(
        issues.iter().any(|issue| {
            issue.code == DiagCode::ICEGEN002 && issue.message.contains("SSA-PARAM")
        }),
        "block parameters and their defining temps must agree on type: {issues:?}"
    );
}

#[test]
fn validate_amir_rejects_inconsistent_gen_payload_and_handle_types() {
    use arandu_middle::types::{Primitive, TypeInterner};

    let interner = TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
    let gen_ty = interner.intern(ArType::GenRef);
    let mut stmts = AmirStmtTable::new();
    stmts.push(AmirStmt::Assign {
        lhs: temp(0),
        rhs: AmirRvalue::GenInsert {
            value: AmirOperand::Copy(temp(1)),
            payload_ty: int_ty,
            arena: GenArenaDomain::CompilerManaged,
            origin: dummy_span(),
        },
    });
    stmts.push(AmirStmt::Assign {
        lhs: temp(2),
        rhs: AmirRvalue::GenGet {
            gen_ref: AmirOperand::Copy(temp(1)),
            payload_ty: int_ty,
            arena: GenArenaDomain::CompilerManaged,
            origin: dummy_span(),
        },
    });
    let blocks = vec![AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::new(0, 2),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    }];
    let func = AmirFunc {
        symbol: symbol(0),
        return_type: int_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: vec![
            AmirTemp {
                id: temp(0),
                ty: bool_ty,
                is_copy: true,
                is_nullable: false,
                span: dummy_span(),
            },
            AmirTemp {
                id: temp(1),
                ty: bool_ty,
                is_copy: true,
                is_nullable: false,
                span: dummy_span(),
            },
            AmirTemp {
                id: temp(2),
                ty: gen_ty,
                is_copy: true,
                is_nullable: false,
                span: dummy_span(),
            },
        ],
        cfg: arandu_middle::cfg::compute_cfg_edges(&blocks),
        blocks,

        block_params: Vec::new(),

        stmts,
    };
    let program = arandu_middle::amir::AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let issues = validate_amir_program(&program, &validation_symbols(), &interner);
    let gen_type_issues = issues
        .iter()
        .filter(|issue| issue.code == DiagCode::ICEGEN002 && issue.message.contains("GEN-TYPE"))
        .count();
    assert_eq!(
        gen_type_issues, 4,
        "all malformed Gen type edges: {issues:?}"
    );
}

#[test]
fn validate_amir_rejects_invalid_block_parameter_ranges_before_following_edges() {
    let interner = arandu_middle::types::TypeInterner::new();
    // Cover a dangling empty range, a missing element, and a range whose end
    // would overflow usize on 32-bit hosts. None may reach unchecked slicing.
    for params in [
        DenseRange::new(1, 0),
        DenseRange::new(0, 1),
        DenseRange {
            start: u32::MAX,
            len: u32::MAX,
        },
    ] {
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                statements: DenseRange::empty(),
                params,
                terminator: AmirTerminator::Return,
            },
        ];
        let func = test_func(Vec::new(), Vec::new(), blocks, AmirStmtTable::new());
        let issues = arandu_middle::amir_validate::validate_amir_func(
            &func,
            &validation_symbols(),
            &interner,
        );
        assert!(
            issues.iter().any(|issue| {
                issue.code == DiagCode::ICEGEN002 && issue.message.contains("IR-RANGE")
            }),
            "invalid parameter range must produce an ICE: {issues:?}"
        );
    }
}

#[test]
fn validate_amir_rejects_overlapping_and_out_of_bounds_statement_ranges() {
    let interner = arandu_middle::types::TypeInterner::new();
    let mut stmts = AmirStmtTable::new();
    stmts.push(AmirStmt::Nop);
    let blocks = vec![
        AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: DenseRange::new(0, 1),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        },
        AmirBasicBlock {
            id: BlockId::from_usize(1),
            statements: DenseRange::new(0, 1),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Unreachable,
        },
        AmirBasicBlock {
            id: BlockId::from_usize(2),
            statements: DenseRange::new(1, 1),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Unreachable,
        },
    ];
    let func = test_func(Vec::new(), Vec::new(), blocks, stmts);

    let issues =
        arandu_middle::amir_validate::validate_amir_func(&func, &validation_symbols(), &interner);
    let range_issues = issues
        .iter()
        .filter(|issue| issue.message.contains("IR-RANGE"))
        .count();
    assert_eq!(range_issues, 2);
}

#[test]
fn temp_ids_are_dense_and_positional() {
    // Confirma a invariante que a otimização depende: para toda AmirFunc,
    // func.temps[i].id == TempId::from_usize(i) para todo i,
    // e func.locals[i].id == LocalId::from_usize(i) para todo i.
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let root_dir = std::path::Path::new(&manifest_dir)
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let fixtures_dir = root_dir.join("tests").join("codegen");

    if !fixtures_dir.exists() {
        return;
    }

    for entry in std::fs::read_dir(&fixtures_dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "aru") {
            let src = std::fs::read_to_string(&path).unwrap();
            let program = arandu_parser::parse(&src).expect("Failed to parse");
            let resolution = resolve_for_test(0, &program);
            let mut tc = type_check(
                resolution,
                &program,
                arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
            );
            let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
            let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering failed");

            for func in &amir.funcs {
                for (i, temp) in func.temps.iter().enumerate() {
                    assert_eq!(
                        temp.id.as_usize(),
                        i,
                        "Temp at index {i} in function {} has mismatched TempId {:?}",
                        tc.symbols.get(func.symbol).name,
                        temp.id
                    );
                }
                for (i, local) in func.locals.iter().enumerate() {
                    assert_eq!(
                        local.id.as_usize(),
                        i,
                        "Local at index {i} in function {} has mismatched LocalId {:?}",
                        tc.symbols.get(func.symbol).name,
                        local.id
                    );
                }
            }
        }
    }
}

#[test]
fn path_use_records_nonempty_use_span_on_local() {
    // Full pipeline: reading `x` in `return x` must set AmirLocal.use_span.
    let src = r#"
func main(): int {
    let x = 42
    return x
}
"#;
    let program = arandu_parser::parse(src).expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics
            .iter()
            .all(|d| d.severity != arandu_middle::Severity::Error),
        "typeck: {:?}",
        tc.diagnostics
    );
    let hir = lower_to_hir(&mut tc, &program).expect("hir");
    let amir = lower_to_amir(&tc, &hir, 8).expect("amir");
    let func = &amir.funcs[0];
    let x = func
        .locals
        .iter()
        .find(|l| {
            l.symbol
                .map(|s| tc.symbols.get(s).name.as_str() == "x")
                .unwrap_or(false)
        })
        .expect("local x");
    let use_sp = x
        .use_span
        .expect("use_span must be set after path load of x");
    assert!(
        use_sp.start != use_sp.end,
        "use_span must be non-empty, got {use_sp:?}"
    );
    // Path `x` in return appears after the `let x = 42` declaration in the source.
    assert!(
        use_sp.start >= x.span.start,
        "use_span {use_sp:?} should not start before decl {:?}",
        x.span
    );
}

#[test]
fn validate_amir_rejects_mismatched_suspend_edge_arguments() {
    use arandu_semantics::passes::type_checker::types::Primitive;
    let interner = arandu_middle::types::TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));

    // Block 1 expects 1 parameter of type int_ty
    let blocks = vec![
        AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            // Suspend passes 0 arguments to bb1, which expects 1 parameter (SSA-EDGE violation)
            terminator: AmirTerminator::Suspend {
                future: AmirOperand::Constant(AmirConstant::Nil),
                resume: BlockId::from_usize(1),
                args: Vec::new(),
            },
        },
        AmirBasicBlock {
            id: BlockId::from_usize(1),
            statements: DenseRange::empty(),
            params: DenseRange::new(0, 1),
            terminator: AmirTerminator::Return,
        },
    ];

    let func = AmirFunc {
        symbol: symbol(0),
        return_type: int_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: vec![AmirTemp {
            id: temp(0),
            ty: bool_ty,
            is_copy: true,
            is_nullable: false,
            span: dummy_span(),
        }],
        cfg: arandu_middle::cfg::compute_cfg_edges(&blocks),
        blocks,
        block_params: vec![BlockParam {
            id: temp(0),
            local: local(0),
            ty: int_ty,
            from: None,
            moved: false,
        }],
        stmts: AmirStmtTable::new(),
    };
    let program = arandu_middle::amir::AmirProgram {
        funcs: vec![func],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };

    let issues = validate_amir_program(&program, &validation_symbols(), &interner);
    assert!(
        issues
            .iter()
            .any(|issue| issue.code == DiagCode::ICEGEN002 && issue.message.contains("SSA-EDGE")),
        "expected SSA-EDGE validation error for mismatched Suspend arguments count: {issues:?}"
    );

    // Now test SSA-TYPE mismatch: pass 1 argument of type bool_ty when int_ty is expected
    let mut func_type_mismatch = program.funcs[0].clone();
    func_type_mismatch.blocks[0].terminator = AmirTerminator::Suspend {
        future: AmirOperand::Constant(AmirConstant::Nil),
        resume: BlockId::from_usize(1),
        args: vec![AmirOperand::Copy(temp(0))], // temp(0) has type bool_ty
    };
    let program_type_mismatch = arandu_middle::amir::AmirProgram {
        funcs: vec![func_type_mismatch],
        literal_pool: AmirLiteralPool::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let issues_type =
        validate_amir_program(&program_type_mismatch, &validation_symbols(), &interner);
    assert!(
        issues_type
            .iter()
            .any(|issue| issue.code == DiagCode::ICEGEN002 && issue.message.contains("SSA-TYPE")),
        "expected SSA-TYPE validation error for incompatible Suspend argument type: {issues_type:?}"
    );
}

#[test]
fn enum_struct_variants_lower_to_valid_amir_end_to_end() {
    let src = r#"
enum Shape {
    Point,
    Circle { radius: int },
    Rect { width: int, height: int },
    Segment(int, int)
}

func area(s: Shape): int {
    return match s {
        Shape.Point => 0
        Shape.Circle { radius: r } => r * r
        Shape.Rect { height, width } => width * height
        Shape.Segment(a, b) => b - a
    }
}

func partial_width(s: Shape): int {
    if s is Shape.Rect { width } {
        return width
    }
    return match s {
        Circle { radius } => radius
        _ => 0
    }
}

func main(): int {
    let r = 5
    let c = Shape.Circle { radius: r }
    let rect = Shape.Rect { height: 10, width: 4 }
    let c2 = Circle { radius: 3 }
    let pos = Shape.Rect(6, 7)
    return area(c) + area(rect) + partial_width(c2) + partial_width(pos)
}
"#;
    let program = arandu_parser::parse(src).expect("parse ADT program");
    let resolution = resolve_for_test(0, &program);
    assert!(
        resolution
            .diagnostics
            .iter()
            .all(|d| d.severity != arandu_middle::Severity::Error),
        "resolve diagnostics: {:?}",
        resolution.diagnostics
    );
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics
            .iter()
            .all(|d| d.severity != arandu_middle::Severity::Error),
        "typeck diagnostics: {:?}",
        tc.diagnostics
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering for ADT program");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering for ADT program");
    let issues = validate_amir_program(&amir, &tc.symbols, &tc.type_info.type_interner);
    assert!(
        issues.is_empty(),
        "expected valid AMIR for ADT program, got: {issues:?}"
    );
}

#[test]
fn generic_enum_struct_variants_and_exhaustiveness_work() {
    let src = r#"
enum Packet<T> {
    Empty,
    Data { id: int, payload: T }
}

func extract(p: Packet<int>): int {
    return match p {
        Packet.Empty => 0
        Packet.Data { id, payload } => id + payload
    }
}

func main(): int {
    let p1 = Packet.Data { payload: 40, id: 2 }
    let p2: Packet<int> = Packet.Empty
    return extract(p1) + extract(p2)
}
"#;
    let program = arandu_parser::parse(src).expect("parse generic ADT program");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics
            .iter()
            .all(|d| d.severity != arandu_middle::Severity::Error),
        "typeck diagnostics: {:?}",
        tc.diagnostics
    );
    let mut hir = lower_to_hir(&mut tc, &program).expect("HIR lowering for generic ADT");
    arandu_semantics::passes::monomorphize::monomorphize_program(&mut tc, &mut hir)
        .expect("monomorphize generic ADT");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering for generic ADT");
    let issues = validate_amir_program(&amir, &tc.symbols, &tc.type_info.type_interner);
    assert!(
        issues.is_empty(),
        "expected valid AMIR for generic ADT program, got: {issues:?}"
    );

    // Non-exhaustive match missing struct variant must report T024NonExhaustiveMatch
    let non_exhaust_src = r#"
enum Msg {
    Ping,
    Text { body: int }
}

func bad(m: Msg): int {
    return match m {
        Msg.Ping => 1
    }
}
"#;
    let bad_prog = arandu_parser::parse(non_exhaust_src).expect("parse non-exhaustive ADT");
    let bad_res = resolve_for_test(0, &bad_prog);
    let bad_tc = type_check(
        bad_res,
        &bad_prog,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        bad_tc
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T024NonExhaustiveMatch),
        "expected T024NonExhaustiveMatch, got: {:?}",
        bad_tc.diagnostics
    );
}

#[test]
fn labeled_break_and_continue_lower_to_valid_amir() {
    let src = r#"
func nested_loops(): int {
    let mut sum = 0;
    'outer: while true {
        'inner: for let mut i = 0; i < 10; i = i + 1 {
            if i == 5 {
                break 'outer;
            }
            if i == 2 {
                continue 'inner;
            }
            sum = sum + i;
        }
    }
    return sum;
}
"#;
    let program = arandu_parser::parse(src).expect("parse labeled loops");
    let res = resolve_for_test(0, &program);
    let mut tc = type_check(
        res,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics.is_empty(),
        "type check failed: {:?}",
        tc.diagnostics
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering for labeled loops");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering for labeled loops");
    let issues = validate_amir_program(&amir, &tc.symbols, &tc.type_info.type_interner);
    assert!(
        issues.is_empty(),
        "expected valid AMIR for labeled loops, got: {issues:?}"
    );
}

#[test]
fn undeclared_loop_label_reports_diagnostic() {
    let src = r#"
func bad_label(): void {
    while true {
        break 'nonexistent;
    }
}
"#;
    let program = arandu_parser::parse(src).expect("parse bad label");
    let res = resolve_for_test(0, &program);
    let tc = type_check(
        res,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics
            .iter()
            .any(|d| d.code == DiagCode::N011BreakContinueOutsideLoop),
        "expected N011BreakContinueOutsideLoop, got: {:?}",
        tc.diagnostics
    );
}

fn lower_valid_amir_for_test(src: &str) -> arandu_middle::amir::AmirProgram {
    let program = arandu_parser::parse(src).expect("parse");
    let res = resolve_for_test(0, &program);
    let mut tc = type_check(
        res,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics
            .iter()
            .all(|d| d.severity != arandu_middle::Severity::Error),
        "unexpected typecheck errors: {:?}",
        tc.diagnostics
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering");
    let amir = lower_to_amir(&tc, &hir, 8).expect("AMIR lowering");
    let issues = validate_amir_program(&amir, &tc.symbols, &tc.type_info.type_interner);
    assert!(
        issues.is_empty(),
        "expected valid AMIR, got issues: {issues:?}"
    );
    amir
}

#[test]
fn ergonomics_unqualified_option_result_ctors_lower_to_valid_amir() {
    lower_valid_amir_for_test(
        r#"
func maybe(flag: bool): Option<int> {
    if flag {
        return Some(7)
    }
    return None
}

func fallible(flag: bool): Result<int, str> {
    if flag {
        return Ok(42)
    }
    return Err("failed")
}

func check(): bool {
    let a = maybe(false)
    let is_none = a == None
    let _ = match fallible(true) {
        Ok(v) => v,
        Err(_) => 0,
    }
    return is_none
}
"#,
    );
}

#[test]
fn ergonomics_unit_enum_equality_and_wildcard_let_lower_to_valid_amir() {
    let amir = lower_valid_amir_for_test(
        r#"
enum Color {
    Red,
    Green,
    Blue,
}

func compare(a: Color, b: Color): bool {
    let _ = 1
    let _ = 2
    if a == b {
        return true
    }
    return a != Color.Blue
}
"#,
    );
    let has_discriminant = amir.funcs.iter().any(|f| {
        f.stmts.payloads.raw.iter().any(|s| {
            matches!(
                s,
                AmirStmt::Assign {
                    rhs: AmirRvalue::Discriminant { .. },
                    ..
                }
            )
        })
    });
    assert!(
        has_discriminant,
        "unit enum equality must lower to Discriminant tag comparison in AMIR"
    );
}

#[test]
fn ergonomics_diverging_arms_and_statement_match_lower_to_valid_amir() {
    lower_valid_amir_for_test(
        r#"
func extract_or_default(opt: Option<int>, flag: bool): int {
    let val = match opt {
        Some(v) => v,
        None => { return -1 }
    }
    let adjusted = if flag { val + 1 } else { return 0 }
    match opt {
        Some(v) => v + 1,
        None => {},
    }
    return adjusted
}
"#,
    );
}

#[test]
fn ergonomics_diverging_match_non_copy_binding_does_not_double_move() {
    lower_valid_amir_for_test(
        r#"
struct Boxed {
    handle: ptr[u8]
}

func make_boxed(ok: bool): Result<Boxed, int> {
    if ok {
        return Ok(Boxed { handle: nil })
    }
    return Err(1)
}

func unwrap_or_abort(ok: bool): Result<Boxed, int> {
    let val = match make_boxed(ok) {
        Ok(b) => b,
        Err(e) => { return Err(e) }
    }
    let val2 = if ok { val } else { return Err(2) }
    return Ok(val2)
}
"#,
    );
}

#[test]
fn onda2_optional_resource_lowering_emits_option_enum_and_drop() {
    let amir = lower_valid_amir_for_test(
        r#"
struct Guard {
    id: int
}

@Destructor
func Guard.destroy(own self): void {}

func make_opt(some: bool): Guard? {
    if some {
        return Guard { id: 7 }
    }
    return nil
}

func use_opt(some: bool): int {
    let g: Guard? = make_opt(some)
    if g is val {
        return val.id
    }
    return 0
}
"#,
    );
    let has_enum_construct = amir.funcs.iter().any(|f| {
        f.stmts.payloads.raw.iter().any(|s| {
            matches!(
                s,
                AmirStmt::Assign {
                    rhs: AmirRvalue::EnumConstruct { .. },
                    ..
                }
            )
        })
    });
    assert!(has_enum_construct, "T? must lower as Option enum in AMIR");
    let has_destructor_drop = amir.funcs.iter().any(|f| {
        f.stmts
            .payloads
            .raw
            .iter()
            .any(|s| matches!(s, AmirStmt::Destroy(_)))
    });
    assert!(
        has_destructor_drop,
        "Guard? (Option<Guard>) must participate in scope Destroy lowering"
    );
}

#[test]
fn onda5_nested_guarded_or_pattern_lowers_to_amir() {
    let amir = lower_valid_amir_for_test(
        r#"
enum Node { Left(int), Right(int) }

public func score(opt: Option<Node>): int {
    return match opt {
        Option.Some(Node.Left(v) | Node.Right(v)) if v > 0 => v
        Option.Some(_) | Option.None => 0
    }
}
"#,
    );
    assert!(
        amir.funcs.iter().any(|f| !f.blocks.is_empty()),
        "expected lowered score() function in AMIR"
    );
}

#[test]
fn cyclic_const_in_amir_lowering_returns_t044_without_overflow() {
    let source = "const A: int = B\nconst B: int = A\nfunc main(): int { return A }\n";
    let program = arandu_parser::parse(source).expect("parse");
    let res = arandu_resolve::resolve_for_test(0, &program);
    let mut tc = arandu_typeck::type_check(
        res,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T044ComptimeEvaluationFailed),
        "type_check should report T044 for cyclic consts: {:?}",
        tc.diagnostics
    );
    // Clear type_check diagnostics to also verify AMIR lowering's defense-in-depth guard.
    tc.diagnostics.clear();
    let hir = arandu_semantics::lower_to_hir(&mut tc, &program).expect("hir");
    let result = arandu_semantics::lower_to_amir(&tc, &hir, 8);
    match result {
        Err(diags) => assert!(
            diags
                .iter()
                .any(|d| d.code == DiagCode::T044ComptimeEvaluationFailed),
            "expected T044 error when lowering cyclic const to AMIR, got: {diags:?}"
        ),
        Ok(_) => panic!("expected T044 error when lowering cyclic const to AMIR"),
    }
}

#[test]
fn validate_amir_rejects_ossa_mem_eq_and_linear_violations() {
    use arandu_middle::types::{Primitive, TypeInterner};

    let interner = TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
    let ref_int_ty = interner.intern(ArType::Ref(int_ty));
    let tuple_ty = interner.intern(ArType::tuple(&[int_ty, int_ty], &interner));

    let mut stmts = AmirStmtTable::new();
    // 1. OSSA-MEM: deref borrow on local s0 that has is_memory=false and no initializing Store.
    stmts.push(AmirStmt::Assign {
        lhs: temp(0),
        rhs: AmirRvalue::Borrow(AmirPlace {
            local: local(0),
            projections: smallvec::smallvec![arandu_middle::amir::AmirProjection::Deref],
        }),
    });
    // 2. OSSA-EQ: raw Equal on aggregate tuple temp _1.
    stmts.push(AmirStmt::Assign {
        lhs: temp(2),
        rhs: AmirRvalue::Binary {
            op: arandu_middle::ops::BinaryOp::Equal,
            left: AmirOperand::Copy(temp(1)),
            right: AmirOperand::Copy(temp(1)),
        },
    });
    // 3. OSSA-LINEAR: non-Copy owning temp _3 moved twice in bb0.
    stmts.push(AmirStmt::Assign {
        lhs: temp(4),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(3))),
    });
    stmts.push(AmirStmt::Assign {
        lhs: temp(5),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(3))),
    });

    let blocks = vec![AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::new(0, 4),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    }];
    let mut bad_local = test_local(0, 1);
    bad_local.ty = ref_int_ty;
    bad_local.is_memory = false;

    let func = test_func(
        vec![bad_local],
        vec![
            AmirTemp {
                ty: ref_int_ty,
                ..test_temp(0)
            },
            AmirTemp {
                ty: tuple_ty,
                ..test_temp(1)
            },
            AmirTemp {
                ty: bool_ty,
                ..test_temp(2)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(3)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(4)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(5)
            },
        ],
        blocks,
        stmts,
    );

    let issues =
        arandu_middle::amir_validate::validate_amir_func(&func, &validation_symbols(), &interner);
    assert!(
        issues.iter().any(|d| d.code == DiagCode::ICEGEN002
            && d.message.contains("OSSA-MEM")
            && d.message.contains("is_memory=true")),
        "expected OSSA-MEM is_memory diagnostic, got: {issues:?}"
    );
    assert!(
        issues.iter().any(|d| d.code == DiagCode::ICEGEN002
            && d.message.contains("OSSA-MEM")
            && d.message.contains("without any initializing Store")),
        "expected OSSA-MEM uninitialized deref diagnostic, got: {issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|d| d.code == DiagCode::ICEGEN002 && d.message.contains("OSSA-EQ")),
        "expected OSSA-EQ diagnostic, got: {issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|d| d.code == DiagCode::ICEGEN002 && d.message.contains("OSSA-LINEAR")),
        "expected OSSA-LINEAR diagnostic, got: {issues:?}"
    );
}

#[test]
fn validate_amir_rejects_cross_block_and_loop_double_moves() {
    use arandu_middle::types::{Primitive, TypeInterner};

    let interner = TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
    let tuple_ty = interner.intern(ArType::tuple(&[int_ty, int_ty], &interner));

    let make_temps = || {
        vec![
            AmirTemp {
                ty: bool_ty,
                ..test_temp(0)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(1)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(2)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(3)
            },
        ]
    };

    // Case A: sequential cross-block double move (bb0 -> bb1).
    let mut seq_stmts = AmirStmtTable::new();
    seq_stmts.push(AmirStmt::Assign {
        lhs: temp(1),
        rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
    });
    seq_stmts.push(AmirStmt::Assign {
        lhs: temp(2),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(1))),
    });
    seq_stmts.push(AmirStmt::Assign {
        lhs: temp(3),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(1))),
    });
    let seq_func = test_func(
        vec![],
        make_temps(),
        vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::new(0, 2),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                statements: DenseRange::new(2, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ],
        seq_stmts,
    );
    let seq_issues = arandu_middle::amir_validate::validate_amir_func(
        &seq_func,
        &validation_symbols(),
        &interner,
    );
    assert!(
        seq_issues
            .iter()
            .any(|d| d.code == DiagCode::ICEGEN002 && d.message.contains("OSSA-LINEAR")),
        "expected cross-block OSSA-LINEAR diagnostic, got: {seq_issues:?}"
    );

    // Case B: loop backedge moving _1 again without redefining it.
    let mut loop_stmts = AmirStmtTable::new();
    loop_stmts.push(AmirStmt::Assign {
        lhs: temp(1),
        rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
    });
    loop_stmts.push(AmirStmt::Assign {
        lhs: temp(2),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(1))),
    });
    let loop_func = test_func(
        vec![],
        make_temps(),
        vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::new(0, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                statements: DenseRange::new(1, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Constant(AmirConstant::Bool(true)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ],
        loop_stmts,
    );
    let loop_issues = arandu_middle::amir_validate::validate_amir_func(
        &loop_func,
        &validation_symbols(),
        &interner,
    );
    assert!(
        loop_issues
            .iter()
            .any(|d| d.code == DiagCode::ICEGEN002 && d.message.contains("OSSA-LINEAR")),
        "expected loop-backedge OSSA-LINEAR diagnostic, got: {loop_issues:?}"
    );
}

#[test]
fn validate_amir_allows_loop_redefined_temp_and_disjoint_branch_moves() {
    use arandu_middle::types::{Primitive, TypeInterner};

    let interner = TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
    let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
    let tuple_ty = interner.intern(ArType::tuple(&[int_ty, int_ty], &interner));

    let make_temps = || {
        vec![
            AmirTemp {
                ty: bool_ty,
                ..test_temp(0)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(1)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(2)
            },
            AmirTemp {
                ty: tuple_ty,
                is_copy: false,
                ..test_temp(3)
            },
        ]
    };

    // Case A: loop body redefines _1 before moving it on each iteration.
    let mut loop_stmts = AmirStmtTable::new();
    loop_stmts.push(AmirStmt::Assign {
        lhs: temp(1),
        rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
    });
    loop_stmts.push(AmirStmt::Assign {
        lhs: temp(2),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(1))),
    });
    let loop_func = test_func(
        vec![],
        make_temps(),
        vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                statements: DenseRange::new(0, 2),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Constant(AmirConstant::Bool(true)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ],
        loop_stmts,
    );
    let loop_issues = arandu_middle::amir_validate::validate_amir_func(
        &loop_func,
        &validation_symbols(),
        &interner,
    );
    assert!(
        !loop_issues
            .iter()
            .any(|d| d.message.contains("OSSA-LINEAR")),
        "unexpected OSSA-LINEAR diagnostic for redefined loop temp: {loop_issues:?}"
    );

    // Case B: disjoint branches each move _1 once and join at bb3.
    let mut branch_stmts = AmirStmtTable::new();
    branch_stmts.push(AmirStmt::Assign {
        lhs: temp(1),
        rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Bool(true))),
    });
    branch_stmts.push(AmirStmt::Assign {
        lhs: temp(2),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(1))),
    });
    branch_stmts.push(AmirStmt::Assign {
        lhs: temp(3),
        rhs: AmirRvalue::Use(AmirOperand::Move(temp(1))),
    });
    let branch_func = test_func(
        vec![],
        make_temps(),
        vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                statements: DenseRange::new(0, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Constant(AmirConstant::Bool(true)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                statements: DenseRange::new(1, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                statements: DenseRange::new(2, 1),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                statements: DenseRange::empty(),
                params: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ],
        branch_stmts,
    );
    let branch_issues = arandu_middle::amir_validate::validate_amir_func(
        &branch_func,
        &validation_symbols(),
        &interner,
    );
    assert!(
        !branch_issues
            .iter()
            .any(|d| d.message.contains("OSSA-LINEAR")),
        "unexpected OSSA-LINEAR diagnostic for disjoint branch moves: {branch_issues:?}"
    );
}
