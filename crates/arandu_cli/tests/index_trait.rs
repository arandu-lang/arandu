//! E2E and diagnostic regressions for `std.core.ops.Index` and `IndexMut` (Onda C).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::fs;
use std::process::Output;

fn run_source(name: &str, source: &str) -> Output {
    let directory = common::temp_dir(&format!("arandu-index-{name}")).unwrap();
    let path = directory.join("main.aru");
    fs::write(&path, source).unwrap();
    let output = common::cli_command()
        .arg("run")
        .arg(&path)
        .output()
        .unwrap();
    fs::remove_dir_all(directory).unwrap();
    output
}

fn check_source(name: &str, source: &str) -> Output {
    let directory = common::temp_dir(&format!("arandu-index-check-{name}")).unwrap();
    let path = directory.join("main.aru");
    fs::write(&path, source).unwrap();
    let output = common::cli_command()
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    fs::remove_dir_all(directory).unwrap();
    output
}

#[test]
fn trait_indexing_works_e2e_across_containers_custom_keys_and_generics() {
    let source = r#"module index_trait_e2e

import std.alloc.deque as deque
import std.alloc.smallvec as smallvec
import std.core.ops as ops
import std.core.io as io

struct Entry {
    public score: int,
}

struct Table {
    first: Entry,
    second: Entry,
}

func Table.index(self: ref Table, key: str): ref Entry {
    if key == "first" {
        return ref self.first
    }
    return ref self.second
}

func Table.indexMut(self: mut ref Table, key: str): mut ref Entry {
    if key == "first" {
        return mut ref self.first
    }
    return mut ref self.second
}

struct PairBox {
    a: int,
    b: int,
}

func PairBox.index(self: ref PairBox, idx: usize): ref int {
    if idx == (0 as usize) {
        return ref self.a
    }
    return ref self.b
}

func PairBox.indexMut(self: mut ref PairBox, idx: usize): mut ref int {
    if idx == (0 as usize) {
        return mut ref self.a
    }
    return mut ref self.b
}

func sumFirstTwo<C: ops.Index<usize, int>>(c: ref C): int {
    return c[0] + c[1]
}

func setAt<C: ops.IndexMut<usize, int>>(c: mut ref C, idx: usize, val: int): void {
    c[idx] = val
}

func main(): int {
    // 1. VecDeque<int>: read, write, compound assign, ref, mut ref
    let mut dq = deque.VecDeque<int>.new()
    dq.pushBack(10)
    dq.pushBack(20)
    dq.pushFront(5)
    // dq is [5, 10, 20]
    dq[1] = 42
    dq[2] += 8
    let r_dq = ref dq[0]
    let m_dq = mut ref dq[2]
    *m_dq = *m_dq + 1 // 29

    // 2. SmallVec4<int> inline (<= 4) & heap (> 4)
    let mut sv = smallvec.SmallVec4<int>.new()
    sv.push(1)
    sv.push(2)
    sv.push(3)
    sv[1] = 22
    sv[2] += 7
    let inline_sum = sumFirstTwo<smallvec.SmallVec4<int>>(ref sv) // 1 + 22 = 23

    sv.push(4)
    sv.push(5)
    sv[4] = 55
    let m_sv = mut ref sv[3]
    *m_sv = 44
    let heap_check = sv[3] + sv[4] // 44 + 55 = 99

    // 3. Vec<int> & PairBox through generic Index & IndexMut
    let mut v = Vec<int>.new()
    v.push(100)
    v.push(200)
    setAt<Vec<int>>(mut ref v, 0 as usize, 111)
    let v_sum = sumFirstTwo<Vec<int>>(ref v) // 111 + 200 = 311

    let dq_sum = sumFirstTwo<deque.VecDeque<int>>(ref dq) // 5 + 42 = 47

    let mut pb = PairBox { a: 7, b: 8 }
    setAt<PairBox>(mut ref pb, 1 as usize, 18)
    let pb_sum = sumFirstTwo<PairBox>(ref pb) // 7 + 18 = 25

    // 4. Custom non-usize key + field mutation through index
    let mut tbl = Table {
        first: Entry { score: 10 },
        second: Entry { score: 20 },
    }
    tbl["first"].score = 33
    let total = *r_dq + dq_sum + inline_sum + heap_check + v_sum + pb_sum + tbl["first"].score + tbl["second"].score + dq[2]
    // 5 + 47 + 23 + 99 + 311 + 25 + 33 + 20 + 29 = 592
    if total != 592 {
        io.println(total)
        return 1
    }

    // 5. Non-Copy String container: borrow & method calls allowed
    let mut words = deque.VecDeque<String>.new()
    words.pushBack("alpha".toString())
    words.pushBack("beta".toString())
    let borrowed = ref words[0]
    let len0 = words[0].len()
    let len1 = borrowed.len()
    if len0 != (5 as usize) || len1 != (5 as usize) {
        return 2
    }
    return 0
}
"#;

    let out = run_source("e2e", source);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
}

