use crate::ParseErrorCode;
use crate::{parse, parse_recovering, parse_to_string};

#[test]
fn array_repetition_retains_one_initializer_in_both_parser_paths() {
    for source in [
        "func main(): void { let table = [false; 256] }",
        "func flags<comptime N: uint>(): [N]bool { return [false; N] }",
        "func main(): void { let table = [false; comptime (128 + 128)] }",
        "func main(): void { let table = comptime [false; 256] }",
        "func main(): void { let table = [[false; 2]; 3] }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
        assert_eq!(direct, canonical, "{source}");
        assert!(
            canonical
                .pool
                .exprs
                .iter()
                .any(|kind| matches!(kind, crate::ExprKind::ArrayRepeat { .. }))
        );
        assert!(
            canonical.pool.exprs.len() < 12,
            "repetition must not expand AST"
        );
    }
    for source in [
        "func main(): void { let x = [false;] }",
        "func main(): void { let x = [false; 2, 3] }",
        "func main(): void { let x = [; 2] }",
    ] {
        assert!(parse(source).is_err(), "{source}");
    }
}

#[test]
fn static_for_shares_the_canonical_ast_without_changing_runtime_for() {
    for source in [
        "func main(): void { comptime for i in 0..4 {} }",
        "func main(): void { for i in 0..4 {} }",
        "func main(): void { comptime for let i = 0; i < 4; i += 1 {} }",
    ] {
        let direct = parse(source).expect("RD parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST AST");
        assert_eq!(direct, canonical);
        assert!(canonical.pool.stmts.iter().any(|s| matches!(s, crate::Stmt::For { is_comptime, .. } if *is_comptime == source.contains("comptime"))));
    }
}

#[test]
fn layout_expressions_share_canonical_cst_ast_and_are_not_attributes() {
    for source in [
        "func main(): usize { return @sizeOf(int) + @alignOf(i64) }",
        "func size<T>(): usize { return @sizeOf(T) }",
        "func main(): usize { return comptime (@sizeOf([3]u16)) }",
        "@test func sample(): void { let n = @alignOf([3]u16); }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST AST");
        assert_eq!(direct, canonical, "{source}");
        assert!(
            canonical
                .pool
                .exprs
                .iter()
                .any(|e| matches!(e, crate::ExprKind::Layout { .. }))
        );
    }
    for source in [
        "func main(): usize { return @sizeOf() }",
        "func main(): usize { return @sizeOf(int, byte) }",
        "func main(): usize { return @sizeOf(3) }",
        "func main(): usize { return @unknown(int) }",
    ] {
        assert!(parse(source).is_err(), "{source}");
        assert!(
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).is_err(),
            "{source}"
        );
    }
}

#[test]
fn computed_generic_arguments_share_the_canonical_ast() {
    for source in [
        "func main(): uint { return count<comptime (add(20, 22))>() }",
        "func main(): uint { return count<comptime (if 1 < 2 { 42 } else { 0 })>() }",
        "func main(): uint { return count<comptime (if 2 > 1 { 42 } else { 0 })>() }",
        "func main(): void { let x: Box<Box<comptime (3)>> = missing }",
        "func main(): uint { return count<comptime (identity<int>(42))>() }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST AST");
        assert_eq!(direct, canonical, "{source}");
        assert_eq!(
            canonical
                .pool
                .type_exprs
                .iter()
                .filter(|ty| matches!(ty, crate::TypeExpr::ConstExpression { .. }))
                .count(),
            1
        );
        assert!(
            !canonical
                .pool
                .exprs
                .iter()
                .any(|expr| matches!(expr, crate::ExprKind::Comptime { .. }))
        );
    }
    for source in [
        "func main(): uint { return count<comptime 42>() }",
        "func main(): uint { return count<comptime ()>() }",
    ] {
        assert!(parse(source).is_err());
        assert!(crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).is_err());
    }
}

#[test]
fn comptime_has_canonical_cst_ast_and_prefix_scope() {
    let source = "func main(): int { let x = comptime (20 + 22); let y = comptime { return 42 }; return comptime 20 + 22 }";
    let direct = parse(source).expect("direct parse");
    let tree = crate::parse_syntax(source);
    let canonical = crate::lower_syntax_to_program(&tree, 0).expect("CST AST");
    assert_eq!(direct, canonical);
    let roots: Vec<_> = canonical
        .pool
        .exprs
        .iter()
        .filter(|kind| matches!(kind, crate::ExprKind::Comptime { .. }))
        .collect();
    assert_eq!(roots.len(), 3);
    assert!(
        crate::highlight_spans(&tree)
            .iter()
            .any(|&(start, end, class)| {
                &source[start as usize..end as usize] == "comptime" && class == "keyword"
            })
    );
    assert!(canonical.pool.exprs.iter().any(|kind| matches!(kind,
        crate::ExprKind::Binary { op: crate::BinaryOp::Add, left, .. }
        if matches!(canonical.pool.expr(*left), crate::ExprKind::Comptime { .. }))));
}

#[test]
fn static_if_preserves_both_branches_and_matches_canonical_cst_lowering() {
    for source in [
        "func main(): int { comptime if true { return 1 } else { return absent } }",
        "func main(): int { comptime if true && false { return 1 } else comptime if true { return 2 } else { return 3 } }",
        "func main(): int { if true { return 1 } else if false { return 2 } else { return 3 } }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST AST");
        assert_eq!(direct, canonical, "{source}");
    }
    let source = "func main(): int { comptime if value is Some(x) { return x } return 0 }";
    assert!(parse(source).is_err());
    assert!(crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).is_err());
}

