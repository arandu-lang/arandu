//! End-to-end tests for `--machine` (`arandu.machine.v1`) unified JSON mode.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use crate::common;

#[test]
fn check_machine_emits_valid_json_for_ok_file() {
    let directory = common::temp_dir("arandu-machine-ok").expect("temporary directory");
    let file = directory.join("ok.aru");
    fs::write(&file, "func main(): int {\n    return 42\n}\n").unwrap();

    let output = common::cli_command()
        .args(["check", "--machine", file.to_str().unwrap()])
        .output()
        .expect("run cli");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected success: stdout={stdout} stderr={stderr}"
    );

    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid json stdout");
    assert_eq!(json["schema"], "arandu.machine.v1");
    assert_eq!(json["command"], "check");
    assert_eq!(json["status"], "ok");
    assert_eq!(json["exit_code"], 0);
    assert!(json["duration_ms"].is_u64());
    assert!(
        json["diagnostics"].as_array().is_some_and(Vec::is_empty),
        "expected empty diagnostics: {json}"
    );
    assert!(json["error"].is_null());
}

#[test]
fn check_machine_emits_structured_diagnostics_for_error_file() {
    let directory = common::temp_dir("arandu-machine-err").expect("temporary directory");
    let file = directory.join("err.aru");
    fs::write(
        &file,
        "@Effects(Pure)\nfunc bad(): int {\n    return todo\n}\n",
    )
    .unwrap();

    let output = common::cli_command()
        .args(["check", "--machine", file.to_str().unwrap()])
        .output()
        .expect("run cli");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "expected failure: {stdout}");

    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid json stdout");
    assert_eq!(json["schema"], "arandu.machine.v1");
    assert_eq!(json["command"], "check");
    assert_eq!(json["status"], "error");
    assert_eq!(json["exit_code"], 1);
    let diag = &json["diagnostics"][0];
    assert_eq!(diag["code"], "T102");
    assert!(diag["span"]["start"].is_u64());
    assert!(diag["span"]["end"].is_u64());
    assert!(
        diag["notes"]
            .as_array()
            .is_some_and(|notes| notes.iter().any(|n| n
                .as_str()
                .is_some_and(|s| s.contains("active effect constraints: @Effects(Pure)")))),
        "expected @Effects(Pure) note in machine diagnostic: {diag}"
    );
}
