#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use arandu_middle::SymbolTable;
use arandu_middle::hir::*;
use arandu_resolve::resolve_for_test;
use arandu_semantics::lower_to_hir;
use arandu_semantics::passes::type_checker::types::{Primitive, TypeInterner};
use arandu_typeck::type_check;

fn lower(src: &str) -> (HirProgram, SymbolTable) {
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics.is_empty(),
        "type check errors: {:?}",
        tc.diagnostics
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    hir.validate_invariants(&hir.pool, &tc.symbols)
        .expect("HIR invariant validation failed");
    (hir, std::sync::Arc::unwrap_or_clone(tc.symbols))
}

fn int_ty() -> arandu_middle::types::TypeId {
    TypeInterner::preinterned_primitive(Primitive::Int)
}

#[test]
fn pattern_presentation_uses_names_and_only_explicitly_requested_spans() {
    let source = "enum State { Empty, Value(int) }\nfunc main(): int { let state = State.Value(7); return match state {\nState.Empty => 0\nState.Value(value) => value\n} }\n";
    let render = |source: &str, show_spans| {
        let program = arandu_parser::parse(source).expect("parse");
        let resolution = resolve_for_test(0, &program);
        let mut tc = type_check(
            resolution,
            &program,
            arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
        );
        assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
        let hir = lower_to_hir(&mut tc, &program).expect("HIR");
        hir.pretty_print(&HirPrettyCtx {
            pool: &hir.pool,
            symbols: &tc.symbols,
            show_spans,
            type_interner: Some(&tc.type_info.type_interner),
        })
    };
    let presentation = render(source, false);
    assert!(presentation.contains("Arm(State.Value(value))"));
    assert!(!presentation.contains("SymbolId"));
    assert!(!presentation.contains("Span {"));
    assert_eq!(presentation, render(&format!("\n\n{source}"), false));
    assert!(render(source, true).contains(" @ Span {"));
}

#[test]
fn only_the_canonical_no_fallback_sets_the_hir_flag() {
    for (annotation, enabled) in [
        ("NoFallback", true),
        ("no_fallback", false),
        ("no_generational_fallback", false),
    ] {
        let source = format!("@{annotation}\nfunc critical() {{}}\n");
        let (hir, _) = lower(&source);
        let HirDecl::Func(function) = hir.pool.decl(hir.decls[0]) else {
            panic!("expected function HIR");
        };
        assert_eq!(
            function.no_fallback, enabled,
            "@{annotation} was removed in 0.2.0 unless canonical"
        );
    }
}

#[test]
fn destructor_annotation_records_an_explicit_type_contract() {
    let program = arandu_parser::parse(
        r#"
struct Resource { handle: ptr[u8] }

@Destructor
func Resource.close(own self): void {}
"#,
    )
    .expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    lower_to_hir(&mut tc, &program).expect("HIR lowering");
    assert_eq!(tc.type_info.destructors.len(), 1);
    let (&type_symbol, &destructor) = tc.type_info.destructors.iter().next().unwrap();
    assert_eq!(tc.symbols.get(type_symbol).name, "Resource");
    assert!(tc.symbols.get(destructor).name.contains("close"));
}

#[test]
fn destructor_requires_a_consuming_receiver() {
    let program = arandu_parser::parse(
        r#"
struct Resource { handle: ptr[u8] }

@Destructor
func Resource.close(mut self): void {}
"#,
    )
    .expect("parse");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let errors = lower_to_hir(&mut tc, &program).expect_err("invalid destructor");
    assert_eq!(
        errors[0].code,
        arandu_middle::DiagCode::T035InvalidDestructor
    );
}

#[test]
fn lowers_io_println_call() {
    lower(
        r#"
import io

func main() {
    io.println("done")
    io.eprint("error")
}
"#,
    );
}

#[test]
fn lowers_err_new_in_result_err() {
    lower(
        r#"
import err

func main(): Result<void, Err> {
    return Result.Err(err.new("boom"))
}
"#,
    );
}

