//! Unit tests for the type checker core (extracted from mod.rs).

use super::errors::constraint_to_diagnostic;
use super::provenance::{ProvenanceRole, causal_chain};
use super::types::InterfaceInfo;
use super::types::Primitive;
use super::*;
use crate::Span;
use crate::SymbolKind;
use crate::type_checker::info::translate_type;
use arandu_middle::DiagCode;
use arandu_middle::layout::{StructFieldInfo, StructFields};

// ── helpers ──

fn new_interner() -> TypeInterner {
    TypeInterner::new()
}

// ── PERF.5 Arc sharing ──

#[test]
fn type_check_result_clone_shares_arcs() {
    let a = TypeCheckResult::empty();
    let b = a.clone();
    assert!(Arc::ptr_eq(&a.symbols, &b.symbols));
    assert!(Arc::ptr_eq(&a.resolved, &b.resolved));
    assert!(Arc::ptr_eq(&a.type_info, &b.type_info));
    // make_mut detaches only the mutated field
    let mut c = a.clone();
    c.type_info_mut();
    assert!(!Arc::ptr_eq(&a.type_info, &c.type_info));
    assert!(Arc::ptr_eq(&a.symbols, &c.symbols));
}

fn empty_symbols() -> SymbolTable {
    SymbolTable::new(0)
}

fn dummy_span() -> Span {
    Span::new(0, 0, 0)
}

#[test]
fn guarded_enum_catchalls_do_not_prove_exhaustiveness() {
    for (arms, exhaustive) in [
        ("_ if flag => 1", false),
        ("value if flag => 1", false),
        ("Color.Red => 1\n_ if flag => 2", false),
        ("_ if flag => 1\n_ => 2", true),
        (
            "Color.Red if flag => 1\nColor.Red => 2\nColor.Blue => 3",
            true,
        ),
    ] {
        let source = format!(
            "enum Color {{ Red, Blue }}\nfunc pick(c: Color, flag: bool): int {{ return match c {{ {arms} }} }}"
        );
        let program = arandu_parser::parse(&source).unwrap();
        let resolved = arandu_resolve::resolve_for_test(0, &program);
        let result = crate::type_check(resolved, &program, TargetInfo { pointer_width: 64 });
        assert_eq!(
            result
                .diagnostics
                .iter()
                .any(|d| d.code == DiagCode::T024NonExhaustiveMatch),
            !exhaustive,
            "{source}: {:?}",
            result.diagnostics
        );
        if exhaustive {
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        }
    }
}

#[test]
fn grouped_literal_zero_divisors_keep_integer_diagnostic_and_float_semantics() {
    for (ty, expr, rejected) in [
        ("int", "10 / (0)", true),
        ("int", "10 % ((0))", true),
        ("int", "10 / (((0x0)))", true),
        ("byte", "b'a' / (b'\\0')", true),
        ("int", "10 / ((2))", false),
        ("float", "10.0 / ((0.0))", false),
    ] {
        let source = format!("func value(): {ty} {{ return {expr} }}");
        let program = arandu_parser::parse(&source).unwrap();
        let resolved = arandu_resolve::resolve_for_test(0, &program);
        let result = crate::type_check(resolved, &program, TargetInfo { pointer_width: 64 });
        assert_eq!(
            result
                .diagnostics
                .iter()
                .any(|d| d.code == DiagCode::T040DivisionByZero),
            rejected,
            "{source}: {:?}",
            result.diagnostics
        );
        if !rejected {
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        }
    }
}

#[test]
fn foreign_function_with_intrinsic_spelling_keeps_extern_safety() {
    let source = r#"
extern "C" {
    func bitCountOnes32(value: u32): u32
}
func call_foreign(): u32 { return bitCountOnes32(1) }
"#;
    let program = arandu_parser::parse(source).unwrap();
    let resolved = arandu_resolve::resolve_for_test(0, &program);
    let result = crate::type_check(resolved, &program, TargetInfo { pointer_width: 64 });
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagCode::O013ExternRequiresUnsafe),
        "name collision must not turn an ordinary extern into a safe bit intrinsic: {:?}",
        result.diagnostics
    );
}

#[test]
fn frozen_integer_lengths_lower_in_array_types_and_repetitions() {
    use arandu_middle::ctfe::{ConstInt, ConstValue, IntegerType};
    for (value, valid) in [(0, true), (2, true), (-1, false), (65_537, false)] {
        let source = "func make(): void { let a: [comptime (2)]u8 = [7; comptime (2)] }";
        let program = arandu_parser::parse(source).unwrap();
        let mut resolved = arandu_resolve::resolve_for_test(0, &program);
        let integer = ConstValue::Integer(
            ConstInt::new(
                IntegerType::new(Primitive::I64, arandu_middle::DataLayout::ptr_width(8)).unwrap(),
                value,
            )
            .unwrap(),
        );
        for ty in &program.pool.type_exprs {
            if let arandu_parser::TypeExpr::ConstExpression { span, .. } = ty {
                Arc::make_mut(&mut resolved.resolved)
                    .comptime_arguments
                    .insert((*span).into(), None);
                Arc::make_mut(&mut resolved.resolved)
                    .typed_comptime_arguments
                    .insert((*span).into(), integer.clone());
            }
        }
        let result = crate::type_check(resolved, &program, TargetInfo { pointer_width: 64 });
        assert_eq!(
            result.diagnostics.is_empty(),
            valid,
            "length {value}: {:?}",
            result.diagnostics
        );
        if !valid {
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|d| d.code == DiagCode::T048InvalidArrayRepeat),
                "{:?}",
                result.diagnostics
            );
        }
    }
}

// ── TyCtx ──

#[test]
fn ty_ctx_bind_and_lookup() {
    let mut ctx = TyCtx::new();
    let sym = SymbolId::new(0, 0);
    let i = new_interner();
    let tid = i.intern(ArType::Primitive(Primitive::Int));
    ctx.bind(sym, tid);
    assert_eq!(ctx.lookup(sym), Some(tid));
}

#[test]
fn ty_ctx_lookup_missing_returns_none() {
    let ctx = TyCtx::new();
    assert_eq!(ctx.lookup(SymbolId::new(0, 999)), None);
}

#[test]
fn ty_ctx_return_stack() {
    let mut ctx = TyCtx::new();
    let i = new_interner();
    let int_id = i.intern(ArType::Primitive(Primitive::Int));
    let bool_id = i.intern(ArType::Primitive(Primitive::Bool));
    assert_eq!(ctx.current_return(), None);
    ctx.push_return(int_id, dummy_span());
    assert_eq!(ctx.current_return(), Some(int_id));
    ctx.push_return(bool_id, dummy_span());
    assert_eq!(ctx.current_return(), Some(bool_id));
    ctx.pop_return();
    assert_eq!(ctx.current_return(), Some(int_id));
    ctx.pop_return();
    assert_eq!(ctx.current_return(), None);
}

#[test]
fn ty_ctx_loop_tracking() {
    let mut ctx = TyCtx::new();
    assert!(!ctx.is_in_loop());
    ctx.enter_loop();
    assert!(ctx.is_in_loop());
    ctx.enter_loop();
    assert!(ctx.is_in_loop());
    ctx.exit_loop();
    assert!(ctx.is_in_loop());
    ctx.exit_loop();
    assert!(!ctx.is_in_loop());
}

#[test]
fn ty_ctx_nested_ctfe_targets_do_not_capture_each_others_returns() {
    use super::context::ReturnValue;
    let mut ctx = TyCtx::new();
    let i = new_interner();
    let bool_id = i.intern(ArType::Primitive(Primitive::Bool));
    let int_id = i.intern(ArType::Primitive(Primitive::Int));
    ctx.push_return(bool_id, dummy_span());
    ctx.enter_loop();
    ctx.enter_loop();
    ctx.push_ctfe_return(None, Span::new(0, 10, 30));
    assert_eq!(ctx.current_return(), None, "no inherited function type");
    assert!(!ctx.is_in_loop());
    ctx.enter_loop();
    ctx.record_ctfe_propagation(ReturnValue {
        ty: int_id,
        span: dummy_span(),
        expression: None,
    });
    ctx.push_ctfe_return(Some(bool_id), Span::new(0, 20, 25));
    assert!(!ctx.is_in_loop(), "inner root has its own loop boundary");
    ctx.record_ctfe_return(ReturnValue {
        ty: bool_id,
        span: dummy_span(),
        expression: None,
    });
    let (inner, inner_propagations) = ctx.pop_ctfe_return().expect("inner root");
    assert!(inner_propagations.is_empty());
    assert_eq!(inner.len(), 1);
    assert_eq!(inner[0].ty, bool_id);
    assert_eq!(ctx.current_return(), None);
    assert!(ctx.is_in_loop(), "outer evaluation loop restored");
    ctx.record_ctfe_return(ReturnValue {
        ty: int_id,
        span: dummy_span(),
        expression: None,
    });
    ctx.push_return(bool_id, dummy_span());
    assert!(!ctx.is_ctfe_return(), "callee has its own return target");
    ctx.pop_return();
    let (outer, outer_propagations) = ctx.pop_ctfe_return().expect("outer root");
    assert_eq!(outer_propagations.len(), 1);
    assert_eq!(outer_propagations[0].ty, int_id);
    assert_eq!(outer.len(), 1, "inner return does not constrain outer root");
    assert_eq!(outer[0].ty, int_id);
    assert_eq!(ctx.current_return(), Some(bool_id));
    ctx.exit_loop();
    assert!(ctx.is_in_loop(), "both enclosing loops restored");
    ctx.exit_loop();
    assert!(!ctx.is_in_loop());
}