#[test]
fn speculative_parsing_does_not_leave_duplicate_comptime_nodes() {
    for source in [
        "func main(): int { let x = comptime { return 42 }; return x + count<0>() }\nfunc count<comptime N: uint>(): int { return N as int }",
        "func main(): void { let values = [1]; values[comptime 0] }",
        "func main(): void { let mut values = [1]; values[comptime 0] = 2 }",
    ] {
        let direct = parse(source).expect("RD parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST AST");
        for program in [direct, canonical] {
            let roots = program
                .pool
                .exprs
                .iter()
                .filter(|kind| matches!(kind, crate::ExprKind::Comptime { .. }))
                .count();
            assert_eq!(
                roots, 1,
                "speculative allocations leaked into AST: {source}"
            );
            assert_eq!(program.pool.exprs.len(), program.pool.expr_spans.len());
            assert_eq!(program.pool.stmts.len(), program.pool.stmt_spans.len());
            assert_eq!(
                program.pool.type_exprs.len(),
                program.pool.type_expr_spans.len()
            );
        }
    }
}

#[test]
fn reserved_expression_staging_does_not_acquire_runtime_branch_semantics() {
    for source in [
        "func main(): int { return comptime if true { 1 } else { 2 } }",
        "func main(): void { comptime while true {} }",
    ] {
        assert!(parse(source).is_err());
        assert!(crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).is_err());
    }
}

#[test]
fn annotation_name_span_excludes_at_and_arguments_in_both_lowering_paths() {
    let source = "@Link(\"m\")\nextern \"C\" {}\n";
    let direct = parse(source).expect("direct parse");
    let tree = crate::parse_syntax_arc(std::sync::Arc::<str>::from(source));
    let cst = crate::lower_syntax_to_program(&tree, 0).expect("CST lowering");
    for program in [&direct, &cst] {
        let crate::TopLevelDecl::Extern(decl) = program.pool.decl(program.decls[0]) else {
            panic!("expected extern declaration");
        };
        let attr = &decl.attrs[0];
        assert_eq!((attr.name_span.start, attr.name_span.end), (1, 5));
        assert_eq!(
            &source[attr.name_span.start as usize..attr.name_span.end as usize],
            "Link"
        );
        assert_eq!(
            &source[attr.span.start as usize..attr.span.end as usize],
            "@Link(\"m\")"
        );
    }
}

fn strip_spans(s: &str) -> String {
    // Remove @line:col-line:col annotations for easier assertion
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '@' {
            // skip @digits:digits-digits:digits
            while let Some(&n) = chars.peek() {
                if n.is_ascii_digit() || n == ':' || n == '-' {
                    chars.next();
                } else {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[test]
fn parse_empty_program() {
    let result = parse_to_string("").unwrap();
    assert!(result.starts_with("Program"));
}

#[test]
fn parse_module_only() {
    let result = parse_to_string("module mymod").unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Module"));
    assert!(s.contains("mymod"));
}

#[test]
fn parse_func_no_params_void_return() {
    let result = parse_to_string("module test\nfunc main() {\n    return\n}\n").unwrap();
    let s = strip_spans(&result);
    // Debug: eprintln!("DUMP: {result}");
    // Debug: eprintln!("STRIPPED: {s}");
    assert!(s.contains("Func main") || s.contains("main"));
    assert!(s.contains("Return") || s.contains("return"));
}

#[test]
fn parse_func_with_params_and_return() {
    let source = "module test\nfunc add(a: int, b: int): int {\n    return a + b\n}\n";
    let program = parse(source).unwrap();
    let crate::TopLevelDecl::Func(function) = program.pool.decl(program.decls[0]) else {
        panic!("expected function declaration");
    };
    let crate::FuncName::Free { name, .. } = &function.name else {
        panic!("expected free function");
    };
    assert_eq!(name.as_str(), "add");
    assert_eq!(function.params.len(), 2);
    assert_eq!(function.params[0].name.as_str(), "a");
    assert_eq!(function.params[1].name.as_str(), "b");
    for parameter in &function.params {
        assert!(matches!(
            program.pool.type_expr(parameter.ty),
            crate::TypeExpr::Primitive { name, .. } if name == "int"
        ));
    }
    let Some(crate::ResultType::Single { ty, .. }) = &function.result else {
        panic!("expected single int return type");
    };
    assert!(matches!(
        program.pool.type_expr(*ty),
        crate::TypeExpr::Primitive { name, .. } if name == "int"
    ));
    let statements = program.pool.stmt_list(function.body.statements);
    assert!(matches!(
        statements
            .first()
            .map(|statement| program.pool.stmt(*statement)),
        Some(crate::Stmt::Return { .. })
    ));
}

#[test]
fn parse_int_literal() {
    let result = parse_to_string("module test\nfunc main() {\n    let x = 42\n}\n").unwrap();
    assert!(result.contains("42"));
}

#[test]
fn parse_float_literal() {
    let result = parse_to_string("module test\nfunc main() {\n    let x = 3.14\n}\n").unwrap();
    assert!(result.contains("3.14"));
}

#[test]
fn parse_bool_literal() {
    let result =
        parse_to_string("module test\nfunc main() {\n    let a = true\n    let b = false\n}\n")
            .unwrap();
    assert!(result.contains("true"));
    assert!(result.contains("false"));
}

#[test]
fn parse_string_literal() {
    let result = parse_to_string("module test\nfunc main() {\n    let s = \"hello\"\n}\n").unwrap();
    assert!(result.contains("hello"));
}

#[test]
fn parse_nil() {
    let result = parse_to_string("module test\nfunc main() {\n    let x = nil\n}\n").unwrap();
    assert!(result.contains("nil") || result.contains("Nil"));
}

#[test]
fn parse_binary_ops() {
    let result = parse_to_string("module test\nfunc main() {\n    let x = 1 + 2 * 3\n}\n").unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("+") || s.contains("*"));
}

#[test]
fn parse_if_else() {
    let source = "module test\nfunc main() {\n    if true {\n        return 1\n    } else {\n        return 2\n    }\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("If"));
    assert!(s.contains("Else"));
}

#[test]
fn parse_while() {
    let source = "module test\nfunc main() {\n    while true {\n        break\n    }\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("While"));
    assert!(s.contains("Break"));
}

#[test]
fn parse_for_in() {
    let source =
        "module test\nfunc main() {\n    for item in items {\n        io.println(item)\n    }\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("For") || s.contains("In"));
}

#[test]
fn parse_struct_decl() {
    let source = "module test\nstruct Point {\n    x: int\n    y: int\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Struct") && s.contains("Point"));
    // Note: stripped spans leave double spaces: "Field  x", "Type  int"
    assert!(s.contains("Field  x"));
    assert!(s.contains("Field  y"));
    assert!(s.contains("Type  int"));
}

#[test]
fn parse_enum_decl() {
    let source = "module test\nenum Option {\n    Some(int)\n    None\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Enum") && s.contains("Option"));
    assert!(s.contains("Some"));
    assert!(s.contains("None"));
}

