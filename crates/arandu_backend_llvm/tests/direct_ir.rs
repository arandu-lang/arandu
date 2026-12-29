#![cfg(target_pointer_width = "64")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use arandu_backend_cranelift::CraneliftBackend;
use arandu_backend_llvm::{emit_llvm_cgus, emit_llvm_ir, emit_llvm_ir_with_alias_metadata};
use arandu_middle::alias_metadata::{FuncAliasMetadata, ProgramAliasMetadata};
use arandu_middle::amir::{AmirProgram, VectorOp};
use arandu_middle::types::VectorType;
use arandu_resolve::resolve_for_test;
use arandu_semantics::{lower_to_amir_with_interfaces, lower_to_hir};
use arandu_typeck::{TypeCheckResult, type_check};
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[path = "../../../tests/support/native_simd.rs"]
mod fixture;

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

fn temporary_module_path() -> std::path::PathBuf {
    let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("arandu-llvm-{}-{id}.ll", std::process::id()))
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
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let (amir, _) = lower_to_amir_with_interfaces(&mut tc, &hir, 8).expect("AMIR lowering failed");
    (amir, tc)
}

fn emit(src: &str) -> String {
    let (amir, tc) = compile_src(src);
    emit_llvm_ir(&amir, &tc.symbols, &*tc.type_info).expect("LLVM emission failed")
}

fn verify(ir: &str) {
    let Some(llvm_as) = tool("llvm-as") else {
        return;
    };
    let path = temporary_module_path();
    fs::write(&path, ir).expect("write IR");
    let output = Command::new(llvm_as)
        .arg(&path)
        .arg("-o")
        .arg("/dev/null")
        .output()
        .expect("run llvm-as");
    let _ = fs::remove_file(&path);
    assert!(
        output.status.success(),
        "llvm-as rejected the module:\n{}\n{}",
        ir,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run(ir: &str) -> Option<i32> {
    let lli = tool("lli")?;
    let path = temporary_module_path();
    fs::write(&path, ir).expect("write IR");
    let status = Command::new(lli).arg(&path).status().expect("run lli");
    let _ = fs::remove_file(&path);
    Some(status.code().expect("lli terminated by signal"))
}

fn run_cranelift(src: &str) -> i32 {
    let (amir, tc) = compile_src(src);
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    unsafe { main() }
}

fn tool(name: &str) -> Option<String> {
    if Command::new(name).arg("--version").output().is_ok() {
        Some(name.to_owned())
    } else {
        None
    }
}

#[test]
fn emits_direct_scalar_ir_and_runs_it() {
    let ir = emit(
        r#"
func add(a: int, b: int): int {
    return a + b
}

func main(): int {
    return add(20, 22)
}
"#,
    );
    assert!(ir.contains("source_filename = \"arandu\""));
    assert!(ir.contains("define internal i32 @add(i32 %t1, i32 %t2)"));
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 42);
    }
}

#[test]
fn lowers_branches_loops_and_mutable_locals() {
    let ir = emit(
        r#"
func abs(value: int): int {
    if value < 0 {
        return -value
    }
    return value
}

func factorial(n: int): int {
    let mut result = 1
    let mut index = 1
    while index <= n {
        result = result * index
        index = index + 1
    }
    return result
}

func main(): int {
    return abs(-20) + factorial(3)
}
"#,
    );
    assert!(ir.contains("br i1"));
    assert!(ir.contains("phi i32"));
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 26);
    }
}

