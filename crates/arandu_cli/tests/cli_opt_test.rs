#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_arandu_cli"))
        .args(args)
        .output()
        .expect("arandu_cli should execute")
}

#[test]
fn opt_test_suite_passes_all_fixtures() {
    let dir = workspace_root().join("tests").join("opt");
    let out = cli(&["opt-test", dir.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("opt-test summary: 8 passed, 0 failed"),
        "{stdout}"
    );
}

#[test]
fn opt_test_reports_failure_on_violated_assertion() {
    let tmp = std::env::temp_dir().join(format!("arandu_opt_fail_{}.aru", std::process::id()));
    fs::write(
        &tmp,
        "// OPT-LEVEL: O2\n// OPT-FUNC: main\n// CALL-COUNT: 99\nfunc main(): int { return 1 }\n",
    )
    .unwrap();
    let out = cli(&["opt-test", tmp.to_str().unwrap()]);
    let _ = fs::remove_file(&tmp);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("CALL-COUNT mismatch"), "{stderr}");
}

#[test]
fn z_remarks_opt_prints_text_and_json_remarks() {
    let fixture = workspace_root()
        .join("tests")
        .join("opt")
        .join("inline_and_gvn.aru");
    let fixture_str = fixture.to_str().unwrap();

    let text_out = cli(&["amir", "--release", "-Zremarks=opt", fixture_str]);
    assert!(
        text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text_err = String::from_utf8_lossy(&text_out.stderr);
    assert!(text_err.contains("[remark:passed][inlining]"), "{text_err}");
    assert!(text_err.contains("[remark:passed][gvn]"), "{text_err}");

    let json_out = cli(&[
        "amir",
        "--release",
        "-Zremarks=all",
        "-Zremarks-format=json",
        fixture_str,
    ]);
    assert!(
        json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json_err = String::from_utf8_lossy(&json_out.stderr);
    assert!(json_err.contains("\"pass\":\"inlining\""), "{json_err}");
    assert!(json_err.contains("\"kind\":\"analysis\""), "{json_err}");
    assert!(json_err.contains("\"analysis_hits\":"), "{json_err}");
}