#[test]
fn parse_extern_decl() {
    let source = "module test\nextern \"C\" {\n    func puts(s: ptr[u8]): int\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Extern"));
}

#[test]
fn parse_type_alias() {
    let source = "module test\ntype MyInt = int\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("MyInt"));
}

#[test]
fn disambiguates_grouped_and_function_types() {
    let source = concat!(
        "module test\n",
        "type Grouped = (int)\n",
        "type Callback = (int, str) -> bool\n",
        "type Factory = () -> (int)\n",
        "type Higher = ((int) -> str, bool) -> int\n",
    );
    let result = parse_to_string(source).unwrap();
    let stripped = strip_spans(&result);
    assert!(stripped.contains("GroupType"), "{stripped}");
    assert!(stripped.contains("FuncType"), "{stripped}");

    // Two or more types without an arrow are a tuple; `()` is not a type.
    let tuple = parse_to_string("module test\ntype Pair = (int, str)\n").unwrap();
    assert!(strip_spans(&tuple).contains("TupleType"), "{tuple}");
    assert!(parse_to_string("module test\ntype Unit = ()\n").is_err());
}

#[test]
fn parse_interface_decl() {
    let source = "module test\ninterface Printable {\n    func print(): void\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Interface") || s.contains("Printable"));
}

#[test]
fn parse_match_int() {
    let source = "module test\nfunc main() {\n    match x {\n        1 => \"one\"\n        _ => \"other\"\n    }\n}\n";
    let result = parse_to_string(source).unwrap();
    assert!(result.contains("Match") || result.contains("Arm"));
}

#[test]
fn match_arms_may_be_separated_by_commas_on_one_line() {
    for source in [
        "func f(x: int): int { return match x { 1 => 10, 2 => 20, _ => 0 } }\n",
        "func f(x: int): int { return match x { 1 => 10, _ => 0, } }\n",
        "func f(x: int): int {\n    return match x {\n        1 => { 10 },\n        _ => 0,\n    }\n}\n",
    ] {
        let rd = parse_to_string(source).expect("recursive descent");
        assert!(
            rd.matches("MatchArm")
                .count()
                .max(rd.matches("Arm").count())
                >= 2,
            "{rd}"
        );
        let program = crate::parse(source).expect("canonical parse");
        let arms = program
            .pool
            .exprs
            .iter()
            .find_map(|kind| match kind {
                crate::ExprKind::Match { arms, .. } => Some(arms.len),
                _ => None,
            })
            .expect("match");
        assert!(arms >= 2, "{source}");
    }
}

#[test]
fn parse_import() {
    let source = "module test\nimport io\nfunc main() { }\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Import"));
}

#[test]
fn parse_var_decl_with_type() {
    let source = "module test\nfunc main() {\n    let x: int = 42\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("x: int") || (s.contains("x") && s.contains("int")));
}

#[test]
fn parse_unary_minus() {
    let source = "module test\nfunc main() {\n    let x = -5\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("-"));
}

#[test]
fn parse_call() {
    let source = "module test\nfunc main() {\n    io.println(\"hi\")\n}\n";
    let result = parse_to_string(source).unwrap();
    assert!(result.contains("Call") || result.contains("println"));
}

#[test]
fn parse_generic_func() {
    let source = "module test\nfunc identity<T>(x: T): T {\n    return x\n}\n";
    let result = parse_to_string(source).unwrap();
    assert!(result.contains("identity") || result.contains("T"));
}

#[test]
fn parse_const_with_colon_type() {
    let source = "module test\npublic const MAX: int = 100\nconst MIN = 0\n";
    let result = parse_to_string(source).unwrap();
    assert!(result.contains("MAX") && result.contains("MIN"));
}

#[test]
fn parse_static_mut_global() {
    let source = "module test\npublic static mut COUNTER: int = 0\nstatic mut FLAG = false\n";
    let result = parse_to_string(source).unwrap();
    assert!(result.contains("StaticMut") && result.contains("COUNTER") && result.contains("FLAG"));
}

