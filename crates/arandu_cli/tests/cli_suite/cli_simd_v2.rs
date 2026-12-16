//! Wave 14 quadruple-backend parity for SIMD v2 hardware ops + CLI `--cpu` / `--target-feature`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::common;

const SIMD_V2_PROGRAM: &str = r#"module simdV2Parity

import std.alloc.vec as vec
import std.core.intrinsics as intrinsics
import std.core.simd as simd

struct MisalignedU8 { anchor: simd.U8x16, bytes: [17]u8 }
struct MisalignedI16 { anchor: simd.I16x8, lanes: [9]i16 }
struct MisalignedI32 { anchor: simd.I32x4, lanes: [5]i32 }
struct MisalignedI64 { anchor: simd.I64x2, lanes: [3]i64 }
struct MisalignedF64 { anchor: simd.F64x2, lanes: [3]f64 }

func testUnalignedAllShapes(): int {
    // 1. F64x2 offset by 1 lane (unaligned 8-byte offset after 16-byte anchor)
    let mut f64Store = MisalignedF64 { anchor: simd.F64x2.splat(0.0), lanes: [9.0, 2.5, 4.5] }
    let f64In = unsafe {
        let p = intrinsics.addressOfShared<f64>(ref f64Store.lanes[1])
        intrinsics.sliceFromRaw<MisalignedF64, f64>(ref f64Store, p, 2 as usize)
    }
    let vf64 = match simd.F64x2.loadUnaligned(f64In) {
        Option.Some(v) => v,
        Option.None => { return 1 }
    }
    if vf64.extractLane(0) != 2.5 || vf64.extractLane(1) != 4.5 { return 2 }
    let f64Scaled = vf64.mul(simd.F64x2.splat(2.0))
    let f64OutOk = f64Scaled.storeUnaligned(unsafe {
        let p = intrinsics.addressOfShared<f64>(ref f64Store.lanes[1])
        intrinsics.mutSliceFromRaw<MisalignedF64, f64>(mut ref f64Store, p, 2 as usize)
    })
    if !f64OutOk || f64Store.lanes[0] != 9.0 || f64Store.lanes[1] != 5.0 || f64Store.lanes[2] != 9.0 { return 3 }

    // 2. I32x4
    let mut i32Store = MisalignedI32 { anchor: simd.I32x4.splat(0 as i32), lanes: [99 as i32, -1 as i32, 2 as i32, -3 as i32, 4 as i32] }
    let vi32 = match simd.I32x4.loadUnaligned(unsafe {
        let p = intrinsics.addressOfShared<i32>(ref i32Store.lanes[1])
        intrinsics.sliceFromRaw<MisalignedI32, i32>(ref i32Store, p, 4 as usize)
    }) {
        Option.Some(v) => v,
        Option.None => { return 4 }
    }
    if vi32.extractLane(0) != (-1 as i32) || vi32.extractLane(3) != (4 as i32) { return 5 }
    if !vi32.neg().storeUnaligned(unsafe {
        let p = intrinsics.addressOfShared<i32>(ref i32Store.lanes[1])
        intrinsics.mutSliceFromRaw<MisalignedI32, i32>(mut ref i32Store, p, 4 as usize)
    }) { return 6 }
    if i32Store.lanes[1] != (1 as i32) || i32Store.lanes[4] != (-4 as i32) { return 7 }

    // 3. I16x8
    let mut i16Store = MisalignedI16 {
        anchor: simd.I16x8.splat(0 as i16),
        lanes: [7 as i16, 1 as i16, -2 as i16, 3 as i16, -4 as i16, 5 as i16, -6 as i16, 7 as i16, -8 as i16],
    }
    let vi16 = match simd.I16x8.loadUnaligned(unsafe {
        let p = intrinsics.addressOfShared<i16>(ref i16Store.lanes[1])
        intrinsics.sliceFromRaw<MisalignedI16, i16>(ref i16Store, p, 8 as usize)
    }) {
        Option.Some(v) => v,
        Option.None => { return 8 }
    }
    if vi16.extractLane(7) != (-8 as i16) { return 9 }
    if !vi16.abs().storeUnaligned(unsafe {
        let p = intrinsics.addressOfShared<i16>(ref i16Store.lanes[1])
        intrinsics.mutSliceFromRaw<MisalignedI16, i16>(mut ref i16Store, p, 8 as usize)
    }) { return 10 }
    if i16Store.lanes[0] != (7 as i16) || i16Store.lanes[8] != (8 as i16) { return 11 }

    // 4. U8x16
    let mut u8Store = MisalignedU8 {
        anchor: simd.U8x16.splat(0 as u8),
        bytes: [77 as u8, 1 as u8, 2 as u8, 3 as u8, 4 as u8, 5 as u8, 6 as u8, 7 as u8, 8 as u8, 9 as u8, 10 as u8, 11 as u8, 12 as u8, 13 as u8, 14 as u8, 15 as u8, 250 as u8],
    }
    let vu8 = match simd.U8x16.loadUnaligned(unsafe {
        let p = intrinsics.addressOfShared<u8>(ref u8Store.bytes[1])
        intrinsics.sliceFromRaw<MisalignedU8, u8>(ref u8Store, p, 16 as usize)
    }) {
        Option.Some(v) => v,
        Option.None => { return 12 }
    }
    if vu8.extractLane(15) != (250 as u8) { return 13 }
    if !vu8.add(simd.U8x16.splat(1 as u8)).storeUnaligned(unsafe {
        let p = intrinsics.addressOfShared<u8>(ref u8Store.bytes[1])
        intrinsics.mutSliceFromRaw<MisalignedU8, u8>(mut ref u8Store, p, 16 as usize)
    }) { return 14 }
    if u8Store.bytes[0] != (77 as u8) || u8Store.bytes[16] != (251 as u8) { return 15 }

    // 5. I64x2 + short-slice rejection via Vec
    let mut i64Store = MisalignedI64 { anchor: simd.I64x2.splat(0 as i64), lanes: [55 as i64, -100 as i64, 200 as i64] }
    let vi64 = match simd.I64x2.loadUnaligned(unsafe {
        let p = intrinsics.addressOfShared<i64>(ref i64Store.lanes[1])
        intrinsics.sliceFromRaw<MisalignedI64, i64>(ref i64Store, p, 2 as usize)
    }) {
        Option.Some(v) => v,
        Option.None => { return 16 }
    }
    if vi64.extractLane(0) != (-100 as i64) || vi64.extractLane(1) != (200 as i64) { return 17 }
    if !vi64.abs().storeUnaligned(unsafe {
        let p = intrinsics.addressOfShared<i64>(ref i64Store.lanes[1])
        intrinsics.mutSliceFromRaw<MisalignedI64, i64>(mut ref i64Store, p, 2 as usize)
    }) { return 18 }
    if i64Store.lanes[1] != (100 as i64) || i64Store.lanes[2] != (200 as i64) { return 19 }

    let mut shortVec = vec.Vec<i64>.new()
    shortVec.push(1 as i64)
    if simd.I64x2.loadUnaligned(shortVec.asSlice()).isSome() { return 20 }
    if vi64.storeUnaligned(shortVec.asMutSlice()) { return 21 }
    if shortVec.getCopy(0).unwrapOr(0 as i64) != (1 as i64) { return 22 }
    return 0
}

