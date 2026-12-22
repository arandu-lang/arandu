//! Wave 15: `@TargetFeature(...)`, `std.core.cpu.hasFeature`, and SIMD v2 stdlib kernels.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::process::Command;

use crate::common;

const DISPATCH_AND_STDLIB_PROGRAM: &str = r#"module targetFeatureParity

import std.alloc.arena as arena
import std.alloc.string as strings
import std.core.cpu as cpu
import std.core.simd as simd
import std.math.linalg as linalg
import std.math.matrix as matrix
import std.text as text

@TargetFeature("avx2", "fma")
func avx2FmaKernel(a: simd.F64x2, b: simd.F64x2, c: simd.F64x2): f64 {
    let r = a.mulAdd(b, c)
    return r.reduceAdd()
}

@TargetFeature("sse4.2")
func sse42Kernel(x: i32): i32 {
    let v = simd.I32x4.new(x, 2 as i32, 3 as i32, 4 as i32)
    return v.reduceAdd()
}

func baselineKernel(a: simd.F64x2, b: simd.F64x2, c: simd.F64x2): f64 {
    let r = a.mulAdd(b, c)
    return r.reduceAdd()
}

func testCpuDispatch(): int {
    let a = simd.F64x2.new(2.0, 3.0)
    let b = simd.F64x2.new(4.0, 5.0)
    let c = simd.F64x2.new(1.0, 2.0)
    let res = if cpu.hasFeature(cpu.Feature.Avx2) && cpu.hasFeature(cpu.Feature.Fma) {
        avx2FmaKernel(a, b, c)
    } else {
        baselineKernel(a, b, c)
    }
    if res != 26.0 { return 1 }
    if cpu.hasFeature(cpu.Feature.Sse42) {
        if sse42Kernel(1 as i32) != (10 as i32) { return 2 }
    }
    return 0
}

func testTextSimdV2(): int {
    let mut s = strings.String.from("hello, Arandu SIMD v2! 1234567890 xyz")
    text.toUpperInPlace(mut ref s)
    if s.asStr() != "HELLO, ARANDU SIMD V2! 1234567890 XYZ" { return 10 }
    text.toLowerInPlace(mut ref s)
    if s.asStr() != "hello, arandu simd v2! 1234567890 xyz" { return 11 }
    let mut shortS = strings.String.from("AbCdEf")
    text.toUpperInPlace(mut ref shortS)
    if shortS.asStr() != "ABCDEF" { return 12 }
    return 0
}

func testLinalgSimdV2(): int {
    // 3x5 odd dimensions exercise both SIMD blocks and scalar tails.
    let optA = matrix.Matrix.new<float>(3, 5, 2.0)
    let optB = matrix.Matrix.new<float>(3, 5, 3.0)
    let optC = matrix.Matrix.new<float>(3, 5, 1.0)
    let optOut = matrix.Matrix.new<float>(3, 5, 0.0)
    if optA is Option.Some(mut a) && optB is Option.Some(mut b) && optC is Option.Some(mut c) && optOut is Option.Some(mut o) {
        let va = a.asView()
        let vb = b.asView()
        let vc = c.asView()
        let mut vo = o.asViewMut()
        if !linalg.addInto(va, vb, vo) { return 20 }
        if vo.get(2, 4).unwrapOr(0.0) != 5.0 { return 21 }
        if !linalg.subInto(va, vb, vo) { return 22 }
        if vo.get(1, 3).unwrapOr(0.0) != -1.0 { return 23 }
        if !linalg.scaleInto(va, 4.0, vo) { return 24 }
        if vo.get(0, 4).unwrapOr(0.0) != 8.0 { return 25 }
        if !linalg.mulAddInto(va, vb, vc, vo) { return 26 }
        if vo.get(2, 4).unwrapOr(0.0) != 7.0 { return 27 }
    } else {
        return 28
    }

    // 3x5 * 5x5 GEMM covers 2x4 SIMD tile, tail column (col 4), and odd row (row 2).
    let optG1 = matrix.Matrix.new<float>(3, 5, 2.0)
    let optG2 = matrix.Matrix.new<float>(5, 5, 3.0)
    let optGOut = matrix.Matrix.new<float>(3, 5, 0.0)
    if optG1 is Option.Some(mut g1) && optG2 is Option.Some(mut g2) && optGOut is Option.Some(mut go) {
        let mut scratch = arena.ScratchArena.withCapacity(4096)
        if !linalg.gemmInto(g1.asView(), g2.asView(), go.asViewMut(), scratch) { return 30 }
        let gv = go.asView()
        if gv.get(0, 0).unwrapOr(0.0) != 30.0 { return 31 }
        if gv.get(1, 3).unwrapOr(0.0) != 30.0 { return 32 }
        if gv.get(1, 4).unwrapOr(0.0) != 30.0 { return 33 }
        if gv.get(2, 0).unwrapOr(0.0) != 30.0 { return 34 }
        if gv.get(2, 4).unwrapOr(0.0) != 30.0 { return 35 }
    } else {
        return 36
    }
    return 0
}

func main(): int {
    let r1 = testCpuDispatch()
    if r1 != 0 { return r1 }
    let r2 = testTextSimdV2()
    if r2 != 0 { return r2 }
    return testLinalgSimdV2()
}
"#;