#[test]
fn emits_calls_for_nominal_destroy_statements() {
    let ir = emit(
        r#"
struct Resource { handle: ptr[u8] }
@Destructor
func Resource.close(own self): void {}

func main(): int {
    let resource = Resource { handle: nil }
    return 0
}
"#,
    );
    assert!(ir.contains("call void @Resource.close("), "{ir}");
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn frees_owned_strings_on_destroy() {
    let ir = emit(
        r#"
func render(n: int): int {
    let text = "owned=${n}"
    return 0
}

func main(): int { return render(1) }
"#,
    );
    assert!(ir.contains("call void @ar_rt_raw_free(ptr "), "{ir}");
    assert!(ir.contains("zeroinitializer, ptr %s"), "{ir}");
    verify(&ir);
}

#[test]
fn lowers_escaped_char_literals() {
    let ir = emit(
        r#"
func main(): int {
    let newline: char = '\n'
    let tab: char = '\t'
    if newline != '\n' { return 1 }
    if tab != '\t' { return 2 }
    return 0
}
"#,
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn lowers_string_literal_with_quotes_and_backslashes() {
    let ir = emit(
        r#"
func keep_str(s: str): int {
    return 0
}

func main(): int {
    let s: str = "<p class=\"badge\">\"hello\\world\"</p>"
    return keep_str(s)
}
"#,
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn lowers_tuple_destructure_and_return() {
    let ir = emit(
        r#"
func pair(): (int, int) {
    return 3, 4
}

func main(): int {
    let left, right = pair()
    return left + right
}
"#,
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 7);
    }
}

#[test]
fn lowers_floating_point_arithmetic() {
    let ir = emit(
        r#"
func half(value: float): float {
    return value / 2.0
}

func main(): int {
    if half(9.0) == 4.5 {
        return 7
    }
    return 1
}
"#,
    );
    assert!(ir.contains("fdiv double"));
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 7);
    }
}

#[test]
fn lowers_float_literal_division_as_fdiv() {
    let ir = emit(
        r#"
func nan_value(): f64 {
    return 0.0 / 0.0
}

func main(): int {
    let v = nan_value()
    if v != v {
        return 0
    }
    return 1
}
"#,
    );
    assert!(ir.contains("fdiv double"));
    assert!(!ir.contains("udiv double"));
    assert!(!ir.contains("icmp eq double"));
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn temp_slot_join_between_call_and_enum_payload_preserves_aggregate_value() {
    let ir = emit(
        r#"
struct Payload {
    a: i64
    b: i64
    c: i64
}

func make_payload(v: i64): Payload {
    return Payload { a: v, b: v + 1, c: v + 2 }
}

func wrap_payload(v: i64): Result<Payload, i64> {
    return Result.Ok(make_payload(v))
}

func pick(flag: bool): Result<Payload, i64> {
    let p = if flag {
        make_payload(10)
    } else {
        wrap_payload(20)?
    }
    return Result.Ok(p)
}

func main(): int {
    let ok1 = match pick(true) {
        Ok(p) => p.a == 10 && p.c == 12,
        Err(_) => false,
    }
    let ok2 = match pick(false) {
        Ok(p) => p.a == 20 && p.c == 22,
        Err(_) => false,
    }
    if ok1 && ok2 {
        return 0
    }
    return 1
}
"#,
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn emits_atomic_intrinsics() {
    let ir = emit(
        r#"
module std.core.atomicTest

extern "arandu-intrinsic" {
    func atomicFetchAdd32(value: ref u32, operand: u32): u32
    func atomicLoad32(value: ref u32): u32
    func atomicCompareExchange32(value: ref u32, expected: u32, desired: u32): u32
}

public func increment(counter: ptr[u32]): u32 {
    unsafe {
        return atomicFetchAdd32(ref *counter, 1 as u32)
    }
}

func main(): int {
    return 0
}
"#,
    );
    assert!(ir.contains("atomicrmw add ptr"));
    assert!(ir.contains("seq_cst"));
    verify(&ir);
}

#[test]
fn emits_atomic_intrinsics_with_explicit_orderings() {
    let ir = emit(
        r#"
module std.core.atomicOrderingTest

extern "arandu-intrinsic" {
    func atomicLoadRelaxed32(value: ref u32): u32
    func atomicStoreRelease32(value: ref u32, replacement: u32): void
    func atomicFetchAddAcqRel32(value: ref u32, operand: u32): u32
    func atomicFenceAcquire(): void
}

public func test_orders(p: ptr[u32]): u32 {
    unsafe {
        let v = atomicLoadRelaxed32(ref *p)
        atomicStoreRelease32(ref *p, v + 1 as u32)
        atomicFenceAcquire()
        return atomicFetchAddAcqRel32(ref *p, 2 as u32)
    }
}

func main(): int {
    return 0
}
"#,
    );
    assert!(
        ir.contains("monotonic, align 4"),
        "expected monotonic: {ir}"
    );
    assert!(ir.contains("release, align 4"), "expected release: {ir}");
    assert!(ir.contains("fence acquire"), "expected fence acquire: {ir}");
    assert!(ir.contains("acq_rel"), "expected acq_rel: {ir}");
    verify(&ir);
}

#[test]
fn emits_vector_arithmetic_ir() {
    let case = fixture::arithmetic(VectorType::F32x4, VectorOp::Add);
    let ir = emit_llvm_ir(&case.program, &case.symbols, &case.info).expect("LLVM emission failed");
    assert!(ir.contains("<4 x float>"));
    assert!(ir.contains("fadd <4 x float>"));
    assert!(ir.contains("extractelement <4 x float>"));
    verify(&ir);
}

#[test]
fn matches_cranelift_exit_code_for_scalar_corpus() {
    let src = r#"
func sum(n: int): int {
    let mut total = 0
    let mut i = 1
    while i <= n {
        total = total + i
        i = i + 1
    }
    return total
}

func main(): int {
    return sum(9)
}
"#;
    let ir = emit(src);
    let Some(llvm_code) = run(&ir) else {
        return;
    };
    assert_eq!(llvm_code, run_cranelift(src));
}

#[test]
fn lowers_structs_arrays_and_aggregate_abi() {
    let ir = emit(
        r#"
struct Point {
    x: int
    y: int
}

func sum_point(p: Point): int {
    return p.x + p.y
}

func make_point(x: int, y: int): Point {
    return Point { x: x, y: y }
}

func main(): int {
    let p = Point { x: 10, y: 20 }
    let q = make_point(3, 4)
    let a: [3]int = [1, 2, 3]
    if sum_point(p) != 30 { return 1 }
    if q.x != 3 { return 2 }
    if a[0] + a[2] != 4 { return 3 }
    return 0
}
"#,
    );
    assert!(ir.contains("sum_point([2 x i32]"));
    assert!(ir.contains("define internal [2 x i32]"));
    assert!(ir.contains("getelementptr inbounds i8"));
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn emits_safe_parameter_attributes() {
    let ir = emit(
        r#"
func read(value: ref int): int {
    return *value
}

func main(): int {
    return 0
}
"#,
    );
    assert!(ir.contains("ptr nonnull %t1"));
    assert!(ir.contains("nounwind"));
    verify(&ir);
}

#[test]
fn zero_extends_unsigned_byte_widening_casts() {
    // `u8 as u32` must zext. Sign-extending 0x80 to i32 breaks SHA-256 padding
    // (beU32 of a block containing 0x80) and Softwares/ita digests.
    let src = r#"
func pack(b0: u8, b1: u8, b2: u8, b3: u8): u32 {
    let x0 = b0 as u32
    let x1 = b1 as u32
    let x2 = b2 as u32
    let x3 = b3 as u32
    return (x0 << 24) | (x1 << 16) | (x2 << 8) | x3
}

func main(): int {
    // 0x80 must become 0x00000080, not 0xffffff80.
    if pack(0x00 as u8, 0x00 as u8, 0x00 as u8, 0x80 as u8) != (0x00000080 as u32) {
        return 1
    }
    if pack(0x80 as u8, 0x00 as u8, 0x00 as u8, 0x00 as u8) != (0x80000000 as u32) {
        return 2
    }
    return 0
}
"#;
    let ir = emit(src);
    assert!(
        ir.contains("zext i8"),
        "unsigned u8 widening must zext:\n{ir}"
    );
    assert!(!ir.contains("sext i8"), "u8 widening must not sext:\n{ir}");
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
        assert_eq!(code, run_cranelift(src));
    }
}

#[test]
fn extracts_result_ok_payload_after_tag() {
    // Place projection `::<variant>::<payload>` must use field_offsets[1]
    // (payload), not [0] (tag). Loading from offset 0 returns the discriminant
    // and corrupts aggregate payloads (Softwares/ita sha256Bytes SEGV).
    let src = r#"
func main(): int {
    let r: Result<int, int> = Result.Ok(42)
    match r {
        Ok(value) => {
            return value
        }
        Err(_) => {
            return 0
        }
    }
}
"#;
    let ir = emit(src);
    assert!(
        ir.contains("getelementptr inbounds i8, ptr") && ir.contains(", i64 8"),
        "Ok payload must be loaded from offset 8 after the tag:\n{ir}"
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 42, "Ok(42) must not read the discriminant as payload");
        assert_eq!(code, run_cranelift(src));
    }
}

#[test]
fn flattens_host_c_abi_fat_str_params() {
    // Runtime helpers such as `ar_fs_read_all` take path as (ptr, len) scalars.
    // Passing `{ ptr, i64 }` by value mis-aligns subsequent out-params and
    // corrupts String length/capacity (SEGV on Softwares/ita).
    let ir = emit(
        r#"
extern "C" {
    func host_take_str(path: str): void
}

func keep_str(path: str): int {
    if path == "ok" {
        return 1
    }
    return 0
}

func main(): int {
    unsafe {
        host_take_str("hi")
    }
    return keep_str("ok")
}
"#,
    );
    assert!(
        ir.contains("declare void @host_take_str(ptr, i64)"),
        "host str param must flatten to ptr+len:\n{ir}"
    );
    assert!(
        !ir.contains("declare void @host_take_str({ ptr, i64 })"),
        "must not pass fat str as a single aggregate to C:\n{ir}"
    );
    assert!(
        ir.contains("define internal i32 @keep_str({ ptr, i64 }"),
        "Arandu→Arandu calls keep first-class fat str:\n{ir}"
    );
    assert!(
        ir.contains("extractvalue { ptr, i64 }"),
        "extern call site must split fat pointer fields:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn uses_sysv_runtime_abi_for_windows_fat_string_returns() {
    let source = r#"
extern "C" {
    func ar_env_arg(index: isize): str
}

func main(): int {
    let executable = unsafe {
        ar_env_arg(0 as isize)
    }
    if executable == "arandu-smith" {
        return 0
    }
    return 1
}
"#;
    let (program, checked) = compile_src(source);
    let mut info = (*checked.type_info).clone();
    info.target_identity = arandu_middle::db::TargetIdentity::from_triple("x86_64-pc-windows-msvc")
        .expect("canonical Windows triple");
    let ir =
        emit_llvm_ir(&program, &checked.symbols, &info).expect("LLVM emission for Windows target");

    assert!(
        ir.contains("declare x86_64_sysvcc { ptr, i64 } @ar_env_arg(i64)"),
        "Windows runtime declaration must retain the runtime ABI:\n{ir}"
    );
    assert!(
        ir.contains("call x86_64_sysvcc { ptr, i64 } @ar_env_arg(i64 "),
        "Windows runtime call must retain the runtime ABI:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn emits_vector_memory_and_shuffle_ir() {
    let case = fixture::memory_shuffle(VectorType::I32x4);
    let ir = emit_llvm_ir(&case.program, &case.symbols, &case.info).expect("LLVM emission failed");
    assert!(ir.contains("insertelement <4 x i32>"));
    assert!(ir.contains("shufflevector <16 x i8>"));
    verify(&ir);
}

/// Names of the module-level `declare` entities, in emission order.
fn declared_symbols(ir: &str) -> Vec<String> {
    ir.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("declare ")?;
            let at = rest.find('@')?;
            let name = rest[at + 1..].split('(').next()?;
            Some(name.trim_matches('"').to_owned())
        })
        .collect()
}

/// Textual LLVM IR makes every declaration a visible module entity, unlike a
/// JIT symbol table. A declaration that the module never references is dead
/// output and, in freestanding targets, a misleading promise about the
/// runtime that will exist at link time.
fn assert_no_orphan_declarations(ir: &str) {
    let body = ir
        .lines()
        .filter(|line| !line.trim_start().starts_with("declare "))
        .collect::<Vec<_>>()
        .join("\n");
    for name in declared_symbols(ir) {
        assert!(
            body.contains(&format!("@{name}(")),
            "declaration @{name} is never referenced by the module:\n{ir}"
        );
    }
}

#[test]
fn scalar_module_declares_no_runtime_helpers() {
    let ir = emit(
        r#"
func main(): int {
    let value: int = 7
    return value
}
"#,
    );
    assert!(
        declared_symbols(&ir).is_empty(),
        "a pure scalar module must not declare any runtime helper:\n{ir}"
    );
    assert!(
        !ir.contains("alloca"),
        "locals without their address taken must not get a stack home:\n{ir}"
    );
    assert!(
        !ir.contains("select i1 true"),
        "identity assignments must alias the SSA value instead of emitting a copy:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn export_emits_flat_c_symbols_for_module_functions() {
    let ir = emit(
        r#"
module hitbox.core.socd

@Export
func apply_socd(raw: u32): u32 { return raw }

@Export("arandu_core_process_inputs")
func process_inputs(raw: u32): u32 { return raw }
"#,
    );
    assert!(
        ir.contains("define i32 @apply_socd(i32"),
        "@Export must emit the unqualified function name:\n{ir}"
    );
    assert!(
        ir.contains("define i32 @arandu_core_process_inputs(i32"),
        "@Export(\"name\") must override the symbol:\n{ir}"
    );
    assert!(
        !ir.contains("hitbox.core.socd.apply_socd"),
        "an exported function must not keep its module-qualified host name:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn unexported_functions_keep_internal_linkage() {
    let ir = emit(
        r#"
module hitbox.core.socd

@Export
func apply_socd(raw: u32): u32 { return helper(raw) }

func helper(raw: u32): u32 { return raw }

func main(): int { return 0 }
"#,
    );
    let definitions: Vec<&str> = ir
        .lines()
        .filter(|line| line.starts_with("define "))
        .collect();
    assert!(
        definitions
            .iter()
            .any(|line| line.contains("@apply_socd(") && !line.contains("internal")),
        "@Export publishes the symbol:\n{ir}"
    );
    assert!(
        definitions
            .iter()
            .any(|line| line.contains(".helper(") && line.contains("internal")),
        "an unannotated function must not leak a global symbol:\n{ir}"
    );
    assert!(
        definitions
            .iter()
            .any(|line| line.contains("@main(") && !line.contains("internal")),
        "main stays visible to the linker:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn string_module_declares_only_the_helpers_it_uses() {
    let ir = emit(
        r#"
func main(): int {
    let n: int = 42
    let text = "n=${n}"
    if text != "n=42" {
        return 1
    }
    return 0
}
"#,
    );
    let declared = declared_symbols(&ir);
    assert!(
        declared.iter().any(|name| name == "ar_jit_i64_to_str"),
        "interpolation must declare the i64 ToStr helper:\n{ir}"
    );
    for forbidden in [
        "ar_co_block_on_i64",
        "ar_co_make_ready_i64",
        "ar_co_poll_i64",
        "ar_gen_insert_raw",
        "ar_rt_spawn_i64",
        "ar_rt_join_i64",
        "ar_rt_block_on_i64",
        "llvm.ctpop.i8",
        "llvm.ctpop.i64",
        "llvm.ctlz.i32",
        "llvm.trap",
    ] {
        assert!(
            !declared.iter().any(|name| name == forbidden),
            "unused runtime helper @{forbidden} leaked into the module:\n{ir}"
        );
    }
    assert_no_orphan_declarations(&ir);
    verify(&ir);
}

#[test]
fn export_marshals_repr_c_aggregates_through_abi_lanes() {
    // An 8-byte `{u32, f32}` is one 64-bit integer lane on every ABI family the
    // host can be built for (SysV, Windows x64, AAPCS64), so the shape below is
    // portable across CI hosts while still proving lane marshalling.
    let ir = emit(
        r#"
@Repr("C")
struct Frame {
    id: u32
    weight: f32
}

@Export
func shift(frame: Frame): Frame {
    let moved = Frame { id: frame.id, weight: frame.weight }
    return moved
}
"#,
    );
    assert!(
        ir.contains("define i64 @shift(i64 %p")
            && ir.lines().any(|line| line.starts_with("ret i64 %")),
        "an 8-byte C struct crosses as one i64 lane:\n{ir}"
    );
    assert!(
        ir.contains("alloca [2 x i32]"),
        "the body must materialize the aggregate representation:\n{ir}"
    );
    assert!(
        ir.contains("getelementptr inbounds i8"),
        "lanes are rebuilt through byte offsets:\n{ir}"
    );
    assert!(
        !ir.contains("define [2 x i32] @shift"),
        "the ABI lane type, not the memory representation, must appear in the signature:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn unsigned_literal_casts_to_float_use_uitofp() {
    // A u64 literal above i64::MAX must convert unsigned; sitofp read it as -2048.
    let src = r#"
func main(): int {
    let wide: u64 = 18446744073709549568
    let real = wide as f64
    if real != 18446744073709549568.0 || real as u64 != wide { return 1 }
    return 0
}
"#;
    let ir = emit(src);
    assert!(
        !ir.contains("sitofp i64 18446744073709549568"),
        "unsigned literal must not use sitofp:\n{ir}"
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0);
    }
}

#[test]
fn negated_and_inverted_literals_take_the_destination_width() {
    let src = r#"
func main(): int {
    let neg: i64 = -5
    if (neg as f64) != -5.0 { return 1 }
    let mask: u64 = ~0
    if mask != 18446744073709551615 { return 2 }
    return 0
}
"#;
    let ir = emit(src);
    assert!(
        !ir.contains("sub i32 0, 5"),
        "i64 negation emitted at i32:\n{ir}"
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, run_cranelift(src));
    }
}

/// Non-UTF-8 byte strings are frozen blobs: the LLVM backend must emit a raw
/// rodata global (not a string-shaped one) and keep every byte intact.
#[test]
fn lowers_non_utf8_byte_string_blob_to_raw_global() {
    let src = r#"
func main(): int {
    let raw = b"\xFF\x00AB"
    if raw.len != 4 { return 1 }
    if raw[0] != b'\xFF' { return 2 }
    if raw[3] != b'B' { return 3 }
    return 42
}
"#;
    let ir = emit(src);
    assert!(
        ir.contains(r#"c"\FF\00AB\00""#),
        "raw blob must reach the rodata global intact:\n{ir}"
    );
    assert_eq!(run_cranelift(src), 42);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 42, "lli must agree with Cranelift");
    }
    verify(&ir);
}

#[test]
fn rotate_and_swap_intrinsics_lower_to_funnel_shifts_and_bswap() {
    let src = include_str!("../../arandu_backend_c/tests/rotate_swap_intrinsics.aru");
    let ir = emit(src);
    for intrinsic in [
        "@llvm.fshl.i32",
        "@llvm.fshr.i32",
        "@llvm.fshl.i64",
        "@llvm.fshr.i64",
        "@llvm.bswap.i32",
        "@llvm.bswap.i64",
    ] {
        assert!(ir.contains(intrinsic), "missing {intrinsic}:\n{ir}");
    }
    assert_no_orphan_declarations(&ir);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    assert_eq!(run_cranelift(src), 0);
}

#[test]
fn count_and_reverse_bit_intrinsics_emit_typed_calls() {
    let src = include_str!("../../arandu_backend_c/tests/bit_intrinsics.aru");
    let ir = emit(src);
    assert!(ir.contains("@llvm.ctpop.i32(i32 "), "typed operand:\n{ir}");
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
}

#[test]
fn fma_and_spin_intrinsics_lower_to_llvm_fma_and_pause() {
    let src = r#"
module std.core.fma_test

extern "arandu-intrinsic" {
    func fma32(a: f32, b: f32, c: f32): f32
    func fma64(a: f64, b: f64, c: f64): f64
    func spinLoopHint(): void
}

func test_math(a: f32, b: f32, c: f32): f32 {
    spinLoopHint()
    return fma32(a, b, c)
}

func test_math64(a: f64, b: f64, c: f64): f64 {
    return fma64(a, b, c)
}

func main(): int {
    let r32 = test_math(2.0, 3.0, 4.0)
    if r32 != 10.0 { return 1 }
    let r64 = test_math64(2.0, 3.0, 4.0)
    if r64 != 10.0 { return 2 }
    return 0
}
"#;
    let ir = emit(src);
    assert!(ir.contains("@llvm.fma.f32"), "missing fma32:\n{ir}");
    assert!(ir.contains("@llvm.fma.f64"), "missing fma64:\n{ir}");
    assert!(
        ir.contains("call void asm sideeffect"),
        "missing pause:\n{ir}"
    );
    assert_no_orphan_declarations(&ir);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    assert_eq!(run_cranelift(src), 0);
}

#[test]
fn extern_c_variadic_emits_ellipsis_and_executes_cleanly() {
    let src = r#"
module std.core.variadic_test

extern "C" {
    func snprintf(buf: ptr[u8], size: usize, fmt: ptr[u8], args: any...): i32
    func malloc(size: usize): ptr[u8]
    func free(p: ptr[u8]): void
}

func main(): int {
    unsafe {
        let buf = malloc(64 as usize)
        let n1 = snprintf(buf, 64 as usize, c"ok")
        let n2 = snprintf(buf, 64 as usize, c"%d:%d", 10 as i32, 25 as i8)
        let b0 = *(buf as ptr[u8])
        free(buf)
        if n1 != (2 as i32) { return 1 }
        if n2 != (5 as i32) { return 2 }
        if b0 != b'1' { return 3 }
    }
    return 0
}
"#;
    let ir = emit(src);
    assert!(
        ir.contains("declare i32 @snprintf(ptr, i64, ptr, ...)"),
        "expected variadic LLVM decl:\n{ir}"
    );
    assert!(
        ir.contains("call i32 (ptr, i64, ptr, ...) @snprintf("),
        "expected variadic LLVM call:\n{ir}"
    );
    assert!(
        ir.contains("i32 25") || ir.contains("sext i8"),
        "expected C default promotion of i8 to i32 in variadic call:\n{ir}"
    );
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    assert_eq!(run_cranelift(src), 0);
}

#[test]
fn overflow_saturating_intrinsics_lower_to_llvm_ops_and_execute() {
    let src = include_str!("../../arandu_backend_c/tests/overflow_saturating_intrinsics.aru");
    let ir = emit(src);
    for intrinsic in [
        "@llvm.sadd.with.overflow.i32",
        "@llvm.uadd.with.overflow.i64",
        "@llvm.smul.with.overflow.i64",
        "@llvm.sadd.sat.i32",
        "@llvm.usub.sat.i64",
    ] {
        assert!(ir.contains(intrinsic), "missing {intrinsic}:\n{ir}");
    }
    assert_no_orphan_declarations(&ir);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    assert_eq!(run_cranelift(src), 0);
}

#[test]
fn diamond_if_lowers_to_select_and_matches_cranelift() {
    let src = r#"
func pickInt(cond: bool, a: int, b: int): int {
    let r = if cond { a } else { b }
    return r
}

func pickEarly(cond: bool, a: int, b: int): int {
    if cond {
        return a + 1
    } else {
        return b + 2
    }
}

func pickFloat(cond: bool, a: f64, b: f64): f64 {
    return if cond { a } else { b }
}

func main(): int {
    if pickInt(true, 10, 20) != 10 { return 1 }
    if pickInt(false, 10, 20) != 20 { return 2 }
    if pickEarly(true, 10, 20) != 11 { return 3 }
    if pickEarly(false, 10, 20) != 22 { return 4 }
    if pickFloat(true, 1.5, 2.5) != 1.5 { return 5 }
    if pickFloat(false, 1.5, 2.5) != 2.5 { return 6 }
    return 0
}
"#;
    let (mut amir, tc) = compile_src(src);
    arandu_mir::optimize_amir_checked_with_level(
        &mut amir,
        &tc.symbols,
        &tc.type_info.type_interner,
        arandu_mir::OptLevel::O1,
    )
    .expect("O1 optimization failed");
    let ir = emit_llvm_ir(&amir, &tc.symbols, &*tc.type_info).expect("LLVM emission failed");
    assert!(
        ir.contains("select i1 "),
        "expected select i1 in LLVM IR:\n{ir}"
    );
    assert_no_orphan_declarations(&ir);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    assert_eq!(unsafe { main() }, 0);
}

#[test]
fn cold_likely_unlikely_and_tail_call_ir() {
    let source = r#"
module std.core.branch_hint_test

extern "arandu-intrinsic" {
    func likely(cond: bool): bool
    func unlikely(cond: bool): bool
}

@Cold
func slow_path(x: int): int {
    return x + 100
}

func step_b(n: int, acc: int): int {
    if n <= 0 {
        return acc
    }
    return step_a(n - 1, acc + 2)
}

func step_a(n: int, acc: int): int {
    if n <= 0 {
        return acc
    }
    return step_b(n - 1, acc + 1)
}

func classify(x: int): int {
    if unlikely(x < 0) {
        return slow_path(x)
    }
    if likely(x >= 0) {
        return step_a(x, 0)
    }
    return -1
}

func main(): int {
    if classify(-5) != 95 { return 1 }
    if classify(4) != 6 { return 2 }
    return 0
}
"#;
    let (mut amir, tc) = compile_src(source);
    arandu_mir::optimize_amir_checked_with_level(
        &mut amir,
        &tc.symbols,
        &tc.type_info.type_interner,
        arandu_mir::OptLevel::O1,
    )
    .expect("O1 optimization failed");
    let ir = emit_llvm_ir(&amir, &tc.symbols, &*tc.type_info).expect("LLVM emission failed");
    assert!(
        ir.contains("@llvm.expect.i1"),
        "expected @llvm.expect.i1 in LLVM IR:\n{ir}"
    );
    assert!(
        ir.contains("cold noinline nounwind"),
        "expected cold noinline function attribute on @Cold function in LLVM IR:\n{ir}"
    );
    assert!(
        ir.contains("tail call "),
        "expected tail call on mutual tail-recursive calls in LLVM IR:\n{ir}"
    );
    assert_no_orphan_declarations(&ir);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    assert_eq!(unsafe { main() }, 0);
}

#[test]
fn simd_bitmask_and_load_unaligned_ir_and_execute() {
    let source = r#"
module std.core.simd

extern "arandu-intrinsic" {
    func addressOfShared<T>(value: ref T): ptr[T]
    func sliceFromRaw<Owner, T>(owner: ref Owner, data: ptr[T], len: usize): []T
    func simdU8x16Bitmask(vector: U8x16): u32
    func simdU8x16LoadUnaligned(source: []u8): U8x16
}

public struct U8x16 {}

func main(): int {
    let buf: [17]u8 = [
        0 as u8,
        0x80 as u8, 0x01 as u8, 0xFF as u8, 0x7F as u8,
        0x00 as u8, 0x85 as u8, 0x10 as u8, 0x90 as u8,
        0x00 as u8, 0x00 as u8, 0x00 as u8, 0x00 as u8,
        0x00 as u8, 0x00 as u8, 0x00 as u8, 0x81 as u8,
    ]
    let unaligned = unsafe {
        let p = addressOfShared<u8>(ref buf[1])
        sliceFromRaw<[17]u8, u8>(ref buf, p, 16 as usize)
    }
    let loaded = unsafe { simdU8x16LoadUnaligned(unaligned) }
    let mask = simdU8x16Bitmask(loaded)
    if mask != (32933 as u32) { return 1 }
    return 0
}
"#;
    let (mut amir, tc) = compile_src(source);
    arandu_mir::optimize_amir_checked_with_level(
        &mut amir,
        &tc.symbols,
        &tc.type_info.type_interner,
        arandu_mir::OptLevel::O1,
    )
    .expect("O1 optimization failed");
    let ir = emit_llvm_ir(&amir, &tc.symbols, &*tc.type_info).expect("LLVM emission failed");
    assert!(
        ir.contains("load <16 x i8>, ptr ") && ir.contains(", align 1"),
        "expected unaligned align 1 vector load in LLVM IR:\n{ir}"
    );
    assert!(
        !ir.contains("load <16 x i8>, ptr ") || !ir.contains(", align 16"),
        "must not emit align 16 on unaligned vector load:\n{ir}"
    );
    assert!(
        ir.contains("icmp slt <16 x i8>") && ir.contains("bitcast <16 x i1>"),
        "expected vector bitmask lowering in LLVM IR:\n{ir}"
    );
    assert_no_orphan_declarations(&ir);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli result:\n{ir}");
    }
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    assert_eq!(unsafe { main() }, 0);
}

#[test]
fn option_none_branch_does_not_drop_uninitialized_payload() {
    let source = r#"
struct Resource {
    closed: int
}
@Destructor
func Resource.close(own self): void {
    // If called on an uninitialized payload, this would trap or access garbage
}

func testNone(): int {
    let opt: Option<Resource> = Option.None
    if opt is Option.Some(s) {
        return 1
    } else {
        return 0
    }
}
func main(): int {
    return testNone()
}
"#;
    let ir = emit(source);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli failed on None branch:\n{ir}");
    }
    let (amir, tc) = compile_src(source);
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    assert_eq!(unsafe { main() }, 0);
}

#[test]
fn mut_ref_pattern_binding_in_if_is_compiles_and_runs() {
    let source = r#"
struct Node {
    value: int
}

func update(node: mut ref Node): int {
    let opt: Option<mut ref Node> = Option.Some(node)
    if opt is Option.Some(r) {
        r.value = 42
        return r.value
    }
    return 0
}

func main(): int {
    let mut n = Node { value: 10 }
    if update(mut ref n) != 42 {
        return 1
    }
    return 0
}
"#;
    let ir = emit(source);
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli failed on mut ref pattern binding:\n{ir}");
    }
    let (amir, tc) = compile_src(source);
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    assert_eq!(unsafe { main() }, 0);
}

#[test]
fn float_to_from_bits_direct_ir() {
    let source = r#"
module std.core.floatBitsTest

extern "arandu-intrinsic" {
    func f64ToBits(value: f64): u64
    func f64FromBits(bits: u64): f64
    func f32ToBits(value: f32): u32
    func f32FromBits(bits: u32): f32
}

func main(): int {
    let original: f64 = 42.5
    let bits: u64 = f64ToBits(original)
    let back: f64 = f64FromBits(bits)
    if back != 42.5 {
        return 1
    }

    let orig32: f32 = 13.25
    let bits32: u32 = f32ToBits(orig32)
    let back32: f32 = f32FromBits(bits32)
    if back32 != 13.25 {
        return 2
    }
    return 0
}
"#;
    let ir = emit(source);
    assert!(ir.contains("bitcast double"));
    assert!(ir.contains("to i64"));
    assert!(ir.contains("bitcast i64"));
    assert!(ir.contains("to double"));
    assert!(ir.contains("bitcast float"));
    assert!(ir.contains("to i32"));
    assert!(ir.contains("bitcast i32"));
    assert!(ir.contains("to float"));
    verify(&ir);
    if let Some(code) = run(&ir) {
        assert_eq!(code, 0, "lli failed on float bitcasts:\n{ir}");
    }
}

#[test]
fn cold_trap_branch_weights_direct_ir() {
    let source = r#"
module std.core.trapWeightTest

func check_index(xs: []int, idx: int): int {
    return xs[idx]
}

func main(): int {
    return 0
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("!prof !"),
        "expected !prof on trap branch in IR:\n{ir}"
    );
    assert!(
        ir.contains("!\"branch_weights\", i32 1, i32 1048576"),
        "expected cold weights in IR:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn ptr_write_u8_const_uses_pointee_width() {
    let source = r#"
module std.core.ptrWriteConstTest

const TAG: u8 = 0x80 as u8

extern "arandu-intrinsic" {
    func ptrWrite<T>(p: ptr[T], val: T): void
}

func fill(p: ptr[u8]): void {
    unsafe {
        ptrWrite<u8>(p, TAG)
    }
}

func main(): int {
    return 0
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("store i8 -128, ptr") || ir.contains("store i8 128, ptr"),
        "expected store i8 for ptrWrite<u8> with const TAG:\n{ir}"
    );
    assert!(
        !ir.contains("store i32 128, ptr"),
        "ptrWrite<u8> must not widen const u8 into store i32:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn bulk_memory_intrinsics_emit_memcpy_and_memset() {
    let source = r#"
module std.core.bulkMemTest

extern "arandu-intrinsic" {
    func copyNonOverlapping<T>(dst: ptr[T], src: ptr[T], count: usize): void
    func writeBytes<T>(dst: ptr[T], val: u8, count: usize): void
}

func fill_and_copy(dst: ptr[u8], src: ptr[u8], n: usize): void {
    unsafe {
        writeBytes<u8>(dst, 0x80 as u8, n)
        copyNonOverlapping<u8>(dst, src, n)
    }
}

func main(): int {
    return 0
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("call void @llvm.memset.p0."),
        "expected llvm.memset intrinsic in IR:\n{ir}"
    );
    assert!(
        ir.contains("call void @llvm.memcpy.p0."),
        "expected llvm.memcpy intrinsic in IR:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn zero_filled_array_elides_redundant_element_stores() {
    let source = r#"
module std.core.zeroArrayTest

func sum_zeroed(): u8 {
    let buf: [64]u8 = [0 as u8; 64]
    return buf[0]
}

func main(): int {
    return sum_zeroed() as int
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("call void @llvm.memset.p0."),
        "expected llvm.memset for 64-byte zero-filled [64]u8:\n{ir}"
    );
    assert!(
        !ir.contains("store i8 0, ptr"),
        "zero-filled [64]u8 must not emit per-byte store i8 0:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn multi_return_scalar_function_avoids_return_alloca_slot() {
    let source = r#"
func pick_byte(v: U8x16, idx: i32): u8 {
    if idx == 0 {
        return 11 as u8
    }
    if idx == 1 {
        return 22 as u8
    }
    return 33 as u8
}

func main(): int {
    return 0
}
"#;
    // Also verify simple scalar multi-return without requiring stdlib U8x16:
    let _ = source;
    let simple = r#"
func choose(flag: int): u8 {
    if flag == 0 {
        return 11 as u8
    }
    if flag == 1 {
        return 22 as u8
    }
    return 33 as u8
}

func main(): int {
    return choose(1) as int
}
"#;
    let ir = emit(simple);
    let fn_start = ir
        .find("define internal i8 @")
        .expect("choose function definition");
    let fn_body = &ir[fn_start..];
    let fn_end = fn_body.find("\n}").expect("choose closing brace");
    let choose_ir = &fn_body[..fn_end];
    assert!(
        !choose_ir.contains("alloca i8"),
        "multi-return scalar function should not stack-allocate %t0:\n{choose_ir}"
    );
    verify(&ir);
}

#[test]
fn runtime_allocator_decls_and_scalar_tbaa_and_cold_traps_emit_cleanly() {
    let source = r#"
extern "C" {
    func ar_rt_raw_malloc(size: usize): ptr[u8]
}

func read_i64(p: ptr[i64], xs: []i32, i: usize): i64 {
    let a: i64 = unsafe { *p }
    return a + (xs[i] as i64)
}

func main(): int {
    let raw = unsafe { ar_rt_raw_malloc(16 as usize) }
    if raw == nil {
        return 1
    }
    return 0
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("declare noalias ptr @ar_rt_raw_malloc(")
            && ir.contains("nounwind allocsize(0)"),
        "expected noalias/nounwind/allocsize(0) on ar_rt_raw_malloc:\n{ir}"
    );
    assert!(
        ir.contains("!\"Arandu TBAA\"") && ir.contains(", !tbaa !"),
        "expected scalar TBAA metadata:\n{ir}"
    );
    assert!(
        ir.contains(
            "define internal void @__arandu_trap_IndexOutOfBounds() cold noinline noreturn nounwind"
        ),
        "expected outlined cold noinline noreturn trap helper:\n{ir}"
    );
    verify(&ir);
}

#[test]
fn emits_and_executes_str_subslice_on_llvm_and_cranelift() {
    let source = r#"
extern "arandu-intrinsic" {
    func strSubslice(source: str, start: usize, len: usize): str
}

func slice_mid(s: str): str {
    unsafe {
        return strSubslice(s, 2 as usize, 4 as usize)
    }
}

func main(): int {
    let sub = slice_mid("xxaranxx")
    if sub == "aran" {
        return 42
    }
    return 1
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("getelementptr inbounds i8, ptr"),
        "expected GEP for strSubslice:\n{ir}"
    );
    verify(&ir);
    assert_eq!(run_cranelift(source), 42);
    if let Some(rc) = run(&ir) {
        assert_eq!(rc, 42);
    }
}

#[test]
fn emits_readonly_param_and_struct_field_tbaa_excluding_unions() {
    let source = r#"
struct Pair {
    a: i64,
    b: f64,
}

@Union
struct Bits {
    i: i64,
    f: f64,
}

func read_ref(x: ref int): int {
    return *x
}

func sum_pair(p: Pair): i64 {
    return p.a + (p.b as i64)
}

func read_union(u: Bits): i64 {
    unsafe {
        return u.i
    }
}

func main(): int {
    let v: int = 12
    let p = Pair { a: 20, b: 10.0 }
    let u = Bits { i: 0 }
    let total = read_ref(ref v) + (sum_pair(p) as int) + (read_union(u) as int)
    return total
}
"#;
    let (amir, tc) = compile_src(source);
    let mut meta = ProgramAliasMetadata::default();
    for func in &amir.funcs {
        if tc.symbols.get(func.symbol).name.as_str() == "read_ref" {
            let mut f_meta = FuncAliasMetadata::default();
            for &p in &func.params {
                f_meta.memory_attrs.read_only_params.push(p);
                f_meta.memory_attrs.no_alias_params.push(p);
            }
            meta.funcs.insert(func.symbol, f_meta);
        }
    }
    let ir = emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, Some(&meta))
        .expect("LLVM emission with alias metadata failed");

    assert!(
        ir.contains("noalias readonly nonnull align"),
        "expected noalias readonly on ref int parameter:\n{ir}"
    );
    assert!(
        ir.contains("!\"Pair\", !"),
        "expected struct-path TBAA type node for Pair:\n{ir}"
    );
    assert!(
        !ir.contains("!\"Bits\", !"),
        "union Bits must NOT emit struct-path TBAA type node:\n{ir}"
    );
    verify(&ir);
    if let Some(rc) = run(&ir) {
        assert_eq!(rc, 42);
    }
}

#[test]
fn emits_option_u8x16_payload_load_without_ice() {
    let source = r#"
module std.core.simd

extern "arandu-intrinsic" {
    func simdU8x16Splat(value: u8): U8x16
}

public struct U8x16 {}

func make_vec(flag: bool): Option<U8x16> {
    if flag {
        return Option.Some(simdU8x16Splat(7 as u8))
    }
    return Option.None
}

func main(): int {
    match make_vec(true) {
        Option.Some(v) => {
            let _x = v
            return 42
        }
        Option.None => {
            return 1
        }
    }
}
"#;
    let ir = emit(source);
    assert!(
        ir.contains("load <16 x i8>, ptr") || ir.contains("<16 x i8>"),
        "expected <16 x i8> vector IR from Option<U8x16>:\n{ir}"
    );
    verify(&ir);
    if let Some(rc) = run(&ir) {
        assert_eq!(rc, 42);
    }
}

#[test]
fn generic_cold_callee_keeps_cold_noinline_after_monomorphization() {
    let source = r#"
@Cold
func slowPath<T>(x: T, extra: int): int {
    let mut acc = extra
    let mut i = 0
    while i < 8 {
        acc = acc * 3 + i + 1
        i = i + 1
    }
    return acc
}

func fastPath<T>(x: T, trigger: bool): int {
    if trigger {
        return slowPath<T>(x, 11)
    }
    return 42
}

func main(): int {
    return fastPath<int>(7, false)
}
"#;
    let program = arandu_parser::parse(source).expect("parse failed");
    let mut resolution = resolve_for_test(0, &program);
    std::sync::Arc::make_mut(&mut resolution.symbols).trusted_stdlib = true;
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(tc.diagnostics.is_empty(), "{:?}", tc.diagnostics);
    let mut hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    arandu_semantics::passes::monomorphize::monomorphize_program(&mut tc, &mut hir)
        .expect("monomorphization failed");
    let (amir, _) = lower_to_amir_with_interfaces(&mut tc, &hir, 8).expect("AMIR lowering failed");
    let ir = emit_llvm_ir(&amir, &tc.symbols, &*tc.type_info).expect("LLVM emission failed");
    assert!(
        ir.lines().any(|line| {
            line.starts_with("define ")
                && line.contains("slowPath")
                && line.contains("cold")
                && line.contains("noinline")
        }),
        "expected monomorphized slowPath definition to carry `cold noinline`:\n{ir}"
    );
    verify(&ir);
    if let Some(rc) = run(&ir) {
        assert_eq!(rc, 42);
    }
}

#[test]
fn dynamic_index_projection_on_mut_ref_and_ref_fixed_array() {
    let ir = emit(
        r#"
func bump(acc: mut ref [8]u64, lane: usize, delta: u64) {
    acc[lane] = acc[lane] + delta
}

func peek(acc: ref [8]u64, lane: usize): u64 {
    return acc[lane]
}

func main(): int {
    let mut acc: [8]u64 = [1, 2, 3, 4, 5, 6, 7, 8]
    let lane: usize = 3
    bump(mut ref acc, lane, 10)
    let got = peek(ref acc, lane)
    if got == 14 {
        return 0
    }
    return 1
}
"#,
    );
    verify(&ir);
    if let Some(rc) = run(&ir) {
        assert_eq!(rc, 0);
    }
}

#[test]
fn float_literal_cast_to_integer_coerces_instead_of_emitting_float_icmp() {
    let ir = emit(
        r#"
func main(): int {
    let real64: f64 = 255.75
    let narrow64 = real64 as u8
    if narrow64 != 255 {
        return 1
    }
    let real32: f32 = -42.9
    let narrow32 = real32 as i8
    if narrow32 != -42 {
        return 2
    }
    return 0
}
"#,
    );
    assert!(ir.contains("fptoui"), "expected fptoui in LLVM IR:\n{ir}");
    assert!(ir.contains("fptosi"), "expected fptosi in LLVM IR:\n{ir}");
    verify(&ir);
    if let Some(rc) = run(&ir) {
        assert_eq!(rc, 0);
    }
}

#[test]
fn contract_violation_trap_emits_named_helper_and_message() {
    use arandu_middle::amir::{
        AmirBasicBlock, AmirFunc, AmirProgram, AmirStmtTable, AmirTerminator, BlockId, TrapKind,
    };
    use arandu_middle::layout::DenseRange;
    use arandu_middle::symbol_table::{ScopeId, Symbol, SymbolId, SymbolKind};
    use arandu_middle::types::ArType;

    let mut symbols = arandu_middle::SymbolTable::new(0);
    let main_sym = SymbolId::new(999, 1);
    symbols.imported_symbols_mut().insert(
        main_sym,
        Symbol {
            id: main_sym,
            name: "main".into(),
            kind: SymbolKind::Func,
            span: arandu_base::Span::new(0, 0, 0),
            scope: ScopeId(0),
            visibility: arandu_middle::Visibility::Public,
            lang_item: None,
        },
    );
    let info = arandu_typeck::TypeInfo::new();
    let void_ty = info.type_interner.intern(ArType::Void);
    let blocks = vec![AmirBasicBlock {
        id: BlockId(0),
        params: DenseRange::empty(),
        statements: DenseRange::empty(),
        terminator: AmirTerminator::Trap(TrapKind::ContractViolation),
    }];
    let cfg = arandu_middle::cfg::compute_cfg_edges(&blocks);
    let func = AmirFunc {
        symbol: main_sym,
        return_type: void_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: Vec::new(),
        blocks,
        block_params: Vec::new(),
        stmts: AmirStmtTable::default(),
        cfg,
    };
    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: Default::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let ir = arandu_backend_llvm::emit_llvm_ir(&program, &symbols, &info)
        .expect("contract violation trap must emit LLVM IR");
    assert!(
        ir.contains("__arandu_trap_ContractViolation"),
        "expected trap helper in LLVM IR:\n{ir}"
    );
    assert!(
        ir.contains("panic: contract violation\\0A"),
        "expected contract violation message in LLVM IR:\n{ir}"
    );
}

#[test]
fn task_arena_fast_state_uses_memory_none_without_coroutines() {
    use arandu_middle::amir::{
        AmirBasicBlock, AmirFunc, AmirProgram, AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp,
        AmirTerminator, BlockId, TempId,
    };
    use arandu_middle::layout::DenseRange;
    use arandu_middle::symbol_table::{ScopeId, Symbol, SymbolId, SymbolKind};
    use arandu_middle::types::ArType;

    let mut symbols = arandu_middle::SymbolTable::new(0);
    let fn_sym = SymbolId::new(999, 1);
    symbols.imported_symbols_mut().insert(
        fn_sym,
        Symbol {
            id: fn_sym,
            name: "sync_alloc".into(),
            kind: SymbolKind::Func,
            span: arandu_base::Span::new(0, 0, 0),
            scope: ScopeId(0),
            visibility: arandu_middle::Visibility::Public,
            lang_item: None,
        },
    );
    let info = arandu_typeck::TypeInfo::new();
    let void_ty = info.type_interner.intern(ArType::Void);
    let ptr_ty = info.type_interner.intern(ArType::Ptr(void_ty));
    let mut stmts = AmirStmtTable::default();
    stmts.push(AmirStmt::Assign {
        lhs: TempId(0),
        rhs: AmirRvalue::ArenaAlloc {
            size: 16,
            align: 8,
            payload_ty: void_ty,
        },
    });
    let blocks = vec![AmirBasicBlock {
        id: BlockId(0),
        params: DenseRange::empty(),
        statements: DenseRange::new(0, 1),
        terminator: AmirTerminator::Return,
    }];
    let cfg = arandu_middle::cfg::compute_cfg_edges(&blocks);
    let func = AmirFunc {
        symbol: fn_sym,
        return_type: void_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: vec![AmirTemp {
            id: TempId(0),
            ty: ptr_ty,
            is_copy: true,
            is_nullable: false,
            span: arandu_base::Span::new(0, 0, 0),
        }],
        blocks,
        block_params: Vec::new(),
        stmts,
        cfg,
    };
    let program = AmirProgram {
        funcs: vec![func],
        literal_pool: Default::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let ir = emit_llvm_ir(&program, &symbols, &info).expect("sync ArenaAlloc must emit LLVM IR");
    verify(&ir);
    assert!(
        ir.contains("declare ptr @ar_task_arena_fast_state() nounwind willreturn memory(none)"),
        "expected memory(none) without coroutines:\n{ir}"
    );
}

#[test]
fn task_arena_fast_state_uses_inaccessiblemem_read_with_coroutines() {
    use arandu_middle::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirOperand, AmirProgram, AmirRvalue, AmirStmt,
        AmirStmtTable, AmirTemp, AmirTerminator, BlockId, TempId,
    };
    use arandu_middle::layout::DenseRange;
    use arandu_middle::symbol_table::{ScopeId, Symbol, SymbolId, SymbolKind};
    use arandu_middle::types::ArType;

    let mut symbols = arandu_middle::SymbolTable::new(0);
    let sync_sym = SymbolId::new(999, 1);
    let coro_sym = SymbolId::new(999, 2);
    for (sym, name) in [(sync_sym, "sync_alloc"), (coro_sym, "coro_alloc")] {
        symbols.imported_symbols_mut().insert(
            sym,
            Symbol {
                id: sym,
                name: name.into(),
                kind: SymbolKind::Func,
                span: arandu_base::Span::new(0, 0, 0),
                scope: ScopeId(0),
                visibility: arandu_middle::Visibility::Public,
                lang_item: None,
            },
        );
    }
    let info = arandu_typeck::TypeInfo::new();
    let void_ty = info.type_interner.intern(ArType::Void);
    let ptr_ty = info.type_interner.intern(ArType::Ptr(void_ty));

    let mut sync_stmts = AmirStmtTable::default();
    sync_stmts.push(AmirStmt::Assign {
        lhs: TempId(0),
        rhs: AmirRvalue::ArenaAlloc {
            size: 16,
            align: 8,
            payload_ty: void_ty,
        },
    });
    let sync_blocks = vec![AmirBasicBlock {
        id: BlockId(0),
        params: DenseRange::empty(),
        statements: DenseRange::new(0, 1),
        terminator: AmirTerminator::Return,
    }];
    let sync_cfg = arandu_middle::cfg::compute_cfg_edges(&sync_blocks);
    let sync_func = AmirFunc {
        symbol: sync_sym,
        return_type: void_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: vec![AmirTemp {
            id: TempId(0),
            ty: ptr_ty,
            is_copy: true,
            is_nullable: false,
            span: arandu_base::Span::new(0, 0, 0),
        }],
        blocks: sync_blocks,
        block_params: Vec::new(),
        stmts: sync_stmts,
        cfg: sync_cfg,
    };

    let mut coro_stmts = AmirStmtTable::default();
    coro_stmts.push(AmirStmt::Assign {
        lhs: TempId(0),
        rhs: AmirRvalue::ArenaAlloc {
            size: 16,
            align: 8,
            payload_ty: void_ty,
        },
    });
    let coro_blocks = vec![
        AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(0, 1),
            terminator: AmirTerminator::Suspend {
                future: AmirOperand::Constant(AmirConstant::Nil),
                resume: BlockId(1),
                args: Vec::new(),
            },
        },
        AmirBasicBlock {
            id: BlockId(1),
            params: DenseRange::empty(),
            statements: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        },
    ];
    let coro_cfg = arandu_middle::cfg::compute_cfg_edges(&coro_blocks);
    let coro_func = AmirFunc {
        symbol: coro_sym,
        return_type: void_ty,
        receiver: None,
        params: Vec::new(),
        locals: Vec::new(),
        temps: vec![AmirTemp {
            id: TempId(0),
            ty: ptr_ty,
            is_copy: true,
            is_nullable: false,
            span: arandu_base::Span::new(0, 0, 0),
        }],
        blocks: coro_blocks,
        block_params: Vec::new(),
        stmts: coro_stmts,
        cfg: coro_cfg,
    };

    let program = AmirProgram {
        funcs: vec![sync_func, coro_func],
        literal_pool: Default::default(),
        extern_funcs: Default::default(),
        debug_bindings: Vec::new(),
        debug_blocks: Vec::new(),
        statics: Vec::new(),
    };
    let ir = emit_llvm_ir(&program, &symbols, &info).expect("coro ArenaAlloc must emit LLVM IR");
    verify(&ir);
    assert!(
        ir.contains(
            "declare ptr @ar_task_arena_fast_state() nounwind willreturn memory(inaccessiblemem: read)"
        ),
        "expected memory(inaccessiblemem: read) when module has coroutines:\n{ir}"
    );
    assert!(
        !ir.contains("declare ptr @ar_task_arena_fast_state() nounwind willreturn memory(none)"),
        "must not emit memory(none) when module has coroutines:\n{ir}"
    );
    let coro_body = ir
        .match_indices("define ")
        .find_map(|(idx, _)| {
            let tail = &ir[idx..];
            let header = tail.lines().next()?;
            header.contains("coro_alloc").then_some(tail)
        })
        .unwrap_or_else(|| panic!("coro_alloc definition not found in:\n{ir}"));
    let coro_body = coro_body.split_once('}').expect("coro_alloc end").0;
    assert!(
        coro_body.contains("call ptr @ar_task_arena_alloc("),
        "suspending function must call @ar_task_arena_alloc directly:\n{coro_body}"
    );
    assert!(
        !coro_body.contains("@ar_task_arena_fast_state"),
        "suspending function must not call @ar_task_arena_fast_state:\n{coro_body}"
    );
}

#[test]
fn emits_nonnull_return_attribute_for_proven_non_null_pointer_returns() {
    let source = r#"
func borrow_id(x: ref int): ptr[int] {
    unsafe { return x as ptr[int] }
}

func main(): int {
    let a = 7
    let p = borrow_id(a)
    return 0
}
"#;
    let (amir, tc) = compile_src(source);
    let meta = arandu_mir::alias_metadata::compute_program_alias_metadata_with_types(
        &amir,
        &tc.symbols,
        &tc.type_info.type_interner,
        Some(tc.type_info.as_ref()),
    );
    let ir = emit_llvm_ir_with_alias_metadata(&amir, &tc.symbols, &*tc.type_info, Some(&meta))
        .expect("LLVM emission failed");
    verify(&ir);
    assert!(
        ir.contains("define ") && ir.contains("nonnull ptr @"),
        "expected `nonnull ptr` on proven non-null return in:\n{ir}"
    );
}

#[test]
fn emits_valid_multi_cgu_modules_with_cross_cgu_calls_function_values_and_statics() {
    let source = r#"
static mut COUNTER: int = 10

struct Guard { delta: int }

@Destructor
func Guard.drop(own self): void {
    unsafe {
        COUNTER = COUNTER + self.delta
    }
}

func double_val(x: int): int {
    return x + x
}

func apply_fn(f: func(int) int, x: int): int {
    let a = f(x)
    let b = f(a)
    return b
}

func bump_counter(d: int): int {
    let g = Guard { delta: d }
    unsafe {
        COUNTER = COUNTER + 1
        return COUNTER
    }
}

func read_counter(): int {
    unsafe {
        return COUNTER
    }
}

func main(): int {
    let _ = bump_counter(3)
    let v = apply_fn(double_val, 2)
    return read_counter() + v
}
"#;
    let (mut amir, tc) = compile_src(source);
    let static_sym = amir
        .funcs
        .iter()
        .flat_map(|f| f.stmts.payloads.iter())
        .find_map(|s| match s {
            arandu_middle::amir::AmirStmt::Assign {
                rhs: arandu_middle::amir::AmirRvalue::StaticAddr(sym),
                ..
            } => Some(*sym),
            _ => None,
        })
        .expect("expected StaticAddr for COUNTER");
    let int_ty = tc
        .type_info
        .type_interner
        .intern(arandu_middle::types::ArType::Primitive(
            arandu_middle::types::Primitive::Int,
        ));
    let int_ctfe_ty = arandu_middle::ctfe::IntegerType::new(
        arandu_middle::types::Primitive::Int,
        arandu_middle::layout::DataLayout::ptr_width(8),
    )
    .expect("ctfe int type");
    amir.statics.push(arandu_middle::amir::AmirStatic {
        symbol: static_sym,
        name: "COUNTER".into(),
        ty: int_ty,
        init: arandu_middle::ctfe::ConstValue::Integer(
            arandu_middle::ctfe::ConstInt::new(int_ctfe_ty, 10).expect("ctfe int value"),
        ),
    });
    let cgus_a = emit_llvm_cgus(&amir, &tc.symbols, &*tc.type_info, None, 2)
        .expect("first multi-CGU emit failed");
    let cgus_b = emit_llvm_cgus(&amir, &tc.symbols, &*tc.type_info, None, 2)
        .expect("second multi-CGU emit failed");
    assert_eq!(cgus_a, cgus_b, "multi-CGU emission must be deterministic");
    assert_eq!(cgus_a.len(), 2, "expected 2 CGUs");

    for cgu in &cgus_a {
        verify(&cgu.ir);
    }

    // CGU 0 owns external static definitions; secondary CGUs referencing COUNTER declare it external.
    assert!(
        cgus_a[0].ir.contains("@COUNTER = global "),
        "expected external definition of @COUNTER in CGU 0:\n{}",
        cgus_a[0].ir
    );
    let secondary_uses_counter = cgus_a[1..]
        .iter()
        .any(|cgu| cgu.ir.contains("@COUNTER = external global i8"));
    assert!(
        secondary_uses_counter,
        "expected at least one secondary CGU to declare `@COUNTER = external global i8`"
    );

    // Every cross-CGU `declare` for an Arandu function must match a non-internal `define` elsewhere.
    let all_ir: Vec<&str> = cgus_a.iter().map(|c| c.ir.as_str()).collect();
    for (ci, ir) in all_ir.iter().enumerate() {
        for line in ir.lines() {
            if let Some(rest) = line.strip_prefix("declare ")
                && let Some(at) = rest.find('@')
                && let Some(paren) = rest[at..].find('(')
            {
                let sym = &rest[at + 1..at + paren];
                if sym.starts_with("llvm.") || sym == "write" || sym.starts_with("ar_") {
                    continue;
                }
                let defined_externally = all_ir.iter().enumerate().any(|(oi, other)| {
                    oi != ci
                        && other.lines().any(|dl| {
                            dl.starts_with("define ")
                                && !dl.starts_with("define internal ")
                                && dl.contains(&format!("@{sym}("))
                        })
                });
                assert!(
                    defined_externally,
                    "CGU {ci} declares @{sym} without a non-internal definition in another CGU:\n{ir}"
                );
            }
        }
    }

    let Some(clang) = tool("clang") else {
        return;
    };
    let tmp_dir = std::env::temp_dir().join(format!(
        "arandu-multicgu-test-{}-{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&tmp_dir).expect("create temp dir");
    let mut objs = Vec::with_capacity(cgus_a.len());
    for cgu in &cgus_a {
        let obj = tmp_dir.join(format!("{}.o", cgu.name));
        let mut child = Command::new(&clang)
            .args(["-c", "-O3", "-Wno-override-module", "-x", "ir", "-"])
            .arg("-o")
            .arg(&obj)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn clang");
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin.write_all(cgu.ir.as_bytes()).expect("write IR");
        }
        let status = child.wait().expect("wait clang");
        assert!(status.success(), "clang failed on {}", cgu.name);
        objs.push(obj);
    }
    let exe = tmp_dir.join("multi_cgu_bin");
    let status = Command::new(&clang)
        .args(&objs)
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("link multi-CGU objects");
    assert!(status.success(), "clang link failed");
    let run_status = Command::new(&exe).status().expect("run multi-CGU binary");
    let _ = fs::remove_dir_all(&tmp_dir);
    let llvm_code = run_status.code().expect("multi-CGU binary exit code");
    let module = CraneliftBackend::try_new()
        .expect("Cranelift backend")
        .compile(&amir, &tc.symbols, &*tc.type_info)
        .expect("Cranelift compile");
    let main = unsafe { module.get_fn::<unsafe fn() -> i32>("main") }.expect("main export");
    let cranelift_code = unsafe { main() };
    assert_eq!(llvm_code, cranelift_code, "LLVM multi-CGU vs Cranelift");
    assert_eq!(llvm_code, 22);
}
