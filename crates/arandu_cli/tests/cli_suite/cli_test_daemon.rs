//! Integration tests for Wave 12B parallel CoW test execution (`--jobs`) and
//! the warm single-threaded test daemon (`__test-daemon`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::common;

const LIB_MANIFEST: &str = "schema = 1\n\n[package]\nname = \"tdpkg\"\nversion = \"0.0.1\"\nedition = \"2026\"\n\n[targets.lib]\nname = \"tdpkg\"\nroot = \"src/lib.aru\"\n";

struct TestDaemonProject {
    root: PathBuf,
    runtime: PathBuf,
}

impl TestDaemonProject {
    fn new(label: &str, lib_src: &str, test_src: &str) -> Self {
        let tmp = common::temp_dir(&format!("arandu_test_daemon_{label}")).unwrap();
        let root = tmp.join("tdpkg");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("arandu.toml"), LIB_MANIFEST).unwrap();
        fs::write(root.join("src/lib.aru"), lib_src).unwrap();
        fs::write(root.join("tests/suite_test.aru"), test_src).unwrap();
        let runtime = tmp.join("run");
        fs::create_dir_all(&runtime).unwrap();
        #[cfg(unix)]
        fs::set_permissions(
            &runtime,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        Self { root, runtime }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = common::cli_command();
        command
            .args(args)
            .current_dir(&self.root)
            .env("ARANDU_DAEMON", "1")
            .env("ARANDU_DAEMON_IDLE_SECS", "60")
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env_remove("CI");
        command
    }

    fn write_lib(&self, src: &str) {
        fs::write(self.root.join("src/lib.aru"), src).unwrap();
    }

    fn write_test(&self, src: &str) {
        fs::write(self.root.join("tests/suite_test.aru"), src).unwrap();
    }

    #[cfg(unix)]
    fn test_daemon_running(&self) -> bool {
        let check = |path: &std::path::Path| -> Option<bool> {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .ok()
                .map(|file| file.try_lock().is_err())
        };
        let lock = self.root.join(".arandu").join("test-daemon.lock");
        if let Some(running) = check(&lock) {
            return running;
        }
        if let Ok(canon) = self.root.canonicalize()
            && let Some(running) = check(&canon.join(".arandu").join("test-daemon.lock"))
        {
            return running;
        }
        false
    }

    #[cfg(unix)]
    fn stop(&self) {
        let _ = self.command(&["__daemon-stop"]).output();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.test_daemon_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !self.test_daemon_running(),
            "the test daemon stops when asked"
        );
    }
}

impl Drop for TestDaemonProject {
    fn drop(&mut self) {
        let _ = self.command(&["__daemon-stop"]).output();
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn parallel_jobs_isolate_timeout_and_sort_events() {
    let lib = "public func id(x: int): int { return x }\n";
    let test_src = "\
import tdpkg.lib as lib
import std.testing as testing

@Test
func alpha_pass(): void {
    testing.expect(lib.id(1) == 1, \"alpha\")
}

@Test
func beta_timeout(): void {
    while true {}
}

@Test
func delta_pass(): void {
    testing.expect(lib.id(2) == 2, \"delta\")
}

@Test
func gamma_pass(): void {
    testing.expect(lib.id(3) == 3, \"gamma\")
}
";
    let proj = TestDaemonProject::new("parallel_timeout", lib, test_src);
    // Without fork(), each parallel worker cold-compiles the package and
    // std.testing inside the per-case timeout window.
    let (timeout_arg, max_elapsed) = if cfg!(unix) {
        ("1", Duration::from_secs(8))
    } else {
        ("5", Duration::from_secs(15))
    };
    let started = Instant::now();
    let out = proj
        .command(&[
            "test",
            "--no-daemon",
            "--jobs",
            "4",
            "--timeout",
            timeout_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run parallel tests");
    let elapsed = started.elapsed();
    assert!(!out.status.success(), "timed out case must fail suite");
    assert!(
        elapsed < max_elapsed,
        "expected isolated {timeout_arg}s timeout to finish quickly, took {elapsed:?}"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid json test report");
    let cases = report["cases"].as_array().expect("cases array");
    assert_eq!(cases.len(), 4);
    let ids: Vec<&str> = cases.iter().map(|c| c["id"].as_str().unwrap()).collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted, "json report cases must be sorted by id");

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let status = case["status"].as_str().unwrap();
        if id.ends_with("beta_timeout") {
            assert_ne!(status, "passed", "beta_timeout must not pass");
        } else {
            assert_eq!(status, "passed", "sibling case {id} should pass");
        }
    }
}

#[cfg(unix)]
#[test]
fn warm_test_daemon_serves_and_invalidates_on_src_and_test_edits() {
    let lib_v1 = "public func add_one(x: int): int { return x + 1 }\n";
    let test_pass = "\
import tdpkg.lib as lib
import std.testing as testing

@Test
func check_add_one(): void {
    testing.expect(lib.add_one(41) == 42, \"41 + 1 == 42\")
}
";
    let test_fail = "\
import tdpkg.lib as lib
import std.testing as testing

@Test
func check_add_one(): void {
    testing.expect(lib.add_one(41) == 99, \"intentional failure\")
}
";
    let lib_v2 = "public func add_one(x: int): int { return x + 10 }\n";

    let proj = TestDaemonProject::new("warm_test_daemon", lib_v1, test_pass);

    // 1. Cold run starts the warm test daemon.
    let first = proj
        .command(&["test", "--jobs", "2", "-v", "--format", "json"])
        .output()
        .expect("first daemon test");
    assert_success(&first);
    assert!(
        String::from_utf8_lossy(&first.stderr).contains("[daemon] tested by the warm test daemon"),
        "stderr={}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        proj.test_daemon_running(),
        "test daemon lock must be held after first run"
    );

    // 2. Warm second run (enforced via ARANDU_DAEMON=require) reuses the daemon.
    let second = proj
        .command(&["test", "--jobs", "2", "-v", "--format", "json"])
        .env("ARANDU_DAEMON", "require")
        .output()
        .expect("warm daemon test");
    assert_success(&second);
    let report2: serde_json::Value = serde_json::from_slice(&second.stdout).expect("json report");
    assert_eq!(report2["summary"]["passed"], 1);

    // 3. Edit only the test file -> single test file recompile reflects failure.
    proj.write_test(test_fail);
    let third = proj
        .command(&["test", "--jobs", "2", "--format", "json"])
        .env("ARANDU_DAEMON", "require")
        .output()
        .expect("edited test run");
    assert!(!third.status.success(), "edited failing test must fail");
    let report3: serde_json::Value = serde_json::from_slice(&third.stdout).expect("json report");
    assert_eq!(report3["summary"]["failed"], 1);

    // 4. Restore passing test -> passes again.
    proj.write_test(test_pass);
    assert_success(
        &proj
            .command(&["test", "--jobs", "2", "--format", "json"])
            .env("ARANDU_DAEMON", "require")
            .output()
            .expect("restored test run"),
    );

    // 5. Edit `src/lib.aru` -> full compiled_cache invalidation reflects new library behavior.
    proj.write_lib(lib_v2);
    let fifth = proj
        .command(&["test", "--jobs", "2", "--format", "json"])
        .env("ARANDU_DAEMON", "require")
        .output()
        .expect("edited lib run");
    assert!(
        !fifth.status.success(),
        "edited library breaking assertion must fail"
    );

    proj.stop();
}