#[test]
fn parse_multi_module_func() {
    let source = "module test\nfunc foo() { }\nfunc bar() { }\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.contains("Func foo") || s.contains("foo"));
    assert!(s.contains("Func bar") || s.contains("bar"));
}

#[test]
fn parse_rejects_missing_rbrace() {
    let err = parse("module test\nfunc main() {\n    return\n").unwrap_err();
    assert!(err.code == ParseErrorCode::ExpectedToken);
}

#[test]
fn parse_recovery_continues_after_error() {
    let output = parse_recovering("module test\nfunc main() {\n    let x = \n    return x\n}\n");
    assert!(!output.diagnostics.is_empty());
    assert!(!output.program.decls.is_empty());
}

#[test]
fn parse_nested_if() {
    let source = "module test\nfunc main() {\n    if a {\n        if b {\n            return 1\n        }\n    }\n}\n";
    let result = parse_to_string(source).unwrap();
    let s = strip_spans(&result);
    assert!(s.matches("If").count() >= 2);
}

#[test]
#[rustfmt::skip]
fn recovery_suppresses_cascade_but_not_distinct_errors() {
    let output = parse_recovering(&"module test
        func main() {
            let x = 
            let good_stmt_1 = 1;
            let good_stmt_2 = 2;
            let y = 
            return x
        }
    ".replace("\r\n", "\n"));
    // Only two syntax errors should be reported, one for x and one for y.
    assert_eq!(
        output.diagnostics.len(),
        2,
        "Should report exactly 2 distinct syntax errors"
    );
}

#[test]
fn distinct_errors_near_each_other_are_not_suppressed() {
    // Two genuinely distinct errors (`let 1` and `let 3`) separated only by a
    // semicolon boundary. The recovery synchronizer advances over the broken
    // region via `advance_raw`, which must still prime the suppression window so
    // the second distinct error is reported rather than swallowed as a cascade.
    let output = parse_recovering("module test\nfunc main() {\n    let 1 = 2; let 3 = 4;\n}\n");
    assert_eq!(
        output.diagnostics.len(),
        2,
        "Two distinct `let <number>` errors must both be reported: {:?}",
        output
            .diagnostics
            .iter()
            .map(|d| format!("{:?}", d.code))
            .collect::<Vec<_>>()
    );
}

#[test]
#[rustfmt::skip]
fn recovery_does_not_leak_past_closing_brace() {
    let output = parse_recovering(&"module test
        func bad() {
            let x = 
        } // RBrace should sync and not leak error state
        
        func good() {
            return 1
        }
    ".replace("\r\n", "\n"));
    let dump = output.program.dump("");
    assert!(dump.contains("good"));
}

#[test]
fn recovery_synchronizes_on_impl_block() {
    let output = parse_recovering(
        "module test\n\
         func bad(\n\
         impl Foo {\n\
             func method(): i64 { return 42; }\n\
         }\n",
    );
    let dump = output.program.dump("");
    assert!(dump.contains("Foo"), "dump must contain impl Foo: {dump}");
    assert!(dump.contains("method"), "dump must contain method: {dump}");
    assert!(
        !output.diagnostics.is_empty(),
        "must have error from func bad("
    );
}

#[test]
fn recovery_synchronizes_on_let_and_var_stmt() {
    let output = parse_recovering(
        "module test\n\
         func main() {\n\
             let 1 = 2\n\
             let valid = 10\n\
             let mut another = 20\n\
             return valid + another\n\
         }\n",
    );
    let dump = output.program.dump("");
    assert!(
        dump.contains("valid"),
        "dump must contain valid variable: {dump}"
    );
    assert!(
        dump.contains("another"),
        "dump must contain another variable: {dump}"
    );
    assert!(
        !output.diagnostics.is_empty(),
        "must report error on let 1 = 2"
    );
}

// ── AstPool unit tests ────────────────────────────────────────────────────────

#[test]
fn ast_pool_alloc_expr_increments_id_and_vectors() {
    use crate::{AstPool, ExprKind};
    use arandu_lexer::Span;

    let mut pool = AstPool::new();
    let span = Span {
        file_id: 0,
        start: 0,
        end: 0,
    };

    // First allocation: id index == 0
    let id0 = pool.alloc_expr(ExprKind::Nil, span);
    assert_eq!(id0.as_usize(), 0);
    assert_eq!(pool.exprs.len(), 1);
    assert_eq!(pool.expr_spans.len(), 1);

    // Second allocation: id index == 1
    let id1 = pool.alloc_expr(ExprKind::Bool { value: true }, span);
    assert_eq!(id1.as_usize(), 1);
    assert_eq!(pool.exprs.len(), 2);
    assert_eq!(pool.expr_spans.len(), 2);

    // Values can be retrieved through the lookup helpers
    assert_eq!(*pool.expr(id0), ExprKind::Nil);
    assert_eq!(pool.expr_span(id0), span);
    assert_eq!(*pool.expr(id1), ExprKind::Bool { value: true });
}

#[test]
fn ast_pool_alloc_stmt_increments_id_and_vectors() {
    use crate::{AstPool, Stmt};
    use arandu_lexer::Span;

    let mut pool = AstPool::new();
    let span = Span {
        file_id: 0,
        start: 0,
        end: 0,
    };

    // First allocation: id index == 0
    let id0 = pool.alloc_stmt(Stmt::Break { span, label: None });
    assert_eq!(id0.as_usize(), 0);
    assert_eq!(pool.stmts.len(), 1);
    assert_eq!(pool.stmt_spans.len(), 1);

    // Second allocation: id index == 1
    let id1 = pool.alloc_stmt(Stmt::Continue { span, label: None });
    assert_eq!(id1.as_usize(), 1);
    assert_eq!(pool.stmts.len(), 2);
    assert_eq!(pool.stmt_spans.len(), 2);

    // Values and spans can be retrieved through lookup helpers
    assert!(matches!(*pool.stmt(id0), Stmt::Break { .. }));
    assert_eq!(pool.stmt_span(id0), span);
    assert!(matches!(*pool.stmt(id1), Stmt::Continue { .. }));
}

// ── Program::dump ─────────────────────────────────────────────────────────────

#[test]
fn program_dump_contains_structural_keywords() {
    let source = "module test\nfunc main() {\n    return 0\n}\n";
    let program = parse(source).unwrap();
    let dump = program.dump(source);
    // The dump should at least mention the program root and the function name
    assert!(
        dump.contains("Program"),
        "expected 'Program' in dump, got:\n{dump}"
    );
    assert!(
        dump.contains("main"),
        "expected 'main' in dump, got:\n{dump}"
    );
}

#[test]
fn program_dump_empty_source_starts_with_program() {
    let program = parse("").unwrap();
    let dump = program.dump("");
    assert!(
        dump.starts_with("Program"),
        "dump of empty source should start with 'Program'"
    );
}

// ── parse_recovering_with_file_id ─────────────────────────────────────────────

#[test]
fn comptime_value_parameters_use_the_const_parameter_ast_in_both_parsers() {
    for marker in ["const", "comptime"] {
        let source = format!("func count<T, {marker} N: uint>(): uint {{ return N }}");
        let direct = parse(&source).expect("RD generic parameter");
        let tree = crate::syntax::parse_syntax(&source);
        let canonical =
            crate::syntax::lower_syntax_to_program(&tree, 0).expect("CST generic parameter");
        assert_eq!(direct, canonical, "{source}");
        let crate::TopLevelDecl::Func(function) = canonical.pool.decl(canonical.decls[0]) else {
            panic!("function");
        };
        assert!(function.generic_params[0].const_ty.is_none());
        assert!(function.generic_params[1].const_ty.is_some());
        let span = function.generic_params[1].span;
        assert_eq!(
            &source[usize::try_from(span.start).expect("start")
                ..usize::try_from(span.end).expect("end")],
            format!("{marker} N: uint")
        );
    }
}

#[test]
fn parse_recovering_with_file_id_propagates_to_program_span() {
    use crate::parse_recovering_with_file_id;

    // Valid source: no diagnostics, program span carries file_id
    let output = parse_recovering_with_file_id("module test\nfunc main() { }\n", 42);
    assert!(
        output.diagnostics.is_empty(),
        "valid source should produce no diagnostics"
    );
    assert_eq!(
        output.program.span.file_id, 42,
        "program span should carry the supplied file_id"
    );
}

#[test]
fn static_statement_in_expression_reports_the_supported_value_form() {
    for construct in ["if true { 1 } else { 2 }", "for i in 0..2 { i }"] {
        let source = format!("func main(): int {{ return comptime {construct} }}");
        let output = crate::parse_recovering_with_file_id(&source, 7);
        assert!(
            output.diagnostics.iter().any(|diagnostic| {
                diagnostic
                    .message
                    .contains("are statements, not expressions")
                    && diagnostic.message.contains("comptime { ... }")
            }),
            "{:?}",
            output.diagnostics
        );
    }
}

#[test]
fn parse_recovering_with_file_id_error_carries_file_id() {
    use crate::parse_recovering_with_file_id;

    // Invalid source: diagnostics must carry the correct file_id in their span
    let output = parse_recovering_with_file_id("module test\nfunc main() {\n    let x =\n}\n", 99);
    assert!(
        !output.diagnostics.is_empty(),
        "invalid source should produce at least one diagnostic"
    );
    for diag in &output.diagnostics {
        assert_eq!(
            diag.span.file_id, 99,
            "error span should carry file_id=99, got {}",
            diag.span.file_id
        );
    }
}

#[test]
fn deeply_nested_expression_does_not_stack_overflow_and_recovers() {
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            for (prefix, suffix) in [("(", ")"), ("!", "")] {
              for (nesting, expected_error) in [(100, false), (115, true)] {
                let mut source = String::from("func main() {\n    let x = ");
                source.push_str(&prefix.repeat(nesting));
                source.push_str("42");
                source.push_str(&suffix.repeat(nesting));
                source.push_str("\n}\nfunc after(): int { return 1 }\n");
                let tree = crate::syntax::parse_syntax(&source);
                let output = crate::syntax::lower_syntax_to_program_recovering(&tree, 0);
                assert_eq!(!output.diagnostics.is_empty(), expected_error, "depth {nesting}");
                assert!(output.program.decls.iter().any(|decl| matches!(output.program.pool.decl(*decl),
                    crate::TopLevelDecl::Func(function)
                        if matches!(&function.name, crate::FuncName::Free { name, .. } if name == "after")
                )), "recovery must preserve the following declaration");
            }
            }
        })
        .expect("spawn bounded parser worker")
        .join()
        .expect("bounded parser worker failed");
}

