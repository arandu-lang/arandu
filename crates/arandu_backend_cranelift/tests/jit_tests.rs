#![cfg(target_pointer_width = "64")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use arandu_backend_cranelift::CraneliftBackend;
use arandu_semantics::literal_pool::AmirLiteralEntry;
use arandu_semantics::{
    DiagCode, lower_to_amir_with_interfaces, lower_to_hir, resolve_for_test, type_check,
};
use std::sync::Arc;

fn compile_src(
    src: &str,
) -> (
    arandu_semantics::amir::AmirProgram,
    arandu_semantics::SymbolTable,
    arandu_semantics::TypeInfo,
) {
    let program = arandu_parser::parse(src).expect("parse failed");
    let mut resolution = resolve_for_test(0, &program);
    Arc::make_mut(&mut resolution.symbols).trusted_stdlib = true;
    let mut tc = type_check(
        resolution,
        &program,
        arandu_semantics::TargetInfo { pointer_width: 64 },
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let (amir, _) = lower_to_amir_with_interfaces(&mut tc, &hir, 8).expect("AMIR lowering failed");
    (
        amir,
        Arc::unwrap_or_clone(tc.symbols),
        Arc::unwrap_or_clone(tc.type_info),
    )
}

fn compile_src_mono(
    src: &str,
) -> (
    arandu_semantics::amir::AmirProgram,
    arandu_semantics::SymbolTable,
    arandu_semantics::TypeInfo,
) {
    let program = arandu_parser::parse(src).expect("parse failed");
    let mut resolution = resolve_for_test(0, &program);
    Arc::make_mut(&mut resolution.symbols).trusted_stdlib = true;
    let mut tc = type_check(
        resolution,
        &program,
        arandu_semantics::TargetInfo { pointer_width: 64 },
    );
    let mut hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let _ =
        arandu_semantics::monomorphize_program(&mut tc, &mut hir).expect("monomorphization failed");
    let (amir, _) = lower_to_amir_with_interfaces(&mut tc, &hir, 8).expect("AMIR lowering failed");
    (
        amir,
        Arc::unwrap_or_clone(tc.symbols),
        Arc::unwrap_or_clone(tc.type_info),
    )
}

fn backend_for_test() -> CraneliftBackend {
    CraneliftBackend::try_new().expect("JIT setup should not fail in test environment")
}

#[test]
fn jit_float_to_unsigned_uses_destination_signedness() {
    let (amir, symbols, info) = compile_src("func convert(x: f64): u64 { return x as u64 }");
    let module = backend_for_test().compile(&amir, &symbols, &info).unwrap();
    // SAFETY: matches the source function's scalar C ABI; module stays alive.
    let convert: unsafe extern "C" fn(f64) -> u64 = unsafe { module.get_fn("convert").unwrap() };
    assert_eq!(unsafe { convert(9223372036854775808.0) }, 1_u64 << 63);
    assert_eq!(unsafe { convert(42.75) }, 42);
}

#[test]
fn jit_literal_shifts_preserve_left_context_signedness() {
    for level in [
        arandu_semantics::OptLevel::O0,
        arandu_semantics::OptLevel::O1,
        arandu_semantics::OptLevel::O2,
    ] {
        let (mut amir, symbols, info) = compile_src(
            "func unsigned(count: u32): u32 { return 2147483648 >> count } func signed(count: i32): i32 { return -8 >> count }",
        );
        arandu_semantics::optimize_amir_checked_with_level(
            &mut amir,
            &symbols,
            &info.type_interner,
            level,
        )
        .unwrap();
        let module = backend_for_test().compile(&amir, &symbols, &info).unwrap();
        // SAFETY: matches each source function's scalar C ABI; module stays alive.
        let unsigned: unsafe extern "C" fn(u32) -> u32 =
            unsafe { module.get_fn("unsigned").unwrap() };
        let signed: unsafe extern "C" fn(i32) -> i32 = unsafe { module.get_fn("signed").unwrap() };
        assert_eq!(unsafe { unsigned(1) }, 1073741824, "{level:?}");
        assert_eq!(unsafe { signed(1) }, -4, "{level:?}");
    }
}

#[test]
fn jit_unit_arguments_preserve_scalar_argument_positions() {
    let (amir, symbols, info) = compile_src(
        "func unit(): void {} func consume(a: void, x: int, b: void, y: int): int { return x + y } func main(): int { let value = unit(); return consume(value, 19, unit(), 23) }",
    );
    let module = backend_for_test().compile(&amir, &symbols, &info).unwrap();
    // SAFETY: matches the source function's scalar C ABI; module stays alive.
    let main: unsafe extern "C" fn() -> i32 = unsafe { module.get_fn("main").unwrap() };
    assert_eq!(unsafe { main() }, 42);
}

#[test]
fn jit_float_literals_preserve_ieee_encodings_after_optimization() {
    for (primitive, cases) in [
        (
            arandu_semantics::types::Primitive::F32,
            &[0_u64, 0x80000000, 1, 0x7f800000, 0xff800000, 0x7fc01234][..],
        ),
        (
            arandu_semantics::types::Primitive::F64,
            &[
                0_u64,
                0x8000000000000000,
                1,
                0x7ff0000000000000,
                0xfff0000000000000,
                0x7ff8000000001234,
            ][..],
        ),
    ] {
        for &bits in cases {
            for level in [
                arandu_semantics::OptLevel::O0,
                arandu_semantics::OptLevel::O1,
                arandu_semantics::OptLevel::O2,
            ] {
                let spelling = if primitive == arandu_semantics::types::Primitive::F32 {
                    "f32"
                } else {
                    "f64"
                };
                let (mut amir, symbols, info) =
                    compile_src(&format!("func value(): {spelling} {{ return 1.0 }}"));
                let ty = arandu_semantics::ctfe::FloatType::new(
                    primitive,
                    arandu_semantics::layout::DataLayout::ptr_width(8),
                )
                .unwrap();
                let value = arandu_semantics::ctfe::ConstFloat::new(ty, bits).unwrap();
                for entry in &mut amir.literal_pool.entries {
                    if matches!(entry, AmirLiteralEntry::FloatBits(_)) {
                        *entry = AmirLiteralEntry::FloatBits(value);
                    }
                }
                arandu_semantics::optimize_amir_checked_with_level(
                    &mut amir,
                    &symbols,
                    &info.type_interner,
                    level,
                )
                .unwrap();
                let module = backend_for_test().compile(&amir, &symbols, &info).unwrap();
                // SAFETY: the source signature above has exactly this C ABI and
                // the compiled module remains alive while the function runs.
                let actual = unsafe {
                    if primitive == arandu_semantics::types::Primitive::F32 {
                        let function: unsafe extern "C" fn() -> f32 =
                            module.get_fn("value").unwrap();
                        u64::from(function().to_bits())
                    } else {
                        let function: unsafe extern "C" fn() -> f64 =
                            module.get_fn("value").unwrap();
                        function().to_bits()
                    }
                };
                assert_eq!(actual, bits, "{spelling} {level:?}");
            }
        }
    }
}

#[test]
fn jit_constant_i32() {
    let src = "func main(): int { return 42; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_signed_negative_cast_preserves_sign() {
    let src = "func main(): int { let a: i8 = -5 as i8; return a as int; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, -5);
}

#[test]
fn jit_add_i32() {
    let src = "func add(a: int, b: int): int { return a + b; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("add").unwrap();
        f(10, 32)
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_control_flow() {
    let src = r#"
    func max(a: int, b: int): int {
        let mut res = 0
        if a > b {
            res = a
        } else {
            res = b
        }
        return res
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("max").unwrap();
        f(10, 20)
    };
    assert_eq!(result, 20);

    let result2: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("max").unwrap();
        f(42, 7)
    };
    assert_eq!(result2, 42);
}

#[test]
fn jit_unsigned_comparison() {
    let src = r#"
    func is_gt(a: u32, b: u32): bool {
        return a > b;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn(u32, u32) -> bool = module.get_fn("is_gt").unwrap();
        f(4294967295, 0)
    };
    assert!(result);
}

#[test]
fn jit_unsigned_div() {
    let src = r#"
    func half(a: u32): u32 {
        return a / 2;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: u32 = unsafe {
        let f: unsafe fn(u32) -> u32 = module.get_fn("half").unwrap();
        f(4_294_967_295)
    };
    // u32::MAX / 2 = 2_147_483_647; signed interpretation (-1 / 2) would be 0.
    assert_eq!(result, 2_147_483_647);
}

#[test]
fn jit_unsigned_mod() {
    let src = r#"
    func rem(a: u32, b: u32): u32 {
        return a % b;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: u32 = unsafe {
        let f: unsafe fn(u32, u32) -> u32 = module.get_fn("rem").unwrap();
        f(4_294_967_295, 4_294_967_294)
    };
    assert_eq!(result, 1);
}

#[test]
fn jit_unsigned_shift_right() {
    let src = r#"
    func shr(a: u32): u32 {
        return a >> 1;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: u32 = unsafe {
        let f: unsafe fn(u32) -> u32 = module.get_fn("shr").unwrap();
        f(4_294_967_295)
    };
    // Logical shift: 0xFFFF_FFFF >> 1 = 0x7FFF_FFFF
    assert_eq!(result, 2_147_483_647);
}

#[test]
fn jit_signed_div() {
    let src = r#"
    func div(a: int, b: int): int {
        return a / b;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe fn(i64, i64) -> i64 = module.get_fn("div").unwrap();
        f(-1, 2)
    };
    assert_eq!(result, 0);
}

#[test]
fn jit_signed_mod() {
    let src = r#"
    func rem(a: int, b: int): int {
        return a % b;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("rem").unwrap();
        f(-7, 3)
    };
    assert_eq!(result, -1);
}

#[test]
fn jit_signed_comparison() {
    let src = r#"
    func is_gt(a: int, b: int): bool {
        return a > b;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("is_gt").unwrap();
        f(-1, 0)
    };
    assert!(!result);
}

#[test]
fn jit_signed_shift_right() {
    let src = r#"
    func shr(a: int): int {
        return a >> 1;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("shr").unwrap();
        f(-1)
    };
    // Arithmetic shift: -1 >> 1 = -1
    assert_eq!(result, -1);
}

#[test]
fn jit_float_add() {
    let src = "func add(a: float, b: float): float { return a + b; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: f64 = unsafe {
        let f: unsafe fn(f64, f64) -> f64 = module.get_fn("add").unwrap();
        f(1.5, 2.5)
    };
    assert_eq!(result, 4.0);
}

#[test]
fn jit_float_mul() {
    let src = "func mul(a: float, b: float): float { return a * b; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: f64 = unsafe {
        let f: unsafe fn(f64, f64) -> f64 = module.get_fn("mul").unwrap();
        f(3.0, 1.5)
    };
    assert_eq!(result, 4.5);
}

#[test]
fn jit_float_compare() {
    let src = "func is_gt(a: float, b: float): bool { return a > b; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: bool = unsafe {
        let f: unsafe fn(f64, f64) -> bool = module.get_fn("is_gt").unwrap();
        f(3.0, 2.0)
    };
    assert!(result);
    let result: bool = unsafe {
        let f: unsafe fn(f64, f64) -> bool = module.get_fn("is_gt").unwrap();
        f(2.0, 3.0)
    };
    assert!(!result);
}

#[test]
fn jit_ieee754_nan_comparisons() {
    let src = r#"
    func cmp_eq(a: float, b: float): bool { return a == b; }
    func cmp_ne(a: float, b: float): bool { return a != b; }
    func cmp_lt(a: float, b: float): bool { return a < b; }
    func cmp_gt(a: float, b: float): bool { return a > b; }
    func cmp_le(a: float, b: float): bool { return a <= b; }
    func cmp_ge(a: float, b: float): bool { return a >= b; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let nan = f64::NAN;
    let one = 1.0;

    unsafe {
        let f_eq: unsafe fn(f64, f64) -> bool = module.get_fn("cmp_eq").unwrap();
        let f_ne: unsafe fn(f64, f64) -> bool = module.get_fn("cmp_ne").unwrap();
        let f_lt: unsafe fn(f64, f64) -> bool = module.get_fn("cmp_lt").unwrap();
        let f_gt: unsafe fn(f64, f64) -> bool = module.get_fn("cmp_gt").unwrap();
        let f_le: unsafe fn(f64, f64) -> bool = module.get_fn("cmp_le").unwrap();
        let f_ge: unsafe fn(f64, f64) -> bool = module.get_fn("cmp_ge").unwrap();

        // IEEE 754-2019: NaN compared to NaN
        assert!(!f_eq(nan, nan), "nan == nan must be false");
        assert!(f_ne(nan, nan), "nan != nan must be true");
        assert!(!f_lt(nan, nan), "nan < nan must be false");
        assert!(!f_gt(nan, nan), "nan > nan must be false");
        assert!(!f_le(nan, nan), "nan <= nan must be false");
        assert!(!f_ge(nan, nan), "nan >= nan must be false");

        // IEEE 754-2019: NaN compared to ordered value
        assert!(!f_eq(nan, one), "nan == 1.0 must be false");
        assert!(f_ne(nan, one), "nan != 1.0 must be true");
        assert!(!f_lt(nan, one), "nan < 1.0 must be false");
        assert!(!f_gt(nan, one), "nan > 1.0 must be false");
        assert!(!f_le(nan, one), "nan <= 1.0 must be false");
        assert!(!f_ge(nan, one), "nan >= 1.0 must be false");

        assert!(!f_eq(one, nan), "1.0 == nan must be false");
        assert!(f_ne(one, nan), "1.0 != nan must be true");
        assert!(!f_lt(one, nan), "1.0 < nan must be false");
        assert!(!f_gt(one, nan), "1.0 > nan must be false");
        assert!(!f_le(one, nan), "1.0 <= nan must be false");
        assert!(!f_ge(one, nan), "1.0 >= nan must be false");

        // Standard ordered comparisons
        assert!(f_eq(one, 1.0), "1.0 == 1.0 must be true");
        assert!(f_ne(one, 2.0), "1.0 != 2.0 must be true");
        assert!(f_lt(one, 2.0), "1.0 < 2.0 must be true");
        assert!(f_gt(2.0, one), "2.0 > 1.0 must be true");
    }
}

#[test]
fn jit_cross_function_call() {
    let src = r#"
    func helper(): int {
        return 42;
    }
    func main(): int {
        return helper();
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_string_literal() {
    let src = r#"func hello(): str { return "hello jit"; }"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: *const u8 = unsafe {
        let f: unsafe fn() -> *const u8 = module.get_fn("hello").unwrap();
        f()
    };
    assert!(!result.is_null());
}

#[test]
fn jit_string_interpolation() {
    // Verifies StringInterp lowering + Cranelift concat (malloc/memcpy).
    // Exercises both `${name}` and `$name` forms without relying on fat-pointer
    // return ABI details beyond "program runs and returns 0".
    let src = r#"
    func main(): int {
        let name = "Bruno"
        let a = "Oi, ${name}"
        let b = "Oi, $name"
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("string interpolation should compile in Cranelift JIT");

    let code: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(code, 0);
}

#[test]
fn jit_to_str_int_interp() {
    // ToStr v0.1: int in interpolation → host helper + StringInterp.
    let src = r#"
    func main(): int {
        let n: int = 42
        let s = "n=${n}"
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("ToStr int interp should compile in Cranelift JIT");

    let code: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(code, 0);
}

#[test]
fn jit_to_str_bool_and_float() {
    let src = r#"
    func main(): int {
        let a = "b=${true}"
        let b = "f=${1.5}"
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("ToStr bool/float interp should compile");

    let code: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(code, 0);
}

#[test]
fn jit_io_println_to_str() {
    // Prelude io.println + ToStr of int (does not assert stdout; just exit 0).
    let src = r#"
    import io
    func main(): int {
        io.println(42)
        io.println("x=${1}")
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("io.println + ToStr should compile");

    let code: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(code, 0);
}

#[test]
fn jit_to_str_method_and_matrix() {
    let src = r#"
    import io
    func main(): int {
        let n: int = 42
        let b: bool = false
        let c: char = 'A'
        let u: uint = 3
        let f: float = 2.5
        let i8v: i8 = -1
        let u32v: u32 = 8
        let s = n.to_str()
        io.println(s)
        io.println(b.to_str())
        io.println(c)
        io.println(u)
        io.println(f)
        io.println(i8v)
        io.println(u32v)
        io.println("m=${b}|${n}|${f}")
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("to_str method matrix should compile");

    let code: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(code, 0);
}

#[test]
fn format_f64_v01_specials_and_integers() {
    use arandu_backend_cranelift::to_str_runtime::format_f64_v01;
    assert_eq!(format_f64_v01(2.0), "2");
    assert_eq!(format_f64_v01(-3.0), "-3");
    assert_eq!(format_f64_v01(f64::NAN), "nan");
    assert_eq!(format_f64_v01(f64::INFINITY), "inf");
    assert_eq!(format_f64_v01(f64::NEG_INFINITY), "-inf");
    assert!(format_f64_v01(1.5).starts_with("1.5"));
}

/// A3.6: host pending_once then block_on yields Ready(payload).
#[test]
fn jit_a3_6_pending_once_block_on() {
    unsafe {
        let s = arandu_backend_cranelift::poll_runtime::ar_co_pending_once_i64(42);
        let mut out = 0i64;
        assert_eq!(
            arandu_backend_cranelift::poll_runtime::ar_co_poll_i64(s, &mut out),
            1,
            "first poll Pending"
        );
        assert_eq!(
            arandu_backend_cranelift::poll_runtime::ar_co_poll_i64(s, &mut out),
            0
        );
        assert_eq!(out, 42);
        let s2 = arandu_backend_cranelift::poll_runtime::ar_co_pending_once_i64(7);
        assert_eq!(
            arandu_backend_cranelift::poll_runtime::ar_co_block_on_i64(s2),
            7
        );
    }
}

/// A3.6: await through CoroutineReady (disc=0 fast path) still returns 42.
#[test]
fn jit_a3_6_await_ready_layout() {
    let src = r#"
    func main(): int {
        let x = async { 42 }
        return await x
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

/// A3.3: async block → stack-ready coroutine + await.
#[test]
fn jit_a3_3_stack_async_block() {
    let src = r#"
    func main(): int {
        let x = async { 42 }
        return await x
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let has_stack = amir.funcs.iter().any(|f| {
        f.blocks.iter().any(|b| {
            for stmt in f.block_stmts(b.id) {
                if let arandu_semantics::amir::AmirStmt::Assign {
                    rhs: arandu_semantics::amir::AmirRvalue::CoroutineReady { stack: true, .. },
                    ..
                } = stmt
                {
                    return true;
                }
            }
            false
        })
    });
    assert!(has_stack, "expected CoroutineReady {{ stack: true }}");
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

/// A3.1: suspend split inside async func (ready-only drive still returns 11).
#[test]
fn jit_a3_1_suspend_split() {
    let src = r#"
    async func inner(): int {
        return 1
    }
    async func outer(): int {
        let a = 10
        let b = await inner()
        return a + b
    }
    func main(): int {
        return await outer()
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    assert!(
        amir.funcs.iter().any(|f| {
            f.blocks.iter().any(|b| {
                matches!(
                    b.terminator,
                    arandu_semantics::amir::AmirTerminator::Suspend { .. }
                )
            })
        }),
        "expected Suspend terminator in outer"
    );
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 11);
}

/// A3.0: async block + await (ready coroutine).
#[test]
fn jit_a3_async_block_await() {
    let src = r#"
    func main(): int {
        let x = async { 42 }
        return await x
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

/// A3.0: async func return sugar + await.
#[test]
fn jit_a3_async_func_await() {
    let src = r#"
    async func answer(): int {
        return 7
    }
    func main(): int {
        return await answer()
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 7);
}

/// BC.4a: `&*p` reborrow through `AmirProjection::Deref` (use_var of pointer local).
#[test]
fn jit_bc4a_reborrow_deref() {
    let src = r#"
    func main(): int {
        let n = 42
        let p = &n
        let q = &*p
        return *q
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

/// BC.4a: field borrow of materialised object (`&p.x`).
#[test]
fn jit_bc4a_field_borrow() {
    let src = r#"
    struct Point {
        x: int
        y: int
    }
    func main(): int {
        let p = Point { x: 11, y: 22 }
        let r = &p.x
        return *r
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 11);
}

#[test]
fn jit_struct_field_access() {
    let src = r#"
    struct Point {
        x: int
        y: int
    }
    func get_x(p: Point): int {
        return p.x
    }
    func get_y(p: Point): int {
        return p.y
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    let p = Point { x: 10, y: 20 };
    let result: i32 = unsafe {
        let f: unsafe extern "C" fn(Point) -> i32 = module.get_fn("get_x").unwrap();
        f(p)
    };
    assert_eq!(result, 10);
    let p2 = Point { x: 10, y: 20 };
    let result: i32 = unsafe {
        let f: unsafe extern "C" fn(Point) -> i32 = module.get_fn("get_y").unwrap();
        f(p2)
    };
    assert_eq!(result, 20);
}

#[test]
fn jit_sub_i32() {
    let src = "func sub(a: int, b: int): int { return a - b; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("sub").unwrap();
        f(10, 3)
    };
    assert_eq!(result, 7);
}

#[test]
fn jit_neg_i32() {
    let src = "func neg(a: int): int { return -a; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("neg").unwrap();
        f(42)
    };
    assert_eq!(result, -42);
}

#[test]
fn jit_equality() {
    let src = r#"
    func eq(a: int, b: int): bool { return a == b; }
    func neq(a: int, b: int): bool { return a != b; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("eq").unwrap();
        f(3, 3)
    };
    assert!(result);
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("eq").unwrap();
        f(3, 4)
    };
    assert!(!result);
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("neq").unwrap();
        f(3, 4)
    };
    assert!(result);
}

#[test]
fn jit_less_than() {
    let src = r#"
    func lt(a: int, b: int): bool { return a < b; }
    func lte(a: int, b: int): bool { return a <= b; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("lt").unwrap();
        f(2, 3)
    };
    assert!(result);
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("lt").unwrap();
        f(3, 2)
    };
    assert!(!result);
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("lte").unwrap();
        f(3, 3)
    };
    assert!(result);
}

#[test]
fn jit_greater_equal() {
    let src = r#"
    func gte(a: int, b: int): bool { return a >= b; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("gte").unwrap();
        f(5, 3)
    };
    assert!(result);
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("gte").unwrap();
        f(3, 5)
    };
    assert!(!result);
    let result: bool = unsafe {
        let f: unsafe fn(i32, i32) -> bool = module.get_fn("gte").unwrap();
        f(3, 3)
    };
    assert!(result);
}

#[test]
fn jit_logical_not() {
    let src = r#"
    func not(a: bool): bool { return !a; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: bool = unsafe {
        let f: unsafe fn(bool) -> bool = module.get_fn("not").unwrap();
        f(true)
    };
    assert!(!result);
    let result: bool = unsafe {
        let f: unsafe fn(bool) -> bool = module.get_fn("not").unwrap();
        f(false)
    };
    assert!(result);
}

#[test]
fn jit_logical_or_and() {
    let src = r#"
    func or(a: bool, b: bool): bool { return a || b; }
    func and(a: bool, b: bool): bool { return a && b; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: bool = unsafe {
        let f: unsafe fn(bool, bool) -> bool = module.get_fn("or").unwrap();
        f(true, false)
    };
    assert!(result);
    let result: bool = unsafe {
        let f: unsafe fn(bool, bool) -> bool = module.get_fn("or").unwrap();
        f(false, false)
    };
    assert!(!result);
    let result: bool = unsafe {
        let f: unsafe fn(bool, bool) -> bool = module.get_fn("and").unwrap();
        f(true, true)
    };
    assert!(result);
    let result: bool = unsafe {
        let f: unsafe fn(bool, bool) -> bool = module.get_fn("and").unwrap();
        f(true, false)
    };
    assert!(!result);
}

#[test]
fn jit_bitwise_and_or_xor() {
    let src = r#"
    func band(a: int, b: int): int { return a & b; }
    func bor(a: int, b: int): int { return a | b; }
    func bxor(a: int, b: int): int { return a ^ b; }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("band").unwrap();
        f(0xFF, 0x0F)
    };
    assert_eq!(result, 0x0F);
    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("bor").unwrap();
        f(0xF0, 0x0F)
    };
    assert_eq!(result, 0xFF);
    let result: i32 = unsafe {
        let f: unsafe fn(i32, i32) -> i32 = module.get_fn("bxor").unwrap();
        f(0xFF, 0x0F)
    };
    assert_eq!(result, 0xF0);
}

#[test]
fn jit_bitwise_not() {
    let src = "func bnot(a: int): int { return ~a; }";
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("bnot").unwrap();
        f(0x0F)
    };
    assert_eq!(result, !0x0F);
}

#[test]
fn jit_int_match() {
    let src = r#"
    func classify(x: int): int {
        return match x {
            1 => 10
            2 => 20
            _ => 30
        }
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("classify").unwrap();
        f(1)
    };
    assert_eq!(result, 10);
    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("classify").unwrap();
        f(2)
    };
    assert_eq!(result, 20);
    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("classify").unwrap();
        f(99)
    };
    assert_eq!(result, 30);
}

#[test]
fn jit_enum_match() {
    let src = r#"
    enum Color {
        Red,
        Green,
        Blue,
    }
    func pick(c: Color): int {
        return match c {
            Color.Red => 1
            Color.Green => 2
            Color.Blue => 3
        }
    }
    func test_red(): int {
        return pick(Color.Red);
    }
    func test_green(): int {
        return pick(Color.Green);
    }
    func test_blue(): int {
        return pick(Color.Blue);
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result_red: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("test_red").unwrap();
        f()
    };
    assert_eq!(result_red, 1);
    let result_green: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("test_green").unwrap();
        f()
    };
    assert_eq!(result_green, 2);
    let result_blue: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("test_blue").unwrap();
        f()
    };
    assert_eq!(result_blue, 3);
}

#[test]
fn jit_enum_none_payload_never_read() {
    let src = r#"
    enum MaybeInt {
        None,
        Some(int),
    }
    func get_value(m: MaybeInt): int {
        return match m {
            MaybeInt.None => 0
            MaybeInt.Some(val) => val
        }
    }
    func run_loop(n: int): int {
        let mut i = 0;
        let mut sum = 0;
        while i < n {
            let m = MaybeInt.None;
            sum = sum + get_value(m);
            i = i + 1;
        }
        return sum;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn(i32) -> i32 = module.get_fn("run_loop").unwrap();
        f(1000)
    };
    assert_eq!(result, 0);
}

#[test]
fn jit_enum_int_payload_uses_pointer_width() {
    let src = r#"
    enum Number {
        Value(isize),
    }
    func main(): isize {
        return match Number.Value(4294967303) {
            Number.Value(value) => value
        }
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i64 = unsafe {
        let f: unsafe fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 4_294_967_303);
}

#[test]
fn jit_tuple() {
    let src = r#"
    func pair(): (int, bool) {
        return 42, true;
    }
    func get_first(): int {
        let x, y = pair();
        return x;
    }
    func get_second(): bool {
        let x, y = pair();
        return y;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let first: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("get_first").unwrap();
        f()
    };
    assert_eq!(first, 42);
    let second: bool = unsafe {
        let f: unsafe fn() -> bool = module.get_fn("get_second").unwrap();
        f()
    };
    assert!(second);
}

#[test]
fn jit_struct_literal() {
    let src = r#"
    struct Point {
        x: int
        y: int
    }
    func get_sum(): int {
        let p = Point { x: 10, y: 20 };
        return p.x + p.y;
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let sum: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("get_sum").unwrap();
        f()
    };
    assert_eq!(sum, 30);
}

#[test]
fn jit_borrows_named_struct_field_as_aggregate_pointer() {
    let src = r#"
    struct Stats {
        code: int
    }
    func Stats.add(self: mut ref Stats, other: ref Stats): void {
        self.code = self.code + other.code
    }
    struct Report {
        total: Stats
    }
    func main(): int {
        let mut report = Report { total: Stats { code: 1 } }
        let delta = Stats { code: 41 }
        report.total.add(delta)
        return report.total.code
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_returns_ice_on_invalid_literal_pool() {
    let (mut amir, symbols, type_info) = compile_src("func main(): int { return 42; }");
    for entry in &mut amir.literal_pool.entries {
        if let AmirLiteralEntry::Int(value) = entry {
            *value = "not_an_int".into();
            break;
        }
    }

    let backend = backend_for_test();
    let err = match backend.compile(&amir, &symbols, &type_info) {
        Err(err) => err,
        Ok(_) => panic!("expected codegen ICE for invalid literal pool"),
    };
    assert_eq!(err.code, DiagCode::ICEGEN001);
    assert!(
        err.message.contains("invalid integer literal"),
        "unexpected ICE message: {}",
        err.message
    );
}

#[test]
fn jit_rejects_invalid_enum_payload_projection_offsets() {
    use arandu_semantics::amir::{AmirRvalue, AmirStmt};
    use arandu_semantics::types::{ArType, Primitive};

    let source = "enum Pair { Values(int, int) } func main(): int { return match Pair.Values(20, 22) { Pair.Values(a, b) => a + b } }";
    for oversized in [false, true] {
        let (mut amir, symbols, info) = compile_src(source);
        let byte = info.type_interner.intern(ArType::Primitive(Primitive::U8));
        let int = info.type_interner.intern(ArType::Primitive(Primitive::Int));
        let large = info
            .type_interner
            .intern(ArType::Array(u64::try_from(i32::MAX).unwrap() + 1, byte));
        let tuple = info.type_interner.intern(ArType::Tuple(
            info.type_interner.push_type_args(&[large, int]),
        ));
        let mut changed = false;
        for function in &mut amir.funcs {
            for statement in function.stmts.payloads.iter_mut() {
                if let AmirStmt::Assign {
                    rhs:
                        AmirRvalue::EnumPayload {
                            index, tuple_ty, ..
                        },
                    ..
                } = statement
                {
                    if oversized {
                        *tuple_ty = Some(tuple);
                        *index = 1;
                    } else {
                        *index = usize::MAX;
                    }
                    changed = true;
                }
            }
        }
        assert!(changed, "fixture must contain tuple payload projections");
        let error = match backend_for_test().compile(&amir, &symbols, &info) {
            Err(error) => error,
            Ok(_) => panic!("invalid payload projection must not produce executable code"),
        };
        assert_eq!(error.code, DiagCode::ICEGEN001);
        let expected = if oversized {
            "offset limit"
        } else {
            "EnumPayload field"
        };
        assert!(error.message.contains(expected), "{}", error.message);
    }
}

/// Regression test: two enums sharing a variant name must not collide
/// on their discriminant tags.
///
/// ## What this guards against
///
/// The variant resolution fallback used to scan `enum_variant_tags` globally
/// by name — so `Color.Red` and `Status.Red` could silently resolve to
/// whichever `SymbolId` the hashmap returned first (non-deterministic with
/// standard HashMap; consistent-but-wrong with FxHashMap since it does not
/// randomize its seed per process, so a collision would mask itself in CI).
///
/// The fix registers both the definition-site SymbolId ("Red") *and* the
/// associated-member SymbolId ("Color.Red") in `enum_variant_tags` during
/// `collect_type_shapes`, so the direct `.get(symbol)` hit never falls
/// through to the name-based global scan.
///
/// ## Why this test is deterministic
///
/// Rather than relying on iteration order to expose the bug, the test
/// encodes the expected discriminant as the JIT return value and asserts
/// it numerically.  A regression produces tag 1 (the wrong variant) instead
/// of 0, failing the assert regardless of hashmap ordering.
#[test]
fn jit_enum_cross_variant_name_no_collision() {
    let src = r#"
        enum Color  { Red, Green }
        enum Status { Yellow, Red }

        func color_tag() : int {
            return match Color.Red {
                Color.Red   => 0
                Color.Green => 1
            }
        }

        func status_tag() : int {
            return match Status.Red {
                Status.Yellow => 0
                Status.Red    => 1
            }
        }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let color_tag: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("color_tag").unwrap();
        f()
    };
    let status_tag: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("status_tag").unwrap();
        f()
    };

    // Color.Red is declared first in Color → match arm 0.
    // Status.Red is declared SECOND in Status (Yellow first) → match arm 1.
    // The asymmetry is intentional: if the bug regresses and Color.Red is
    // resolved using Status.Red's discriminant (1) or vice-versa (0),
    // the wrong arm fires and the assert catches it — regardless of which
    // direction the cross-enum lookup goes and regardless of hashmap ordering.
    assert_eq!(color_tag, 0, "Color.Red must match arm 0 (tag 0 in Color)");
    assert_eq!(
        status_tag, 1,
        "Status.Red must match arm 1 (tag 1 in Status, Yellow is 0)"
    );
}

#[test]
fn jit_ice_call_through_a_value_that_is_not_a_function() {
    use arandu_semantics::amir::{AmirConstant, AmirOperand, AmirStmt, InstrId};
    let src = "func main(): int { return 0; }";
    let (mut amir, symbols, type_info) = compile_src(src);

    // Convert the first statement to a call through a non-function value.
    let id = amir.funcs[0].blocks[0]
        .statements
        .iter_ids::<InstrId>()
        .next()
        .unwrap();

    *amir.funcs[0].stmts.get_mut(id).unwrap() = AmirStmt::Call {
        lhs: None,
        callee: AmirOperand::Constant(AmirConstant::Bool(true)),
        args: Default::default(),
        return_borrow: None,
    };

    let backend = backend_for_test();
    let err = match backend.compile(&amir, &symbols, &type_info) {
        Err(e) => e,
        Ok(_) => panic!("should return ICE"),
    };

    assert!(
        err.message
            .contains("call through a value that is not a function"),
        "msg: {}",
        err.message
    );
}

#[test]
fn jit_err_new_is_non_nil_handle() {
    // `err.new` returns a non-null message handle so `e != nil` works for Result.Err.
    let src = r#"
        import err

        func fail(): Result<int, Err> {
            return Result.Err(err.new("boom"))
        }

        func ok(): Result<int, Err> {
            return Result.Ok(7)
        }

        func main(): int {
            let v = ok() catch 0
            let _, e = fail()
            if e != nil {
                return v
            }
            return 0
        }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("err.new Result path should compile");

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 7, "Err handle from err.new must be non-nil");
}

#[test]
fn jit_safe_field_and_null_coalesce() {
    let src = r#"
        struct Point {
            x: int
            y: int
        }

        func readX(p: Point?): int {
            return p?.x ?? 0
        }

        func main(): int {
            let missing: Point? = nil
            let a = readX(missing)
            let p: Point? = Point { x: 3, y: 9 }
            let b = readX(p)
            return a + b
        }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("safe field should compile");

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 3);
}

#[test]
fn jit_nullable_int_zero_not_nil() {
    let src = r#"
        func main(): int {
            let a: int? = nil
            let b: int? = 0
            let c: int? = 5
            let x = a ?? 99
            let y = b ?? 99
            let z = c ?? 99
            return x + y * 100 + z * 10000
        }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("int? should compile");
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 50099, "int? = 0 must not collapse to nil");
}

#[test]
fn jit_catch_and_err_message() {
    let src = r#"
        import err
        import io

        func fail(): Result<int, Err> {
            return Result.Err(err.new("missingPath"))
        }

        func ok(): Result<int, Err> {
            return Result.Ok(7)
        }

        func main(): int {
            let a = fail() catch 3
            let b = ok() catch 0
            let _ = fail() catch |e| {
                io.println(e)
                0
            }
            return a * 10 + b
        }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("catch + err message should compile");
    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 37);
}

#[test]
fn jit_enum_match_main() {
    let src = r#"
        enum Color {
            Red,
            Green,
            Blue,
        }

        func pick(c: Color): int {
            return match c {
                Color.Red => 1
                Color.Green => 2
                Color.Blue => 3
            }
        }

        func main(): int {
            return pick(Color.Green)
        }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("enum match should compile");

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 2);
}

/// G4: type-erased ABI copies the aggregate bytes, not its incidental JIT pointer.
#[test]
fn jit_gen_insert_get_copy_tuple() {
    use arandu_base::span::Span;
    use arandu_semantics::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirOperand, AmirProgram, AmirRvalue, AmirStmt,
        AmirStmtTable, AmirTemp, AmirTerminator, BlockId, GenArenaDomain, TempId,
    };
    use arandu_semantics::cfg::compute_cfg_edges;
    use arandu_semantics::layout::DenseRange;
    use arandu_semantics::literal_pool::AmirLiteralPool;
    use arandu_semantics::types::{ArType, Primitive, TypeInterner};
    use arandu_semantics::{SymbolKind, SymbolTable};

    let interner = TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
    let tuple_ty = interner.intern(ArType::tuple(&[int_ty, int_ty], &interner));
    let gen_ty = interner.intern(ArType::GenRef);

    let mut stmts = AmirStmtTable::new();
    // t1 = (42, 43)
    stmts.push(AmirStmt::Assign {
        lhs: TempId::from_usize(1),
        rhs: AmirRvalue::Tuple {
            items: vec![
                AmirOperand::Constant(AmirConstant::Pool(
                    arandu_semantics::literal_pool::LiteralId(0),
                )),
                AmirOperand::Constant(AmirConstant::Pool(
                    arandu_semantics::literal_pool::LiteralId(1),
                )),
            ],
        },
    });
    stmts.push(AmirStmt::Assign {
        lhs: TempId::from_usize(2),
        rhs: AmirRvalue::GenInsert {
            value: AmirOperand::Copy(TempId::from_usize(1)),
            payload_ty: tuple_ty,
            arena: GenArenaDomain::CompilerManaged,
            origin: Span::new(0, 0, 0),
        },
    });
    stmts.push(AmirStmt::Assign {
        lhs: TempId::from_usize(3),
        rhs: AmirRvalue::GenGet {
            gen_ref: AmirOperand::Copy(TempId::from_usize(2)),
            payload_ty: tuple_ty,
            arena: GenArenaDomain::CompilerManaged,
            origin: Span::new(0, 0, 0),
        },
    });
    stmts.push(AmirStmt::Assign {
        lhs: TempId::from_usize(0),
        rhs: AmirRvalue::FieldAccess {
            base: AmirOperand::Copy(TempId::from_usize(3)),
            field: 1,
        },
    });
    let block = AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::new(0, 4),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    };
    let blocks = vec![block];
    let cfg = compute_cfg_edges(&blocks);
    let mut pool = AmirLiteralPool::default();
    let lit = pool.intern_int("42");
    assert_eq!(lit.0, 0);
    let updated = pool.intern_int("43");
    assert_eq!(updated.0, 1);

    let mut symbols = SymbolTable::new(0);
    let scope = symbols.global_scope();
    let main_sym = symbols
        .define(scope, "main", SymbolKind::Func, Span::new(0, 0, 0))
        .expect("define main");

    let func = AmirFunc {
        symbol: main_sym,
        return_type: int_ty,
        receiver: None,
        params: vec![],
        locals: vec![],
        temps: vec![
            AmirTemp {
                id: TempId::from_usize(0),
                ty: int_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            },
            AmirTemp {
                id: TempId::from_usize(1),
                ty: tuple_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            },
            AmirTemp {
                id: TempId::from_usize(2),
                ty: gen_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            },
            AmirTemp {
                id: TempId::from_usize(3),
                ty: tuple_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 0),
            },
        ],
        blocks,

        block_params: Vec::new(),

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
    let type_info = arandu_semantics::TypeInfo {
        type_interner: interner,
        ..Default::default()
    };
    let backend = backend_for_test();
    let module = backend
        .compile(&program, &symbols, &type_info)
        .expect("gen JIT compile");
    let result: i64 = unsafe {
        let f: unsafe fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 43);
}

