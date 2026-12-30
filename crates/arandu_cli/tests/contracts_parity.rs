//! Cross-backend + CTFE + ASan + purity/ghost parity tests for native contracts
//! (Wave 3 Slice C3).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn write_and_run(name: &str, source: &str, extra_args: &[&str]) -> Output {
    let dir = common::temp_dir(&format!("arandu-contracts-parity-{name}")).unwrap();
    let path = dir.join("main.aru");
    fs::write(&path, source).unwrap();
    let mut cmd = common::cli_command();
    cmd.arg("run").args(extra_args).arg(&path);
    let output = cmd.output().unwrap();
    let _ = fs::remove_dir_all(dir);
    output
}

fn write_and_check(name: &str, source: &str, extra_args: &[&str]) -> Output {
    let dir = common::temp_dir(&format!("arandu-contracts-check-{name}")).unwrap();
    let path = dir.join("main.aru");
    fs::write(&path, source).unwrap();
    let mut cmd = common::cli_command();
    cmd.arg("check").args(extra_args).arg(&path);
    let output = cmd.output().unwrap();
    let _ = fs::remove_dir_all(dir);
    output
}

fn write_project(dir: &Path, main_src: &str) {
    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        dir.join("arandu.toml"),
        r#"schema = 1

[package]
name = "contract_parity"
version = "0.1.0"
edition = "2026"

[targets.bin]
name = "contract_parity"
root = "src/main.aru"
"#,
    )
    .unwrap();
    fs::write(src_dir.join("main.aru"), main_src).unwrap();
}

fn build_artifact_path(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|line| {
            line.split("artifact=").nth(1).map(|rest| {
                rest.split(',')
                    .next()
                    .unwrap_or(rest)
                    .trim()
                    .trim_end_matches(')')
                    .to_owned()
            })
        })
        .expect("expected artifact=<path> in arandu build stdout")
}