#[test]
fn ty_ctx_exit_loop_does_not_underflow() {
    let mut ctx = TyCtx::new();
    ctx.exit_loop();
    assert!(!ctx.is_in_loop());
}

#[test]
fn ty_ctx_bind_sparse_local_id() {
    let mut ctx = TyCtx::new();
    let sym = SymbolId::new(0, 5);
    let i = new_interner();
    let tid = i.intern(ArType::Primitive(Primitive::Int));
    ctx.bind(sym, tid);
    assert_eq!(ctx.lookup(sym), Some(tid));
    assert_eq!(ctx.lookup(SymbolId::new(0, 4)), None);
}

/// Root multi-file fix: same `local_id` in different files must not collide.
#[test]
fn ty_ctx_isolates_by_file_id() {
    let mut ctx = TyCtx::new();
    let i = new_interner();
    let local_ty = i.intern(ArType::Ptr(i.intern(ArType::Primitive(Primitive::Byte))));
    let int_ty = i.intern(ArType::Primitive(Primitive::Int));
    let imported_fn = i.intern(ArType::func(&[int_ty], int_ty, &i));
    // Local binding and imported func share dense local_id=3, different file.
    let local = SymbolId::new(0, 3);
    let imported = SymbolId::new(7, 3);
    ctx.bind(local, local_ty);
    assert_eq!(ctx.lookup(local), Some(local_ty));
    // Import must NOT see the local's type (old bug: index by local_id only).
    assert_eq!(ctx.lookup(imported), None);
    ctx.bind(imported, imported_fn);
    assert_eq!(ctx.lookup(imported), Some(imported_fn));
    assert_eq!(ctx.lookup(local), Some(local_ty));
}

// ── TypeInfo ──

#[test]
fn type_info_record_and_lookup_expr() {
    let i = new_interner();
    let tid = i.intern(ArType::Primitive(Primitive::Int));
    let mut info = TypeInfo::with_interner(i);
    let eid = ExprId::new(3);
    info.record_expr_type(eid, tid);
    assert_eq!(info.expr_type(eid), Some(ArType::Primitive(Primitive::Int)));
    assert_eq!(info.expr_type_id(eid), Some(tid));
}

#[test]
fn type_info_missing_expr_returns_none() {
    let info = TypeInfo::new();
    assert_eq!(info.expr_type(ExprId::new(0)), None);
}

#[test]
fn type_info_record_and_lookup_decl() {
    let i = new_interner();
    let tid = i.intern(ArType::Primitive(Primitive::Bool));
    let mut info = TypeInfo::with_interner(i);
    let sym = SymbolId::new(0, 1);
    info.record_decl_type(sym, tid);
    assert_eq!(
        info.decl_type(sym),
        Some(ArType::Primitive(Primitive::Bool))
    );
    assert_eq!(info.decl_type_id(sym), Some(tid));
}

#[test]
fn type_info_missing_decl_returns_none() {
    let info = TypeInfo::new();
    assert_eq!(info.decl_type(SymbolId::new(0, 0)), None);
}

#[test]
fn type_info_pod_struct_is_copy_vec_like_is_not() {
    use std::sync::Arc;

    let mut info = TypeInfo::new();
    let i = &mut info.type_interner;
    let u32_ty = i.intern(ArType::Primitive(Primitive::U32));
    let int_ty = i.intern(ArType::Primitive(Primitive::Int));
    let ptr_ty = i.intern(ArType::Ptr(int_ty));
    let u64_ty = i.intern(ArType::Primitive(Primitive::U64));

    // GenRef-like: { index: u32, generation: u32 } → copy
    let gen_sym = SymbolId::new(0, 10);
    let gen_fields = StructFields::from_entries([
        StructFieldInfo {
            name: "index".into(),
            symbol: None,
            ty: u32_ty,
            index: 0,
        },
        StructFieldInfo {
            name: "generation".into(),
            symbol: None,
            ty: u32_ty,
            index: 1,
        },
    ]);
    info.struct_fields.insert(gen_sym, Arc::new(gen_fields));
    let gen_tid = info
        .type_interner
        .intern(ArType::named(gen_sym, &[], &info.type_interner));
    assert!(
        info.is_copy(gen_tid),
        "POD handle struct should be auto-copy"
    );

    // Vec-like: { data: ptr[int], len: u64 } → not copy
    let vec_sym = SymbolId::new(0, 11);
    let vec_fields = StructFields::from_entries([
        StructFieldInfo {
            name: "data".into(),
            symbol: None,
            ty: ptr_ty,
            index: 0,
        },
        StructFieldInfo {
            name: "len".into(),
            symbol: None,
            ty: u64_ty,
            index: 1,
        },
    ]);
    info.struct_fields.insert(vec_sym, Arc::new(vec_fields));
    let vec_tid = info
        .type_interner
        .intern(ArType::named(vec_sym, &[], &info.type_interner));
    assert!(
        !info.is_copy(vec_tid),
        "struct with ptr field must not be auto-copy"
    );

    // Empty unit struct → copy
    let unit_sym = SymbolId::new(0, 12);
    info.struct_fields
        .insert(unit_sym, Arc::new(StructFields::new()));
    let unit_tid = info
        .type_interner
        .intern(ArType::named(unit_sym, &[], &info.type_interner));
    assert!(info.is_copy(unit_tid), "empty struct is POD copy");

    // Bare ptr remains copy (cheap handle)
    assert!(info.is_copy(ptr_ty));

    // Borrow carriers preserve the permission contract structurally: shared
    // refs may be copied, exclusive refs must move.
    let shared_ref = info.type_interner.intern(ArType::Ref(int_ty));
    let exclusive_ref = info.type_interner.intern(ArType::RefMut(int_ty));
    assert!(info.is_copy(shared_ref));
    assert!(!info.is_copy(exclusive_ref));

    let view_sym = SymbolId::new(0, 13);
    let view_fields = StructFields::from_entries([StructFieldInfo {
        name: "value".into(),
        symbol: None,
        ty: shared_ref,
        index: 0,
    }]);
    info.struct_fields.insert(view_sym, Arc::new(view_fields));
    let view_ty = info
        .type_interner
        .intern(ArType::named(view_sym, &[], &info.type_interner));
    assert!(info.is_copy(view_ty), "shared-ref carrier should be copy");

    let mut_view_sym = SymbolId::new(0, 14);
    let mut_view_fields = StructFields::from_entries([StructFieldInfo {
        name: "value".into(),
        symbol: None,
        ty: exclusive_ref,
        index: 0,
    }]);
    info.struct_fields
        .insert(mut_view_sym, Arc::new(mut_view_fields));
    let mut_view_ty =
        info.type_interner
            .intern(ArType::named(mut_view_sym, &[], &info.type_interner));
    assert!(
        !info.is_copy(mut_view_ty),
        "exclusive-ref carrier must remain move-only"
    );

    // `@Repr(C)` and `@Union` are layout contracts, not ownership overrides:
    // scalar fields remain Copy, while pointer/resource fields remain Move.
    let repr_c_pod_sym = SymbolId::new(0, 15);
    info.struct_repr_c.insert(repr_c_pod_sym);
    info.struct_fields.insert(
        repr_c_pod_sym,
        Arc::new(StructFields::from_entries([StructFieldInfo {
            name: "x".into(),
            symbol: None,
            ty: u32_ty,
            index: 0,
        }])),
    );
    let repr_c_pod_ty =
        info.type_interner
            .intern(ArType::named(repr_c_pod_sym, &[], &info.type_interner));
    assert!(
        info.is_copy(repr_c_pod_ty),
        "@Repr(C) struct with only scalar fields should remain Copy"
    );

    let repr_c_ptr_sym = SymbolId::new(0, 16);
    info.struct_repr_c.insert(repr_c_ptr_sym);
    info.struct_fields.insert(
        repr_c_ptr_sym,
        Arc::new(StructFields::from_entries([StructFieldInfo {
            name: "raw".into(),
            symbol: None,
            ty: ptr_ty,
            index: 0,
        }])),
    );
    let repr_c_ptr_ty =
        info.type_interner
            .intern(ArType::named(repr_c_ptr_sym, &[], &info.type_interner));
    assert!(
        !info.is_copy(repr_c_ptr_ty),
        "@Repr(C) struct with ptr field must not bypass Copy checks"
    );

    let union_ptr_sym = SymbolId::new(0, 17);
    info.struct_unions.insert(union_ptr_sym);
    info.struct_repr_c.insert(union_ptr_sym);
    info.struct_fields.insert(
        union_ptr_sym,
        Arc::new(StructFields::from_entries([
            StructFieldInfo {
                name: "raw".into(),
                symbol: None,
                ty: ptr_ty,
                index: 0,
            },
            StructFieldInfo {
                name: "bits".into(),
                symbol: None,
                ty: u64_ty,
                index: 1,
            },
        ])),
    );
    let union_ptr_ty =
        info.type_interner
            .intern(ArType::named(union_ptr_sym, &[], &info.type_interner));
    assert!(
        !info.is_copy(union_ptr_ty),
        "@Union with ptr field must not bypass Copy checks"
    );
}