func testFloatHardwareOps(): int {
    let f4a = simd.F32x4.new(4.0 as f32, -9.0 as f32, 16.0 as f32, -25.0 as f32)
    let f4b = simd.F32x4.new(1.0 as f32, -3.0 as f32, 20.0 as f32, -30.0 as f32)
    let f4Min = f4a.min(f4b)
    let f4Max = f4a.max(f4b)
    if f4Min.extractLane(0) != (1.0 as f32) || f4Min.extractLane(1) != (-9.0 as f32) || f4Min.extractLane(2) != (16.0 as f32) { return 30 }
    if f4Max.extractLane(0) != (4.0 as f32) || f4Max.extractLane(1) != (-3.0 as f32) || f4Max.extractLane(3) != (-25.0 as f32) { return 31 }
    let f4Abs = f4a.abs()
    if f4Abs.extractLane(1) != (9.0 as f32) || f4Abs.extractLane(3) != (25.0 as f32) { return 32 }
    let f4Neg = f4a.neg()
    if f4Neg.extractLane(0) != (-4.0 as f32) || f4Neg.extractLane(1) != (9.0 as f32) { return 33 }
    let f4Sqrt = f4Abs.sqrt()
    if f4Sqrt.extractLane(0) != (2.0 as f32) || f4Sqrt.extractLane(1) != (3.0 as f32) || f4Sqrt.extractLane(2) != (4.0 as f32) || f4Sqrt.extractLane(3) != (5.0 as f32) { return 34 }
    let f4Fma = f4Sqrt.mulAdd(simd.F32x4.splat(2.0 as f32), simd.F32x4.splat(1.0 as f32))
    if f4Fma.extractLane(0) != (5.0 as f32) || f4Fma.extractLane(3) != (11.0 as f32) { return 35 }
    if f4Sqrt.reduceAdd() != (14.0 as f32) { return 36 }
    if f4a.reduceMin() != (-25.0 as f32) || f4a.reduceMax() != (16.0 as f32) { return 37 }

    // Float NaN semantics: unordered picks `other` (second argument)
    let zero = simd.F32x4.splat(0.0 as f32)
    let nan = zero.div(zero)
    let fallback = simd.F32x4.splat(7.0 as f32)
    if nan.min(fallback).extractLane(0) != (7.0 as f32) { return 38 }
    if nan.max(fallback).extractLane(1) != (7.0 as f32) { return 39 }

    // F64x2 ops
    let d2a = simd.F64x2.new(-9.0, 16.0)
    let d2b = simd.F64x2.new(3.0, -4.0)
    if d2a.min(d2b).extractLane(0) != -9.0 || d2a.max(d2b).extractLane(1) != 16.0 { return 40 }
    let d2Root = d2a.abs().sqrt()
    if d2Root.extractLane(0) != 3.0 || d2Root.extractLane(1) != 4.0 { return 41 }
    let d2Fma = d2Root.mulAdd(simd.F64x2.splat(4.0), simd.F64x2.splat(-2.0))
    if d2Fma.extractLane(0) != 10.0 || d2Fma.extractLane(1) != 14.0 { return 42 }
    if d2Fma.reduceAdd() != 24.0 || d2Fma.reduceMin() != 10.0 || d2Fma.reduceMax() != 14.0 { return 43 }
    return 0
}

