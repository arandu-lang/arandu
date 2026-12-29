#![cfg(target_pointer_width = "64")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use arandu_backend_cranelift::CraneliftBackend;
use arandu_backend_llvm::emit_llvm_ir_with_alias_metadata;
use arandu_middle::alias_metadata::{
    AliasScopeId, ExclusiveBorrowWindow, FuncAliasMetadata, ProgramAliasMetadata,
};
use arandu_middle::amir::{AmirProgram, AmirRvalue, AmirStmt};
use arandu_middle::types::ArType;
use arandu_resolve::resolve_for_test;
use arandu_semantics::{lower_to_amir_with_interfaces, lower_to_hir};
use arandu_typeck::{TypeCheckResult, type_check};

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

fn temp_path(ext: &str) -> std::path::PathBuf {
    let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "arandu-llvm-meta-{}-{id}.{ext}",
        std::process::id()
    ))
}

fn compile_src(src: &str) -> (AmirProgram, TypeCheckResult) {
    let program = arandu_parser::parse(src).expect("parse failed");
    let mut resolution = resolve_for_test(0, &program);
    std::sync::Arc::make_mut(&mut resolution.symbols).trusted_stdlib = true;
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics.is_empty(),
        "type check failed: {:?}",
        tc.diagnostics
    );
    let mut hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    arandu_semantics::passes::monomorphize::monomorphize_program(&mut tc, &mut hir)
        .expect("monomorphize failed");
    let (amir, _) = lower_to_amir_with_interfaces(&mut tc, &hir, 8).expect("AMIR lowering failed");
    (amir, tc)
}

fn tool_exists(name: &str) -> bool {
    Command::new(name).arg("--version").output().is_ok()
}

fn run_cranelift(amir: &AmirProgram, tc: &TypeCheckResult) -> i32 {
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    unsafe { main() }
}