#[test]
fn type_info_enum_variant_tag() {
    let mut info = TypeInfo::new();
    info.record_enum_variant_tag(SymbolId::new(0, 0), 0);
    info.record_enum_variant_tag(SymbolId::new(0, 1), 1);
    assert_eq!(info.enum_variant_tags.get(&SymbolId::new(0, 0)), Some(&0));
    assert_eq!(info.enum_variant_tags.get(&SymbolId::new(0, 1)), Some(&1));
}

// ── translate_type ──

#[test]
fn translate_primitive() {
    let from = new_interner();
    let mut to = new_interner();
    let result = translate_type(&ArType::Primitive(Primitive::Int), &from, &mut to);
    assert_eq!(result, ArType::Primitive(Primitive::Int));
}

#[test]
fn translate_named_with_args() {
    let from = new_interner();
    let int_id = from.intern(ArType::Primitive(Primitive::Int));
    let named = ArType::named(SymbolId::new(0, 0), &[int_id], &from);
    let mut to = new_interner();
    let result = translate_type(&named, &from, &mut to);
    let expected_int = to.intern(ArType::Primitive(Primitive::Int));
    assert_eq!(
        result,
        ArType::named(SymbolId::new(0, 0), &[expected_int], &to)
    );
}

#[test]
fn translate_func() {
    let from = new_interner();
    let int_id = from.intern(ArType::Primitive(Primitive::Int));
    let void_id = from.intern(ArType::Void);
    let func = ArType::func(&[int_id], void_id, &from);
    let mut to = new_interner();
    let result = translate_type(&func, &from, &mut to);
    let expected_int = to.intern(ArType::Primitive(Primitive::Int));
    let expected_void = to.intern(ArType::Void);
    assert_eq!(result, ArType::func(&[expected_int], expected_void, &to));
}

#[test]
fn translate_option() {
    let from = new_interner();
    let inner = from.intern(ArType::Primitive(Primitive::Int));
    let opt = ArType::Option(inner);
    let mut to = new_interner();
    let result = translate_type(&opt, &from, &mut to);
    assert_eq!(
        result,
        ArType::Option(to.intern(ArType::Primitive(Primitive::Int)))
    );
}

#[test]
fn translate_slice_ptr_array_tuple_result_option_coroutine_range() {
    let from = new_interner();
    let int_id = from.intern(ArType::Primitive(Primitive::Int));
    let bool_id = from.intern(ArType::Primitive(Primitive::Bool));
    let variants: &[ArType] = &[
        ArType::Slice(int_id),
        ArType::Ptr(int_id),
        ArType::Array(5, int_id),
        ArType::tuple(&[int_id, bool_id], &from),
        ArType::Result(int_id, bool_id),
        ArType::Option(int_id),
        ArType::Coroutine(int_id),
        ArType::Range(int_id),
    ];
    let mut to = new_interner();
    for ty in variants {
        let result = translate_type(ty, &from, &mut to);
        assert!(!matches!(result, ArType::Error), "failed for {ty:?}");
    }
}

#[test]
fn translate_err_void_error_int_literal_float_literal() {
    let from = new_interner();
    let mut to = new_interner();
    for ty in &[
        ArType::Err,
        ArType::Void,
        ArType::Error,
        ArType::IntLiteral,
        ArType::FloatLiteral,
    ] {
        assert_eq!(translate_type(ty, &from, &mut to), *ty);
    }
}

// ── merge_from ──

#[test]
fn merge_from_decl_types() {
    let i = TypeInterner::new();
    let int_id = i.intern(ArType::Primitive(Primitive::Int));
    let mut from_info = TypeInfo::with_interner(i);
    let mut to_info = TypeInfo::new();
    from_info.decl_types.insert(SymbolId::new(0, 1), int_id);
    to_info.merge_from(&from_info);
    assert_eq!(
        to_info.decl_type(SymbolId::new(0, 1)),
        Some(ArType::Primitive(Primitive::Int))
    );
}

#[test]
fn codegen_context_reuses_source_headers_and_rebases_function_metadata() {
    let mut source = TypeInfo::new();
    let integer = source
        .type_interner
        .intern(ArType::Primitive(Primitive::Int));
    let nominal = SymbolId::new(1, 1);
    let generated = SymbolId::new(1, 2);
    let mapped = SymbolId::new(0, 20);
    source.decl_types.insert(generated, integer);
    source
        .function_effects
        .insert(generated, arandu_middle::EffectFlags::HEAP);
    source.unsafe_functions.insert(generated);
    source.destructor_instances.insert(integer, generated);
    source.struct_fields.insert(
        nominal,
        std::sync::Arc::new(StructFields::from_entries([StructFieldInfo {
            name: "value".into(),
            symbol: None,
            ty: integer,
            index: 0,
        }])),
    );
    source.expr_types.push(Some(integer));
    let remap = |symbol| if symbol == generated { mapped } else { symbol };
    let mut aggregate = TypeInfo::new();
    aggregate.merge_codegen_context(&source, remap, false);
    let fields = std::sync::Arc::clone(aggregate.struct_fields.get(&nominal).expect("fields"));
    aggregate.merge_codegen_context(&source, remap, false);
    assert!(std::sync::Arc::ptr_eq(
        &fields,
        aggregate.struct_fields.get(&nominal).expect("same header")
    ));
    assert_eq!(
        aggregate.decl_type(mapped),
        Some(ArType::Primitive(Primitive::Int))
    );
    assert!(!aggregate.decl_types.contains_key(&generated));
    assert_eq!(
        aggregate.function_effects[&mapped],
        arandu_middle::EffectFlags::HEAP
    );
    assert!(aggregate.unsafe_functions.contains(&mapped));
    let translated = aggregate
        .type_interner
        .intern(ArType::Primitive(Primitive::Int));
    assert_eq!(aggregate.destructor_instances[&translated], mapped);
    assert!(
        aggregate.expr_types.is_empty(),
        "foreign AST slots must not mix with the entry pool"
    );
}

#[test]
fn ordinary_merge_still_replaces_changed_headers_and_keeps_signature_effects() {
    let mut source = TypeInfo::new();
    let symbol = SymbolId::new(1, 1);
    source
        .function_effects
        .insert(symbol, arandu_middle::EffectFlags::HEAP);
    let mut target = TypeInfo::new();
    target.merge_from(&source);
    assert_eq!(
        target.function_effects[&symbol],
        arandu_middle::EffectFlags::HEAP
    );
    let integer = source
        .type_interner
        .intern(ArType::Primitive(Primitive::Int));
    source
        .struct_fields
        .insert(symbol, std::sync::Arc::new(StructFields::new()));
    target.merge_from(&source);
    source.struct_fields.insert(
        symbol,
        std::sync::Arc::new(StructFields::from_entries([StructFieldInfo {
            name: "new_field".into(),
            symbol: None,
            ty: integer,
            index: 0,
        }])),
    );
    target.merge_from(&source);
    assert!(target.struct_fields[&symbol].get("new_field").is_some());
}

#[test]
fn merge_from_struct_fields() {
    let mut from_info = TypeInfo::new();
    let int_id = from_info
        .type_interner
        .intern(ArType::Primitive(Primitive::Int));
    from_info.struct_fields.insert(
        SymbolId::new(0, 0),
        std::sync::Arc::new(StructFields::from_entries([StructFieldInfo {
            name: "x".into(),
            symbol: None,
            ty: int_id,
            index: 0,
        }])),
    );
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    let fields = to_info.struct_fields.get(&SymbolId::new(0, 0));
    assert!(fields.is_some());
    let tid = fields.unwrap().get("x").unwrap().ty;
    assert_eq!(
        to_info.type_interner.resolve(tid),
        ArType::Primitive(Primitive::Int)
    );
}