func testIntHardwareOps(): int {
    // I32x4 including INT32_MIN wrap on abs/neg, shifts (and amount >= 32 mask), reductions
    let i32Min = (-2147483647 as i32) - (1 as i32)
    let i32a = simd.I32x4.new(i32Min, -16 as i32, 8 as i32, 100 as i32)
    let i32b = simd.I32x4.new(-1 as i32, 5 as i32, -20 as i32, 50 as i32)
    if i32a.min(i32b).extractLane(0) != i32Min || i32a.min(i32b).extractLane(2) != (-20 as i32) { return 50 }
    if i32a.max(i32b).extractLane(0) != (-1 as i32) || i32a.max(i32b).extractLane(3) != (100 as i32) { return 51 }
    if i32a.abs().extractLane(0) != i32Min || i32a.abs().extractLane(1) != (16 as i32) { return 52 }
    if i32a.neg().extractLane(0) != i32Min || i32a.neg().extractLane(1) != (16 as i32) { return 53 }
    // shift by 34 == shift by (34 & 31) = 2; arithmetic shr preserves sign
    if i32a.shl(34 as u32).extractLane(2) != (32 as i32) { return 54 }
    if i32a.shr(34 as u32).extractLane(1) != (-4 as i32) { return 55 }
    if simd.I32x4.new(10 as i32, -3 as i32, 20 as i32, 5 as i32).reduceAdd() != (32 as i32) { return 56 }
    if i32a.reduceMin() != i32Min || i32a.reduceMax() != (100 as i32) { return 57 }

    // I16x8 including INT16_MIN
    let i16Min = (-32767 as i16) - (1 as i16)
    let i16a = simd.I16x8.new(i16Min, -8 as i16, 4 as i16, 1 as i16, 2 as i16, 3 as i16, 4 as i16, 5 as i16)
    let i16b = simd.I16x8.splat(0 as i16)
    if i16a.min(i16b).extractLane(0) != i16Min || i16a.max(i16b).extractLane(0) != (0 as i16) { return 60 }
    if i16a.abs().extractLane(0) != i16Min || i16a.abs().extractLane(1) != (8 as i16) { return 61 }
    if i16a.neg().extractLane(7) != (-5 as i16) { return 62 }
    if i16a.shl(18 as u32).extractLane(2) != (16 as i16) { return 63 }
    if i16a.shr(17 as u32).extractLane(1) != (-4 as i16) { return 64 }
    if simd.I16x8.splat(10 as i16).reduceAdd() != (80 as i16) { return 65 }
    if i16a.reduceMin() != i16Min || i16a.reduceMax() != (5 as i16) { return 66 }

    // U8x16 unsigned min/max (>127), logical shr, wrapping u8 reduceAdd
    let u8a = simd.U8x16.new(200 as u8, 10 as u8, 255 as u8, 0 as u8, 1 as u8, 2 as u8, 3 as u8, 4 as u8, 5 as u8, 6 as u8, 7 as u8, 8 as u8, 9 as u8, 10 as u8, 11 as u8, 12 as u8)
    let u8b = simd.U8x16.splat(100 as u8)
    if u8a.min(u8b).extractLane(0) != (100 as u8) || u8a.max(u8b).extractLane(0) != (200 as u8) { return 70 }
    if u8a.shl(9 as u32).extractLane(1) != (20 as u8) { return 71 }
    if u8a.shr(10 as u32).extractLane(0) != (50 as u8) { return 72 }
    if simd.U8x16.splat(20 as u8).reduceAdd() != (64 as u8) { return 73 }
    if u8a.reduceMin() != (0 as u8) || u8a.reduceMax() != (255 as u8) { return 74 }

    // I64x2 signed min/max (I64x2 has bitselect lowering in Cranelift & Wasm), abs, neg, shl/shr, reduce
    let i64Min = (-9223372036854775807 as i64) - (1 as i64)
    let i64a = simd.I64x2.new(i64Min, -64 as i64)
    let i64b = simd.I64x2.new(-10 as i64, 50 as i64)
    if i64a.min(i64b).extractLane(0) != i64Min || i64a.max(i64b).extractLane(0) != (-10 as i64) { return 80 }
    if i64a.abs().extractLane(0) != i64Min || i64a.abs().extractLane(1) != (64 as i64) { return 81 }
    if i64a.neg().extractLane(1) != (64 as i64) { return 82 }
    if i64b.shl(66 as u32).extractLane(1) != (200 as i64) { return 83 }
    if i64a.shr(66 as u32).extractLane(1) != (-16 as i64) { return 84 }
    if i64b.reduceAdd() != (40 as i64) || i64a.reduceMin() != i64Min || i64b.reduceMax() != (50 as i64) { return 85 }
    return 0
}

