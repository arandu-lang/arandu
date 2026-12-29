#![allow(clippy::expect_used, clippy::unwrap_used)]
use arandu_parser::ast_pool::ExprKind;
use arandu_parser::{lower_syntax_to_program, parse_syntax_arc};
use std::sync::Arc;

fn shape(src: &str) -> String {
    let tree = parse_syntax_arc(Arc::from(src));
    let prog = lower_syntax_to_program(&tree, 0).expect("parse");
    let mut out = String::new();
    use arandu_parser::TopLevelDecl;
    for d in &prog.decls {
        if let TopLevelDecl::Func(f) = prog.pool.decl(*d) {
            for &sid in prog.pool.stmt_list(f.body.statements) {
                if let arandu_parser::Stmt::VarDecl { value, .. } = prog.pool.stmt(sid) {
                    out.push_str(&fmt_expr(&prog, *value));
                }
            }
        }
    }
    out
}

fn fmt_expr(prog: &arandu_parser::Program, e: arandu_parser::ast_pool::ExprId) -> String {
    match prog.pool.expr(e) {
        ExprKind::StructLiteral { fields, .. } => {
            format!(
                "StructLiteral(nfields={})",
                prog.pool.field_init_list(*fields).len()
            )
        }
        ExprKind::Call { callee, args } => {
            let trailing = prog
                .pool
                .expr_list(*args)
                .last()
                .is_some_and(|&arg| matches!(prog.pool.expr(arg), ExprKind::Lambda { .. }));
            format!("Call(trailing={trailing}, cal={})", fmt_expr(prog, *callee))
        }
        ExprKind::Field { base, field } => {
            format!("Field({}, .{})", fmt_expr(prog, *base), field)
        }
        ExprKind::Path { path } => format!("Path({:?})", path),
        other => format!("{:?}", other),
    }
}

#[test]
fn shapes() {
    let empty = shape("func main(): int {\n    let b = lib.Empty {}\n    return 1\n}");
    let fielded = shape("func main(): int {\n    let b = lib.Fielded { x: 1 }\n    return 1\n}");
    let local = shape("func main(): int {\n    let b = Empty {}\n    return 1\n}");
    assert_eq!(empty, "StructLiteral(nfields=0)");
    assert_eq!(fielded, "StructLiteral(nfields=1)");
    assert_eq!(local, "StructLiteral(nfields=0)");
}

#[test]
fn variant_sugar_shape() {
    let tree = parse_syntax_arc(Arc::from("func f(): Option<int> {\n    return .None\n}"));
    let prog = lower_syntax_to_program(&tree, 0).expect("parse");
    use arandu_parser::TopLevelDecl;
    let mut found = false;
    for d in &prog.decls {
        if let TopLevelDecl::Func(f) = prog.pool.decl(*d) {
            for &sid in prog.pool.stmt_list(f.body.statements) {
                if let arandu_parser::Stmt::Return { values, .. } = prog.pool.stmt(sid)
                    && let Some(&e) = values.first()
                {
                    assert!(
                        matches!(
                            prog.pool.expr(e),
                            ExprKind::VariantSugar { name, .. } if name == "None"
                        ),
                        "got {:?}",
                        prog.pool.expr(e)
                    );
                    found = true;
                }
            }
        }
    }
    assert!(found, "return .None not found");
}

#[test]
fn enum_variant_in_if_while_condition_does_not_steal_body_brace() {
    let sources = [
        // Empty block and single-ident block after Enum.Variant in `if ... else`
        "func f(a: Mode): int {\n    if a == Mode.Fast {} else {}\n    return 0\n}",
        "func f(a: Mode, x: int, y: int): int {\n    let v = if a == Mode.Fast { x } else { y }\n    return v\n}",
        "func f(a: Mode): int {\n    if a == Mode.Fast { return 1 } else { return 2 }\n}",
        // Single-ident block after bare uppercase const in `if`
        "func f(a: int, x: int, y: int): int {\n    let v = if a == LIMIT { x } else { y }\n    return v\n}",
        // `while` condition ending in Enum.Variant
        "func f(a: Mode): void {\n    while a == Mode.Fast {}\n}",
        // Delimited struct literals inside conditions / iterables must keep working
        "func f(): int {\n    let mut total = 0\n    comptime for entry in [Entry { value: 20 }] {\n        total = total + entry.value\n    }\n    return total\n}",
        "func f(a: Entry): int {\n    if a == (Entry { value: 20 }) { return 1 } else { return 0 }\n}",
        "func f(): int {\n    if check(Entry { value: 20 }) { return 1 } else { return 0 }\n}",
    ];
    for src in sources {
        let tree = parse_syntax_arc(Arc::from(src));
        lower_syntax_to_program(&tree, 0)
            .unwrap_or_else(|e| panic!("CST-first parse failed for:\n{src}\nerror: {e}"));
        arandu_parser::parse(src)
            .unwrap_or_else(|e| panic!("RD parse failed for:\n{src}\nerror: {e}"));
    }
}