fn run_clang_o3(ir: &str) -> Option<i32> {
    if !tool_exists("clang") {
        return None;
    }
    let ll = temp_path("ll");
    let bin = temp_path("out");
    fs::write(&ll, ir).expect("write IR");
    let comp = Command::new("clang")
        .args(["-O3", "-Wno-override-module"])
        .arg(&ll)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("invoke clang");
    let _ = fs::remove_file(&ll);
    assert!(
        comp.status.success(),
        "clang failed:\n{}\nIR:\n{ir}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let run = Command::new(&bin).status().expect("run binary");
    let _ = fs::remove_file(&bin);
    Some(run.code().expect("terminated by signal"))
}

fn verify_opt_o3(ir: &str) {
    if !tool_exists("opt") {
        return;
    }
    let ll = temp_path("ll");
    fs::write(&ll, ir).expect("write IR");
    let out = Command::new("opt")
        .args(["-passes=verify,default<O3>", "-disable-output"])
        .arg(&ll)
        .output()
        .expect("invoke opt");
    let _ = fs::remove_file(&ll);
    assert!(
        out.status.success(),
        "opt verify+O3 rejected IR:\n{}\nIR:\n{ir}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn emits_noalias_dereferenceable_memory_attrs_and_scoped_alias_metadata() {
    let src = r#"
func pure_add(a: int, b: int): int {
    return a + b
}

func bump(x: int, y: int): int {
    let mut local_x: int = x
    let r: mut ref int = mut ref local_x
    *r = *r + y
    return local_x
}

func add_into(dst: mut ref int, src: int): int {
    *dst = *dst + src
    return *dst
}

func read_ref(src: ref int): int {
    return *src
}

func main(): int {
    let mut v: int = 10
    let a = pure_add(5, 7)
    let b = bump(a, 8)
    let r = add_into(mut ref v, b)
    return r + (read_ref(ref v) - v)
}
"#;
    let (amir, tc) = compile_src(src);
    let mut meta = ProgramAliasMetadata::default();

    for func in &amir.funcs {
        let name = tc.symbols.get(func.symbol).name.as_str();
        let mut f_meta = FuncAliasMetadata::default();
        if name == "pure_add" {
            f_meta.memory_attrs.read_none = true;
        }
        if name == "read_ref" {
            f_meta.memory_attrs.read_only = true;
            f_meta.memory_attrs.arg_mem_read_only = true;
        }
        if name == "add_into" {
            f_meta.memory_attrs.arg_mem_read_write = true;
            for &p in &func.params {
                if matches!(
                    tc.type_info
                        .type_interner
                        .resolve(func.temps[p.as_usize()].ty),
                    ArType::RefMut(_)
                ) {
                    f_meta.memory_attrs.no_alias_params.push(p);
                }
            }
        }
        if name == "bump" {
            let mut scope_id = None;
            let mut stmt_alias_scopes: BTreeMap<_, Vec<AliasScopeId>> = BTreeMap::new();
            for block in &func.blocks {
                for sid in func.block_stmt_ids(block.id) {
                    match func.stmt(sid) {
                        AmirStmt::Assign {
                            lhs,
                            rhs: AmirRvalue::BorrowMut(place),
                        } => {
                            let s = AliasScopeId(0);
                            scope_id = Some(s);
                            f_meta.windows.push(ExclusiveBorrowWindow {
                                scope_id: s,
                                decl_block: block.id,
                                decl_stmt: sid,
                                owner_local: place.local,
                                ref_temp: *lhs,
                            });
                        }
                        AmirStmt::Assign {
                            rhs: AmirRvalue::Load(_),
                            ..
                        }
                        | AmirStmt::Store { .. } => {
                            if let Some(s) = scope_id {
                                stmt_alias_scopes.entry(sid).or_default().push(s);
                            }
                        }
                        _ => {}
                    }
                }
            }
            f_meta.stmt_alias_scopes = stmt_alias_scopes;
        }
        meta.funcs.insert(func.symbol, f_meta);
    }

    let ir = emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, Some(&meta))
        .expect("emit LLVM IR with alias metadata");

    assert!(
        ir.contains("memory(none) nounwind"),
        "missing memory(none):\n{ir}"
    );
    assert!(
        ir.contains("memory(argmem: read) nounwind"),
        "missing memory(argmem: read):\n{ir}"
    );
    assert!(
        ir.contains("memory(argmem: readwrite) nounwind"),
        "missing memory(argmem: readwrite):\n{ir}"
    );
    assert!(
        ir.contains("noalias nonnull align"),
        "missing noalias+align param attr:\n{ir}"
    );
    assert!(
        ir.contains("dereferenceable(4)"),
        "missing dereferenceable:\n{ir}"
    );
    assert!(
        ir.contains("call void @llvm.experimental.noalias.scope.decl(metadata !"),
        "missing noalias.scope.decl intrinsic:\n{ir}"
    );
    assert!(
        ir.contains("!alias.scope !"),
        "missing !alias.scope metadata:\n{ir}"
    );

    verify_opt_o3(&ir);
    let expected = run_cranelift(&amir, &tc);
    assert_eq!(expected, 30);
    if let Some(clang_exit) = run_clang_o3(&ir) {
        assert_eq!(clang_exit, expected);
    }
}

#[test]
fn simd_float_compare_and_select_verify_and_match_cranelift() {
    let src = r#"
module std.core.simd

public struct F32x4 {}
public struct F64x2 {}
public struct U8x16 {}

extern "arandu-intrinsic" {
    func simdF32x4Splat(value: f32): F32x4
    func simdF32x4Insert0(vector: F32x4, value: f32): F32x4
    func simdF32x4Lt(left: F32x4, right: F32x4): U8x16
    func simdF32x4Select(mask: U8x16, yes: F32x4, no: F32x4): F32x4
    func simdF32x4Extract0(vector: F32x4): f32
    func simdF32x4Extract1(vector: F32x4): f32

    func simdF64x2Splat(value: f64): F64x2
    func simdF64x2Insert1(vector: F64x2, value: f64): F64x2
    func simdF64x2Gt(left: F64x2, right: F64x2): U8x16
    func simdF64x2Select(mask: U8x16, yes: F64x2, no: F64x2): F64x2
    func simdF64x2Extract0(vector: F64x2): f64
    func simdF64x2Extract1(vector: F64x2): f64
}

func main(): int {
    let a = simdF32x4Insert0(simdF32x4Splat(5.0 as f32), 1.0 as f32)
    let b = simdF32x4Splat(3.0 as f32)
    let m32 = simdF32x4Lt(a, b)
    let s32 = simdF32x4Select(m32, a, b)

    let x = simdF64x2Insert1(simdF64x2Splat(10.0), 2.0)
    let y = simdF64x2Splat(4.0)
    let m64 = simdF64x2Gt(x, y)
    let s64 = simdF64x2Select(m64, x, y)

    let total = (simdF32x4Extract0(s32) as int)
        + (simdF32x4Extract1(s32) as int)
        + (simdF64x2Extract0(s64) as int)
        + (simdF64x2Extract1(s64) as int)
    return total
}
"#;
    let (amir, tc) = compile_src(src);
    let ir = emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, None)
        .expect("emit LLVM IR");
    assert!(
        !ir.contains("zext <4 x i1> to <4 x float>"),
        "invalid float zext:\n{ir}"
    );
    assert!(
        !ir.contains("zext <2 x i1> to <2 x double>"),
        "invalid double zext:\n{ir}"
    );
    verify_opt_o3(&ir);
    let expected = run_cranelift(&amir, &tc);
    assert_eq!(expected, 18);
    if let Some(clang_exit) = run_clang_o3(&ir) {
        assert_eq!(clang_exit, expected);
    }
}