#[test]
fn long_operator_chains_and_deep_blocks_are_bounded() {
    const STACK: usize = 512 * 1024;
    {
        {
            let chain = |terms: usize| {
                format!(
                    "func main(): int {{\n    return {}\n}}\nfunc after(): int {{ return 1 }}\n",
                    vec!["1"; terms].join(" + ")
                )
            };
            let blocks = |depth: usize| {
                format!(
                    "func main(): int {{\n{}    return 1\n{}    return 0\n}}\nfunc after(): int {{ return 1 }}\n",
                    "    if true {\n".repeat(depth),
                    "    }\n".repeat(depth)
                )
            };
            for (source, expected_error, case) in [
                (chain(400), false, "400-term chain"),
                (chain(2000), true, "2000-term chain"),
                (blocks(60), false, "60 nested blocks"),
                (blocks(100), true, "100 nested blocks"),
            ] {
                std::thread::Builder::new()
                    .stack_size(STACK)
                    .spawn(move || {
                        let tree = crate::syntax::parse_syntax(&source);
                        let output = crate::syntax::lower_syntax_to_program_recovering(&tree, 0);
                        assert_eq!(!output.diagnostics.is_empty(), expected_error, "{case}");
                        assert!(output.program.decls.iter().any(|decl| matches!(output.program.pool.decl(*decl),
                            crate::TopLevelDecl::Func(function)
                                if matches!(&function.name, crate::FuncName::Free { name, .. } if name == "after")
                        )), "{case}: recovery must preserve the following declaration");
                    })
                    .expect("spawn bounded parser worker")
                    .join()
                    .expect(case);
            }
        }
    }
}