#[test]
fn comparison_with_lt_and_gt_does_not_misparse_as_generic_args() {
    let sources = [
        "func f(d: usize): int {\n    if d < (1 as usize) || d > (9 as usize) { return 1 } else { return 0 }\n}",
        "func f(a: int, b: int, c: int, d: int): int {\n    if a < b || c > (d) { return 1 } else { return 0 }\n}",
        "func f(x: int, y: int, z: int): int {\n    if x < (y + 1) && z > (0) { return 1 } else { return 0 }\n}",
        "func f(): int {\n    let v = Vec.new<u8>()\n    let g = make<int>\n    return 0\n}",
    ];
    for src in sources {
        let tree = parse_syntax_arc(Arc::from(src));
        lower_syntax_to_program(&tree, 0)
            .unwrap_or_else(|e| panic!("CST-first parse failed for:\n{src}\nerror: {e}"));
        arandu_parser::parse(src)
            .unwrap_or_else(|e| panic!("RD parse failed for:\n{src}\nerror: {e}"));
    }
}

#[test]
fn newline_does_not_continue_call_index_or_prefix_operator() {
    use arandu_parser::{Stmt, TopLevelDecl, UnaryOp};

    // 1. Seed 54 pattern: `let dead = 1\n-73` inside an `else` expression block
    //    must parse as TWO statements (`VarDecl` + `Expr(Unary(Neg, 73))`).
    let cases = [
        (
            "func main(): int {\n    let x = if true { 1 } else {\n        let dead: int = 1\n        -73\n    }\n    return x\n}",
            "minus",
        ),
        (
            "func main(): int {\n    let x = if true { 1 } else {\n        let dead: int = 1\n        (0)\n    }\n    return x\n}",
            "lparen",
        ),
        (
            "func main(): int {\n    let a = [1, 2]\n    let x = if true { a } else {\n        let dead: int = 1\n        [3, 4]\n    }\n    return 0\n}",
            "lbracket",
        ),
    ];
    for (src, label) in cases {
        let tree = parse_syntax_arc(Arc::from(src));
        let cst = lower_syntax_to_program(&tree, 0)
            .unwrap_or_else(|e| panic!("CST-first failed ({label}):\n{src}\nerror: {e}"));
        let rd = arandu_parser::parse(src)
            .unwrap_or_else(|e| panic!("RD failed ({label}):\n{src}\nerror: {e}"));
        for (name, prog) in [("cst", &cst), ("rd", &rd)] {
            let func = prog
                .decls
                .iter()
                .find_map(|d| match prog.pool.decl(*d) {
                    TopLevelDecl::Func(f) => Some(f),
                    _ => None,
                })
                .unwrap();
            let stmt_idx = if label == "lbracket" { 1 } else { 0 };
            let target_stmt = prog.pool.stmt_list(func.body.statements)[stmt_idx];
            let Stmt::VarDecl { value, .. } = prog.pool.stmt(target_stmt) else {
                panic!("{name}/{label}: expected VarDecl");
            };
            let ExprKind::If { else_block, .. } = prog.pool.expr(*value) else {
                panic!("{name}/{label}: expected If");
            };
            let stmts = prog.pool.stmt_list(prog.pool.block(*else_block).statements);
            assert_eq!(stmts.len(), 2, "{name}/{label}: expected 2 stmts in else");
            let Stmt::Expr { expr, .. } = prog.pool.stmt(stmts[1]) else {
                panic!("{name}/{label}: expected trailing Expr stmt");
            };
            match label {
                "minus" => assert!(matches!(
                    prog.pool.expr(*expr),
                    ExprKind::Unary {
                        op: UnaryOp::Neg,
                        ..
                    }
                )),
                "lparen" => assert!(matches!(prog.pool.expr(*expr), ExprKind::Group { .. })),
                "lbracket" => assert!(matches!(prog.pool.expr(*expr), ExprKind::Array { .. })),
                _ => unreachable!(),
            }
        }
    }

    // 2. Trailing operators, member chaining, and expressions inside `(...)`
    //    or `[...]` must still continue across newlines.
    let valid_continuations = [
        "func f(a: int, b: int): int {\n    let x = a -\n        b\n    return x\n}",
        "func f(a: int, b: int): int {\n    let x = a *\n        b\n    return x\n}",
        "func f(a: int, b: int): int {\n    let x = a &\n        b\n    return x\n}",
        "func f(a: int, b: int): int {\n    let x = (\n        a\n        - b\n    )\n    return x\n}",
        "func f(a: int, b: int): int {\n    let x = add(\n        a\n        - b,\n        1\n    )\n    return x\n}",
        "func f(a: int, b: int): int {\n    let xs = [\n        a\n        - b\n    ]\n    return xs[0]\n}",
        "func f(a: int, b: int): int {\n    return a\n        .foo()\n        .bar()\n}",
    ];
    for src in valid_continuations {
        let tree = parse_syntax_arc(Arc::from(src));
        lower_syntax_to_program(&tree, 0)
            .unwrap_or_else(|e| panic!("CST-first continuation failed:\n{src}\nerror: {e}"));
        arandu_parser::parse(src)
            .unwrap_or_else(|e| panic!("RD continuation failed:\n{src}\nerror: {e}"));
    }

    // A `{ ... }` block nested inside `(...)` restores normal statement ASI.
    let nested_block = "func f(): int {\n    return wrap(if true {\n        let y: int = 1\n        -2\n    } else { 0 })\n}";
    let tree = parse_syntax_arc(Arc::from(nested_block));
    let cst = lower_syntax_to_program(&tree, 0).expect("CST-first nested block");
    let rd = arandu_parser::parse(nested_block).expect("RD nested block");
    for (name, prog) in [("cst", &cst), ("rd", &rd)] {
        let func = prog
            .decls
            .iter()
            .find_map(|d| match prog.pool.decl(*d) {
                TopLevelDecl::Func(f) => Some(f),
                _ => None,
            })
            .unwrap();
        let ret_stmt = prog.pool.stmt_list(func.body.statements)[0];
        let Stmt::Return { values, .. } = prog.pool.stmt(ret_stmt) else {
            panic!("{name}: expected Return");
        };
        let ExprKind::Call { args, .. } = prog.pool.expr(values[0]) else {
            panic!("{name}: expected Call");
        };
        let ExprKind::If { then_block, .. } = prog.pool.expr(prog.pool.expr_list(*args)[0]) else {
            panic!("{name}: expected If arg");
        };
        assert_eq!(
            prog.pool
                .stmt_list(prog.pool.block(*then_block).statements)
                .len(),
            2,
            "{name}: expected nested block inside parens to keep ASI (2 stmts)"
        );
    }

    // 3. Even inside `(...)`, a newline before `(` must not silently call the
    //    previous argument (missing comma error instead of calling `a(b)`).
    let rejected_inside_parens =
        "func f(a: int, b: int): int {\n    return add(\n        a\n        (b)\n    )\n}";
    let tree = parse_syntax_arc(Arc::from(rejected_inside_parens));
    assert!(
        lower_syntax_to_program(&tree, 0).is_err(),
        "CST-first should reject `add(a\\n(b))`"
    );
    assert!(
        arandu_parser::parse(rejected_inside_parens).is_err(),
        "RD should reject `add(a\\n(b))`"
    );
}