func main(): int {
    let r1 = testUnalignedAllShapes()
    if r1 != 0 { return r1 }
    let r2 = testFloatHardwareOps()
    if r2 != 0 { return r2 }
    return testIntHardwareOps()
}
"#;

#[test]
fn simd_v2_hardware_ops_quadruple_backend_parity() {
    let root = common::temp_dir("arandu-simd-v2-parity").unwrap();
    let path = root.join("simd_v2.aru");
    fs::write(&path, SIMD_V2_PROGRAM).unwrap();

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

    // 2. LLVM (opt -passes=verify,default<O3> if available, plus baseline & native run)
    if Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let ir = common::cli_command()
            .args(["emit-llvm"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            ir.status.success(),
            "emit-llvm failed: {}",
            String::from_utf8_lossy(&ir.stderr)
        );
        if Command::new("opt")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            let ll = root.join("simd_v2.ll");
            fs::write(&ll, &ir.stdout).unwrap();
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
        let mut llvm_profiles = vec!["baseline", "native"];
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            llvm_profiles.push("x86-64-v3");
        }
        for cpu in llvm_profiles {
            let out = common::cli_command()
                .args(["run", "-b", "llvm", "--cpu", cpu])
                .arg(&path)
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(0),
                "LLVM --cpu {cpu} failed (code={:?}):\nstderr={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // 3. C backend (clang -O2 -fwrapv with UBSan on unix, plus ARANDU_SCALAR_SIMD fallback)
    let emit_c = common::cli_command()
        .arg("emit-c")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        emit_c.status.success(),
        "emit-c failed: {}",
        String::from_utf8_lossy(&emit_c.stderr)
    );
    if Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let c_file = root.join("simd_v2.c");
        fs::write(&c_file, &emit_c.stdout).unwrap();
        for (idx, scalar) in [false, true].into_iter().enumerate() {
            let exe = root.join(format!("simd_v2_c_{idx}.bin"));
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

    // 4. WebAssembly backend via Wasmtime host
    let emit_wasm = common::cli_command()
        .arg("emit-wasm")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        emit_wasm.status.success(),
        "emit-wasm failed: {}",
        String::from_utf8_lossy(&emit_wasm.stderr)
    );
    crate::wasm_host::run_main(&emit_wasm.stdout).assert_returns(0, "simd_v2_wasm");

    fs::remove_dir_all(root).unwrap();
}