#[test]
fn deeply_nested_type_does_not_stack_overflow_and_recovers() {
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            for (prefix, suffix) in [
                ("ref ", ""),
                ("mut ref ", ""),
                ("own ", ""),
                ("[]", ""),
                ("[1]", ""),
                ("ptr[", "]"),
                ("(", ")"),
            ] {
                for (nesting, expected_error) in [(100, false), (115, true)] {
                    let source = format!(
                        "func main() {{ let x: {}i32{} = 42;\n}}\nfunc after(): int {{ return 1 }}\n",
                        prefix.repeat(nesting),
                        suffix.repeat(nesting),
                    );
                    let tree = crate::syntax::parse_syntax(&source);
                    let output = crate::syntax::lower_syntax_to_program_recovering(&tree, 0);
                    assert_eq!(
                        !output.diagnostics.is_empty(),
                        expected_error,
                        "{prefix} depth {nesting}",
                    );
                    assert!(
                        output.program.decls.iter().any(|decl| matches!(
                            output.program.pool.decl(*decl),
                            crate::TopLevelDecl::Func(function)
                                if matches!(&function.name, crate::FuncName::Free { name, .. } if name == "after")
                        )),
                        "recovery must preserve the following declaration",
                    );
                }
            }
        })
        .expect("spawn bounded type parser worker")
        .join()
        .expect("bounded type parser worker failed");
}

#[test]
fn mut_slice_type_parses_consistently_in_direct_and_cst_paths() {
    let source = "func process(buf: mut []u8): void { }";
    let direct = parse(source).expect("direct parse");
    let canonical =
        crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
    assert_eq!(direct, canonical);
    assert!(
        canonical
            .pool
            .type_exprs
            .iter()
            .any(|ty| matches!(ty, crate::TypeExpr::MutSlice { .. }))
    );
}

#[test]
fn move_lambda_parses_with_is_move_flag() {
    for source in [
        "func main(): void { let f = move || 42; }",
        "func main(): void { let f = move |x: int| x + 1; }",
        "func main(): void { let f = own || { return 10; }; }",
    ] {
        let program = parse(source).expect("move lambda parse");
        assert!(
            program
                .pool
                .exprs
                .iter()
                .any(|e| matches!(e, crate::ExprKind::Lambda { is_move: true, .. })),
            "expected is_move: true in {source}"
        );
    }
}