#[test]
fn ghost_statements_and_contextual_fallback_have_cst_rd_parity() {
    let src = r#"
@Spec
func helper(x: int): bool {
    return x >= 0
}

func f(x: int): int
    requires x >= 0
    ensures result >= x
{
    ghost let snapshot = x
    ghost {
        let checked = helper(snapshot)
    }
    let ghost = 1
    let y = ghost + x
    ghost_fn(y)
    return y
}
"#;
    let tree = parse_syntax_arc(Arc::from(src));
    let cst_prog = lower_syntax_to_program(&tree, 0).expect("CST-first parse");
    let rd_prog = arandu_parser::parse(src).expect("RD parse");
    assert_eq!(cst_prog.dump(src), rd_prog.dump(src));

    use arandu_parser::{Stmt, TopLevelDecl};
    let func = rd_prog
        .decls
        .iter()
        .find_map(|d| match rd_prog.pool.decl(*d) {
            TopLevelDecl::Func(f)
                if matches!(&f.name, arandu_parser::FuncName::Free { name, .. } if name == "f") =>
            {
                Some(f)
            }
            _ => None,
        })
        .expect("func f");
    let stmts: Vec<_> = rd_prog
        .pool
        .stmt_list(func.body.statements)
        .iter()
        .map(|&sid| rd_prog.pool.stmt(sid))
        .collect();
    assert!(matches!(stmts[0], Stmt::VarDecl { is_ghost: true, .. }));
    assert!(matches!(stmts[1], Stmt::Ghost { .. }));
    assert!(matches!(
        stmts[2],
        Stmt::VarDecl {
            is_ghost: false,
            ..
        }
    ));
}