/// Regression guard for the legacy Vec host ABI (`ar_vec_new` / `ar_vec_push` /
/// `ar_vec_len`). The JIT declares these as imports in `jit/symbols.rs`; compile
/// never sees the Rust runtime signature, so a declaration drift (wrong arity or
/// return type) must fail here instead of silently calling a mismatched symbol.
#[test]
fn jit_vec_legacy_handle_len_abi() {
    use arandu_base::span::Span;
    use arandu_semantics::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirOperand, AmirProgram, AmirStmt, AmirStmtTable,
        AmirTemp, AmirTerminator, BlockId, TempId,
    };
    use arandu_semantics::cfg::compute_cfg_edges;
    use arandu_semantics::layout::DenseRange;
    use arandu_semantics::literal_pool::AmirLiteralPool;
    use arandu_semantics::types::{ArType, Primitive, TypeInterner};
    use arandu_semantics::{SymbolKind, SymbolTable};

    let interner = TypeInterner::new();
    let int_ty = interner.intern(ArType::Primitive(Primitive::Int));

    let mut symbols = SymbolTable::new(0);
    let scope = symbols.global_scope();
    let main_sym = symbols
        .define(scope, "main", SymbolKind::Func, Span::new(0, 0, 0))
        .expect("define main");
    let vec_new_sym = symbols
        .define(
            scope,
            "ar_vec_new",
            SymbolKind::ExternFunc,
            Span::new(0, 0, 0),
        )
        .expect("define ar_vec_new");
    let vec_push_sym = symbols
        .define(
            scope,
            "ar_vec_push",
            SymbolKind::ExternFunc,
            Span::new(0, 0, 0),
        )
        .expect("define ar_vec_push");
    let vec_len_sym = symbols
        .define(
            scope,
            "ar_vec_len",
            SymbolKind::ExternFunc,
            Span::new(0, 0, 0),
        )
        .expect("define ar_vec_len");

    let mut pool = AmirLiteralPool::default();
    let ten = pool.intern_int("10");
    let twenty = pool.intern_int("20");

    // t1 = ar_vec_new()
    // ar_vec_push(t1, 10); ar_vec_push(t1, 20)
    // t0 = ar_vec_len(t1)
    // return t0
    let mut stmts = AmirStmtTable::new();
    stmts.push(AmirStmt::Call {
        lhs: Some(TempId::from_usize(1)),
        callee: AmirOperand::FunctionRef(vec_new_sym),
        args: vec![].into(),
        return_borrow: None,
    });
    stmts.push(AmirStmt::Call {
        lhs: None,
        callee: AmirOperand::FunctionRef(vec_push_sym),
        args: vec![
            AmirOperand::Copy(TempId::from_usize(1)),
            AmirOperand::Constant(AmirConstant::Pool(ten)),
        ]
        .into(),
        return_borrow: None,
    });
    stmts.push(AmirStmt::Call {
        lhs: None,
        callee: AmirOperand::FunctionRef(vec_push_sym),
        args: vec![
            AmirOperand::Copy(TempId::from_usize(1)),
            AmirOperand::Constant(AmirConstant::Pool(twenty)),
        ]
        .into(),
        return_borrow: None,
    });
    stmts.push(AmirStmt::Call {
        lhs: Some(TempId::from_usize(0)),
        callee: AmirOperand::FunctionRef(vec_len_sym),
        args: vec![AmirOperand::Copy(TempId::from_usize(1))].into(),
        return_borrow: None,
    });
    let block = AmirBasicBlock {
        id: BlockId::from_usize(0),
        statements: DenseRange::new(0, 4),
        params: DenseRange::empty(),
        terminator: AmirTerminator::Return,
    };
    let cfg = compute_cfg_edges(std::slice::from_ref(&block));
    let temp = |id: usize| AmirTemp {
        id: TempId::from_usize(id),
        ty: int_ty,
        is_copy: true,
        is_nullable: false,
        span: Span::new(0, 0, 0),
    };
    let func = AmirFunc {
        symbol: main_sym,
        return_type: int_ty,
        receiver: None,
        params: vec![],
        locals: vec![],
        temps: vec![temp(0), temp(1)],
        blocks: vec![block],

        block_params: Vec::new(),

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
    let type_info = arandu_semantics::TypeInfo {
        type_interner: interner,
        ..Default::default()
    };
    let backend = backend_for_test();
    let module = backend
        .compile(&program, &symbols, &type_info)
        .expect("vec handle ABI JIT compile");
    let result: i64 = unsafe {
        let f: unsafe fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 2);
}