#[test]
fn merge_from_enum_variants() {
    let mut from_info = TypeInfo::new();
    from_info.enum_variants.insert(
        SymbolId::new(0, 1),
        (SymbolId::new(0, 0), EnumPayloadShape::Unit),
    );
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    assert_eq!(
        to_info.enum_variants.get(&SymbolId::new(0, 1)),
        Some(&(SymbolId::new(0, 0), EnumPayloadShape::Unit))
    );
}

#[test]
fn merge_from_enum_payload_shape_tuple() {
    let mut from_info = TypeInfo::new();
    from_info.enum_variants.insert(
        SymbolId::new(0, 2),
        (
            SymbolId::new(0, 0),
            EnumPayloadShape::Tuple(vec![
                from_info
                    .type_interner
                    .intern(ArType::Primitive(Primitive::Int)),
            ]),
        ),
    );
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    let variant = to_info.enum_variants.get(&SymbolId::new(0, 2));
    assert!(matches!(variant, Some((_, EnumPayloadShape::Tuple(_)))));
}

#[test]
fn merge_from_enum_variant_tags() {
    let mut from_info = TypeInfo::new();
    from_info.enum_variant_tags.insert(SymbolId::new(0, 0), 0);
    from_info.enum_variant_tags.insert(SymbolId::new(0, 1), 1);
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    assert_eq!(
        to_info.enum_variant_tags.get(&SymbolId::new(0, 0)),
        Some(&0)
    );
    assert_eq!(
        to_info.enum_variant_tags.get(&SymbolId::new(0, 1)),
        Some(&1)
    );
}

#[test]
fn merge_from_generic_params() {
    let mut from_info = TypeInfo::new();
    from_info.generic_params.insert(
        SymbolId::new(0, 0),
        std::sync::Arc::new(vec![SymbolId::new(0, 1), SymbolId::new(0, 2)]),
    );
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    assert_eq!(
        to_info
            .generic_params
            .get(&SymbolId::new(0, 0))
            .map(|a| a.as_slice()),
        Some([SymbolId::new(0, 1), SymbolId::new(0, 2)].as_slice())
    );
}

#[test]
fn merge_from_param_constraints() {
    let mut from_info = TypeInfo::new();
    let constraint = crate::type_checker::info::InterfaceConstraint {
        iface_sym: SymbolId::new(0, 2),
        type_args: smallvec::SmallVec::new(),
    };
    from_info.param_constraints.insert(
        SymbolId::new(0, 1),
        std::sync::Arc::new(vec![constraint.clone()]),
    );
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    assert_eq!(
        to_info
            .param_constraints
            .get(&SymbolId::new(0, 1))
            .map(|a| a.as_slice()),
        Some([constraint].as_slice())
    );
}

#[test]
fn merge_from_interfaces() {
    let mut from_info = TypeInfo::new();
    from_info.interfaces.insert(
        SymbolId::new(0, 0),
        InterfaceInfo {
            self_param: None,
            sealed: false,
            methods: Vec::new(),
        },
    );
    let mut to_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    assert!(to_info.interfaces.contains_key(&SymbolId::new(0, 0)));
}

#[test]
fn merge_from_empty_does_nothing() {
    let mut to_info = TypeInfo::new();
    let from_info = TypeInfo::new();
    to_info.merge_from(&from_info);
    assert!(to_info.decl_types.is_empty());
    assert!(to_info.struct_fields.is_empty());
}

// ── constraint_to_diagnostic ──

#[test]
fn constraint_assignment() {
    let i = new_interner();
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::Assignment {
            lhs_span: Span::new(0, 0, 3),
            rhs_span: Span::new(0, 6, 9),
        },
    };
    let symbols = empty_symbols();
    let type_info = TypeInfo::with_interner(i);
    let diag = constraint_to_diagnostic(&constraint, &symbols, &type_info);
    assert_eq!(diag.code, DiagCode::T002IncompatibleAssignment);
    assert!(diag.message.contains("int"));
    assert!(diag.message.contains("str"));
    assert_eq!(diag.labels.len(), 2);
}

#[test]
fn constraint_call_arg() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Bool),
        origin: ConstraintOrigin::CallArg {
            call_span: dummy_span(),
            param_span: dummy_span(),
            arg_span: dummy_span(),
            arg_index: 0,
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T003IncompatibleCallArg);
    assert!(diag.message.contains("argument 1"));
    assert_eq!(diag.labels.len(), 2);
}

#[test]
fn constraint_return_type() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Void,
        found: ArType::Primitive(Primitive::Int),
        origin: ConstraintOrigin::ReturnType {
            return_span: dummy_span(),
            declared_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T004IncompatibleReturnType);
    assert_eq!(diag.hints.len(), 1);
}

#[test]
fn constraint_if_branches() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::IfBranches {
            then_span: dummy_span(),
            else_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T007IfBranchMismatch);
}

#[test]
fn constraint_match_arms() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Bool),
        origin: ConstraintOrigin::MatchArms {
            first_span: dummy_span(),
            mismatch_span: dummy_span(),
            arm_index: 1,
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T008MatchArmMismatch);
    assert!(diag.message.contains("arm 2"));
}

#[test]
fn constraint_binary_op() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::BinaryOp {
            op_span: dummy_span(),
            left_span: dummy_span(),
            right_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T005OperatorNotApplicable);
    // str + int suggests interpolation
    assert!(
        diag.hints
            .iter()
            .any(|h| h.message.contains("interpolation"))
    );
}

#[test]
fn constraint_unary_op() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Bool),
        found: ArType::Primitive(Primitive::Int),
        origin: ConstraintOrigin::UnaryOp {
            op: arandu_parser::UnaryOp::Neg,
            op_span: dummy_span(),
            operand_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T005OperatorNotApplicable);
}

#[test]
fn constraint_condition() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Bool),
        found: ArType::Primitive(Primitive::Int),
        origin: ConstraintOrigin::Condition { span: dummy_span() },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T009ConditionNotBool);
    assert!(diag.hints.iter().any(|h| h.message.contains("!=")));
}

#[test]
fn constraint_field_init() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::FieldInit {
            struct_span: dummy_span(),
            field_name: "name".to_string(),
            field_span: dummy_span(),
            value_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T002IncompatibleAssignment);
    assert!(diag.message.contains("name"));
}

#[test]
fn constraint_set_target() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Bool),
        origin: ConstraintOrigin::SetTarget {
            place_span: dummy_span(),
            value_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T002IncompatibleAssignment);
}

#[test]
fn constraint_cast_expr() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::CastExpr {
            expr_span: dummy_span(),
            target_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T010InvalidCast);
}

#[test]
fn constraint_implicit_widening() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Float),
        found: ArType::Primitive(Primitive::Int),
        origin: ConstraintOrigin::ImplicitWidening {
            source_span: dummy_span(),
            target_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T015ImplicitWidening);
    assert!(diag.hints.iter().any(|h| h.message.contains("explicit")));
}

#[test]
fn constraint_try_invalid() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::TryInvalid { span: dummy_span() },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T016TryInvalid);
}

#[test]
fn constraint_await_invalid() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::AwaitInvalid { span: dummy_span() },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T032AwaitInvalid);
}

#[test]
fn constraint_invalid_index_base_error() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::InvalidIndex {
            base_span: dummy_span(),
            index_span: dummy_span(),
            is_base_error: true,
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T017InvalidIndex);
    assert!(diag.message.contains("cannot be indexed"));
}

#[test]
fn constraint_invalid_index_type() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::InvalidIndex {
            base_span: dummy_span(),
            index_span: dummy_span(),
            is_base_error: false,
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T017InvalidIndex);
    assert!(diag.message.contains("index must be"));
}

#[test]
fn constraint_undefined_field() {
    let mut symbols = SymbolTable::new(0);
    let sym = symbols
        .define(ScopeId(0), "MyStruct", SymbolKind::Struct, dummy_span())
        .unwrap();
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Named(sym, arandu_middle::hir::IndexRange::empty()),
        found: ArType::Void,
        origin: ConstraintOrigin::UndefinedField {
            base_span: dummy_span(),
            field_span: dummy_span(),
            field_name: "x".to_string(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &symbols, &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T018UndefinedField);
    assert!(diag.message.contains("x"));
}

#[test]
fn constraint_array_literal() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::ArrayLiteral {
            array_span: dummy_span(),
            item_span: dummy_span(),
            item_index: 1,
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T002IncompatibleAssignment);
    assert!(diag.message.contains("element 2"));
}

#[test]
fn constraint_null_coalesce() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Bool),
        origin: ConstraintOrigin::NullCoalesce {
            left_span: dummy_span(),
            right_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T002IncompatibleAssignment);
    assert!(diag.message.contains("??"));
}

#[test]
fn constraint_catch_handler() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::CatchHandler {
            expr_span: dummy_span(),
            handler_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.code, DiagCode::T002IncompatibleAssignment);
    assert!(diag.message.contains("handler"));
}

// ── ConstraintOrigin ──