fn cc_supports_asan(dir: &Path) -> bool {
    let probe_c = dir.join("asan_probe.c");
    let probe_bin = dir.join("asan_probe");
    if fs::write(&probe_c, "int main(void) { return 0; }\n").is_err() {
        return false;
    }
    Command::new("cc")
        .args(["-fsanitize=address,undefined", "-o"])
        .arg(&probe_bin)
        .arg(&probe_c)
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn purity_v006_rejected_in_enforce_and_ignore_modes() {
    let impure_contract = r#"
import std.io as io

func impureHelper(x: int): bool {
    io.println(x)
    return x > 0
}

func bad(x: int): int
    requires impureHelper(x)
{
    return x
}

func main(): int {
    return bad(1)
}
"#;
    for mode in ["--contracts=enforce", "--contracts=ignore"] {
        let out = write_and_run(
            &format!("v006-{}", mode.replace('=', "-")),
            impure_contract,
            &[mode],
        );
        assert!(
            !out.status.success(),
            "impure contract must fail even in {mode}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("V006"),
            "expected V006 in {mode}, got:\n{stderr}"
        );
    }

    let impure_spec = r#"
extern "C" {
    func puts(s: ptr[u8]): int
}

@Spec
func badSpec(x: int): bool {
    return x >= 0 && unsafe { puts(0 as ptr[u8]) } == 0
}

func main(): int {
    return 0
}
"#;
    let out = write_and_check("v006-spec", impure_spec, &["--contracts=ignore"]);
    assert!(!out.status.success(), "impure @Spec must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("V006"),
        "expected V006 for @Spec, got:\n{stderr}"
    );
}

#[test]
fn ghost_and_spec_enforce_v007_and_erase_in_ignore() {
    let ghost_escape = r#"
func f(x: int): int {
    ghost let snap = x + 1
    return snap
}

func main(): int {
    return f(1)
}
"#;
    let out = write_and_check("v007-ghost-let", ghost_escape, &[]);
    assert!(!out.status.success(), "runtime use of ghost let must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("V007"),
        "expected V007 for ghost let, got:\n{stderr}"
    );

    let spec_escape = r#"
@Spec
func isNonNeg(x: int): bool {
    return x >= 0
}

func main(): int {
    if isNonNeg(1) { return 0 }
    return 1
}
"#;
    let out = write_and_check("v007-spec-call", spec_escape, &[]);
    assert!(!out.status.success(), "runtime call to @Spec must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("V007"),
        "expected V007 for @Spec call, got:\n{stderr}"
    );

    // Valid use of @Spec + ghost let + ghost block + contextual variable fallback.
    let valid_ghost = r#"
@Spec
func isNonNeg(x: int): bool {
    return x >= 0
}

func f(x: int): int
    requires isNonNeg(x)
    ensures result >= x
{
    ghost let snap = x
    ghost {
        let _ = isNonNeg(snap)
    }
    let ghost = 2
    let requires = 3
    let ensures = 4
    let invariant = 5
    let decreases = 6
    return x + ghost + requires + ensures + invariant + decreases
}

func main(): int {
    if f(10) != 30 { return 1 }
    return 0
}
"#;
    for mode in ["--contracts=enforce", "--contracts=ignore"] {
        let out = write_and_run(
            &format!("ghost-ok-{}", mode.replace('=', "-")),
            valid_ghost,
            &[mode],
        );
        assert!(
            out.status.success(),
            "valid ghost/@Spec failed in {mode}:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn cranelift_opt_c_asan_and_llvm_parity() {
    let valid_src = r#"
import std.alloc.string as strings

@Spec
func isPositive(n: int): bool {
    return n > 0
}

func bump(counter: mut ref int, delta: int): int
    requires isPositive(delta)
    ensures counter.new == counter.old + delta
    ensures result == counter.new
{
    *counter = *counter + delta
    return *counter
}

func makeMsg(flag: bool): strings.String
    ensures result.len() > 0
{
    if flag {
        return strings.String.from("hello")
    }
    return strings.String.from("world")
}

func sumDown(n: int): int
    requires n >= 0
    ensures result >= 0
{
    let mut i = n
    let mut acc = 0
    while i > 0
        invariant i >= 0
        decreases i
    {
        acc = acc + i
        i = i - 1
    }
    return acc
}

func main(): int {
    let mut c = 10
    if bump(mut ref c, 5) != 15 { return 1 }
    let m = makeMsg(true)
    if m.len() != 5 { return 2 }
    if sumDown(5) != 15 { return 3 }
    return 0
}
"#;

    let trap_src = r#"
func requirePos(x: int): int
    requires x > 0
{
    return x
}

func main(): int {
    let _ = requirePos(-3)
    return 0
}
"#;

    // 1. Cranelift dev & --opt
    for args in [
        vec!["--contracts=enforce"],
        vec!["--opt", "--contracts=enforce"],
    ] {
        let out = write_and_run("cranelift-valid", valid_src, &args);
        assert!(
            out.status.success(),
            "cranelift valid {:?} failed:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let trap = write_and_run("cranelift-trap", trap_src, &args);
        assert!(
            !trap.status.success(),
            "cranelift trap {:?} must fail",
            args
        );
    }

    // 2. C backend (+ optional ASan/LSan on non-Copy String ensures + .old/.new)
    let dir = common::temp_dir("arandu-contracts-c-llvm").unwrap();
    let valid_path = dir.join("valid.aru");
    let trap_path = dir.join("trap.aru");
    fs::write(&valid_path, valid_src).unwrap();
    fs::write(&trap_path, trap_src).unwrap();

    let valid_c = dir.join("valid.c");
    let trap_c = dir.join("trap.c");
    let emit_valid = common::cli_command()
        .args(["emit-c", "--contracts=enforce"])
        .arg(&valid_path)
        .output()
        .unwrap();
    assert!(
        emit_valid.status.success(),
        "emit-c valid failed:\n{}",
        String::from_utf8_lossy(&emit_valid.stderr)
    );
    fs::write(&valid_c, &emit_valid.stdout).unwrap();
    let emit_trap = common::cli_command()
        .args(["emit-c", "--contracts=enforce"])
        .arg(&trap_path)
        .output()
        .unwrap();
    assert!(
        emit_trap.status.success(),
        "emit-c trap failed:\n{}",
        String::from_utf8_lossy(&emit_trap.stderr)
    );
    fs::write(&trap_c, &emit_trap.stdout).unwrap();

    let valid_bin = dir.join("valid_c_bin");
    let cc_ok = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(&valid_bin)
        .arg(&valid_c)
        .args(["-lm", "-lpthread"])
        .output()
        .unwrap();
    if cc_ok.status.success() {
        let run_ok = Command::new(&valid_bin).output().unwrap();
        assert!(
            run_ok.status.success(),
            "C backend valid binary failed:\n{}",
            String::from_utf8_lossy(&run_ok.stderr)
        );
    } else {
        eprintln!(
            "skipping C binary execution (cc failed): {}",
            String::from_utf8_lossy(&cc_ok.stderr)
        );
    }

    let trap_bin = dir.join("trap_c_bin");
    let cc_trap = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(&trap_bin)
        .arg(&trap_c)
        .args(["-lm", "-lpthread"])
        .output()
        .unwrap();
    if cc_trap.status.success() {
        let run_trap = Command::new(&trap_bin).output().unwrap();
        assert!(
            !run_trap.status.success(),
            "C backend trap binary must fail"
        );
    }

    if cc_supports_asan(&dir) {
        let asan_bin = dir.join("valid_asan_bin");
        let cc_asan = Command::new("cc")
            .args(["-O1", "-g", "-fsanitize=address,undefined", "-o"])
            .arg(&asan_bin)
            .arg(&valid_c)
            .args(["-lm", "-lpthread"])
            .output()
            .unwrap();
        if cc_asan.status.success() {
            let mut asan_cmd = Command::new(&asan_bin);
            // LeakSanitizer (`detect_leaks=1`) is unsupported on macOS ARM64.
            if cfg!(target_os = "linux") {
                asan_cmd.env("ASAN_OPTIONS", "detect_leaks=1");
            }
            let run_asan = asan_cmd.output().unwrap();
            assert!(
                run_asan.status.success(),
                "ASan/LSan failed on non-Copy String ensures + .old/.new:\n{}",
                String::from_utf8_lossy(&run_asan.stderr)
            );
        } else {
            eprintln!(
                "skipping ASan run (link failed): {}",
                String::from_utf8_lossy(&cc_asan.stderr)
            );
        }
    } else {
        eprintln!("skipping ASan check (host cc lacks libasan)");
    }

    // 3. LLVM backend (enforce traps, --release ignores)
    let proj_dir = dir.join("llvm_proj");
    write_project(&proj_dir, trap_src);
    let build_enforce = common::cli_command()
        .args(["build", "-b", "llvm", "--contracts=enforce"])
        .arg(&proj_dir)
        .output()
        .unwrap();
    if build_enforce.status.success() {
        let bin = build_artifact_path(&String::from_utf8_lossy(&build_enforce.stdout));
        let run_enforce = Command::new(&bin).output().unwrap();
        assert!(
            !run_enforce.status.success(),
            "LLVM enforce binary must trap on violation"
        );
    } else {
        eprintln!(
            "skipping LLVM enforce parity (build failed): {}",
            String::from_utf8_lossy(&build_enforce.stderr)
        );
    }

    let build_release = common::cli_command()
        .args(["build", "-b", "llvm", "--release"])
        .arg(&proj_dir)
        .output()
        .unwrap();
    if build_release.status.success() {
        let bin = build_artifact_path(&String::from_utf8_lossy(&build_release.stdout));
        let run_release = Command::new(&bin).output().unwrap();
        assert!(
            run_release.status.success(),
            "LLVM --release binary must ignore contracts:\n{}",
            String::from_utf8_lossy(&run_release.stderr)
        );
    }

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn ctfe_comptime_checks_requires_contracts() {
    let ok_src = r#"
func requirePos(x: int): int
    requires x > 0
{
    return x * 2
}

const OK: int = comptime requirePos(5)

func main(): int {
    if OK != 10 { return 1 }
    return 0
}
"#;
    let ok = write_and_run("ctfe-ok", ok_src, &["--contracts=enforce"]);
    assert!(
        ok.status.success(),
        "comptime valid requires must succeed:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let bad_src = r#"
func requirePos(x: int): int
    requires x > 0
{
    return x * 2
}

const BAD: int = comptime requirePos(-1)

func main(): int {
    return BAD
}
"#;
    let bad = write_and_check("ctfe-bad", bad_src, &["--contracts=enforce"]);
    assert!(
        !bad.status.success(),
        "comptime violating requires must fail compilation"
    );
}
