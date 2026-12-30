//! E2E tests for `arandu test --pbt` deterministic property-based testing
//! and shrinking (Wave 3 Slice D4).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::fs;
use std::path::Path;

fn write_project(dir: &Path, name: &str, main_src: &str) {
    let src_dir = dir.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        dir.join("arandu.toml"),
        format!(
            r#"schema = 1

[package]
name = "{name}"
version = "0.1.0"
edition = "2026"

[targets.bin]
name = "{name}"
root = "src/main.aru"
"#
        ),
    )
    .unwrap();
    fs::write(src_dir.join("main.aru"), main_src).unwrap();
}

#[test]
fn pbt_passes_valid_contract_function() {
    let dir = common::temp_dir("arandu-pbt-valid").unwrap();
    write_project(
        &dir,
        "pbt_valid",
        r#"
func absVal(x: int): int
    requires x >= -50 && x <= 50
    ensures result >= 0
{
    if x < 0 {
        return 0 - x
    }
    return x
}

func main(): int {
    return absVal(0)
}
"#,
    );
    let out = common::cli_command()
        .args(["test", "--pbt", "--pbt-cases", "24", "--seed", "7"])
        .arg(&dir)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "valid PBT failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("pbt PASS absVal"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pbt_shrinks_buggy_ensures_deterministically_with_same_seed() {
    let dir = common::temp_dir("arandu-pbt-shrink").unwrap();
    write_project(
        &dir,
        "pbt_shrink",
        r#"
func bad(x: int): int
    requires x >= 0
    ensures result < 10
{
    return x
}

func main(): int {
    return bad(0)
}
"#,
    );
    let run1 = common::cli_command()
        .args(["test", "--pbt", "--pbt-cases", "48", "--seed", "42"])
        .arg(&dir)
        .output()
        .unwrap();
    let run2 = common::cli_command()
        .args(["test", "--pbt", "--pbt-cases", "48", "--seed", "42"])
        .arg(&dir)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);

    assert!(!run1.status.success(), "buggy ensures must fail --pbt");
    assert!(!run2.status.success(), "buggy ensures must fail --pbt");
    let err1 = String::from_utf8_lossy(&run1.stderr);
    let err2 = String::from_utf8_lossy(&run2.stderr);
    assert_eq!(err1, err2, "same seed must produce identical shrink report");
    assert!(
        err1.contains("minimal counterexample: bad(10)"),
        "expected minimal counterexample bad(10), got:\n{err1}"
    );
}

#[test]
fn pbt_respects_ranged_type_alias_constraints() {
    let dir = common::temp_dir("arandu-pbt-range").unwrap();
    write_project(
        &dir,
        "pbt_range",
        r#"
type Percent = u8 in 0..=100

func checkPct(p: Percent): int
    ensures result >= 0 && result <= 100
{
    return p as int
}

func main(): int {
    return checkPct(50 as Percent)
}
"#,
    );
    let out = common::cli_command()
        .args(["test", "--pbt", "--pbt-cases", "32", "--seed", "19"])
        .arg(&dir)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "ranged type alias PBT failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("pbt PASS checkPct"),
        "stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );
}