#[test]
fn move_out_of_trait_index_reports_o015_and_immutable_reports_t026() {
    let o015_source = r#"module o015_trait_index

import std.alloc.deque as deque

func main(): int {
    let mut dq = deque.VecDeque<String>.new()
    dq.pushBack("hello".toString())
    let moved = dq[0]
    return moved.len() as int
}
"#;
    let out = check_source("o015", o015_source);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && combined.contains("O015"),
        "expected O015 error on moving String out of VecDeque[0], got:\n{combined}"
    );

    let t026_assign_source = r#"module t026_trait_assign

import std.alloc.deque as deque

func touch(d: ref deque.VecDeque<int>): void {
    d[0] = 1
}

func main(): int {
    return 0
}
"#;
    let out = check_source("t026-assign", t026_assign_source);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && combined.contains("T026"),
        "expected T026 error on assigning through immutable VecDeque ref, got:\n{combined}"
    );

    let t026_mut_ref_source = r#"module t026_trait_mut_ref

import std.alloc.deque as deque

func main(): int {
    let dq = deque.VecDeque<int>.new()
    let r = mut ref dq[0]
    *r = 5
    return 0
}
"#;
    let out = check_source("t026-mut-ref", t026_mut_ref_source);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && combined.contains("T026"),
        "expected T026 error on taking mut ref from immutable VecDeque, got:\n{combined}"
    );
}

fn build_and_run_llvm(name: &str, source: &str) -> Option<Output> {
    if std::process::Command::new("clang")
        .arg("--version")
        .output()
        .is_err()
    {
        return None;
    }
    let directory = common::temp_dir(&format!("arandu-llvm-{name}")).unwrap();
    let src_dir = directory.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        directory.join("arandu.toml"),
        "schema = 1\n\n[package]\nname = \"llvm_reg\"\nversion = \"0.1.0\"\nedition = \"2026\"\n\n[targets.bin]\nname = \"llvm_reg\"\nroot = \"src/main.aru\"\n",
    )
    .unwrap();
    fs::write(src_dir.join("main.aru"), source).unwrap();

    let build = common::cli_command()
        .current_dir(&directory)
        .args(["build", "--release", "--no-daemon", "-b", "llvm"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "LLVM build failed for {name}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let bin = fs::read_dir(directory.join("target").join("release"))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_dir(entry.path().join("bin")).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.starts_with("llvm_reg"))
        })
        .expect("built LLVM binary not found");

    let run = std::process::Command::new(&bin).output().unwrap();
    let _ = fs::remove_dir_all(directory);
    Some(run)
}