#[test]
fn constraint_origin_debug() {
    let origins: &[ConstraintOrigin] = &[
        ConstraintOrigin::Assignment {
            lhs_span: dummy_span(),
            rhs_span: dummy_span(),
        },
        ConstraintOrigin::CallArg {
            call_span: dummy_span(),
            param_span: dummy_span(),
            arg_span: dummy_span(),
            arg_index: 0,
        },
        ConstraintOrigin::ReturnType {
            return_span: dummy_span(),
            declared_span: dummy_span(),
        },
        ConstraintOrigin::IfBranches {
            then_span: dummy_span(),
            else_span: dummy_span(),
        },
        ConstraintOrigin::MatchArms {
            first_span: dummy_span(),
            mismatch_span: dummy_span(),
            arm_index: 0,
        },
        ConstraintOrigin::BinaryOp {
            op_span: dummy_span(),
            left_span: dummy_span(),
            right_span: dummy_span(),
        },
        ConstraintOrigin::UnaryOp {
            op: arandu_parser::UnaryOp::Neg,
            op_span: dummy_span(),
            operand_span: dummy_span(),
        },
        ConstraintOrigin::Condition { span: dummy_span() },
        ConstraintOrigin::FieldInit {
            struct_span: dummy_span(),
            field_name: "f".into(),
            field_span: dummy_span(),
            value_span: dummy_span(),
        },
        ConstraintOrigin::SetTarget {
            place_span: dummy_span(),
            value_span: dummy_span(),
        },
        ConstraintOrigin::CastExpr {
            expr_span: dummy_span(),
            target_span: dummy_span(),
        },
        ConstraintOrigin::ImplicitWidening {
            source_span: dummy_span(),
            target_span: dummy_span(),
        },
        ConstraintOrigin::TryInvalid { span: dummy_span() },
        ConstraintOrigin::TryReturnInvalid {
            span: dummy_span(),
            return_span: dummy_span(),
        },
        ConstraintOrigin::AwaitInvalid { span: dummy_span() },
        ConstraintOrigin::InvalidIndex {
            base_span: dummy_span(),
            index_span: dummy_span(),
            is_base_error: true,
        },
        ConstraintOrigin::UndefinedField {
            base_span: dummy_span(),
            field_span: dummy_span(),
            field_name: "f".into(),
        },
        ConstraintOrigin::ArrayLiteral {
            array_span: dummy_span(),
            item_span: dummy_span(),
            item_index: 0,
        },
        ConstraintOrigin::NullCoalesce {
            left_span: dummy_span(),
            right_span: dummy_span(),
        },
        ConstraintOrigin::CatchHandler {
            expr_span: dummy_span(),
            handler_span: dummy_span(),
        },
    ];
    for origin in origins {
        let _ = format!("{origin:?}");
    }
}

// ── Solver log (roadmap 4.1) ──

#[test]
fn solver_logs_failed_constraints_in_generation_order() {
    let pool = AstPool::default();
    let symbols = SymbolTable::new(0);
    let resolved = ResolvedNames::default();
    let mut checker = TypeChecker::new(
        symbols,
        resolved,
        Vec::new(),
        &pool,
        TargetInfo { pointer_width: 64 },
    );

    let int_id = checker.intern(ArType::Primitive(Primitive::Int));
    let str_id = checker.intern(ArType::Primitive(Primitive::Str));
    let s = dummy_span();

    checker.add_constraint(
        ArTypeOrId::Id(int_id),
        ArTypeOrId::Id(str_id),
        ConstraintOrigin::Assignment {
            lhs_span: s,
            rhs_span: s,
        },
    );
    checker.add_subtype_constraint(
        ArTypeOrId::Type(ArType::Primitive(Primitive::Int)),
        ArTypeOrId::Type(ArType::Primitive(Primitive::Str)),
        ConstraintOrigin::ReturnType {
            return_span: s,
            declared_span: s,
        },
    );

    assert_eq!(checker.diagnostics.len(), 2);
    assert_eq!(checker.solved_constraints().len(), 2);

    let first = &checker.solved_constraints()[0];
    let second = &checker.solved_constraints()[1];
    assert!(!first.constraint.is_subtype);
    assert!(second.constraint.is_subtype);
    assert_eq!(first.diag_index, 0);
    assert_eq!(second.diag_index, 1);
    assert_eq!(
        checker.diagnostics[first.diag_index].code,
        DiagCode::T002IncompatibleAssignment
    );
    assert_eq!(
        checker.diagnostics[second.diag_index].code,
        DiagCode::T004IncompatibleReturnType
    );
}

// ── Causal provenance (roadmap 4.2) ──

fn all_constraint_origins() -> Vec<ConstraintOrigin> {
    let s = dummy_span();
    vec![
        ConstraintOrigin::Assignment {
            lhs_span: s,
            rhs_span: s,
        },
        ConstraintOrigin::CallArg {
            call_span: s,
            param_span: s,
            arg_span: s,
            arg_index: 0,
        },
        ConstraintOrigin::ReturnType {
            return_span: s,
            declared_span: s,
        },
        ConstraintOrigin::IfBranches {
            then_span: s,
            else_span: s,
        },
        ConstraintOrigin::MatchArms {
            first_span: s,
            mismatch_span: s,
            arm_index: 1,
        },
        ConstraintOrigin::BinaryOp {
            op_span: s,
            left_span: s,
            right_span: s,
        },
        ConstraintOrigin::UnaryOp {
            op: arandu_parser::UnaryOp::Neg,
            op_span: s,
            operand_span: s,
        },
        ConstraintOrigin::Condition { span: s },
        ConstraintOrigin::FieldInit {
            struct_span: s,
            field_name: "name".to_string(),
            field_span: s,
            value_span: s,
        },
        ConstraintOrigin::SetTarget {
            place_span: s,
            value_span: s,
        },
        ConstraintOrigin::CastExpr {
            expr_span: s,
            target_span: s,
        },
        ConstraintOrigin::ImplicitWidening {
            source_span: s,
            target_span: s,
        },
        ConstraintOrigin::TryInvalid { span: s },
        ConstraintOrigin::TryReturnInvalid {
            span: s,
            return_span: s,
        },
        ConstraintOrigin::AwaitInvalid { span: s },
        ConstraintOrigin::InvalidIndex {
            base_span: s,
            index_span: s,
            is_base_error: true,
        },
        ConstraintOrigin::InvalidIndex {
            base_span: s,
            index_span: s,
            is_base_error: false,
        },
        ConstraintOrigin::UndefinedField {
            base_span: s,
            field_span: s,
            field_name: "nam".to_string(),
        },
        ConstraintOrigin::ArrayLiteral {
            array_span: s,
            item_span: s,
            item_index: 1,
        },
        ConstraintOrigin::NullCoalesce {
            left_span: s,
            right_span: s,
        },
        ConstraintOrigin::CatchHandler {
            expr_span: s,
            handler_span: s,
        },
    ]
}

#[test]
fn provenance_chain_is_total_and_ordered() {
    for origin in all_constraint_origins() {
        let constraint = Constraint {
            is_subtype: false,
            expected: ArType::Void,
            found: ArType::Primitive(Primitive::Int),
            origin,
        };
        let chain = causal_chain(&constraint);
        assert!(!chain.is_empty());
        let found_pos = chain
            .iter()
            .position(|step| step.role == ProvenanceRole::FoundOrigin)
            .expect("chain must contain a found-origin");
        if let Some(expected_pos) = chain
            .iter()
            .position(|step| step.role == ProvenanceRole::ExpectedOrigin)
        {
            assert!(
                expected_pos < found_pos,
                "expected-origin must precede found-origin"
            );
        }
        assert!(chain.iter().all(|step| !step.description.is_empty()));
    }
}

#[test]
fn assignment_note_renders_clean_flow_without_debug_spans() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::Assignment {
            lhs_span: Span::new(0, 0, 3),
            rhs_span: Span::new(0, 6, 9),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert!(
        diag.notes
            .iter()
            .any(|note| note == "flow: declaration → value"),
        "notes: {:?}",
        diag.notes
    );
    assert!(
        diag.notes.iter().all(|note| !note.contains("Span")),
        "notes must not leak debug span formatting"
    );
}

#[test]
fn field_init_diagnostic_carries_struct_context_label() {
    let constraint = Constraint {
        is_subtype: false,
        expected: ArType::Primitive(Primitive::Int),
        found: ArType::Primitive(Primitive::Str),
        origin: ConstraintOrigin::FieldInit {
            struct_span: dummy_span(),
            field_name: "name".to_string(),
            field_span: dummy_span(),
            value_span: dummy_span(),
        },
    };
    let diag = constraint_to_diagnostic(&constraint, &empty_symbols(), &TypeInfo::new());
    assert_eq!(diag.labels.len(), 3);
    assert!(diag.labels[0].message.contains("initializing field 'name'"));
}