#[test]
fn resolves_prelude_namespace_symbols() {
    let program = arandu_parser::parse(
        r#"
import err

func main() {
    _ = err.new("x")
}
"#,
    )
    .expect("parse");
    let resolution = resolve_for_test(0, &program);
    let tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    let scope = tc.symbols.global_scope();
    assert!(
        tc.symbols.lookup_module(scope, "err").is_some(),
        "expected imported module `err`"
    );
    assert!(
        tc.symbols.lookup_module_member("io", "println").is_some(),
        "expected prelude member `io.println`"
    );
    assert!(
        tc.symbols.lookup_module_member("io", "eprint").is_some(),
        "expected prelude member `io.eprint`"
    );
    assert!(
        tc.symbols.lookup_module_member("err", "new").is_some(),
        "expected prelude member `err.new`"
    );
}

#[test]
fn lowers_imported_namespace_calls() {
    lower(
        r#"
import err
import io

func main() {
    err.new("boom")
    io.println("ok")
}
"#,
    );
}

// ── Struct lowering ─────────────────────────────────────────────────

#[test]
fn lowers_struct_fields_with_types() {
    let (hir, symbols) = lower(
        "struct Point {
            x: int
            y: int
        }",
    );
    assert_eq!(hir.decls.len(), 1);
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Struct(s) => {
            assert_eq!(symbol_name(&symbols, s.symbol), "Point");
            let fields = hir.pool.struct_fields_list(s.fields);
            assert_eq!(fields.len(), 2);
            assert_eq!(symbol_name(&symbols, fields[0].symbol), "x");
            assert_eq!(fields[0].ty, int_ty());
            assert_eq!(symbol_name(&symbols, fields[1].symbol), "y");
        }
        other => panic!("expected Struct, got {other:?}"),
    }
}

// ── Function lowering ───────────────────────────────────────────────