#[test]
fn jit_ref_str_deref() {
    let src = r#"
func check(s: ref str): bool {
    let val: str = *s
    return val == "hello"
}

func main(): bool {
    let greeting: str = "hello"
    return check(&greeting)
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn() -> bool = module.get_fn("main").unwrap();
        f()
    };
    assert!(result);
}

#[test]
fn jit_char_unsigned_comparison() {
    let src = r#"
func main(): bool {
    let a: char = 'a'
    let b: char = 'b'
    return a < b && b > a
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn() -> bool = module.get_fn("main").unwrap();
        f()
    };
    assert!(result);
}

#[test]
fn jit_int_to_float_and_back_cast() {
    let src = r#"
func main(): bool {
    let x: int = 42
    let f: float = x as float
    let y: int = f as int
    return y == 42
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn() -> bool = module.get_fn("main").unwrap();
        f()
    };
    assert!(result);
}

#[test]
fn jit_float_promotion_and_demotion() {
    let src = r#"
func main(): bool {
    let a: f32 = 3.5 as f32
    let b: f64 = a as f64
    let c: f32 = b as f32
    return c == 3.5
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn() -> bool = module.get_fn("main").unwrap();
        f()
    };
    assert!(result);
}

#[test]
fn jit_unsigned_comparisons_prevent_sign_extension_bug() {
    let src = r#"
func main(): bool {
    let u1: u8 = 250 as u8
    let u2: u8 = 5 as u8
    return u1 > u2
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: bool = unsafe {
        let f: unsafe fn() -> bool = module.get_fn("main").unwrap();
        f()
    };
    assert!(result);
}

#[test]
fn jit_array_indexing_in_bounds() {
    let src = r#"
func main(): int {
    let arr: [3]int = [10, 20, 30]
    return arr[1]
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 20);
}

#[test]
fn jit_array_indexing_all_positions_and_mutation() {
    let src = r#"
func main(): int {
    let mut arr: [3]int = [10, 20, 30]
    arr[1] = 50
    return arr[0] + arr[1] + arr[2]
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 10 + 50 + 30);
}

#[test]
fn jit_array_indexing_dynamic_variable() {
    let src = r#"
func main(): int {
    let arr: [5]int = [100, 200, 300, 400, 500]
    let mut sum = 0
    let mut i = 0
    while i < 5 {
        sum = sum + arr[i]
        i = i + 1
    }
    return sum
}
"#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i32 = unsafe {
        let f: unsafe fn() -> i32 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 100 + 200 + 300 + 400 + 500);
}