#[test]
fn llvm_dynamic_index_on_vec_and_mut_ref_fixed_array() {
    let source = r#"
import std.alloc.vec as vec

func bump(acc: mut ref [8]u64, lane: usize, delta: u64) {
    acc[lane] = acc[lane] + delta
}

func peek(acc: ref [8]u64, lane: usize): u64 {
    return acc[lane]
}

func main(): int {
    let mut acc: [8]u64 = [1, 2, 3, 4, 5, 6, 7, 8]
    let lane: usize = 5
    bump(mut ref acc, lane, 20)
    if peek(ref acc, lane) != 26 {
        return 1
    }

    let mut starts = vec.Vec<usize>.withCapacity(4)
    starts.push(10)
    starts.push(20)
    starts.push(30)
    let ti: usize = 2
    if starts[ti] != 30 {
        return 2
    }
    return 0
}
"#;
    let cranelift = run_source("vec-mut-ref-array", source);
    assert!(
        cranelift.status.success(),
        "Cranelift run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );
    if let Some(llvm) = build_and_run_llvm("vec-mut-ref-array", source) {
        assert!(
            llvm.status.success(),
            "LLVM run failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }
}

#[test]
fn result_and_option_local_try_if_let_catch_coalesce_have_no_double_free() {
    let source = r#"
import std.alloc.vec as vec

struct ErrWithVec {
    items: vec.Vec<int>
}

func makeErr(v: int): Result<int, ErrWithVec> {
    let mut items = vec.Vec<int>.new()
    items.push(v)
    items.push(v + 1)
    return Result.Err(ErrWithVec { items: items })
}

func makeOk(v: int): Result<int, ErrWithVec> {
    return Result.Ok(v)
}

func propagateLocal(fail: bool): Result<int, ErrWithVec> {
    let res = if fail { makeErr(40) } else { makeOk(7) }
    let ok = res?
    return Result.Ok(ok + 1)
}

func makeSomeVec(v: int): Option<vec.Vec<int>> {
    let mut items = vec.Vec<int>.new()
    items.push(v)
    return Option.Some(items)
}

func propagateOpt(present: bool): Option<int> {
    let opt = if present { makeSomeVec(99) } else { Option.None }
    let v = opt?
    return Option.Some(v[0])
}

func main(): int {
    // 1. `let res = ...; res?` on Err(ErrWithVec)
    let r1 = propagateLocal(true)
    if let Err(e) = r1 {
        if e.items.len() != 2 || e.items[0] != 40 {
            return 1
        }
    } else {
        return 2
    }

    // 2. `let res = ...; res?` on Ok + `if let Ok(v) = res`
    let r2 = propagateLocal(false)
    if let Ok(v) = r2 {
        if v != 8 {
            return 3
        }
    } else {
        return 4
    }

    // 3. `let res = ...; res catch |e| { ... }` on ErrWithVec
    let r3 = makeErr(15)
    let recovered = r3 catch |e| {
        e.items[0] + e.items[1]
    }
    if recovered != 31 {
        return 5
    }

    // 4. `let opt = ...; opt?` with Option<Vec<int>>
    let o1 = propagateOpt(true)
    if let Some(v) = o1 {
        if v != 99 {
            return 6
        }
    } else {
        return 7
    }

    // 5. `let opt = ...; opt ?? fallback` with Option<Vec<int>>
    let o2 = makeSomeVec(55)
    let fallback = vec.Vec<int>.new()
    let chosen = o2 ?? fallback
    if chosen[0] != 55 {
        return 8
    }

    return 0
}
"#;
    let cranelift = run_source("result-err-vec-no-double-free", source);
    assert!(
        cranelift.status.success(),
        "Cranelift run failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        cranelift.status.code(),
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );
    if let Some(llvm) = build_and_run_llvm("result-err-vec-no-double-free", source) {
        assert!(
            llvm.status.success(),
            "LLVM run failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
            llvm.status.code(),
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }
}

#[test]
fn ref_of_ref_auto_deref_and_large_struct_field_read_work_in_cranelift_and_llvm() {
    let source = r#"
import std.alloc.vec as vec

struct BigProps {
    pad: [16]u64
    disabled: bool
    tag: int
}

func checkNode(n: ref BigProps): int {
    if n.disabled {
        return 100
    }
    return n.tag
}

func main(): int {
    let mut nodes = vec.Vec<BigProps>.new()
    let p = BigProps {
        pad: [0 as u64; 16],
        disabled: false,
        tag: 42,
    }
    // Reading scalar fields from a large Copy struct must not emit W010.
    let d = p.disabled
    let t = p.tag
    if d || t != 42 {
        return 1
    }
    nodes.push(p)

    // `nodes.index(0)` returns `ref BigProps`; passing `ref node` exercises
    // `Ref(Ref(BigProps)) -> Ref(BigProps)` auto-deref in `lower_call_arg`.
    let node = nodes.index(0 as usize)
    let got = checkNode(ref node)
    if got != 42 {
        return 2
    }
    return 0
}
"#;
    let cranelift = run_source("ref-of-ref-and-w010", source);
    let cranelift_stderr = String::from_utf8_lossy(&cranelift.stderr);
    assert!(
        cranelift.status.success(),
        "Cranelift run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cranelift.stdout),
        cranelift_stderr
    );
    assert!(
        !cranelift_stderr.contains("W010"),
        "scalar field read from large Copy struct must not emit W010:\n{cranelift_stderr}"
    );
    if let Some(llvm) = build_and_run_llvm("ref-of-ref-and-w010", source) {
        assert!(
            llvm.status.success(),
            "LLVM run failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
            llvm.status.code(),
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }
}

#[test]
fn rfc0045_safe_field_moves_non_copy_without_double_free_and_safe_index_rejects_non_copy() {
    let safe_field_src = r#"
struct Holder {
    s: String
    other: String
}

func makeHolder(some: bool): Holder? {
    if some {
        return Option.Some(Holder {
            s: String.from("hello-rfc0045"),
            other: String.from("sibling-dropped"),
        })
    }
    return Option.None
}

func takeLocal(some: bool): String? {
    let h = makeHolder(some)
    return h?.s
}

func main(): int {
    let a = takeLocal(true)
    if let Some(v) = a {
        if v.len() != 13 {
            return 1
        }
    } else {
        return 2
    }

    let b = takeLocal(false)
    if let Some(_) = b {
        return 3
    }

    // Temporary rvalue `makeHolder(true)?.s` must also move cleanly without double-free.
    let c = makeHolder(true)?.s
    if let Some(v) = c {
        if v.len() != 13 {
            return 4
        }
    } else {
        return 5
    }
    return 0
}
"#;
    let cranelift = run_source("rfc0045-safe-field-non-copy", safe_field_src);
    assert!(
        cranelift.status.success(),
        "Cranelift safe-field failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        cranelift.status.code(),
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );
    if let Some(llvm) = build_and_run_llvm("rfc0045-safe-field-non-copy", safe_field_src) {
        assert!(
            llvm.status.success(),
            "LLVM safe-field failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
            llvm.status.code(),
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }

    let safe_index_non_copy_src = r#"
import std.alloc.vec as vec

func main(): int {
    let mut v = vec.Vec<String>.new()
    v.push(String.from("owned"))
    let opt: vec.Vec<String>? = Option.Some(v)
    let _ = opt?[0 as usize]
    return 0
}
"#;
    let rejected = run_source("rfc0045-safe-index-non-copy-o015", safe_index_non_copy_src);
    assert!(
        !rejected.status.success(),
        "safe index on Option<Vec<String>> must be rejected with O015"
    );
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("O015"),
        "expected O015 diagnostic for `?[]` on non-Copy element, got:\n{stderr}"
    );

    let for_non_copy_src = r#"
func main(): int {
    let arr = [String.from("a"), String.from("bb")]
    let mut total: usize = 0
    for s in arr {
        total += s.len()
    }
    if total != 3 {
        return 1
    }
    return 0
}
"#;
    let for_borrowed = run_source("rfc0045-for-non-copy-borrow", for_non_copy_src);
    assert!(
        for_borrowed.status.success(),
        "for-in over non-Copy array elements now borrows as `ref T` without double-free:\n{}",
        String::from_utf8_lossy(&for_borrowed.stderr)
    );
}

#[test]
fn wave16_arasy_audit_ergonomics_stdlib_and_cranelift_llvm_parity() {
    let source = r#"
import std.alloc.vec as vec
import std.bytes as bytes
import std.core.math as math

const SENTINEL: int = 7

struct BigEntity {
    id: int
    payload: [32]u64
    score: f32
}

func readEntityId(e: ref BigEntity): int {
    return e.id
}

func checkAutoReborrow(e: mut ref BigEntity): int {
    // P1.6: passing `ref e` where `e: mut ref BigEntity` to `ref BigEntity`
    return readEntityId(ref e)
}

func main(): int {
    // P1.7: uppercase constant directly before `{` in `if` header
    let mut flag = 0
    if SENTINEL == 7 {
        flag |= 4
    }
    if flag != 4 {
        return 1
    }

    // P1.5: nested `if / else if` value expression
    let largest = 1
    let qy: f32 = -2.5 as f32
    let sign: f32 = if largest == 0 {
        if qy < (0.0 as f32) { -1.0 as f32 } else { 1.0 as f32 }
    } else if largest == 1 {
        if qy < (0.0 as f32) { -1.0 as f32 } else { 1.0 as f32 }
    } else {
        1.0 as f32
    }
    if sign >= (0.0 as f32) {
        return 2
    }

    // P2.2: f32 inherent math methods
    let c = (-3.5 as f32).abs().clamp(0.0 as f32, 2.0 as f32)
    if c != (2.0 as f32) {
        return 3
    }
    let root = (9.0 as f32).sqrt()
    let lo_r: f32 = 2.99 as f32
    let hi_r: f32 = 3.01 as f32
    if root < lo_r || root > hi_r {
        return 4
    }

    // P2.1: Vec.insert, Vec.remove, Vec.sortBy + Option.unwrap/expect + Result.expect
    let mut ents = vec.Vec<BigEntity>.new()
    ents.push(BigEntity { id: 30, payload: [0 as u64; 32], score: 1.0 as f32 })
    ents.push(BigEntity { id: 10, payload: [0 as u64; 32], score: 2.0 as f32 })
    ents.insert(1 as usize, BigEntity { id: 20, payload: [0 as u64; 32], score: 3.0 as f32 })
    ents.sortBy((a: ref BigEntity, b: ref BigEntity) => a.id - b.id)
    if ents.index(0 as usize).id != 10 || ents.index(1 as usize).id != 20 || ents.index(2 as usize).id != 30 {
        return 5
    }
    let removed = ents.remove(1 as usize)
    if removed.id != 20 || ents.len() != (2 as usize) {
        return 6
    }
    let mut e0 = ents.remove(0 as usize)
    if checkAutoReborrow(mut ref e0) != 10 {
        return 7
    }

    let optVal = Option.Some(99).expect("must be some")
    let optUnwrap = Option.Some(1).unwrap()
    let resVal: Result<int, str> = Result.Ok(50)
    if optVal + optUnwrap + resVal.expect("must be ok") != 150 {
        return 8
    }

    // P2.2: std.bytes endianness round-trip
    let mut buf = vec.Vec<u8>.new()
    bytes.pushU32Le(mut ref buf, 0x12345678 as u32)
    bytes.pushF32Le(mut ref buf, 1.5 as f32)
    let got_u32 = bytes.readU32Le(buf.asSlice(), 0 as usize).unwrap()
    let got_f32 = bytes.readF32Le(buf.asSlice(), 4 as usize).unwrap()
    if got_u32 != (0x12345678 as u32) || got_f32 != (1.5 as f32) {
        return 9
    }

    return 0
}
"#;
    let cranelift = run_source("wave16-arasy-audit", source);
    assert!(
        cranelift.status.success(),
        "Cranelift wave16 failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        cranelift.status.code(),
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );
    if let Some(llvm) = build_and_run_llvm("wave16-arasy-audit", source) {
        assert!(
            llvm.status.success(),
            "LLVM wave16 failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
            llvm.status.code(),
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }

    // P0.1: Cranelift `--emit obj` produces a standalone object file cleanly.
    let dir = common::temp_dir("wave16-cranelift-emit-obj").expect("temp dir");
    fs::create_dir_all(dir.join("src")).expect("mkdir src");
    fs::write(
        dir.join("arandu.toml"),
        "schema = 1\n[package]\nname = \"objpkg\"\nversion = \"0.1.0\"\nedition = \"2026\"\n[targets.bin]\nname = \"objpkg\"\nroot = \"src/main.aru\"\n",
    )
    .expect("write manifest");
    fs::write(dir.join("src/main.aru"), "func main(): int { return 0 }\n").expect("write main");
    let obj_out = dir.join("out.o");
    let out = common::cli_command()
        .args([
            "build",
            dir.to_str().unwrap(),
            "-b",
            "cranelift",
            "--emit",
            "obj",
            "-o",
            obj_out.to_str().unwrap(),
            "--no-daemon",
        ])
        .output()
        .expect("run cranelift --emit obj");
    assert!(
        out.status.success(),
        "cranelift --emit obj failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        fs::metadata(&obj_out).is_ok_and(|m| m.len() > 0),
        "expected non-empty object file at {}",
        obj_out.display()
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wave16_phase3_for_vec_literals_derive_ptr_and_fmt_spec() {
    let source = r#"
import std.alloc.vec as vec

@Derive(PartialEq)
struct Vec2 {
    x: f32
    y: f32
}

@Derive(Clone)
struct Entity {
    id: u64
    name: String
}

enum EditorMode {
    Edit,
    Playing,
}

func checkPtrParam(ptr: ptr[u8]): bool {
    let nullp: ptr[u8] = nil
    return ptr == nullp
}

func main(): int {
    // P1.1: `for e in vec` (Copy + index + non-Copy borrowed as `ref T` + `ref Vec<T>`)
    let mut nums = vec.Vec<int>.new()
    nums.push(10)
    nums.push(20)
    nums.push(30)
    let mut sum = 0
    for x in nums {
        sum += x
    }
    if sum != 60 {
        return 1
    }
    let mut weighted: usize = 0
    for i, x in nums {
        weighted += i * (x as usize)
    }
    // 0*10 + 1*20 + 2*30 = 80
    if weighted != (80 as usize) {
        return 2
    }

    let mut ents = vec.Vec<Entity>.new()
    ents.push(Entity { id: 1, name: String.from("hero") })
    ents.push(Entity { id: 2, name: String.from("boss") })
    let mut id_sum: u64 = 0
    let mut name_len: usize = 0
    for e in ents {
        id_sum += e.id
        name_len += e.name.len()
    }
    if id_sum != 3 || name_len != 8 || ents.len() != 2 {
        return 3
    }
    let ents_ref = ref ents
    let mut id_sum2: u64 = 0
    for e in ents_ref {
        id_sum2 += e.id
    }
    if id_sum2 != 3 {
        return 4
    }

    // P1.3: Bidirectional numeric literal inference (shifts, masks, u64 assignments)
    let v: u64 = 0x123456789ABCDEF0
    let lo = (v & 0xFFFFFFFF) as u32
    let hi = ((v >> 32) & 0xFFFFFFFF) as u32
    let bit: u64 = 1 << 40
    let mut largest: u64 = 3
    largest = 0
    largest += 1
    if lo != (0x9ABCDEF0 as u32) || hi != (0x12345678 as u32) || bit != (1099511627776 as u64) || largest != 1 {
        return 5
    }

    // P1.4: `@Derive(PartialEq)` with `f32`, `@Derive(Clone)` with `String`, unit enum `==`
    let a = Vec2 { x: 1.5 as f32, y: 2.5 as f32 }
    let b = Vec2 { x: 1.5 as f32, y: 2.5 as f32 }
    let c = Vec2 { x: 0.0 as f32, y: 2.5 as f32 }
    if !(a == b) || a == c {
        return 6
    }
    let mode = EditorMode.Edit
    if !(mode == EditorMode.Edit) || mode == EditorMode.Playing {
        return 7
    }
    let cloned = ents[0].clone()
    if cloned.id != 1 || cloned.name.asStr() != "hero" {
        return 8
    }

    // P1.7 (Bug 2): contextual `ptr` identifier
    let ptr = 42
    let nullp: ptr[u8] = nil
    if ptr != 42 || !checkPtrParam(nullp) {
        return 9
    }

    // P2.3: format specifiers (`:.2`, `:016x`, `:04X`, `:04d`, `:08b`)
    let px: f32 = 3.14159 as f32
    let py: f32 = -0.5 as f32
    let h: u64 = 0xdeadbeef
    let n: u32 = 0x2a
    let d: i32 = 7
    let bval: u32 = 42
    let formatted: String = "pos=(${px:.2}, ${py:.2}) hex=0x${h:016x} HEX=${n:04X} dec=${d:04d} bin=${bval:08b}"
    if formatted.asStr() != "pos=(3.14, -0.50) hex=0x00000000deadbeef HEX=002A dec=0007 bin=00101010" {
        println(formatted.asStr())
        return 10
    }

    return 0
}
"#;
    let cranelift = run_source("wave16-phase3", source);
    assert!(
        cranelift.status.success(),
        "Cranelift phase3 failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        cranelift.status.code(),
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );
    if let Some(llvm) = build_and_run_llvm("wave16-phase3", source) {
        assert!(
            llvm.status.success(),
            "LLVM phase3 failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
            llvm.status.code(),
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }
}

#[test]
fn pirarucu_ref_enum_payload_mut_ref_loop_fs_effects_and_stdin_readline() {
    let source = r#"
import std.fs as fs
import std.io as io
import std.alloc.vec as vec

enum SqlVal {
    Null,
    Int(i64),
    Text(String),
}

func readStrLe(data: []u8, pos: mut ref usize): String {
    let start = *pos
    *pos = start + (3 as usize)
    return String.from("abc")
}

// Gap 4: fs.readToBytes / fs.writeBytes do NOT require `Foreign` effect.
@Effects(FileRead)
func checkReadOnlyEffect(path: str): bool {
    let _ = fs.readToBytes(path)
    return true
}

@Effects(FileWrite)
func checkWriteOnlyEffect(path: str, data: []u8): bool {
    let _ = fs.writeBytes(path, data)
    return true
}

func main(): int {
    // Bug 1: `if let Enum.Variant(x) = ref val` on enum with non-Copy String payload
    let val = SqlVal.Int(30 as i64)
    let mut got: i64 = -1
    if let SqlVal.Int(x) = ref val {
        got = x
    }
    if got != 30 {
        return 1
    }

    // Bug 2: reading scalar `pos` BEFORE `mut ref pos` inside a loop must reload from memory
    let arr: [16]u8 = [0 as u8; 16]
    let data = arr[0..16]
    let mut pos: usize = 0
    let mut i: usize = 0
    let mut before_sum: usize = 0
    let mut after_sum: usize = 0
    while i < 3 {
        let before = pos
        let s = readStrLe(data, mut ref pos)
        let after = pos
        let _ = s.len()
        before_sum += before
        after_sum += after
        i += 1
    }
    // before: 0 + 3 + 6 = 9; after: 3 + 6 + 9 = 18
    if before_sum != 9 || after_sum != 18 || pos != 9 {
        return 2
    }

    // Gap 3: Stdin.readLine() reads lines and returns Ok(None) on EOF
    let stdin_h = io.stdin()
    let line1 = match stdin_h.readLine() {
        Ok(opt) => opt,
        Err(_) => { return 3 }
    }
    let line2 = match stdin_h.readLine() {
        Ok(opt) => opt,
        Err(_) => { return 4 }
    }
    let line3 = match stdin_h.readLine() {
        Ok(opt) => opt,
        Err(_) => { return 5 }
    }
    let s1 = match line1 {
        Some(s) => s,
        None => { return 6 }
    }
    let s2 = match line2 {
        Some(s) => s,
        None => { return 7 }
    }
    if s1.asStr() != "SELECT 1;" || s2.asStr() != "SELECT 2;" {
        return 8
    }
    if let Option.Some(_) = line3 {
        return 9
    }

    return 0
}
"#;
    let dir = common::temp_dir("pirarucu-e2e").expect("temp dir");
    let src = dir.join("main.aru");
    fs::write(&src, source).expect("write source");
    let mut child = common::cli_command()
        .args(["run", src.to_str().unwrap(), "--no-daemon"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn arandu run");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin
            .write_all(b"SELECT 1;\r\nSELECT 2;\n")
            .expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait output");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "Pirarucu E2E failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn tamandua_and_pirarucu_nested_getmut_vec_index_tcp_connect_addr_and_net_effects() {
    let source = r#"
import std.alloc.vec as vec
import std.net as net

struct Pool {
    backends: vec.Vec<usize>
}

// Verify `std.net` does NOT leak `Foreign` effect — only `Net` is required.
@Effects(Net)
func checkNetOnlyEffect(): bool {
    let bad_addr = net.SocketAddr.new("127.0.0.1", 1)
    let _ = net.TcpStream.connectAddr(bad_addr)
    return true
}

func main(): int {
    // 1. Pirarucu: Vec<Vec<usize>> + getMut + push
    let mut groups = vec.Vec<vec.Vec<usize>>.new()
    groups.push(vec.Vec<usize>.new())
    if let Option.Some(mem) = groups.getMut(0 as usize) {
        mem.push(42 as usize)
        mem.push(77 as usize)
    }
    if groups[0].len() != (2 as usize) || groups[0][0] != (42 as usize) || groups[0][1] != (77 as usize) {
        return 1
    }

    // 2. Tamandua: Vec<Pool> + getMut + pool.backends.set + nested Vec index
    let mut pools = vec.Vec<Pool>.new()
    let mut b = vec.Vec<usize>.new()
    b.push(10 as usize)
    b.push(20 as usize)
    pools.push(Pool { backends: b })
    if let Option.Some(pool) = pools.getMut(0 as usize) {
        pool.backends.set(0 as usize, 99 as usize)
        if let Option.Some(slot) = pool.backends.getMut(1 as usize) {
            *slot = 123 as usize
        }
    }
    if pools[0].backends[0] != (99 as usize) || pools[0].backends[1] != (123 as usize) {
        return 2
    }

    // 3. `unwrap()` on `getMut` also propagates mutations cleanly
    let m = groups.getMut(0 as usize).unwrap()
    m.push(88 as usize)
    if groups[0].len() != (3 as usize) || groups[0][2] != (88 as usize) {
        return 3
    }

    return 0
}
"#;
    let cranelift = run_source("tamandua-pirarucu-getmut", source);
    assert!(
        cranelift.status.success(),
        "Cranelift tamandua/pirarucu getMut failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        cranelift.status.code(),
        String::from_utf8_lossy(&cranelift.stdout),
        String::from_utf8_lossy(&cranelift.stderr)
    );
    if let Some(llvm) = build_and_run_llvm("tamandua-pirarucu-getmut", source) {
        assert!(
            llvm.status.success(),
            "LLVM tamandua/pirarucu getMut failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
            llvm.status.code(),
            String::from_utf8_lossy(&llvm.stdout),
            String::from_utf8_lossy(&llvm.stderr)
        );
    }
}

#[test]
fn aratu_mutum_sarapo_append_utf8_and_interp_ref_str() {
    let dir = common::temp_dir("aratu-mutum-sarapo").expect("temp dir");
    let source = r#"
import std.fs as fs
import std.alloc.vec as vec

func takeRefStr(s: ref str): usize {
    return (*s).len()
}

@Effects(FileWrite, FileRead)
func checkAppend(dirPath: str): int {
    let .Ok(mut d) = fs.Dir.open(dirPath) else {
        return 10
    }
    let _ = match d.writeFile("log.txt", "line1\n") {
        Ok(n) => n,
        Err(_) => { return 11 }
    }
    let _ = match d.appendFile("log.txt", "line2\n") {
        Ok(n) => n,
        Err(_) => { return 12 }
    }
    let _ = match d.appendFile("log.txt", "line3\n") {
        Ok(n) => n,
        Err(_) => { return 13 }
    }
    let _, _ = d.close()
    return 0
}

func main(): int {
    // 1. mutum: String.fromUtf8 preserves multibyte UTF-8 ("café ação ç") and rejects invalid bytes
    let mut utf8_bytes = vec.Vec<u8>.new()
    // "café" = 63 61 66 C3 A9
    utf8_bytes.push(0x63 as u8)
    utf8_bytes.push(0x61 as u8)
    utf8_bytes.push(0x66 as u8)
    utf8_bytes.push(0xC3 as u8)
    utf8_bytes.push(0xA9 as u8)
    let ok_s = match String.fromUtf8(utf8_bytes.asSlice()) {
        Ok(s) => s,
        Err(_) => { return 1 }
    }
    if ok_s.asStr() != "café" || ok_s.len() != (5 as usize) {
        return 2
    }

    let mut bad_bytes = vec.Vec<u8>.new()
    bad_bytes.push(0x61 as u8)
    bad_bytes.push(0xFF as u8)
    bad_bytes.push(0x62 as u8)
    match String.fromUtf8(bad_bytes.asSlice()) {
        Ok(_) => { return 3 }
        Err(e) => {
            if e.validUpTo() != (1 as usize) {
                return 4
            }
        }
    }
    let lossy = String.fromUtf8Lossy(bad_bytes.asSlice())
    if lossy.len() != (5 as usize) {
        return 5
    }

    // 2. sarapo: temporary interpolated string passed directly to `ref str` in a loop (no double-free)
    let mut total: usize = 0
    let mut i = 0
    while i < 5 {
        total += takeRefStr(ref "row=${i}")
        total += takeRefStr("row=${i}")
        i += 1
    }
    if total != (50 as usize) {
        return 6
    }

    // 3. aratu: O(1) append via OpenOptions.appendOnly() / Dir.appendFile()
    let rc = checkAppend(".")
    if rc != 0 {
        return rc
    }
    let content = match fs.readToString("log.txt") {
        Ok(s) => s,
        Err(_) => { return 14 }
    }
    if content.asStr() != "line1\nline2\nline3\n" {
        return 15
    }

    return 0
}
"#;
    let src = dir.join("main.aru");
    fs::write(&src, source).expect("write source");
    let out = common::cli_command()
        .current_dir(&dir)
        .args(["run", src.to_str().unwrap(), "--no-daemon"])
        .output()
        .expect("run aratu-mutum-sarapo");
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "aratu/mutum/sarapo E2E failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
