//! E2E runtime tests for native contracts (Wave 3 Slice B2 + B3):
//! `requires`, `ensures` (`result` on Copy & non-Copy `String`, `.old`/`.new`),
//! `while`/`for` `invariant` & `decreases`, `--contracts` modes, release defaults,
//! and incremental session rebuilds on mode switches.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::fs;
use std::process::{Command, Output};

fn run_source(name: &str, source: &str, extra_args: &[&str]) -> Output {
    let dir = common::temp_dir(&format!("arandu-contracts-{name}")).unwrap();
    let path = dir.join("main.aru");
    fs::write(&path, source).unwrap();
    let mut cmd = common::cli_command();
    cmd.arg("run").args(extra_args).arg(&path);
    let output = cmd.output().unwrap();
    let _ = fs::remove_dir_all(dir);
    output
}

#[test]
fn requires_violation_respects_all_four_contract_modes() {
    let source = r#"
func requirePos(x: int): int
    requires x > 0
{
    return x + 1
}

func main(): int {
    let _ = requirePos(-5)
    return 0
}
"#;

    let enforce = run_source("req-enforce", source, &["--contracts=enforce"]);
    assert!(!enforce.status.success(), "enforce must trap");
    let enforce_err = String::from_utf8_lossy(&enforce.stderr);
    assert!(
        enforce_err.contains("panic: contract violation"),
        "expected contract violation message, got: {enforce_err:?}"
    );

    let quick = run_source("req-quick", source, &["--contracts=quick_enforce"]);
    assert!(!quick.status.success(), "quick_enforce must trap");
    let quick_err = String::from_utf8_lossy(&quick.stderr);
    assert!(
        !quick_err.contains("panic: contract violation"),
        "quick_enforce must trap silently, got: {quick_err:?}"
    );

    let observe = run_source("req-observe", source, &["--contracts=observe"]);
    assert!(
        observe.status.success(),
        "observe must not trap, stderr={:?}",
        String::from_utf8_lossy(&observe.stderr)
    );
    let observe_err = String::from_utf8_lossy(&observe.stderr);
    assert!(
        observe_err.contains("contract violation observed"),
        "expected observe message, got: {observe_err:?}"
    );

    let ignore = run_source("req-ignore", source, &["--contracts=ignore"]);
    assert!(
        ignore.status.success(),
        "ignore must exit 0 neutrally, stderr={:?}",
        String::from_utf8_lossy(&ignore.stderr)
    );
    assert!(
        ignore.stderr.is_empty(),
        "ignore must produce no stderr, got: {:?}",
        String::from_utf8_lossy(&ignore.stderr)
    );
}