#[test]
fn lambda_parameters_take_a_colon_like_every_declaration() {
    for (source, typed) in [
        ("func main(): void { let f = (x: int) => x + 1; }", 1),
        (
            "func main(): void { let f = (x: int, y: int) => { return x + y; }; }",
            2,
        ),
        ("func main(): void { let f = (x int) => x; }", 1),
        ("func main(): void { let f = (x) => x; }", 0),
    ] {
        let program = parse(source).expect("lambda parse");
        let params = program
            .pool
            .exprs
            .iter()
            .find_map(|e| match e {
                crate::ExprKind::Lambda { params, .. } => Some(*params),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no lambda in {source}"));
        let annotated = program
            .pool
            .lambda_param_list(params)
            .iter()
            .filter(|param| program.pool.lambda_param(**param).ty.is_some())
            .count();
        assert_eq!(annotated, typed, "{source}");
    }
}

#[test]
fn call_label_shorthand_parses() {
    let source =
        "func main(): void { let port = 8080; let host = \"0.0.0.0\"; connect(port:, host:); }";
    let program = parse(source).expect("label shorthand call parse");
    // Should have Call with 2 args, both Path (port and host)
    let has_two_arg_call = program.pool.exprs.iter().any(|e| {
        if let crate::ExprKind::Call { args, .. } = e {
            let list = program.pool.expr_list(*args);
            list.len() == 2
        } else {
            false
        }
    });
    assert!(
        has_two_arg_call,
        "expected 2-arg call from shorthand port:, host:"
    );
}

#[test]
fn pipe_placeholder_inserts_at_underscore() {
    let source = "func main(): void { let res = data |> write(path, _, len); }";
    let program = parse(source).expect("pipe placeholder parse");
    let has_matching_call = program.pool.exprs.iter().any(|e| {
        if let crate::ExprKind::Call { args, .. } = e {
            let list = program.pool.expr_list(*args);
            if list.len() == 3 {
                // The second argument should be the piped `data` (path with "data")
                if let crate::ExprKind::Path { path } = program.pool.expr(list[1]) {
                    return path.len() == 1 && path[0] == "data";
                }
            }
        }
        false
    });
    assert!(
        has_matching_call,
        "expected `data` inserted at placeholder index 1"
    );
}

#[test]
fn tuple_let_binding_parses() {
    let source = "func main(): void { let (a, b) = pair; }";
    let program = parse(source).expect("tuple let binding parse");
    let has_var_decl = program.pool.stmts.iter().any(|s| {
        if let crate::Stmt::VarDecl { bindings, .. } = s {
            bindings.len() == 2 && bindings[0].name == "a" && bindings[1].name == "b"
        } else {
            false
        }
    });
    assert!(has_var_decl, "expected VarDecl with bindings a and b");
}

#[test]
fn guard_statement_parses() {
    let source = "func main(): void { guard x > 0 else { return; } do_something(); }";
    let program = parse(source).expect("guard statement parse");
    assert!(
        program
            .pool
            .stmts
            .iter()
            .any(|s| matches!(s, crate::Stmt::If { .. })),
        "expected guard to lower into Stmt::If"
    );
}

#[test]
fn labeled_loops_and_breaks_parse() {
    let source = r#"
    func test_loops(): void {
        'outer: while true {
            'inner: for let mut i = 0; i < 10; i = i + 1 {
                if i == 5 {
                    break 'outer;
                }
                if i == 2 {
                    continue 'inner;
                }
            }
        }
    }
    "#;
    let program = parse(source).expect("labeled loop should parse");
    let has_outer_while = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::While { label: Some(l), .. } if l == "outer"));
    let has_inner_for = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::For { label: Some(l), .. } if l == "inner"));
    let has_break_outer = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::Break { label: Some(l), .. } if l == "outer"));
    let has_continue_inner = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::Continue { label: Some(l), .. } if l == "inner"));
    assert!(has_outer_while, "expected while with label 'outer'");
    assert!(has_inner_for, "expected for with label 'inner'");
    assert!(has_break_outer, "expected break with label 'outer'");
    assert!(has_continue_inner, "expected continue with label 'inner'");
}

#[test]
fn zig_style_labeled_loops_and_breaks_parse() {
    let source = r#"
    func test_loops(): void {
        outer: while true {
            inner: for let mut i = 0; i < 10; i = i + 1 {
                if i == 5 {
                    break :outer;
                }
                if i == 2 {
                    continue :inner;
                }
            }
        }
    }
    "#;
    let program = parse(source).expect("zig-style labeled loop should parse");
    let has_outer_while = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::While { label: Some(l), .. } if l == "outer"));
    let has_inner_for = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::For { label: Some(l), .. } if l == "inner"));
    let has_break_outer = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::Break { label: Some(l), .. } if l == "outer"));
    let has_continue_inner = program
        .pool
        .stmts
        .iter()
        .any(|s| matches!(s, crate::Stmt::Continue { label: Some(l), .. } if l == "inner"));
    assert!(has_outer_while, "expected while with label outer");
    assert!(has_inner_for, "expected for with label inner");
    assert!(has_break_outer, "expected break with label :outer");
    assert!(has_continue_inner, "expected continue with label :inner");
}