#[test]
fn lowers_function_with_params_and_return_type() {
    let (hir, symbols) = lower(
        "func add(x: int, y: int): int {
            return x + y
        }",
    );
    assert_eq!(hir.decls.len(), 1);
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            assert_eq!(symbol_name(&symbols, f.symbol), "add");
            let params = hir.pool.params_list(f.params);
            assert_eq!(params.len(), 2);
            assert_eq!(symbol_name(&symbols, params[0].symbol), "x");
            assert_eq!(symbol_name(&symbols, params[1].symbol), "y");
            // return_type is the interned return TypeId from Func(params, ret)
            assert_eq!(
                f.return_type,
                int_ty(),
                "expected int return type, got {:?}",
                f.return_type
            );
            assert!(f.body.is_some());
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            assert!(!statements.is_empty());
            match &hir.pool.stmt(statements[0]).kind {
                HirStmtKind::Return { values } => {
                    let exprs = hir.pool.expr_list(*values);
                    assert_eq!(exprs.len(), 1);
                    assert!(matches!(
                        hir.pool.expr(exprs[0]).kind,
                        HirExprKind::Binary { .. }
                    ));
                }
                other => panic!("expected Return, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Variable declarations ───────────────────────────────────────────

#[test]
fn lowers_var_decl_with_type_annotation() {
    let (hir, symbols) = lower(
        "func main() {
            let x: int = 42
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[0]).kind {
                HirStmtKind::VarDecl {
                    bindings, value, ..
                } => {
                    let bindings_slice = hir.pool.bindings_list(*bindings);
                    assert_eq!(bindings_slice.len(), 1);
                    assert_eq!(symbol_name(&symbols, bindings_slice[0].symbol), "x");
                    assert!(
                        bindings_slice[0].ty
                            != arandu_middle::types::TypeInterner::preinterned_error_id(),
                        "expected resolved type, got Error"
                    );
                    match &hir.pool.expr(*value).kind {
                        HirExprKind::Int(v) => assert_eq!(v, "42"),
                        other => panic!("expected Int, got {other:?}"),
                    }
                }
                other => panic!("expected VarDecl, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Expressions carry types ─────────────────────────────────────────

#[test]
fn expr_nodes_carry_resolved_types() {
    let (hir, _symbols) = lower(
        "func main() {
            let x: int = 10
            let y: int = x + 5
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[1]).kind {
                HirStmtKind::VarDecl { value, .. } => {
                    assert!(
                        hir.pool.expr(*value).ty
                            != arandu_middle::types::TypeInterner::preinterned_error_id(),
                        "binary expr should have a resolved type"
                    );
                }
                other => panic!("expected VarDecl, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Path expressions resolve to symbols ─────────────────────────────

#[test]
fn path_expr_resolves_symbol() {
    let (hir, _symbols) = lower(
        "func main() {
            let x: int = 10
            let y: int = x
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[1]).kind {
                HirStmtKind::VarDecl { value, .. } => match &hir.pool.expr(*value).kind {
                    HirExprKind::Path { symbol } => {
                        assert!(symbol.local_id.0 != 0, "symbol should be resolved");
                    }
                    other => panic!("expected Path, got {other:?}"),
                },
                other => panic!("expected VarDecl, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Call expressions ────────────────────────────────────────────────

#[test]
fn lowers_call_expression() {
    let (hir, _symbols) = lower(
        "func add(x: int, y: int): int {
            return x + y
        }
        func main() {
            let result: int = add(1, 2)
        }",
    );
    match hir.pool.decl(hir.decls[1]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[0]).kind {
                HirStmtKind::VarDecl { value, .. } => match &hir.pool.expr(*value).kind {
                    HirExprKind::Call { callee, args, .. } => {
                        assert!(matches!(
                            hir.pool.expr(*callee).kind,
                            HirExprKind::Path { .. }
                        ));
                        let args_slice = hir.pool.expr_list(*args);
                        assert_eq!(args_slice.len(), 2);
                    }
                    other => panic!("expected Call, got {other:?}"),
                },
                other => panic!("expected VarDecl, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

#[test]
fn lowers_call_with_trailing_block() {
    // `foo(1) { 2 }` is `foo(1, () => { 2 })`: the block is the last argument.
    let (hir, _symbols) = lower(
        "func foo(a: int, f: () -> int): int {
            return a + f()
        }
        func main() {
            let result: int = foo(1) {
                2
            }
        }",
    );
    let main_func = hir
        .decls
        .iter()
        .find_map(|&d| match hir.pool.decl(d) {
            HirDecl::Func(f) if symbol_name(&_symbols, f.symbol) == "main" => Some(f),
            _ => None,
        })
        .expect("main function not found");
    let body = hir.pool.block(main_func.body.unwrap());
    let statements = hir.pool.stmt_list(body.statements);
    match &hir.pool.stmt(statements[0]).kind {
        HirStmtKind::VarDecl { value, .. } => match &hir.pool.expr(*value).kind {
            HirExprKind::Call { args, .. } => {
                assert_eq!(hir.pool.expr_list(*args).len(), 2);
            }
            other => panic!("expected Call, got {other:?}"),
        },
        other => panic!("expected VarDecl, got {other:?}"),
    }
}

// ── Enum lowering ───────────────────────────────────────────────────

#[test]
fn lowers_enum_with_variants() {
    let (hir, symbols) = lower(
        "enum Color {
            Red
            Green
            Blue
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Enum(e) => {
            assert_eq!(symbol_name(&symbols, e.symbol), "Color");
            let variants = hir.pool.enum_variants_list(e.variants);
            assert_eq!(variants.len(), 3);
            assert_eq!(symbol_name(&symbols, variants[0].symbol), "Color.Red");
            assert_eq!(symbol_name(&symbols, variants[1].symbol), "Color.Green");
            assert_eq!(symbol_name(&symbols, variants[2].symbol), "Color.Blue");
            assert!(variants[0].payload.is_none());
        }
        other => panic!("expected Enum, got {other:?}"),
    }
}

// ── If statement lowering ───────────────────────────────────────────

#[test]
fn lowers_if_stmt() {
    let (hir, _symbols) = lower(
        "func main() {
            let x: int = 10
            if x > 5 {
                let y: int = 1
            } else {
                let y: int = 2
            }
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[1]).kind {
                HirStmtKind::If {
                    condition,
                    then_block,
                    else_block,
                } => {
                    assert!(matches!(condition, HirCondition::Expr(_)));
                    assert!(
                        !hir.pool
                            .stmt_list(hir.pool.block(*then_block).statements)
                            .is_empty()
                    );
                    assert!(else_block.is_some());
                }
                other => panic!("expected If, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Group expressions are transparent ───────────────────────────────

#[test]
fn group_expressions_unwrap() {
    let (hir, _symbols) = lower(
        "func main() {
            let x: int = (42)
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[0]).kind {
                HirStmtKind::VarDecl { value, .. } => {
                    assert!(
                        matches!(hir.pool.expr(*value).kind, HirExprKind::Int(_)),
                        "expected Int after group unwrap, got {:?}",
                        hir.pool.expr(*value).kind
                    );
                }
                other => panic!("expected VarDecl, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Const lowering ──────────────────────────────────────────────────

#[test]
fn lowers_const_declaration() {
    let (hir, symbols) = lower("const MAX int = 100");
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Const(c) => {
            assert_eq!(symbol_name(&symbols, c.symbol), "MAX");
            // const type comes from synth_expr, which gives IntLiteral for unadorned int
            assert!(
                c.ty != arandu_middle::types::TypeInterner::preinterned_error_id(),
                "const type should be resolved, got {:?}",
                c.ty
            );
            assert!(matches!(hir.pool.expr(c.value).kind, HirExprKind::Int(_)));
        }
        other => panic!("expected Const, got {other:?}"),
    }
}

// ── Struct literal lowering ─────────────────────────────────────────

#[test]
fn lowers_struct_literal() {
    let (hir, _symbols) = lower(
        "struct Point {
            x: int
            y: int
        }
        func main() {
            let p: Point = Point { x: 1, y: 2 }
        }",
    );
    match hir.pool.decl(hir.decls[1]) {
        HirDecl::Func(f) => {
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[0]).kind {
                HirStmtKind::VarDecl { value, .. } => match &hir.pool.expr(*value).kind {
                    HirExprKind::StructLiteral {
                        struct_symbol,
                        fields,
                    } => {
                        assert!(
                            struct_symbol.local_id.0 != 0,
                            "struct symbol should be resolved"
                        );
                        let fields_slice = hir.pool.field_inits_list(*fields);
                        assert_eq!(fields_slice.len(), 2);
                        assert_eq!(fields_slice[0].name, "x");
                        assert_eq!(fields_slice[1].name, "y");
                    }
                    other => panic!("expected StructLiteral, got {other:?}"),
                },
                other => panic!("expected VarDecl, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Symbol consistency ──────────────────────────────────────────────

#[test]
fn func_param_symbols_match_usage() {
    let (hir, _symbols) = lower(
        "func identity(x: int): int {
            return x
        }",
    );
    match hir.pool.decl(hir.decls[0]) {
        HirDecl::Func(f) => {
            let params = hir.pool.params_list(f.params);
            let param_symbol = params[0].symbol;
            let body = hir.pool.block(f.body.unwrap());
            let statements = hir.pool.stmt_list(body.statements);
            match &hir.pool.stmt(statements[0]).kind {
                HirStmtKind::Return { values } => {
                    let exprs = hir.pool.expr_list(*values);
                    match &hir.pool.expr(exprs[0]).kind {
                        HirExprKind::Path { symbol } => {
                            assert_eq!(
                                *symbol, param_symbol,
                                "usage symbol should match param definition"
                            );
                        }
                        other => panic!("expected Path, got {other:?}"),
                    }
                }
                other => panic!("expected Return, got {other:?}"),
            }
        }
        other => panic!("expected Func, got {other:?}"),
    }
}

// ── Golden Tests ───────────────────────────────────────────────────

#[test]
fn test_hir_golden_files() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let root_dir = std::path::Path::new(&manifest_dir)
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let fixtures_dir = root_dir.join("tests").join("hir");

    if !fixtures_dir.exists() {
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
        // Golden spans use LF byte offsets on every platform, including
        // pre-existing Windows worktrees whose fixtures may still be CRLF.
        let src = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\r\n", "\n");

        let program = arandu_parser::parse(&src).unwrap_or_else(|err| {
            panic!("failed to parse {name}: {err:?}");
        });
        let resolution = resolve_for_test(0, &program);
        let mut tc = type_check(
            resolution,
            &program,
            arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
        );
        assert!(
            tc.diagnostics.is_empty(),
            "type check failed for {}: {:?}",
            name,
            tc.diagnostics
        );
        let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
        hir.validate_invariants(&hir.pool, &tc.symbols)
            .expect("HIR invariant validation failed");
        let ctx = HirPrettyCtx {
            pool: &hir.pool,
            symbols: &tc.symbols,
            show_spans: false,
            type_interner: Some(&tc.type_info.type_interner),
        };
        let pretty = hir.pretty_print(&ctx);

        arandu_test_support::assert_golden_text("hir", name, "hir", &pretty);
    }
}

#[test]
fn test_type_aliases() {
    lower(
        r#"
        struct Box {
            val: int
        }
        type MyBox = Box
        type NestedBox = MyBox

        func takes_box(b: Box): int {
            return b.val
        }

        func main(): int {
            let x: MyBox = Box { val: 42 }
            let y: NestedBox = x
            return takes_box(y)
        }
        "#,
    );
}

#[test]
fn test_cyclic_type_alias_safety() {
    let src = r#"
        type X = Y
        type Y = X
        func main() {}
    "#;
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    // Since X = Y = X is cyclic, it should result in a compiler error or poison, but not crash!
    assert!(!tc.diagnostics.is_empty() || tc.type_info.expr_types.iter().all(|s| s.is_none()));
}

fn lower_export_result(
    src: &str,
) -> Result<arandu_typeck::TypeCheckResult, Vec<arandu_middle::Diagnostic>> {
    let program = arandu_parser::parse(src).expect("parse failed");
    let resolution = resolve_for_test(0, &program);
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    lower_to_hir(&mut tc, &program).map(|_| tc)
}

fn symbol_named<'a>(
    tc: &'a arandu_typeck::TypeCheckResult,
    name: &str,
) -> &'a arandu_middle::Symbol {
    tc.symbols
        .iter()
        .find(|symbol| symbol.name == name)
        .unwrap_or_else(|| panic!("symbol {name} not found"))
}

#[test]
fn export_uses_flat_c_symbols_regardless_of_module() {
    let tc = lower_export_result(
        r#"
module hitbox.core.socd

@Export
func apply_socd(raw: u32): u32 { return raw }

@Export("arandu_core_process_inputs")
func process_inputs(raw: u32): u32 { return raw }
"#,
    )
    .expect("valid export");

    assert_eq!(
        tc.symbols.host_func_name(symbol_named(&tc, "apply_socd")),
        "apply_socd"
    );
    assert_eq!(
        tc.symbols
            .host_func_name(symbol_named(&tc, "process_inputs")),
        "arandu_core_process_inputs"
    );
}

#[test]
fn export_rejects_types_without_a_stable_c_representation() {
    for signature in [
        "func f(value: char): u32 { return 0 }",
        "func f(value: [4]u32): u32 { return 0 }",
        "func f(value: ptr[[]u32]): u32 { return 0 }",
        "func f(value: Result<u32, u32>): u32 { return 0 }",
        "func f(value: Option<u32>): u32 { return 0 }",
        "func f(value: []str): u32 { return 0 }",
    ] {
        let errors = lower_export_result(&format!("@Export\n{signature}\n"))
            .expect_err("must reject non-C signature");
        assert_eq!(
            errors[0].code,
            arandu_middle::DiagCode::T049InvalidFfiExport,
            "{signature}"
        );
    }
}

#[test]
fn extern_c_rejects_types_without_a_stable_c_representation() {
    for signature in [
        "func f(value: char): u32",
        "func f(value: [4]u32): u32",
        "func f(value: Option<u32>): u32",
        "func f(value: (u32) -> u32): u32",
        "func f(value: u32): Result<u32, u32>",
    ] {
        let errors = lower_export_result(&format!("extern \"C\" {{\n    {signature}\n}}\n"))
            .expect_err("must reject non-C signature");
        assert_eq!(
            errors[0].code,
            arandu_middle::DiagCode::T049InvalidFfiExport,
            "{signature}"
        );
        assert!(errors[0].message.contains("to C"), "{}", errors[0].message);
    }
}

#[test]
fn extern_c_accepts_scalars_pointers_str_and_varargs() {
    lower_export_result(
        r#"
struct Opaque { value: int }

extern "C" {
    func scalar(a: i32, b: f64, c: bool, d: usize): u64
    func pointers(p: ptr[u8], o: mut ref Opaque, r: ref u32): void
    func text(s: str, bytes: []u8): str
    func printf(format: ptr[u8], args: i32...): i32
    func erased(unit: void, value: ptr[int]): i32
}
"#,
    )
    .expect("scalars, pointers, str, slices and varargs cross the C boundary");
}

#[test]
fn export_accepts_fixed_width_aliases_str_and_array_fields() {
    let tc = lower_export_result(
        r#"
@Repr("C")
struct Packet {
    tag: int
    size: usize
    name: str
    payload: [8]u8
}

@Export
func handle(packet: Packet, text: str): int { return 0 }

@Export
func lend(value: ref u32): void {
    return
}
"#,
    )
    .expect("fixed-width aliases, str and array fields are part of the C contract");
    assert_eq!(
        tc.symbols.host_func_name(symbol_named(&tc, "handle")),
        "handle"
    );
}

#[test]
fn export_rejects_async_generic_and_colliding_symbols() {
    for source in [
        "@Export\nasync func f(): u32 { return 0 }\n",
        "@Export\nfunc f<T>(value: T): T { return value }\n",
        "@Export(\"same\")\nfunc a(): u32 { return 1 }\n@Export(\"same\")\nfunc b(): u32 { return 2 }\n",
    ] {
        let errors = lower_export_result(source).expect_err("must reject invalid export shape");
        assert_eq!(
            errors[0].code,
            arandu_middle::DiagCode::T049InvalidFfiExport
        );
    }
}

#[test]
fn export_accepts_repr_c_structs_and_synchronous_slices() {
    let tc = lower_export_result(
        r#"
@Repr("C")
struct Frame {
    id: u32
    weight: f32
}

@Export
func frame_id(frame: Frame): u32 { return frame.id }

@Export
func checksum(data: []u8): u32 {
    let mut total: u32 = 0
    return total
}

@Export
func frame_view(frame: ptr[Frame], out: mut []u32): void {
    return
}
"#,
    )
    .expect("C-compatible aggregates must be exportable");
    assert_eq!(
        tc.symbols.host_func_name(symbol_named(&tc, "frame_id")),
        "frame_id"
    );
    assert_eq!(
        tc.symbols.host_func_name(symbol_named(&tc, "checksum")),
        "checksum"
    );
}

#[test]
fn export_accepts_an_owning_destructor_as_an_opaque_handle_release() {
    let tc = lower_export_result(
        r#"
struct Buffer {
    data: ptr[u8]
    len: usize
}

@Destructor
@Export("buffer_release")
func Buffer.close(own self): void {
    return
}

"#,
    )
    .expect("a @Destructor is the one method with a written-down C receiver");
    assert_eq!(
        tc.symbols.host_func_name(symbol_named(&tc, "Buffer.close")),
        "buffer_release"
    );
}

#[test]
fn export_rejects_methods_that_are_not_destructors() {
    let diagnostics = lower_export_result(
        r#"
struct Frame {
    id: u32
}

@Export
func Frame.id_copy(self: ref Frame): u32 {
    return self.id
}
"#,
    )
    .expect_err("a borrowed method has no C receiver convention");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("@Destructor")),
        "{diagnostics:?}"
    );
}

#[test]
fn export_rejects_repr_c_structs_with_non_c_fields() {
    for source in [
        r#"
struct Plain {
    a: u32
}

@Export
func f(value: Plain): u32 { return 0 }
"#,
        r#"
struct Inner {
    a: u32
}

@Repr("C")
struct Outer {
    inner: Inner
}

@Export
func f(value: Outer): u32 { return 0 }
"#,
        r#"
@Repr("C")
struct Empty {}

@Export
func f(value: Empty): u32 { return 0 }
"#,
    ] {
        let errors = lower_export_result(source).expect_err("nested non-C field");
        assert_eq!(
            errors[0].code,
            arandu_middle::DiagCode::T049InvalidFfiExport
        );
    }
}

#[test]
fn export_accepts_fixed_width_pointers_and_unit() {
    let tc = lower_export_result(
        r#"
struct Frame { id: u32 }

@Export
func reset(frame: ptr[Frame], flags: u64, gain: f32, active: bool): void {}
"#,
    )
    .expect("valid export");
    assert_eq!(
        tc.symbols.host_func_name(symbol_named(&tc, "reset")),
        "reset"
    );
}