#[test]
fn jit_abi_struct_pass_and_return_by_value() {
    let src = r#"
    struct Point {
        x: int
        y: int
    }

    func add_points(a: Point, b: Point): Point {
        return Point { x: a.x + b.x, y: a.y + b.y }
    }

    func main(): int {
        let p1 = Point { x: 10, y: 20 }
        let p2 = Point { x: 30, y: 40 }
        let p3 = add_points(p1, p2)
        return p3.x + p3.y
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, (10 + 30) + (20 + 40));
}

#[test]
fn jit_abi_mixed_int_float_by_value() {
    let src = r#"
    struct Particle {
        id: int
        speed: float
    }

    func accelerate(p: Particle, delta: float): Particle {
        return Particle { id: p.id, speed: p.speed + delta }
    }

    func main(): int {
        let p = Particle { id: 7, speed: 1.5 }
        let p2 = accelerate(p, 2.5)
        if p2.speed == 4.0 && p2.id == 7 {
            return 42
        }
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_abi_two_floats_sse_by_value() {
    let src = r#"
    struct Vec2 {
        x: float
        y: float
    }

    func add_vectors(a: Vec2, b: Vec2): Vec2 {
        return Vec2 { x: a.x + b.x, y: a.y + b.y }
    }

    func main(): int {
        let v1 = Vec2 { x: 1.25, y: 2.5 }
        let v2 = Vec2 { x: 3.75, y: 1.5 }
        let v3 = add_vectors(v1, v2)
        if v3.x == 5.0 && v3.y == 4.0 {
            return 100
        }
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 100);
}

#[test]
fn jit_abi_nested_struct_by_value() {
    let src = r#"
    struct Inner {
        a: int
        b: int
    }

    struct Outer {
        in1: Inner
    }

    func inspect_outer(o: Outer): int {
        return o.in1.a + o.in1.b
    }

    func main(): int {
        let o = Outer { in1: Inner { a: 15, b: 25 } }
        return inspect_outer(o)
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 40);
}

#[test]
fn jit_abi_zst_struct() {
    let src = r#"
    struct Empty {}

    func do_nothing(e: Empty): Empty {
        return e
    }

    func main(): int {
        let e = Empty {}
        let e2 = do_nothing(e)
        return 99
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 99);
}

#[test]
fn jit_abi_struct_greater_than_16_bytes_indirect() {
    let src = r#"
    struct Big {
        a: int
        b: int
        c: int
    }

    func sum_big(b: Big): int {
        return b.a + b.b + b.c
    }

    func main(): int {
        let b = Big { a: 10, b: 20, c: 30 }
        return sum_big(b)
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 60);
}

#[test]
fn jit_pointer_tag_enum() {
    let src = r#"
    enum Node {
        Leaf(ref int),
        Branch(ref int),
        Empty,
    }

    func eval_node(n: Node): int {
        return match n {
            Node.Leaf(r) => *r
            Node.Branch(r) => *r * 2
            Node.Empty => 0
        }
    }

    func main(): int {
        let x: int = 15
        let y: int = 25
        let n1 = Node.Leaf(ref x)
        let n2 = Node.Branch(ref y)
        let n3 = Node.Empty
        let r1 = eval_node(n1)
        let r2 = eval_node(n2)
        let r3 = eval_node(n3)
        return r1 + r2 + r3
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("pointer tag enum should compile");

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 65);
}

#[test]
fn jit_nested_aggregate_deep_projection_struct_array() {
    let src = r#"
    struct Point {
        x: int
        y: int
    }

    struct Line {
        start: Point
        end: Point
    }

    struct Shape {
        id: int
        origin: Point
        lines: [2]Line
    }

    func inspect_shape(s: Shape): int {
        let p_origin_x = s.origin.x
        let p2_y = s.lines[1].end.y
        let p0_x = s.lines[0].start.x
        return s.id + p_origin_x + p2_y + p0_x
    }

    func main(): int {
        let p1 = Point { x: 10, y: 20 }
        let l0 = Line { start: Point { x: 1, y: 2 }, end: Point { x: 3, y: 4 } }
        let l1 = Line { start: Point { x: 5, y: 6 }, end: Point { x: 7, y: 8 } }
        let arr: [2]Line = [l0, l1]
        let s = Shape { id: 100, origin: p1, lines: arr }
        return inspect_shape(s)
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    // 100 + 10 (p_origin_x) + 8 (p2_y) + 1 (p0_x) = 119
    assert_eq!(result, 119);
}

#[test]
fn jit_user_defined_alloc_and_free_execute_successfully() {
    let src = r#"
    func alloc(size: int): int {
        return size * 3
    }

    func free(value: int): int {
        return value + 5
    }

    func main(): int {
        let a = alloc(10)
        let b = free(20)
        return a + b
    }
    "#;
    let (amir, symbols, type_info) = compile_src(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    // alloc(10) = 30, free(20) = 25 -> 55
    assert_eq!(result, 55);
}

#[test]
fn jit_user_defined_generic_option_executes_successfully() {
    let src = r#"
    enum Option<T> {
        Some(T),
        None,
    }

    func unwrap_or(opt: Option<int>, default_val: int): int {
        return match opt {
            Option.Some(v) => v
            Option.None => default_val
        }
    }

    func wrap<T>(x: T): Option<T> {
        return Option.Some(x)
    }

    func main(): int {
        let a = Option.Some(42)
        let b: Option<int> = Option.None
        let c = wrap(15)
        return unwrap_or(a, 0) + unwrap_or(b, 8) + unwrap_or(c, 0)
    }
    "#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 65);
}

#[test]
fn jit_enum_struct_variants_execute_end_to_end() {
    let src = r#"
    enum Shape<T> {
        Circle { radius: T }
        Rect { width: T, height: T }
        Empty
    }

    func area(s: Shape<int>): int {
        return match s {
            Shape.Circle { radius } => radius * radius * 3
            Shape.Rect { height: h, width } => width * h
            Shape.Empty => 0
        }
    }

    func main(): int {
        let radius = 4
        let c = Shape.Circle { radius }
        let r = Shape<int>.Rect { height: 7, width: 6 }
        let e: Shape<int> = Shape.Empty
        return area(c) + area(r) + area(e)
    }
    "#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    // Circle: 4 * 4 * 3 = 48; Rect: 6 * 7 = 42; Empty: 0 => 90
    assert_eq!(result, 90);
}

#[test]
fn jit_ptr_read_write_str() {
    let src = r#"
    module std.core.memTest

    extern "C" {
        func ar_rt_alloc_aligned(size: usize, align: usize): ptr[u8]
    }
    extern "arandu-intrinsic" {
        func ptrRead<T>(p: ptr[T]): T
        func ptrWrite<T>(p: ptr[T], val: T): void
    }

    public func main(): int {
        let p = unsafe { ar_rt_alloc_aligned(32 as usize, 8 as usize) } as ptr[str]
        ptrWrite<str>(p, "updated")
        let read = ptrRead<str>(p)
        if read == "updated" {
            return 42
        }
        return 0
    }
    "#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_dx_ergonomics_suite() {
    let src = r#"
    module dx.test

    struct Config {
        port: int = 8080
        retries: int = 3
        label: str
    }

    func Config.bump(mut self, delta: int): void {
        self.port = self.port + delta
    }

    func Config.total(ref self): int {
        return self.port + self.retries
    }

    func add(x: int, y: int): int {
        return x + y
    }

    func double(x: int): int {
        return x * 2
    }

    func parseTag(data: []u8): Option<int> {
        if data.len == 4 && data[0] == b'A' && data[3] == b'Z' {
            return .Some(10)
        }
        return .None
    }

    public func main(): int {
        let mut cfg = Config { label: "api" }
        cfg.bump(delta: 20)
        let s = "hello"
        let bytes = b"ABZ"
        let sub = bytes[0..2]
        let tag_bytes = b"A12Z"
        let .Some(tag_val) = parseTag(data: tag_bytes) else {
            return -1
        }
        let piped = tag_val
            |> add(y: 5)
            |> double()
        return cfg.total() + (s.len as int) + (sub.len as int) + piped
    }
    "#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    // cfg.total() = 8080 + 20 + 3 = 8103
    // s.len = 5, sub.len = 2
    // piped = (10 + 5) * 2 = 30
    // total = 8103 + 5 + 2 + 30 = 8140
    assert_eq!(result, 8140);
}

/// Non-UTF-8 byte strings are frozen blobs, not arrays: the raw `0xFF` byte
/// must survive AMIR and reach the JIT unchanged (regression for the
/// `ICE-GEN-001` that `lower_byte_string` used to raise).
#[test]
fn jit_non_utf8_byte_string_blob_keeps_raw_bytes() {
    let src = r#"
    public func main(): int {
        let raw = b"\xFF\x00AB"
        if raw.len != 4 { return 1 }
        if raw[0] != b'\xFF' { return 2 }
        if raw[1] != b'\0' { return 3 }
        if (raw[2] as int) != 65 { return 4 }
        if (raw[3] as int) != 66 { return 5 }
        let tail = raw[2..4]
        if tail.len != 2 { return 6 }
        if tail[0] != b'A' { return 7 }
        return 42
    }
    "#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let result: i64 = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main").unwrap();
        f()
    };
    assert_eq!(result, 42);
}

#[test]
fn jit_optional_destructor_invokes_only_for_some_not_nil() {
    let src = r#"
struct Handle {
    token: int,
    counter: ptr[int]
}

@Destructor
func Handle.destroy(own self): void {
    let c = self.counter
    unsafe {
        *c = *c + self.token
    }
}

func make_opt(some: bool, tok: int, counter: ptr[int]): Handle? {
    if some {
        return Handle { token: tok, counter: counter }
    }
    return nil
}

public func test_drop(counter: ptr[int]): int {
    if true {
        let a: Handle? = make_opt(some: true, tok: 10, counter: counter)
        let b: Handle? = make_opt(some: false, tok: 99, counter: counter)
        let _ = b
        let extracted = if a is h { h.token } else { 0 }
        if extracted != 10 { return -1 }
    }
    unsafe {
        return *counter
    }
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let mut counter: i64 = 0;
    let result: i64 = unsafe {
        let f: unsafe extern "C" fn(*mut i64) -> i64 = module.get_fn("test_drop").unwrap();
        f(&mut counter)
    };
    assert_eq!(result, 10);
}

#[test]
fn jit_drop_flags_exact_once_across_conditional_move_and_overwrite() {
    let src = r#"
struct Handle {
    token: int,
    counter: ptr[int]
}

@Destructor
func Handle.destroy(own self): void {
    let c = self.counter
    unsafe {
        *c = *c + self.token
    }
}

func consume(own h: Handle): void {
    let _ = h
}

func opt_handle(some: bool, tok: int, counter: ptr[int]): Handle? {
    if some {
        return Handle { token: tok, counter: counter }
    }
    return nil
}

public func run_case(take_a: bool, init_b: bool, take_c: bool, counter: ptr[int]): int {
    if true {
        let a = Handle { token: 10, counter: counter }
        if take_a {
            consume(h: a)
        }

        let b: Handle? = opt_handle(some: init_b, tok: 20, counter: counter)
        if b is hb {
            consume(h: hb)
        }

        let mut c = Handle { token: 30, counter: counter }
        if take_c {
            consume(h: c)
        }
        c = Handle { token: 40, counter: counter }
        let _ = c
    }
    unsafe {
        return *counter
    }
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let f: unsafe extern "C" fn(bool, bool, bool, *mut i64) -> i64 =
        unsafe { module.get_fn("run_case").unwrap() };

    for &take_a in &[false, true] {
        for &init_b in &[false, true] {
            for &take_c in &[false, true] {
                let mut counter: i64 = 0;
                let observed = unsafe { f(take_a, init_b, take_c, &mut counter) };
                // consume() also drops `h` on return, so consumed Handles STILL increment once;
                // the critical property is EXACT-ONCE (neither leaked nor double-freed).
                let expected = 10 + if init_b { 20 } else { 0 } + 30 + 40;
                assert_eq!(
                    observed, expected,
                    "mismatch for take_a={take_a}, init_b={init_b}, take_c={take_c}"
                );
            }
        }
    }
}

#[test]
fn jit_large_array_drop_loop_invokes_destructor_on_all_elements() {
    let src = r#"
struct Elem {
    weight: int,
    sum: ptr[int]
}

@Destructor
func Elem.destroy(own self): void {
    let s = self.sum
    unsafe {
        *s = *s + self.weight
    }
}

public func test_arr(sum: ptr[int]): int {
    if true {
        let arr: [10]Elem = [
            Elem { weight: 1, sum: sum },
            Elem { weight: 2, sum: sum },
            Elem { weight: 3, sum: sum },
            Elem { weight: 4, sum: sum },
            Elem { weight: 5, sum: sum },
            Elem { weight: 6, sum: sum },
            Elem { weight: 7, sum: sum },
            Elem { weight: 8, sum: sum },
            Elem { weight: 9, sum: sum },
            Elem { weight: 10, sum: sum }
        ]
        let _ = arr
    }
    unsafe {
        return *sum
    }
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let mut sum: i64 = 0;
    let observed = unsafe {
        let f: unsafe extern "C" fn(*mut i64) -> i64 = module.get_fn("test_arr").unwrap();
        f(&mut sum)
    };
    assert_eq!(observed, 55);
}

#[test]
fn jit_export_aggregate_function_value_uses_internal_thunk() {
    let src = r#"
@Repr("C")
struct Pair {
    a: int,
    b: int
}

@Export("api_pair")
public func api(p: Pair): Pair {
    return Pair { a: p.a + 10, b: p.b + 20 }
}

func apply(f: (Pair) -> Pair, p: Pair): int {
    let out = f(p)
    return out.a + out.b
}

public func main_test(): int {
    let f = api
    return apply(f, Pair { a: 3, b: 4 })
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_test").unwrap();
        f()
    };
    assert_eq!(observed, 37);
}

#[test]
fn jit_range_variable_index_and_iteration() {
    let src = r#"
func sum_slice(s: []int): int {
    let sub = s[1..4]
    let mut acc = 0
    for i in 0..sub.len {
        acc += sub[i]
    }
    for j in 0..=2 {
        acc += s[j]
    }
    return acc
}

public func main_range(): int {
    let arr: [5]int = [10, 20, 30, 40, 50]
    let sub = arr[1..4]
    return sum_slice(arr[0..5]) + sub[1]
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_range").unwrap();
        f()
    };
    // sub = [20, 30, 40] -> sum 90; s[0..=2] = 10+20+30 = 60; + arr[1..4][1] (30) = 180
    assert_eq!(observed, 180);
}

#[test]
fn jit_never_diverging_if_branch() {
    let src = r#"
func unreachable_branch(): ! {
    return unreachable_branch()
}

public func pick_never(cond: bool): int {
    let v = if cond { unreachable_branch() } else { 77 }
    return v
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let observed = unsafe {
        let f: unsafe extern "C" fn(u8) -> i64 = module.get_fn("pick_never").unwrap();
        f(0)
    };
    assert_eq!(observed, 77);
}

#[test]
fn jit_cold_wrapper_calling_cold_in_entry_block_passes_verifier() {
    let src = r#"
@Cold
func inner_cold(): int {
    return 99
}

@Cold
func outer_cold(): int {
    return inner_cold()
}

public func main_cold(trigger: bool): int {
    if trigger {
        return outer_cold()
    }
    return 7
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("cold wrapper calling @Cold in entry block must pass Cranelift verifier");

    let observed = unsafe {
        let f: unsafe extern "C" fn(u8) -> i64 = module.get_fn("main_cold").unwrap();
        f(0)
    };
    assert_eq!(observed, 7);
}

#[test]
fn jit_void_generic_ref_and_deref() {
    let src = r#"
func mkVoid(): void {
    return
}

func helper<A, B>(a: A, b: B): B {
    let mut mut_a: A = a
    let r: ref A = ref mut_a
    let _loaded: A = *r
    return b
}

public func main_void_ref(): int {
    return helper<void, int>(mkVoid(), 42)
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend
        .compile(&amir, &symbols, &type_info)
        .expect("&void local stack slot and deref must compile cleanly in Cranelift");

    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_void_ref").unwrap();
        f()
    };
    assert_eq!(observed, 42);
}

#[test]
fn jit_ptr_write_u8_const_does_not_clobber_adjacent_bytes() {
    let src = r#"
const TAG: u8 = 0x80 as u8

extern "arandu-intrinsic" {
    func ptrWrite<T>(p: ptr[T], val: T): void
}

public func main_ptr_write_u8(): int {
    let mut buf: [4]u8 = [0x11 as u8, 0x22 as u8, 0x33 as u8, 0x44 as u8]
    unsafe {
        let p = (mut ref buf[0]) as ptr[u8]
        ptrWrite<u8>(p, TAG)
    }
    if buf[0] != (0x80 as u8) { return 1 }
    if buf[1] != (0x22 as u8) { return 2 }
    if buf[2] != (0x33 as u8) { return 3 }
    if buf[3] != (0x44 as u8) { return 4 }
    return 0
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_ptr_write_u8").unwrap();
        f()
    };
    assert_eq!(observed, 0);
}

#[test]
fn jit_bulk_memory_intrinsics_write_bytes_and_copy_non_overlapping() {
    let src = r#"
extern "arandu-intrinsic" {
    func copyNonOverlapping<T>(dst: ptr[T], src: ptr[T], count: usize): void
    func writeBytes<T>(dst: ptr[T], val: u8, count: usize): void
}

public func main_bulk_mem(): int {
    let mut bytes: [8]u8 = [1 as u8; 8]
    unsafe {
        let null_u8: ptr[u8] = nil
        writeBytes<u8>(null_u8, 0xAA as u8, 0 as usize)
        let bp = (mut ref bytes[0]) as ptr[u8]
        writeBytes<u8>(bp, 0x5A as u8, 8 as usize)
    }
    if bytes[0] != (0x5A as u8) || bytes[7] != (0x5A as u8) { return 1 }

    let src_words: [4]u64 = [10 as u64, 20 as u64, 30 as u64, 40 as u64]
    let mut dst_words: [4]u64 = [0 as u64; 4]
    unsafe {
        let sp = (ref src_words[0]) as ptr[u64]
        let dp = (mut ref dst_words[0]) as ptr[u64]
        copyNonOverlapping<u64>(dp, sp, 4 as usize)
    }
    if dst_words[0] != (10 as u64) || dst_words[3] != (40 as u64) { return 2 }
    return 0
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_bulk_mem").unwrap();
        f()
    };
    assert_eq!(observed, 0);
}

#[test]
fn jit_inline_copy_non_overlapping_lengths_and_large_stack_promotion() {
    let src = r#"
extern "arandu-intrinsic" {
    func copyNonOverlapping<T>(dst: ptr[T], src: ptr[T], count: usize): void
    func writeBytes<T>(dst: ptr[T], val: u8, count: usize): void
}

struct Big1900 {
    bytes: [1900]u8
}

func test_copy_len(n: usize): bool {
    let mut src: [72]u8 = [0 as u8; 72]
    let mut dst: [72]u8 = [0xAA as u8; 72]
    let mut i: usize = 0 as usize
    while i < 72 as usize {
        src[i] = ((i + 1) as u8)
        i = i + 1 as usize
    }
    unsafe {
        let sp = (ref src[0]) as ptr[u8]
        let dp = (mut ref dst[0]) as ptr[u8]
        copyNonOverlapping<u8>(dp, sp, n)
    }
    i = 0 as usize
    while i < n {
        if dst[i] != ((i + 1) as u8) { return false }
        i = i + 1 as usize
    }
    while i < 72 as usize {
        if dst[i] != (0xAA as u8) { return false }
        i = i + 1 as usize
    }
    return true
}

public func main_inline_bulk(): int {
    let lens: [16]usize = [
        0 as usize, 1 as usize, 2 as usize, 3 as usize,
        4 as usize, 5 as usize, 7 as usize, 8 as usize,
        9 as usize, 15 as usize, 16 as usize, 17 as usize,
        31 as usize, 32 as usize, 33 as usize, 64 as usize
    ]
    let mut idx = 0
    while idx < 16 {
        if !test_copy_len(lens[idx as usize]) {
            return idx + 1
        }
        idx = idx + 1
    }

    let mut const_buf: [27]u8 = [0 as u8; 27]
    unsafe {
        writeBytes<u8>((mut ref const_buf[0]) as ptr[u8], 0x5C as u8, 27 as usize)
    }
    if const_buf[0] != (0x5C as u8) || const_buf[26] != (0x5C as u8) {
        return 100
    }

    let big = Big1900 { bytes: [0 as u8; 1900] }
    if big.bytes[1899] != (0 as u8) {
        return 101
    }
    return 0
}
"#;
    let (amir, symbols, type_info) = compile_src_mono(src);
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();

    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_inline_bulk").unwrap();
        f()
    };
    assert_eq!(observed, 0);
}

#[test]
fn cranelift_executes_inlined_multi_return_enum_struct_after_o1() {
    let src = r#"
    extern "arandu-intrinsic" {
        func strSubslice(source: str, start: usize, len: usize): str
    }

    struct Pair {
        a: i64,
        b: i64,
    }

    enum MaybePair {
        Some(Pair),
        None,
    }

    func checked_add_pair(x: i64, y: i64): MaybePair {
        if x < 0 {
            return MaybePair.None
        }
        if x == 0 {
            return MaybePair.Some(Pair { a: y, b: y + 1 })
        }
        return MaybePair.Some(Pair { a: x + y, b: x - y })
    }

    func slice_view(s: str): str {
        unsafe { return strSubslice(s, 1 as usize, 3 as usize) }
    }

    public func main_wave6a(): i64 {
        let mut acc: i64 = 0
        let mut i: i64 = 0
        while i < 10 {
            match checked_add_pair(i, 3) {
                MaybePair.Some(p) => { acc = acc + p.a + p.b }
                MaybePair.None => { return -1 }
            }
            i = i + 1
        }
        if slice_view("xabcd") == "abc" {
            return acc
        }
        return -2
    }
    "#;
    let (mut amir, symbols, type_info) = compile_src_mono(src);
    arandu_mir::optimize_amir_checked_with_level(
        &mut amir,
        &symbols,
        &type_info.type_interner,
        arandu_mir::OptLevel::O1,
    )
    .expect("O1 MIR optimization should preserve multi-return SSA");
    for func in &amir.funcs {
        arandu_mir::verify_ssa(func).expect("post-O1 SSA check");
    }
    let backend = backend_for_test();
    let module = backend.compile(&amir, &symbols, &type_info).unwrap();
    let observed = unsafe {
        let f: unsafe extern "C" fn() -> i64 = module.get_fn("main_wave6a").unwrap();
        f()
    };
    // i=0 => 3 + 4 = 7; i=1..9 => sum((i+3) + (i-3)) = sum(2i) = 2*(45) = 90 => total 97
    assert_eq!(observed, 97);
}

#[test]
fn jit_slp_f32x4_matches_o0_and_o2() {
    let src = r#"
func vec4_poly(x0: f32, x1: f32, x2: f32, x3: f32, s: f32, t: f32, u: f32, v: f32): f32 {
    let a0 = x0 * s + t
    let a1 = x1 * s + t
    let a2 = x2 * s + t
    let a3 = x3 * s + t
    let b0 = a0 * u + v
    let b1 = a1 * u + v
    let b2 = a2 * u + v
    let b3 = a3 * u + v
    let c0 = b0 * s + t
    let c1 = b1 * s + t
    let c2 = b2 * s + t
    let c3 = b3 * s + t
    return (c0 + c1) + (c2 + c3)
}

func main_slp(): i32 {
    let mut i: i32 = 0
    let mut acc: f32 = 0.0
    while i < 4 {
        let f: f32 = i as f32
        acc = acc + vec4_poly(f, f + 1.0, f + 2.0, f + 3.0, 2.0, 1.0, 1.5, 0.5)
        i = i + 1
    }
    return acc as i32
}
"#;
    let run_at = |level: arandu_mir::OptLevel| -> (i32, bool) {
        let (mut amir, symbols, info) = compile_src(src);
        arandu_mir::optimize_amir_checked_with_level(
            &mut amir,
            &symbols,
            &info.type_interner,
            level,
        )
        .expect("optimize");
        let vectorized = amir.funcs.iter().any(|f| {
            f.stmts.payloads.iter().any(|s| {
                matches!(
                    s,
                    arandu_semantics::amir::AmirStmt::Assign {
                        rhs: arandu_semantics::amir::AmirRvalue::VectorOp { .. },
                        ..
                    }
                )
            })
        });
        let module = backend_for_test().compile(&amir, &symbols, &info).unwrap();
        let f: unsafe extern "C" fn() -> i32 = unsafe { module.get_fn("main_slp").unwrap() };
        (unsafe { f() }, vectorized)
    };

    let (o0_val, o0_vec) = run_at(arandu_mir::OptLevel::O0);
    let (o2_val, o2_vec) = run_at(arandu_mir::OptLevel::O2);
    assert!(!o0_vec);
    assert!(o2_vec, "expected SlpVectorizePass to emit VectorOp at O2");
    assert_eq!(o2_val, o0_val);
}

#[test]
fn jit_loop_vectorize_i32x4_reduction_matches_o0_and_o2() {
    let src = r#"
extern "arandu-intrinsic" {
    func sliceLen<T>(source: []T): usize
}

func sum_slice(a: []i32): i32 {
    let mut i: usize = 0 as usize
    let mut acc: i32 = 0
    while i < unsafe { sliceLen<i32>(a) } {
        acc = acc + a[i]
        i = i + (1 as usize)
    }
    return acc
}

func sum_first_n(n: i32): i32 {
    let arr: [16]i32 = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    let s: []i32 = arr[0..n]
    return sum_slice(s)
}
"#;
    let run_at = |level: arandu_mir::OptLevel| -> (Vec<i32>, bool) {
        let (mut amir, symbols, info) = compile_src(src);
        arandu_mir::optimize_amir_checked_with_level(
            &mut amir,
            &symbols,
            &info.type_interner,
            level,
        )
        .expect("optimize");
        let vectorized = amir.funcs.iter().any(|f| {
            f.stmts.payloads.iter().any(|s| {
                matches!(
                    s,
                    arandu_semantics::amir::AmirStmt::Assign {
                        rhs: arandu_semantics::amir::AmirRvalue::VectorReduce { .. },
                        ..
                    }
                )
            })
        });
        let module = backend_for_test().compile(&amir, &symbols, &info).unwrap();
        let f: unsafe extern "C" fn(i32) -> i32 = unsafe { module.get_fn("sum_first_n").unwrap() };
        let outs = [0, 1, 3, 4, 5, 11, 16]
            .into_iter()
            .map(|n| unsafe { f(n) })
            .collect();
        (outs, vectorized)
    };

    let (o0_vals, o0_vec) = run_at(arandu_mir::OptLevel::O0);
    let (o2_vals, o2_vec) = run_at(arandu_mir::OptLevel::O2);
    assert!(!o0_vec);
    assert!(
        o2_vec,
        "expected LoopVectorizePass to emit VectorReduce at O2"
    );
    assert_eq!(o0_vals, vec![0, 1, 6, 10, 15, 66, 136]);
    assert_eq!(o2_vals, o0_vals);
}