#[test]
fn an_uppercase_static_mut_is_an_assignment_target() {
    let program = parse(
        "static mut COUNTER: int = 0\nfunc bump(): void {\n    unsafe {\n        COUNTER = COUNTER + 1\n        COUNTER += 2\n    }\n}\n",
    )
    .expect("static mut assignment parses");
    let roots = program
        .pool
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            crate::Stmt::Set { places, .. } => places.first().map(|place| place.root.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(roots, ["COUNTER", "COUNTER"]);
}

#[test]
fn a_leading_star_writes_through_the_place() {
    let program = parse(
        "func f(r: mut ref mut ref int, n: int): void {\n    let a = n\n    *r.x = a\n    **r = 1\n    let b = a\n        * 2\n}\n",
    )
    .expect("deref assignment parses");
    let derefs = program
        .pool
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            crate::Stmt::Set { places, .. } => places.first().map(|place| {
                place
                    .suffixes
                    .iter()
                    .filter(|suffix| matches!(suffix, crate::PlaceSuffix::Deref { .. }))
                    .count()
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    // `*r.x` derefs after the field; `**r` derefs twice; `* 2` with a space
    // continues the multiplication on the previous line.
    assert_eq!(derefs, [1, 2]);
}

#[test]
fn a_function_type_is_a_result_type_in_both_parser_paths() {
    for source in [
        "func pick(flag: bool): (int) -> int { return double }",
        "func pair(): (int, bool) { return 1, true }",
        "func nested(): ((int) -> int, bool) { return double, true }",
        "func none(): () -> void { return idle }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
        assert_eq!(direct, canonical, "{source}");
    }
}

#[test]
fn an_owning_closure_type_parses_the_same_in_both_parser_paths() {
    for source in [
        "func make(): own () -> int { return counter }",
        "func keep(job: own (int) -> void + Send) { }",
        "func many(jobs: Vec<own () -> void + marker.Send>) { }",
        "func legacy(job: own func(int) int) { }",
        "func plain(value: own Vec<int>) { }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
        assert_eq!(direct, canonical, "{source}");
    }
    let owned =
        crate::parse_to_string("func keep(job: own (int) -> void + Send) { }").expect("parse");
    assert!(owned.contains("OwnFuncType"), "{owned}");
    let plain = crate::parse_to_string("func plain(value: own Vec<int>) { }").expect("parse");
    assert!(!plain.contains("OwnFuncType"), "{plain}");
}

#[test]
fn a_generic_function_value_ends_at_an_expression_boundary_in_both_paths() {
    for source in [
        "func f() { let d = Pair { drop: release<int>, size: 1 } }",
        "func f() { keep(release<int>) }",
        "func f() { let d: (int) -> int = id<int>; }",
        "func f() { let c = a < b }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
        assert_eq!(direct, canonical, "{source}");
    }
    let dump = crate::parse_to_string("func f() { keep(release<int>) }").expect("parse");
    assert!(dump.contains("Generic"), "{dump}");
}

#[test]
fn a_statement_may_end_with_self() {
    let source = "func Box.take(self: own Box): Box {\n    let moved = self\n    let again = moved\n    return again\n}\n";
    let direct = parse(source).expect("direct parse");
    let canonical =
        crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
    assert_eq!(direct, canonical);
}

#[test]
fn parameterized_trailing_lambdas_parse_the_same_in_both_paths() {
    for source in [
        "func f() { let a = v.map { x => *x * 3 } }",
        "func f() { let b = v.filter { (x) => *x > 1 } }",
        "func f() { let c = v.fold(0) { (acc, x) => acc + *x } }",
        "func f() { let d = v.map { x: int => *x + 1 } }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
        assert_eq!(direct, canonical, "{source}");
    }
}

#[test]
fn bare_func_types_and_nullable_precedence_match_in_both_parser_paths() {
    for source in [
        "func keep(f: func(int, str) -> bool): func(int) -> int { return f }",
        "func multi(f: own (int) -> int + Send + Sync) { }",
        "func slices(a: []int?, b: [4]int?, c: mut []int?, d: ref int?, e: ([]int)?, f: (ref int)?, g: ptr[u8]?, h: (func(int) -> int)?, i: (int) -> int?) { }",
    ] {
        let direct = parse(source).expect("direct parse");
        let canonical =
            crate::lower_syntax_to_program(&crate::parse_syntax(source), 0).expect("CST parse");
        assert_eq!(direct, canonical, "{source}");
    }

    let bare_dump = crate::parse_to_string("func keep(f: func(int) -> bool) { }").expect("parse");
    assert!(bare_dump.contains("BareFuncType"), "{bare_dump}");
    let cb_dump = crate::parse_to_string("func keep(f: (int) -> bool) { }").expect("parse");
    assert!(
        cb_dump.contains("FuncType") && !cb_dump.contains("BareFuncType"),
        "{cb_dump}"
    );

    let slice_elem_opt = crate::parse_to_string("func f(a: []int?) { }").expect("parse");
    assert!(
        slice_elem_opt.contains("Slice @1:11-1:17 Nullable @1:13-1:17 Type @1:13-1:16 int"),
        "expected []int? to mean [](int?), got: {slice_elem_opt}"
    );

    let slice_opt = crate::parse_to_string("func f(a: ([]int)?) { }").expect("parse");
    assert!(
        slice_opt.contains("Nullable @1:11-1:19 GroupType @1:11-1:18 (Slice @1:12-1:17"),
        "expected ([]int)? to wrap GroupType in Nullable, got: {slice_opt}"
    );

    assert!(
        parse("func bad(x: own once int) { }").is_err(),
        "`own once` on non-function type must fail to parse"
    );
}

#[test]
fn contract_clauses_and_type_ranges_match_in_both_parser_paths() {
    for source in [
        "type Percent = u8 in 0..=100",
        "type Half = i32 in 0..10",
        "func abs(x: int): int\n    requires x >= -100\n    ensures result >= 0\n{\n    return x\n}",
        "func with_match(x: int): int\n    ensures match result {\n        0 => true,\n        _ => result > 0,\n    }\n{\n    return x\n}",
        "func old_val(c: mut ref int): int\n    ensures result == c.old + 1\n{\n    return c + 1\n}",
        "extern \"C\" {\n    func c_abs(x: i32): i32\n        requires x > -2147483647\n}",
        "interface Counter {\n    func inc(self: mut ref Self): int\n        ensures result >= 0\n}",
        "func loops(n: int): int {\n    let mut i = 0\n    while i < n\n        invariant i >= 0 && i <= n\n        decreases n - i\n    {\n        i = i + 1\n    }\n    for j in 0..n\n        invariant j >= 0\n        decreases n - j\n    {\n        i = j\n    }\n    return i\n}",
        "func ctx_keywords(): int {\n    let requires = 1\n    let ensures = 2\n    let invariant = 3\n    let decreases = 4\n    while invariant < 10 {\n        return requires + ensures + decreases\n    }\n    return 0\n}",
    ] {
        let direct =
            parse(source).unwrap_or_else(|e| panic!("direct parse failed for {source}:\n{e:?}"));
        let canonical = crate::lower_syntax_to_program(&crate::parse_syntax(source), 0)
            .unwrap_or_else(|e| panic!("CST parse failed for {source}:\n{e:?}"));
        assert_eq!(direct, canonical, "RD vs CST mismatch for:\n{source}");
    }

    // Recovery must not panic on malformed contract clauses or type ranges.
    let bad_alias = crate::parse_recovering("type Bad = u8 in 42");
    assert!(!bad_alias.diagnostics.is_empty());
    let bad_contract = crate::parse_recovering("func f(x: int): int requires { return x }");
    assert!(!bad_contract.diagnostics.is_empty());
}