#[test]
fn ensures_checks_result_on_int_and_non_copy_string() {
    let int_ok = r#"
func addOne(x: int): int
    ensures result == x + 1
{
    return x + 1
}
func main(): int {
    if addOne(4) != 5 { return 1 }
    return 0
}
"#;
    let out = run_source("ens-int-ok", int_ok, &["--contracts=enforce"]);
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    let int_bad = r#"
func badAdd(x: int): int
    ensures result > x
{
    return x - 1
}
func main(): int {
    return badAdd(4)
}
"#;
    let out = run_source("ens-int-bad", int_bad, &["--contracts=enforce"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("panic: contract violation"));

    let str_ok = r#"
import std.alloc.string as strings

func greeting(): strings.String
    ensures result.len() > 0
{
    return strings.String.from("olá")
}

func main(): int {
    let s = greeting()
    if s.len() == 0 { return 1 }
    return 0
}
"#;
    let out = run_source("ens-str-ok", str_ok, &["--contracts=enforce"]);
    assert!(
        out.status.success(),
        "non-Copy String ensures should pass without OSSA/double-free, stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ensures_old_and_new_track_mut_ref_pre_and_post_state() {
    let ok_src = r#"
func inc(x: mut ref int): void
    ensures x.new > x.old
{
    set *x = *x + 1
}
func main(): int {
    let mut n = 10
    inc(mut ref n)
    if n != 11 { return 1 }
    return 0
}
"#;
    let out = run_source("old-new-ok", ok_src, &["--contracts=enforce"]);
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    let bad_src = r#"
func brokenInc(x: mut ref int): void
    ensures x.new > x.old
{
    set *x = *x
}
func main(): int {
    let mut n = 10
    brokenInc(mut ref n)
    return 0
}
"#;
    let out = run_source("old-new-bad", bad_src, &["--contracts=enforce"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("panic: contract violation"));
}

#[test]
fn while_and_for_invariant_and_decreases_enforce_loop_contracts() {
    let valid_while = r#"
func main(): int {
    let mut i = 5
    while i > 0
        invariant i >= 0
        decreases i
    {
        set i = i - 1
    }
    return 0
}
"#;
    let out = run_source("while-ok", valid_while, &["--contracts=enforce"]);
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    let entry_fail = r#"
func main(): int {
    let mut i = -1
    while i > 0
        invariant i >= 0
    {
        set i = i - 1
    }
    return 0
}
"#;
    let out = run_source("while-inv-entry-bad", entry_fail, &["--contracts=enforce"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("panic: contract violation"));

    let non_decreasing = r#"
func main(): int {
    let mut i = 0
    let mut steps = 0
    while steps < 3
        decreases 3
    {
        set steps = steps + 1
        set i = i + 1
    }
    return i
}
"#;
    let out = run_source("while-dec-bad", non_decreasing, &["--contracts=enforce"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("panic: contract violation"));

    let valid_for = r#"
func main(): int {
    let mut sum = 0
    for i in 0..4
        invariant i >= 0 && i < 4
        decreases 4 - i
    {
        set sum = sum + i
    }
    if sum != 6 { return 1 }
    return 0
}
"#;
    let out = run_source("for-ok", valid_for, &["--contracts=enforce"]);
    assert!(
        out.status.success(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn build_defaults_enforce_in_dev_ignore_in_release_and_rebuilds_on_mode_change() {
    let dir = common::temp_dir("arandu-contracts-build").unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("arandu.toml"),
        "schema = 1\n\n[package]\nname = \"contract_pkg\"\nversion = \"0.1.0\"\nedition = \"2026\"\n\n[toolchain]\narandu = \"0.4\"\n\n[targets.bin]\nname = \"contract_pkg\"\nroot = \"src/main.aru\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/main.aru"),
        r#"
func requirePos(x: int): int
    requires x > 0
{
    return x
}
func main(): int {
    let _ = requirePos(-1)
    return 0
}
"#,
    )
    .unwrap();

    let extract_artifact = |stdout: &[u8]| -> std::path::PathBuf {
        let text = String::from_utf8_lossy(stdout);
        let raw = text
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
            .unwrap_or_else(|| panic!("missing artifact= in build output:\n{text}"));
        std::path::PathBuf::from(raw)
    };

    // 1. Default dev build -> enforce (traps).
    let build_dev = common::cli_command()
        .args(["build", "--no-daemon"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        build_dev.status.success(),
        "dev build failed: {}",
        String::from_utf8_lossy(&build_dev.stderr)
    );
    let dev_bin = extract_artifact(&build_dev.stdout);
    let run_dev = Command::new(&dev_bin).output().unwrap();
    assert!(
        !run_dev.status.success(),
        "dev build must enforce contracts"
    );
    assert!(String::from_utf8_lossy(&run_dev.stderr).contains("panic: contract violation"));

    // 2. Default release build -> ignore (exits 0 neutrally).
    let build_rel = common::cli_command()
        .args(["build", "--release", "--no-daemon"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        build_rel.status.success(),
        "release build failed: {}",
        String::from_utf8_lossy(&build_rel.stderr)
    );
    let rel_bin = extract_artifact(&build_rel.stdout);
    let run_rel = Command::new(&rel_bin).output().unwrap();
    assert!(
        run_rel.status.success(),
        "release build must default to ignore, stderr={:?}",
        String::from_utf8_lossy(&run_rel.stderr)
    );

    // 3. Explicit --contracts=enforce with --release -> traps.
    let build_rel_enf = common::cli_command()
        .args(["build", "--release", "--contracts=enforce", "--no-daemon"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        build_rel_enf.status.success(),
        "release enforce build failed: {}",
        String::from_utf8_lossy(&build_rel_enf.stderr)
    );
    let rel_enf_bin = extract_artifact(&build_rel_enf.stdout);
    let run_rel_enf = Command::new(&rel_enf_bin).output().unwrap();
    assert!(
        !run_rel_enf.status.success(),
        "release --contracts=enforce must trap"
    );

    // 4. Incremental rebuild check (without -o so session-fingerprint is recorded).
    let first = common::cli_command()
        .args(["build", "--no-daemon", "--contracts=enforce", "-v"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "first project build failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = common::cli_command()
        .args(["build", "--no-daemon", "--contracts=ignore", "-v"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "second project build failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let second_stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        !second_stdout.contains("incremental: up-to-date"),
        "switching --contracts must trigger rebuild, got stdout: {second_stdout:?}"
    );

    let _ = fs::remove_dir_all(dir);
}