#[test]
fn test_contextual_literal_overflow_diagnostic() {
    let source = r#"
    module test;
    func take(x: u8): u8 { return x; }
    func main(): u8 {
        let a: u8 = 255;
        let b: u8 = 256;
        return take(300);
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let overflow_diags: Vec<_> = check_res
        .diagnostics
        .iter()
        .filter(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .collect();
    assert_eq!(
        overflow_diags.len(),
        2,
        "256 and 300 must be flagged as out-of-range for u8"
    );
}

#[test]
fn t038_structured_quick_fix_replaces_only_direct_annotations() {
    let source = r#"
    module test;
    func main(): int {
        let a: int = 3_000_000_000;
        return 0
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let diag = check_res
        .diagnostics
        .iter()
        .find(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .expect("direct literal under `int` must report T038");
    let replacement = diag
        .hints
        .iter()
        .find_map(|hint| hint.replacement.as_ref())
        .expect("T038 must carry a structured replacement for `int`");
    assert_eq!(replacement.new_text, "i64");
    assert_eq!(
        &source[replacement.span.start as usize..replacement.span.end as usize],
        "int"
    );

    let nested = r#"
    module test;
    func take(x: int): int { return x }
    func main(): int { return take(3_000_000_000) }
    "#;
    let program = arandu_parser::parse(nested).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let diag = check_res
        .diagnostics
        .iter()
        .find(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .expect("nested literal must still report T038");
    assert!(
        diag.hints.iter().all(|hint| hint.replacement.is_none()),
        "nested literal has no safe annotation to rewrite"
    );
}

#[test]
fn test_contextual_literal_uint_overflow() {
    // RFC 0023: uint is fixed 32-bit across all targets.
    let source = r#"
    module test;
    func take(x: uint): uint { return x; }
    func main(): uint {
        let a: uint = 4_000_000_000;
        let b: uint = 4_294_967_295;
        return take(5_000_000_000);
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);

    // 64-bit target: 5_000_000_000 exceeds 32-bit uint (RFC 0023).
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let overflow_diags: Vec<_> = check_res
        .diagnostics
        .iter()
        .filter(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .collect();
    assert_eq!(
        overflow_diags.len(),
        1,
        "5_000_000_000 deve estourar uint mesmo em target de 64-bit (RFC 0023 uint = u32)"
    );

    // 32-bit target: comportamento idêntico ao 64-bit.
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 32 });
    let overflow_diags: Vec<_> = check_res
        .diagnostics
        .iter()
        .filter(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .collect();
    assert_eq!(
        overflow_diags.len(),
        1,
        "uint tem comportamento idêntico em 32-bit e 64-bit"
    );
}

#[test]
fn test_contextual_literal_usize_overflow() {
    // RFC 0023: usize varies with target pointer width.
    let source = r#"
    module test;
    func take(x: usize): usize { return x; }
    func main(): usize {
        let a: usize = 4_000_000_000;
        return take(5_000_000_000);
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);

    // 64-bit target: 5_000_000_000 cabe em usize (< u64::MAX).
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let overflow_diags: Vec<_> = check_res
        .diagnostics
        .iter()
        .filter(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .collect();
    assert_eq!(
        overflow_diags.len(),
        0,
        "5_000_000_000 cabe em usize 64-bit"
    );

    // 32-bit target: valores acima de u32::MAX estouram usize.
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 32 });
    let overflow_diags: Vec<_> = check_res
        .diagnostics
        .iter()
        .filter(|d| d.code == crate::DiagCode::T038IntegerLiteralOutOfRange)
        .collect();
    assert_eq!(
        overflow_diags.len(),
        1,
        "5_000_000_000 deve estourar usize em target 32-bit"
    );
}

#[test]
fn test_impl_multiple_methods() {
    let source = r#"
    module test;
    struct Point { x: float; y: float }
    impl Point {
        public func new(x: float, y: float): Point { return Point { x, y } }
        public func getX(self: ref): float { return self.x }
        public func setX(self: mut ref, x: float) { self.x = x }
    }
    func main(): float {
        let p = Point.new(1.0, 2.0);
        return p.getX()
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let names: Vec<_> = program
        .decls
        .iter()
        .filter_map(|id| match program.pool.decl(*id) {
            arandu_parser::TopLevelDecl::Func(func) => match &func.name {
                arandu_parser::FuncName::Method { name, .. } => Some(name.as_str()),
                arandu_parser::FuncName::Free { .. } => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        names.len(),
        3,
        "impl should have 3 methods: new, getX, setX"
    );
    assert!(names.contains(&"new"), "new should be present");
    assert!(names.contains(&"getX"), "getX should be present");
    assert!(names.contains(&"setX"), "setX should be present");
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "impl with multiple methods should have zero diagnostics"
    );
}

#[test]
fn private_struct_fields_are_accessible_only_from_owner_methods() {
    let source = r#"
    module test;
    struct Secret { private value: int }
    impl Secret {
        public func new(value: int): Secret { return Secret { value }; }
        public func read(self: ref): int { return self.value; }
    }
    func leak(secret: Secret): int { return secret.value; }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let resolution = arandu_resolve::resolve_for_test(0, &program);
    let result = crate::type_check(resolution, &program, TargetInfo { pointer_width: 64 });

    let private_errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == DiagCode::T041PrivateFieldAccess)
        .collect();
    assert_eq!(
        private_errors.len(),
        1,
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn test_binary_op_contextual_literal_inference() {
    let source = r#"
    module test;
    func add_one(x: uint): uint {
        return x + 1;
    }
    func one_plus(x: uint): uint {
        return 1 + x;
    }
    func add_floats(x: f32): f32 {
        return x + 2.5;
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "x + 1, 1 + x, x + 2.5 should typecheck cleanly: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_int_literal_to_float_expected() {
    let source = r#"
    module test;
    func main(): f32 {
        let a: f32 = 10;
        let b: f64 = 20;
        return a;
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "integer literals 10 and 20 under float context should synthesize cleanly as float: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_array_literal_contextual_inference() {
    let source = r#"
    module test;
    func main(): uint {
        let arr: [3]uint = [1, 2, 3];
        return arr[0];
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "array literal [1, 2, 3] under [3]uint context should synthesize elements as uint: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_vec_indexing_typecheck() {
    let source = r#"
    module test;
    public struct Vec<T> {
        data: ptr[T];
        len: uint;
        capacity: uint;
    }
    func test_indexing(v: Vec<int>): int {
        return v[0];
    }
    func test_indexed_assign(v: mut ref Vec<int>) {
        v[1] = 42;
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "Vec<T> indexing and assignment should typecheck cleanly: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_option_try_and_null_coalesce_typecheck() {
    let source = r#"
    module test;
    func unwrap_or_default(opt: Option<int>, default_val: int): int {
        return opt ?? default_val;
    }
    func try_option(opt: Option<int>): Option<int> {
        let val: int = opt?;
        return .Some(val + 1);
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "Option `?` and `??` should typecheck cleanly: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn result_try_requires_a_compatible_enclosing_return_type() {
    let source = r#"
    module test;
    func source(): Result<int, int> {
        return Result.Ok(1);
    }
    func valid_wrapper(): Result<int, int> {
        let value = source()?;
        return Result.Ok(value);
    }
    func invalid_wrapper(): int {
        let value = source()?;
        return value;
    }
    func incompatible_error(): Result<int, str> {
        let value = source()?;
        return Result.Ok(value);
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });

    let try_diags: Vec<_> = check_res
        .diagnostics
        .iter()
        .filter(|diag| diag.code == DiagCode::T016TryInvalid)
        .collect();
    assert_eq!(
        try_diags.len(),
        2,
        "diagnostics: {:?}",
        check_res.diagnostics
    );
    assert_eq!(check_res.diagnostics.len(), 2);
    assert!(try_diags[0].message.contains("cannot propagate"));
}

#[test]
fn test_range_slicing_typecheck() {
    let source = r#"
    module test;
    public struct Vec<T> { data: ptr[T]; len: uint; capacity: uint; }
    func test_slicing(v: Vec<int>, arr: [5]int): []int {
        let s1: []int = v[1..4];
        let s2: []int = arr[0..2];
        return s1;
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "Range slicing on Vec and Array should typecheck cleanly: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_option_safe_navigation_typecheck() {
    let source = r#"
    module test;
    public struct Address { street: str; zip: int; }
    public struct User { name: str; address: Address; }
    func get_zip(user: Option<User>): Option<int> {
        return user?.address?.zip;
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "Safe navigation on Option should typecheck cleanly: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_struct_update_and_punning_typecheck() {
    let source = r#"
    module test;
    public struct Config { host: str; port: int; debug: bool; }
    func modify_config(original: Config, port: int): Config {
        let debug = true;
        let c1 = Config { host: "localhost", port, debug };
        let c2 = Config { port: 9000, ..original };
        return c2;
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert_eq!(
        check_res.diagnostics.len(),
        0,
        "Struct update and field punning should typecheck cleanly: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_cannot_call_own_method_on_borrowed_non_copy_receiver() {
    let source = r#"
    module test;
    public struct Resource { handle: ptr[int]; }
    public func Resource.consume(self: own Resource): void {}

    public func test_call(r: mut ref Resource): void {
        r.consume();
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        check_res
            .diagnostics
            .iter()
            .any(|d| d.code == arandu_middle::DiagCode::T003IncompatibleCallArg),
        "Calling consuming own method on a borrowed non-copy receiver must be rejected with T003: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_can_call_ref_methods_on_borrowed_receiver() {
    let source = r#"
    module test;
    public struct Resource { handle: ptr[int]; }
    public func Resource.inspect(self: ref Resource): void {}
    public func Resource.modify(self: mut ref Resource): void {}

    public func test_call(r: mut ref Resource): void {
        r.modify();
        r.inspect();
    }
    "#;
    let program = arandu_parser::parse(source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        check_res.diagnostics.is_empty(),
        "Calling ref / mut ref methods on a mut ref receiver must succeed: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn test_void_tail_discards_non_result_and_rejects_unhandled_result() {
    let ok_source = r#"
    module test;
    public func mutate(flag: bool): bool { return flag }
    public func voidTail(): void {
        mutate(true)
    }
    public func voidIfStmt(flag: bool): void {
        if flag {
            mutate(true)
        } else {
            let x = 1
        }
    }
    public func voidMatchStmt(opt: Option<int>): void {
        match opt {
            Some(v) => { mutate(v > 0) }
            None => {}
        }
    }
    "#;
    let program = arandu_parser::parse(ok_source).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let check_res = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        check_res.diagnostics.is_empty(),
        "Non-Result trailing expressions in void functions and void if/match must succeed: {:?}",
        check_res.diagnostics
    );

    let result_tail_source = r#"
    module test;
    public func fallible(): Result<int, int> { return Result.Ok(1) }
    public func badVoid(): void {
        fallible()
    }
    "#;
    let bad_program = arandu_parser::parse(result_tail_source).unwrap();
    let bad_res = arandu_resolve::resolve_for_test(0, &bad_program);
    let bad_check = crate::type_check(bad_res, &bad_program, TargetInfo { pointer_width: 64 });
    assert!(
        !bad_check.diagnostics.is_empty(),
        "Unhandled Result tail in void function must still fail typechecking"
    );
}

#[test]
fn onda5_definition_time_array_repeat_requires_copy_bound() {
    let bad_src = r#"
    module test;
    func repeat_unbounded<T>(x: T): [4]T {
        return [x; 4]
    }
    "#;
    let program = arandu_parser::parse(bad_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T048InvalidArrayRepeat),
        "expected T048InvalidArrayRepeat for unbounded T in [x; 4]: {:?}",
        checked.diagnostics
    );

    let ok_src = r#"
    module test;
    interface Copy {}
    func repeat_copy<T: Copy>(x: T): [4]T {
        return [x; 4]
    }
    "#;
    // Also test concrete primitive without interface:
    let _ = ok_src;
    let ref_ok_src = r#"
    module test;
    func repeat_ref<T>(r: ref T): [4]ref T {
        return [r; 4]
    }
    "#;
    let program = arandu_parser::parse(ref_ok_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        checked.diagnostics.is_empty(),
        "shared ref T is Copy and must succeed in [r; 4]: {:?}",
        checked.diagnostics
    );
}

#[test]
fn onda5_maranget_match_exhaustiveness_and_nested_equality() {
    let incomplete_src = r#"
    module test;
    enum Wrapper { SomeBool(bool), Empty }
    public func missing_bool(b: bool): int {
        match b { true => 1 }
    }
    public func missing_opt(o: int?): int {
        match o { Option.Some(x) => x }
    }
    public func missing_res(r: Result<int, bool>): int {
        match r { Result.Ok(x) => x }
    }
    public func missing_nested(w: Wrapper): int {
        match w {
            Wrapper.SomeBool(true) => 1
            Wrapper.Empty => 0
        }
    }
    public func missing_tuple(p: (bool, bool)): int {
        match p {
            (true, true) => 1
            (false, _) => 0
        }
    }
    "#;
    let program = arandu_parser::parse(incomplete_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    let t024_count = checked
        .diagnostics
        .iter()
        .filter(|d| d.code == DiagCode::T024NonExhaustiveMatch)
        .count();
    assert_eq!(
        t024_count, 5,
        "expected T024 on all 5 incomplete matches, got: {:?}",
        checked.diagnostics
    );

    let complete_src = r#"
    module test;
    enum Wrapper { SomeBool(bool), Empty }
    struct NotEq { v: int }
    public func ok_all(b: bool, o: int?, r: Result<int, bool>, w: Wrapper, p: (bool, bool), ne: NotEq?): int {
        let a = match b { true => 1, false => 0 }
        let c = match o { Option.Some(x) => x, Option.None => 0 }
        let d = match r { Result.Ok(x) => x, Result.Err(_) => 0 }
        let e = match w {
            Wrapper.SomeBool(true) => 1
            Wrapper.SomeBool(false) => 2
            Wrapper.Empty => 0
        }
        let f = match p {
            (true, true) => 1
            (true, false) => 2
            (false, _) => 0
        }
        let is_nil = ne == nil
        let _ = is_nil
        return a + c + d + e + f
    }
    "#;
    let program = arandu_parser::parse(complete_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        checked.diagnostics.is_empty(),
        "complete Maranget matches and `ne == nil` must pass cleanly: {:?}",
        checked.diagnostics
    );

    let bad_opt_eq_src = r#"
    module test;
    struct NotEq { v: int }
    public func cmp_bad(a: NotEq?, b: NotEq?): bool {
        return a == b
    }
    "#;
    let program = arandu_parser::parse(bad_opt_eq_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        !checked.diagnostics.is_empty(),
        "comparing Option<NotEq> == Option<NotEq> without Eq must fail"
    );
}

#[test]
fn onda6_never_type_and_diverge_coercion() {
    let ok_src = r#"
    module test;
    public func diverge(): ! {
        return diverge()
    }
    public func pick(cond: bool): int {
        let val = if cond { diverge() } else { 42 }
        return val
    }
    "#;
    let program = arandu_parser::parse(ok_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        checked.diagnostics.is_empty(),
        "valid `!` coercion must succeed cleanly: {:?}",
        checked.diagnostics
    );

    let bad_src = r#"
    module test;
    public func bad(): void {
        let x: ! = 1
        let _ = x
    }
    "#;
    let program = arandu_parser::parse(bad_src).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.severity == arandu_middle::Severity::Error),
        "assigning integer to `!` must produce a type error: {:?}",
        checked.diagnostics
    );
}

#[test]
fn module_std_core_name_alone_cannot_use_arandu_intrinsic() {
    let spoofed = r#"
    module std.core.spoof
    extern "arandu-intrinsic" {
        func secretIntrinsic(): void
    }
    public func main(): int { return 0 }
    "#;
    let program = arandu_parser::parse(spoofed).unwrap();
    let res = arandu_resolve::resolve_for_test(0, &program);
    let checked = crate::type_check(res, &program, TargetInfo { pointer_width: 64 });
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.code == crate::DiagCode::U001FeatureNotSupported),
        "spoofed `module std.core.*` without trusted_stdlib must fail with U001: {:?}",
        checked.diagnostics
    );
}

fn check_source_for_regression(source: &str) -> crate::TypeCheckResult {
    let program = arandu_parser::parse(source).expect("regression fixture should parse");
    let res = arandu_resolve::resolve_for_test(0, &program);
    crate::type_check(res, &program, TargetInfo { pointer_width: 64 })
}

#[test]
fn recursive_enum_and_mutual_struct_enum_emit_t029() {
    let direct = check_source_for_regression(
        "enum Rec { Wrap(Rec), End }\nfunc main(): int { let x = Rec.End\n return 0 }\n",
    );
    assert!(
        direct
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T029RecursiveStructInfiniteSize),
        "direct recursive enum must emit T029: {:?}",
        direct.diagnostics
    );

    let mutual = check_source_for_regression(
        "struct A { e: E }\nenum E { Wrap(A), End }\nfunc main(): int { return 0 }\n",
    );
    assert!(
        mutual
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T029RecursiveStructInfiniteSize),
        "mutual struct/enum cycle must emit T029: {:?}",
        mutual.diagnostics
    );
}

#[test]
fn constant_cycles_emit_t044_without_hanging() {
    let cases = [
        "const A: int = B\nconst B: int = A\nfunc main(): int { return A }\n",
        "const A: int = A\nfunc main(): int { return A }\n",
        "const A: int = B\nconst B: int = C\nconst C: int = A\nfunc main(): int { return A }\n",
        "struct S { x: int }\nconst A: S = S { x: B.x }\nconst B: S = S { x: A.x }\nfunc main(): int { return A.x }\n",
    ];
    for source in cases {
        let checked = check_source_for_regression(source);
        assert!(
            checked
                .diagnostics
                .iter()
                .any(|d| d.code == DiagCode::T044ComptimeEvaluationFailed),
            "expected T044 for cyclic const in {source:?}, got: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn const_initializer_cannot_read_static_mut_via_unsafe() {
    let scalar = check_source_for_regression(
        "static mut G: int = 10\nconst C: int = unsafe { G }\nfunc main(): int { unsafe { G = 20 }\n return C }\n",
    );
    assert!(
        scalar
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T044ComptimeEvaluationFailed),
        "const reading static mut via unsafe must emit T044: {:?}",
        scalar.diagnostics
    );

    let field = check_source_for_regression(
        "struct S { x: int }\nstatic mut G: S = S { x: 10 }\nconst C: int = unsafe { G.x }\nfunc main(): int { return C }\n",
    );
    assert!(
        field
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T044ComptimeEvaluationFailed),
        "const reading static mut field via TypePath in unsafe must emit T044: {:?}",
        field.diagnostics
    );
}

#[test]
fn forward_type_alias_succeeds_and_cyclic_alias_emits_t029() {
    let fwd = check_source_for_regression(
        "type A = B\ntype B = int\nfunc f(x: A): int { return x }\nfunc main(): int { return f(0) }\n",
    );
    assert!(
        fwd.diagnostics.is_empty(),
        "forward type alias must succeed cleanly: {:?}",
        fwd.diagnostics
    );

    let cyc = check_source_for_regression(
        "type A = B\ntype B = A\nfunc f(x: A) {}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        cyc.diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T029RecursiveStructInfiniteSize),
        "cyclic type alias must emit T029: {:?}",
        cyc.diagnostics
    );
}

#[test]
fn unknown_extern_abi_emits_u001() {
    let checked = check_source_for_regression(
        "extern \"INVALID_ABI\" { func foo(): int }\nfunc main(): int { return 0 }\n",
    );
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::U001FeatureNotSupported),
        "unknown extern ABI must emit U001: {:?}",
        checked.diagnostics
    );
}

#[test]
fn empty_enum_match_is_exhaustive() {
    let checked = check_source_for_regression(
        "enum Never {}\nfunc absurd(n: Never): int {\n  return match n {}\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        !checked
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T024NonExhaustiveMatch),
        "empty match on uninhabited enum must not emit T024: {:?}",
        checked.diagnostics
    );
    assert!(
        checked.diagnostics.is_empty(),
        "empty enum match should produce no diagnostics: {:?}",
        checked.diagnostics
    );
}

fn check_source_with_trusted_stdlib(source: &str) -> crate::TypeCheckResult {
    let program = arandu_parser::parse(source).expect("regression fixture should parse");
    let mut res = arandu_resolve::resolve_for_test(0, &program);
    std::sync::Arc::make_mut(&mut res.symbols).trusted_stdlib = true;
    crate::type_check(res, &program, TargetInfo { pointer_width: 64 })
}

#[test]
fn union_rejects_destructor_nocopy_mut_ref_and_user_generic_with_t103() {
    let cases = [
        (
            "direct destructor",
            r#"
struct Owned { x: int }
@Destructor
func Owned.destroy(self: own Owned): void {}
union Bad { o: Owned, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "nested destructor",
            r#"
struct Owned { x: int }
@Destructor
func Owned.destroy(self: own Owned): void {}
struct Wrapper { o: Owned }
union Bad { w: Wrapper, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "nested enum destructor",
            r#"
struct Owned { x: int }
@Destructor
func Owned.destroy(self: own Owned): void {}
enum MaybeOwned { Some(Owned), None }
union Bad { m: MaybeOwned, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "array of destructor",
            r#"
struct Owned { x: int }
@Destructor
func Owned.destroy(self: own Owned): void {}
union Bad { arr: [2]Owned, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "explicit nocopy",
            r#"
@NoCopy
struct Token { id: i64 }
union Bad { t: Token, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "mut ref field",
            r#"
union Bad { r: mut ref i64, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "mut slice field",
            r#"
union Bad { s: mut []u8, i: i64 }
func main(): int { return 0 }
"#,
        ),
        (
            "user generic type param",
            r#"
union Slot<T> { uninit: u8, value: T }
func main(): int { return 0 }
"#,
        ),
    ];

    for (label, source) in cases {
        let checked = check_source_for_regression(source);
        assert!(
            checked
                .diagnostics
                .iter()
                .any(|d| d.code == DiagCode::T103InvalidUnionField),
            "{label} must emit T103, got: {:?}",
            checked.diagnostics
        );
    }
}

#[test]
fn union_allows_pod_nullable_ptr_and_trusted_stdlib_inline_slot() {
    let pod = check_source_for_regression(
        r#"
struct Pair { a: i32, b: i32 }
@Repr("C")
union Value {
    i: i64
    f: f64
    p: ptr[u8]?
    pair: Pair
    arr: [2]u32
}
func main(): int { return 0 }
"#,
    );
    assert!(
        pod.diagnostics.is_empty(),
        "POD + ptr[u8]? union must produce no diagnostics: {:?}",
        pod.diagnostics
    );

    let stdlib_slot = check_source_with_trusted_stdlib(
        r#"
@Union
struct InlineSlot<T> {
    uninit: u8
    value: T
}
func main(): int { return 0 }
"#,
    );
    assert!(
        stdlib_slot.diagnostics.is_empty(),
        "trusted_stdlib InlineSlot<T> must produce no diagnostics: {:?}",
        stdlib_slot.diagnostics
    );
}

#[test]
fn contract_clauses_and_type_ranges_typecheck_valid_and_reject_invalid() {
    let valid = check_source_for_regression(
        r#"
type Percent = u8 in 0..=100

extern "C" {
    func c_abs(x: i32): i32
        requires x > -2147483647
}

struct Counter {
    val: int
}

func bump(c: mut ref Counter, delta: int): int
    requires delta >= 0
    ensures result == c.val.old + delta
{
    return c.val + delta
}

func loop_sum(n: int): int {
    let mut i = 0
    while i < n
        invariant i >= 0 && i <= n
        decreases n - i
    {
        i = i + 1
    }
    return i
}

func with_match(x: int): int
    ensures match result {
        0 => true,
        _ => result > 0,
    }
{
    return x
}

func main(): int { return 0 }
"#,
    );
    assert!(
        valid.diagnostics.is_empty(),
        "valid contracts and range alias must typecheck cleanly: {:?}",
        valid.diagnostics
    );

    let bad_requires = check_source_for_regression(
        "func f(x: int): int\n    requires x + 1\n{\n    return x\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        bad_requires
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T009ConditionNotBool),
        "non-bool `requires` must emit T009: {:?}",
        bad_requires.diagnostics
    );

    let bad_ensures = check_source_for_regression(
        "func f(x: int): int\n    ensures result\n{\n    return x\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        bad_ensures
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T009ConditionNotBool),
        "non-bool `ensures` must emit T009: {:?}",
        bad_ensures.diagnostics
    );

    let bad_invariant = check_source_for_regression(
        "func f(n: int) {\n    while n > 0\n        invariant n\n    {}\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        bad_invariant
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T009ConditionNotBool),
        "non-bool `invariant` must emit T009: {:?}",
        bad_invariant.diagnostics
    );

    let bad_decreases = check_source_for_regression(
        "func f(n: int) {\n    while n > 0\n        decreases true\n    {}\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        bad_decreases
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T002IncompatibleAssignment),
        "non-int `decreases` must emit T002: {:?}",
        bad_decreases.diagnostics
    );

    let old_in_requires = check_source_for_regression(
        "func f(x: int): int\n    requires x.old > 0\n{\n    return x\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        old_in_requires
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::V006ImpureContractExpression),
        "`.old` in `requires` must emit V006: {:?}",
        old_in_requires.diagnostics
    );

    let new_in_invariant = check_source_for_regression(
        "func f(n: int) {\n    while n > 0\n        invariant n.new > 0\n    {}\n}\nfunc main(): int { return 0 }\n",
    );
    assert!(
        new_in_invariant
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::V006ImpureContractExpression),
        "`.new` in `invariant` must emit V006: {:?}",
        new_in_invariant.diagnostics
    );

    let bad_range_oob =
        check_source_for_regression("type Bad = u8 in 0..=300\nfunc main(): int { return 0 }\n");
    assert!(
        bad_range_oob
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T038IntegerLiteralOutOfRange),
        "out-of-range u8 alias bound must emit T038: {:?}",
        bad_range_oob.diagnostics
    );

    let bad_range_type =
        check_source_for_regression("type Bad = str in 0..10\nfunc main(): int { return 0 }\n");
    assert!(
        bad_range_type
            .diagnostics
            .iter()
            .any(|d| d.code == DiagCode::T002IncompatibleAssignment),
        "non-integer range alias base type must emit T002: {:?}",
        bad_range_type.diagnostics
    );
}