fn run_cli_in(dir: &Path, args: &[&str]) -> std::process::Output {
    common::cli_command()
        .args(args)
        .current_dir(dir)
        .output()
        .expect("cli should run")
}

#[test]
fn cli_cpu_and_target_feature_selection_and_cache_invalidation() {
    let tmp = common::temp_dir("arandu-cpu-flags-test").unwrap();
    let project = tmp.join("cpu_app");

    let init = run_cli_in(&tmp, &["new", "cpu_app", "--bin", "--vcs=none"]);
    assert!(
        init.status.success(),
        "new failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // 1. Baseline build + verify cache hit
    let b1 = run_cli_in(&project, &["build", "--cpu", "baseline"]);
    assert!(
        b1.status.success(),
        "baseline build failed:\n{}",
        String::from_utf8_lossy(&b1.stderr)
    );
    let b2 = run_cli_in(&project, &["build", "--cpu", "baseline"]);
    assert!(b2.status.success());
    let s2 = String::from_utf8_lossy(&b2.stdout);
    assert!(
        s2.contains("incremental: up-to-date"),
        "repeat --cpu baseline build should be up-to-date, got: {s2}"
    );

    // 2. Switching to --cpu native must invalidate SessionFingerprint
    let b3 = run_cli_in(&project, &["build", "--cpu", "native"]);
    assert!(
        b3.status.success(),
        "native build failed:\n{}",
        String::from_utf8_lossy(&b3.stderr)
    );
    let s3 = String::from_utf8_lossy(&b3.stdout);
    assert!(
        !s3.contains("incremental: up-to-date"),
        "switching --cpu baseline -> native must invalidate build cache, got: {s3}"
    );

    let b4 = run_cli_in(&project, &["build", "--cpu", "native"]);
    assert!(b4.status.success());
    assert!(
        String::from_utf8_lossy(&b4.stdout).contains("incremental: up-to-date"),
        "repeat --cpu native build should be up-to-date"
    );

    // 3. Explicit microarchitecture & feature overrides on x86_64
    if cfg!(target_arch = "x86_64") && Command::new("clang").arg("--version").output().is_ok() {
        let bx3 = run_cli_in(
            &project,
            &[
                "build",
                "--backend=llvm",
                "--cpu",
                "x86-64-v3",
                "--target-feature",
                "+avx2,+fma",
            ],
        );
        assert!(
            bx3.status.success(),
            "x86-64-v3 +avx2,+fma build failed:\n{}",
            String::from_utf8_lossy(&bx3.stderr)
        );
    }

    // 4. Reject --cpu / --target-feature on bare-metal and wasm targets
    let bare = run_cli_in(
        &project,
        &["build", "--target=thumbv7em-none-eabihf", "--cpu", "native"],
    );
    assert!(
        !bare.status.success(),
        "bare-metal target must reject --cpu"
    );

    let wasm = run_cli_in(
        &project,
        &[
            "build",
            "--target=wasm32-wasi",
            "--target-feature",
            "+simd128",
        ],
    );
    assert!(
        !wasm.status.success(),
        "wasm32 target must reject --target-feature"
    );

    fs::remove_dir_all(tmp).unwrap();
}