#[test]
fn void_generic_params_and_loads_verify_and_match_cranelift() {
    let src = r#"
struct BoxedVoid<A, B> {
    first: A,
    second: B,
}

func helper<A, B>(a: A, b: B): B {
    let local_box = BoxedVoid<A, B> { first: a, second: b }
    let copy_first: A = local_box.first
    let mut mut_a: A = copy_first
    mut_a = a
    let _again: A = mut_a
    return local_box.second
}

func mkVoid(): void {}

func main(): int {
    return helper<void, int>(mkVoid(), 42)
}
"#;
    let (amir, tc) = compile_src(src);
    let ir = emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, None)
        .expect("emit LLVM IR");
    assert!(
        !ir.contains("void %"),
        "invalid void parameter in LLVM IR:\n{ir}"
    );
    assert!(
        !ir.contains("load void"),
        "invalid load void in LLVM IR:\n{ir}"
    );
    verify_opt_o3(&ir);
    let expected = run_cranelift(&amir, &tc);
    assert_eq!(expected, 42);
    if let Some(clang_exit) = run_clang_o3(&ir) {
        assert_eq!(clang_exit, expected);
    }
}

#[test]
fn eight_byte_aligned_aggregates_use_word_sized_llvm_chunks() {
    let src = r#"
struct Triple64 {
    a: u64,
    b: u64,
    c: u64,
}

func fold_opt(opt: Option<i64>, t: Triple64): i64 {
    let base = (t.a + t.b + t.c) as i64
    return match opt {
        Some(v) => base + v,
        None => base,
    }
}

func main(): int {
    let t = Triple64 { a: 10, b: 15, c: 5 }
    return fold_opt(Some(12), t) as int
}
"#;
    let (amir, tc) = compile_src(src);
    let ir = emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, None)
        .expect("emit LLVM IR");
    assert!(
        ir.contains("[3 x i64]"),
        "24-byte 8-byte-aligned Triple64 must use [3 x i64]:\n{ir}"
    );
    assert!(
        ir.contains("[2 x i64]"),
        "16-byte 8-byte-aligned Option<i64> must use [2 x i64]:\n{ir}"
    );
    assert!(
        !ir.contains("[24 x i8]") && !ir.contains("[16 x i8]"),
        "word-aligned aggregates must not emit [N x i8] chunks:\n{ir}"
    );
    verify_opt_o3(&ir);
    let expected = run_cranelift(&amir, &tc);
    assert_eq!(expected, 42);
    if let Some(clang_exit) = run_clang_o3(&ir) {
        assert_eq!(clang_exit, expected);
    }
}