#[test]
fn target_feature_annotation_rejects_invalid_and_mixed_arch_arguments() {
    let root = common::temp_dir("arandu-target-feature-diag").unwrap();
    let cases = [
        (
            "empty",
            "@TargetFeature()\nfunc f(): int { return 0 }\nfunc main(): int { return f() }\n",
        ),
        (
            "unknown",
            "@TargetFeature(\"avxx2\")\nfunc f(): int { return 0 }\nfunc main(): int { return f() }\n",
        ),
        (
            "mixed_same_attr",
            "@TargetFeature(\"avx2\", \"neon\")\nfunc f(): int { return 0 }\nfunc main(): int { return f() }\n",
        ),
        (
            "mixed_stacked",
            "@TargetFeature(\"avx2\")\n@TargetFeature(\"neon\")\nfunc f(): int { return 0 }\nfunc main(): int { return f() }\n",
        ),
    ];
    for (name, src) in cases {
        let path = root.join(format!("{name}.aru"));
        fs::write(&path, src).unwrap();
        let out = common::cli_command()
            .args(["check"])
            .arg(&path)
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success(),
            "case '{name}' should have failed check"
        );
        assert!(
            combined.contains("N014"),
            "case '{name}' should emit N014, got:\n{combined}"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn target_feature_dispatch_and_stdlib_simd_v2_quadruple_backend_parity() {
    let root = common::temp_dir("arandu-target-feature-parity").unwrap();
    let path = root.join("tf_parity.aru");
    fs::write(&path, DISPATCH_AND_STDLIB_PROGRAM).unwrap();

    // 1. Cranelift JIT (unoptimized & optimized)
    for opt in [false, true] {
        let mut cmd = common::cli_command();
        cmd.arg("run").arg(&path);
        if opt {
            cmd.arg("--opt");
        }
        let out = cmd.output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "Cranelift opt={opt} failed (code={:?}):\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. LLVM IR attributes + opt -passes=verify,default<O3> + baseline run
    let emit_llvm = common::cli_command()
        .args(["emit-llvm"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        emit_llvm.status.success(),
        "emit-llvm failed:\n{}",
        String::from_utf8_lossy(&emit_llvm.stderr)
    );
    let ir_text = String::from_utf8_lossy(&emit_llvm.stdout);
    if cfg!(target_arch = "x86_64") {
        assert!(
            ir_text.contains("\"target-features\"=\"+avx2,+fma\""),
            "expected LLVM target-features attribute group for avx2+fma"
        );
        assert!(
            ir_text.contains("noinline"),
            "expected @TargetFeature function to emit noinline"
        );
    }
    if Command::new("opt")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let ll = root.join("tf_parity.ll");
        fs::write(&ll, &emit_llvm.stdout).unwrap();
        let opt_out = Command::new("opt")
            .args(["-passes=verify,default<O3>", "-disable-output"])
            .arg(&ll)
            .output()
            .unwrap();
        assert!(
            opt_out.status.success(),
            "opt verify+O3 rejected IR:\n{}",
            String::from_utf8_lossy(&opt_out.stderr)
        );
    }
    if Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let out = common::cli_command()
            .args(["run", "-b", "llvm", "--cpu", "baseline"])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "LLVM --cpu baseline failed (code={:?}):\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 3. C backend (clang -O2 -fwrapv -fsanitize=undefined + scalar fallback)
    let emit_c = common::cli_command()
        .arg("emit-c")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        emit_c.status.success(),
        "emit-c failed:\n{}",
        String::from_utf8_lossy(&emit_c.stderr)
    );
    let c_text = String::from_utf8_lossy(&emit_c.stdout);
    assert!(
        c_text.contains("target(\"avx2,fma\")"),
        "expected GCC/Clang target(\"avx2,fma\") attribute in emitted C"
    );
    if Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let c_file = root.join("tf_parity.c");
        fs::write(&c_file, &emit_c.stdout).unwrap();
        for (idx, scalar) in [false, true].into_iter().enumerate() {
            let exe = root.join(format!("tf_parity_c_{idx}.bin"));
            let mut clang = Command::new("clang");
            clang.args(["-O2", "-fwrapv", "-w"]);
            if scalar {
                clang.arg("-DARANDU_SCALAR_SIMD");
            }
            if cfg!(unix) {
                clang.args(["-fsanitize=undefined", "-fno-sanitize-recover=all"]);
            }
            let comp = clang
                .arg(&c_file)
                .arg("-lm")
                .arg("-o")
                .arg(&exe)
                .output()
                .unwrap();
            assert!(
                comp.status.success(),
                "C compile scalar={scalar} failed:\n{}",
                String::from_utf8_lossy(&comp.stderr)
            );
            let run = Command::new(&exe).output().unwrap();
            assert_eq!(
                run.status.code(),
                Some(0),
                "C run scalar={scalar} failed (code={:?}):\nstderr={}",
                run.status.code(),
                String::from_utf8_lossy(&run.stderr)
            );
        }
    }

    // 4. WebAssembly backend via Wasmtime (hasFeature folds to false, baseline runs)
    let emit_wasm = common::cli_command()
        .arg("emit-wasm")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        emit_wasm.status.success(),
        "emit-wasm failed:\n{}",
        String::from_utf8_lossy(&emit_wasm.stderr)
    );
    crate::wasm_host::run_main(&emit_wasm.stdout).assert_returns(0, "target_feature_wasm");

    fs::remove_dir_all(root).unwrap();
}