#[test]
fn slice_mut_and_readonly_params_emit_entry_alias_scopes_and_match_cranelift() {
    let src = r#"
extern "arandu-intrinsic" {
    func mutSliceFromRaw<Owner, T>(owner: mut ref Owner, data: ptr[T], len: usize): mut []T
    func addressOf<T>(value: mut ref T): ptr[T]
}

func saxpy_step(dst: mut []f64, x: []f64, a: f64, n: usize): void {
    let mut i: usize = 0
    while i < n {
        dst[i] = dst[i] + a * x[i]
        i = i + 1
    }
}

func main(): int {
    let mut dst: [4]f64 = [1.0, 2.0, 3.0, 4.0]
    let x: [4]f64 = [10.0, 20.0, 30.0, 40.0]
    let dst_view = unsafe {
        let p = addressOf<f64>(mut ref dst[0])
        mutSliceFromRaw<[4]f64, f64>(mut ref dst, p, 4 as usize)
    }
    saxpy_step(dst_view, x[0..4], 2.0, 4 as usize)
    return (dst[0] + dst[3]) as int
}
"#;
    let (amir, tc) = compile_src(src);
    let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
        &amir,
        &tc.symbols,
        &tc.type_info.type_interner,
        Some(tc.type_info.as_ref()),
    );
    let ir =
        emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, Some(&alias_meta))
            .expect("emit LLVM IR");
    let saxpy_ir = ir
        .split("define internal void @saxpy_step")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .unwrap_or_else(|| panic!("missing @saxpy_step definition:\n{ir}"));
    assert!(
        saxpy_ir.contains("@llvm.experimental.noalias.scope.decl"),
        "expected entry alias scope decl inside @saxpy_step:\n{saxpy_ir}"
    );
    assert!(
        saxpy_ir.contains("!alias.scope") && saxpy_ir.contains("!noalias"),
        "expected !alias.scope and !noalias metadata inside @saxpy_step:\n{saxpy_ir}"
    );
    verify_opt_o3(&ir);
    let expected = run_cranelift(&amir, &tc);
    assert_eq!(expected, 105);
    if let Some(clang_exit) = run_clang_o3(&ir) {
        assert_eq!(clang_exit, expected);
    }
}

#[test]
fn large_copy_aggregate_uses_readonly_noalias_indirect_abi_and_keeps_export_and_fnptr_by_value() {
    let src = r#"
@Repr("C")
public struct BigVec4 {
    a: i64,
    b: i64,
    c: i64,
    d: i64,
}

func sum_internal(v: BigVec4): i64 {
    return v.a + v.b + v.c + v.d
}

@Export
public func sum_exported(v: BigVec4): i64 {
    return v.a + v.b + v.c + v.d
}

func sum_via_ptr_target(v: BigVec4): i64 {
    return v.a + v.b + v.c + v.d + 1
}

func apply_big(f: func(BigVec4) i64, v: BigVec4): i64 {
    return f(v)
}

func main(): int {
    let mut v = BigVec4 { a: 1, b: 2, c: 3, d: 4 }
    let r1 = sum_internal(v)
    v.a = 10
    let r2 = sum_internal(v)
    let r3 = apply_big(sum_via_ptr_target, v)
    return (r1 + r2 + r3) as int
}
"#;
    let (amir, tc) = compile_src(src);
    let alias_meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
        &amir,
        &tc.symbols,
        &tc.type_info.type_interner,
        Some(tc.type_info.as_ref()),
    );
    let find_sym = |name: &str| {
        amir.funcs
            .iter()
            .find(|f| tc.symbols.host_func_name(tc.symbols.get(f.symbol)) == name)
            .unwrap_or_else(|| panic!("missing function {name}"))
            .symbol
    };
    let s_internal = find_sym("sum_internal");
    let s_exported = find_sym("sum_exported");
    let s_fnptr = find_sym("sum_via_ptr_target");
    assert!(
        !alias_meta
            .for_func(s_internal)
            .unwrap()
            .memory_attrs
            .copy_ro_params
            .is_empty(),
        "expected internal read-only BigVec4 helper to get copy_ro_params"
    );
    assert!(
        alias_meta
            .for_func(s_exported)
            .unwrap()
            .memory_attrs
            .copy_ro_params
            .is_empty(),
        "expected @Export BigVec4 function to stay by-value"
    );
    assert!(
        alias_meta
            .for_func(s_fnptr)
            .unwrap()
            .memory_attrs
            .copy_ro_params
            .is_empty(),
        "expected address-taken BigVec4 function to stay by-value"
    );

    let ir =
        emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, Some(&alias_meta))
            .expect("emit LLVM IR");
    let internal_header = ir
        .lines()
        .find(|l| l.starts_with("define ") && l.contains("@sum_internal("))
        .unwrap_or_else(|| panic!("missing @sum_internal header:\n{ir}"));
    assert!(
        internal_header.contains("ptr noalias readonly nonnull align"),
        "expected readonly noalias indirect ABI on @sum_internal:\n{internal_header}"
    );
    verify_opt_o3(&ir);

    let expected_default = run_cranelift(&amir, &tc);
    let clif_ro = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, Some(&alias_meta))
        .expect("Cranelift compile with alias metadata");
    let main_ro = unsafe { clif_ro.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    let expected_ro = unsafe { main_ro() };
    assert_eq!(expected_default, 49);
    assert_eq!(expected_ro, expected_default);
    if let Some(clang_exit) = run_clang_o3(&ir) {
        assert_eq!(clang_exit, expected_default);
    }
}
