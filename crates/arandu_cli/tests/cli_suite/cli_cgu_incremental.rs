//! Integration tests for Phase 1: Partitioned Codegen in Cranelift (CGUs) & Machine Code Caching.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common;

fn run_cli_in(dir: &Path, args: &[&str]) -> std::process::Output {
    common::cli_command()
        .args(args)
        .current_dir(dir)
        .output()
        .expect("cli should run")
}

fn files_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_file()
                && matches!(
                    path.extension().and_then(|value| value.to_str()),
                    Some("o" | "obj")
                )
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[test]
fn long_generic_cgu_paths_link_execute_and_relink_outside_checkout() {
    let tmp = common::temp_dir("arandu_cgu_long_path").unwrap();
    // Keep the directory itself below MAX_PATH while making the absolute
    // monomorphized object path exceed it. Spaces also exercise MSVC quoting.
    let parent = tmp.join(format!("project with spaces {}", "x".repeat(48)));
    fs::create_dir(&parent).unwrap();
    let project = parent.join("long_cgu");
    let init = run_cli_in(&parent, &["new", "long_cgu", "--bin", "--vcs=none"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let function = format!("choose_{}", "typed_comptime_argument_".repeat(4));
    let source = format!(
        "func {function}<comptime Enabled: bool, comptime Adjustment: i64>(): int {{\n\
         comptime if Enabled {{ return Adjustment as int }} else {{ return 0 }}\n}}\n\
         func main(): int {{ return {function}<comptime (true), comptime (42)>() }}\n"
    );
    fs::write(project.join("src/main.aru"), &source).unwrap();
    let build = || {
        let mut command = common::cli_command();
        // The Windows test must exercise vswhere + link.exe discovery, even
        // when the developer/runner selected a different linker for Cargo.
        command.env_remove("ARANDU_LINKER");
        command
            .args(["build", "-v"])
            .current_dir(&project)
            .output()
            .unwrap()
    };
    let cold = build();
    assert!(
        cold.status.success(),
        "{}",
        String::from_utf8_lossy(&cold.stderr)
    );
    let states = files_named(&project.join("target/dev"), "build-state.json");
    assert_eq!(states.len(), 1);
    let state: serde_json::Value = serde_json::from_slice(&fs::read(&states[0]).unwrap()).unwrap();
    #[cfg(windows)]
    assert_eq!(
        state["linker"], "system",
        "must use native MSVC, not rustc fallback"
    );
    let objects = files_in_dir(&states[0].parent().unwrap().join("incremental/cgu"));
    assert!(
        objects
            .iter()
            .any(|path| path.to_string_lossy().encode_utf16().count() > 260),
        "fixture must exercise an absolute object path longer than MAX_PATH: {objects:?}"
    );
    let executable = states[0]
        .parent()
        .unwrap()
        .join(state["artifact"].as_str().unwrap());
    assert_eq!(Command::new(&executable).status().unwrap().code(), Some(42));
    let cached = build();
    assert!(
        cached.status.success(),
        "{}",
        String::from_utf8_lossy(&cached.stderr)
    );
    assert!(String::from_utf8_lossy(&cached.stdout).contains("incremental: up-to-date"));
    fs::write(
        project.join("src/main.aru"),
        source.replace("comptime (42)", "comptime (43)"),
    )
    .unwrap();
    let changed = build();
    assert!(
        changed.status.success(),
        "{}",
        String::from_utf8_lossy(&changed.stderr)
    );
    let changed_state: serde_json::Value =
        serde_json::from_slice(&fs::read(&states[0]).unwrap()).unwrap();
    let changed_executable = states[0]
        .parent()
        .unwrap()
        .join(changed_state["artifact"].as_str().unwrap());
    assert_eq!(
        Command::new(changed_executable).status().unwrap().code(),
        Some(43)
    );
    let _ = fs::remove_dir_all(tmp);
}

#[test]
fn corrupted_cgu_object_is_recompiled_instead_of_reused() {
    let tmp = common::temp_dir("arandu_cgu_corruption_test").unwrap();
    let project = tmp.join("cgu_corruption");
    let init = run_cli_in(&tmp, &["new", "cgu_corruption", "--bin", "--vcs=none"]);
    assert!(init.status.success());

    let source = project.join("src/main.aru");
    fs::write(&source, "func main(): int { return 1 }\n").unwrap();
    let cold = run_cli_in(&project, &["build", "-v"]);
    assert!(cold.status.success());
    let state = files_named(&project.join("target/dev"), "build-state.json");
    let cgu_dir = state[0].parent().unwrap().join("incremental/cgu");
    let object = files_in_dir(&cgu_dir).pop().expect("one CGU object");
    let mut corrupted = fs::read(&object).unwrap();
    corrupted[0] ^= 0xff;
    fs::write(&object, corrupted).unwrap();

    fs::write(&source, "func main(): int { return 2 }\n").unwrap();
    let rebuilt = run_cli_in(&project, &["build", "-v"]);
    assert!(
        rebuilt.status.success(),
        "rebuild failed: {}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rebuilt.stderr).contains("[cgu] 1 units: 0 cached, 1 recompiled")
    );

    let _ = fs::remove_dir_all(tmp);
}

#[test]
fn new_generic_instance_reuses_unrelated_cgus_and_matches_a_clean_build() {
    let tmp = common::temp_dir("arandu_cgu_instance_cutoff").unwrap();
    let project = tmp.join("instance_cutoff");
    assert!(
        run_cli_in(&tmp, &["new", "instance_cutoff", "--bin", "--vcs=none"])
            .status
            .success()
    );
    let source = project.join("src/main.aru");
    let original = "func identity<T>(x: T): T { return x }\nfunc untouched(): int { return identity<int>(42) }\nfunc changed(): int { return 0 }\nfunc main(): int { return untouched() + changed() }\n";
    fs::write(&source, original).unwrap();
    let cold = run_cli_in(&project, &["build", "-v"]);
    assert!(
        cold.status.success(),
        "{}",
        String::from_utf8_lossy(&cold.stderr)
    );
    let edited = original.replace(
        "return 0",
        "let flag = identity<bool>(true); if flag { return 1 }; return 0",
    );
    fs::write(&source, &edited).unwrap();
    let incremental = run_cli_in(&project, &["build", "-v"]);
    assert!(
        incremental.status.success(),
        "{}",
        String::from_utf8_lossy(&incremental.stderr)
    );
    assert!(
        String::from_utf8_lossy(&incremental.stderr)
            .contains("[cgu] 5 units: 3 cached, 2 recompiled"),
        "{}",
        String::from_utf8_lossy(&incremental.stderr)
    );
    let state_path = files_named(&project.join("target/dev"), "build-state.json")
        .pop()
        .expect("build state");
    let state: serde_json::Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    let binary = state_path
        .parent()
        .unwrap()
        .join(state["artifact"].as_str().unwrap());
    assert_eq!(Command::new(&binary).status().unwrap().code(), Some(43));
    let cached = files_in_dir(&state_path.parent().unwrap().join("incremental/cgu"))
        .into_iter()
        .map(|path| {
            (
                path.file_name().unwrap().to_owned(),
                fs::read(&path).unwrap(),
            )
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let clean = tmp.join("clean_instance_cutoff");
    assert!(
        run_cli_in(
            &tmp,
            &["new", "clean_instance_cutoff", "--bin", "--vcs=none"]
        )
        .status
        .success()
    );
    fs::write(clean.join("src/main.aru"), edited).unwrap();
    let built = run_cli_in(&clean, &["build", "-v"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let clean_state_path = files_named(&clean.join("target/dev"), "build-state.json")
        .pop()
        .expect("clean state");
    let clean_state: serde_json::Value =
        serde_json::from_slice(&fs::read(&clean_state_path).unwrap()).unwrap();
    let clean_binary = clean_state_path
        .parent()
        .unwrap()
        .join(clean_state["artifact"].as_str().unwrap());
    assert_eq!(
        Command::new(clean_binary).status().unwrap().code(),
        Some(43)
    );
    for object in files_in_dir(&clean_state_path.parent().unwrap().join("incremental/cgu")) {
        assert_eq!(
            cached.get(object.file_name().unwrap()),
            Some(&fs::read(&object).unwrap()),
            "incremental and clean objects must match byte for byte"
        );
    }
    let _ = fs::remove_dir_all(tmp);
}

#[test]
fn partitioned_cgu_compiles_caches_and_links_multicgu_project() {
    let tmp = common::temp_dir("arandu_cgu_test").unwrap();
    let project = tmp.join("cgu_app");

    // 1. Create a new package
    let init = run_cli_in(&tmp, &["new", "cgu_app", "--bin", "--vcs=none"]);
    assert!(
        init.status.success(),
        "new failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // 2. Write multi-function source
    let src_v1 = r#"module cgu_app

func helper(): int {
    return 10;
}

func calculate(): int {
    return helper() + 32;
}

func main(): int {
    return calculate();
}
"#;
    fs::write(project.join("src/main.aru"), src_v1).unwrap();

    // 3. Cold build
    let build1 = run_cli_in(&project, &["build", "-v"]);
    assert!(
        build1.status.success(),
        "build 1 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&build1.stdout),
        String::from_utf8_lossy(&build1.stderr)
    );
    let stderr1 = String::from_utf8_lossy(&build1.stderr);
    assert!(
        stderr1.contains("[cgu] 3 units: 0 cached, 3 recompiled"),
        "expected all 3 CGUs to be compiled cold, got: {stderr1}"
    );

    // 4. Verify executable runs and returns 42
    let build_states = files_named(&project.join("target/dev"), "build-state.json");
    assert_eq!(build_states.len(), 1);
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&build_states[0]).unwrap()).unwrap();
    let bin_path = build_states[0]
        .parent()
        .unwrap()
        .join(state["artifact"].as_str().unwrap());
    assert!(bin_path.is_file());
    let run1 = Command::new(&bin_path).output().unwrap();
    assert_eq!(run1.status.code(), Some(42));

    // Verify incremental CGU cache directory exists with 3 objects
    let cgu_dir = build_states[0].parent().unwrap().join("incremental/cgu");
    assert!(cgu_dir.is_dir());
    let cgus1 = files_in_dir(&cgu_dir);
    assert_eq!(
        cgus1.len(),
        3,
        "expected exactly 3 CGU files for 3 functions"
    );
    assert!(
        cgus1
            .iter()
            .any(|p| p.file_name().unwrap().to_string_lossy().contains("main"))
    );
    assert!(
        cgus1
            .iter()
            .any(|p| p.file_name().unwrap().to_string_lossy().contains("helper"))
    );
    assert!(cgus1.iter().any(|p| {
        p.file_name()
            .unwrap()
            .to_string_lossy()
            .contains("calculate")
    }));

    // 5. Build without changes -> Phase 0 early cutoff
    let build2 = run_cli_in(&project, &["build"]);
    assert!(build2.status.success());
    assert!(String::from_utf8_lossy(&build2.stdout).contains("incremental: up-to-date"));

    // 6. Modify ONLY `calculate()` function body.
    // Notice `helper()` and `main()` are NOT changed!
    let src_v2 = r#"module cgu_app

func helper(): int {
    return 10;
}

func calculate(): int {
    return helper() + 90;
}

func main(): int {
    return calculate();
}
"#;
    fs::write(project.join("src/main.aru"), src_v2).unwrap();

    // 7. Incremental rebuild
    let build3 = run_cli_in(&project, &["build", "-v"]);
    assert!(
        build3.status.success(),
        "build 3 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&build3.stdout),
        String::from_utf8_lossy(&build3.stderr)
    );
    let stderr3 = String::from_utf8_lossy(&build3.stderr);
    assert!(
        stderr3.contains("[cgu] 3 units: 2 cached, 1 recompiled"),
        "expected 2 CGUs cached and 1 recompiled, got: {stderr3}"
    );

    // 8. Run updated binary -> should now return 10 + 90 = 100
    let state3: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&build_states[0]).unwrap()).unwrap();
    let bin_path3 = build_states[0]
        .parent()
        .unwrap()
        .join(state3["artifact"].as_str().unwrap());
    let run3 = Command::new(&bin_path3).output().unwrap();
    assert_eq!(run3.status.code(), Some(100));

    // CGU directory should now have 4 CGU files:
    // (main, helper, calculate_v1, calculate_v2)
    let cgus3 = files_in_dir(&cgu_dir);
    assert_eq!(cgus3.len(), 4, "expected 4 CGU files in cache");

    // 9. A newly discovered but unreachable module changes the input closure,
    // yet leaves every emitted CGU unchanged. The verified executable should
    // be reused without invoking the linker again.
    fs::write(
        project.join("src/unused.aru"),
        "public func unused(): int { return 7; }\n",
    )
    .unwrap();
    let previous_artifact = state3["artifact"].as_str().unwrap().to_owned();
    let previous_digest = state3["artifact_digest"].as_str().unwrap().to_owned();
    let build4 = run_cli_in(&project, &["build", "-v"]);
    assert!(
        build4.status.success(),
        "build 4 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&build4.stdout),
        String::from_utf8_lossy(&build4.stderr)
    );
    let stderr4 = String::from_utf8_lossy(&build4.stderr);
    assert!(stderr4.contains("[cgu] 3 units: 3 cached, 0 recompiled"));
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    ))]
    {
        assert!(stderr4.contains("[incremental-artifact] all CGUs are verified cache hits"));
        assert!(String::from_utf8_lossy(&build4.stdout).contains("backend=incremental-reuse"));
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    assert!(String::from_utf8_lossy(&build4.stdout).contains("backend=cranelift-dev"));

    let state4: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&build_states[0]).unwrap()).unwrap();
    assert_eq!(
        state4["artifact"].as_str(),
        Some(previous_artifact.as_str())
    );
    assert_eq!(
        state4["artifact_digest"].as_str(),
        Some(previous_digest.as_str())
    );
    assert_eq!(Command::new(&bin_path3).status().unwrap().code(), Some(100));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn removing_a_cached_cgu_forces_relink_instead_of_reusing_stale_executable() {
    let tmp = common::temp_dir("arandu_cgu_removal_test").unwrap();
    let project = tmp.join("cgu_removal");
    assert!(
        run_cli_in(&tmp, &["new", "cgu_removal", "--bin", "--vcs=none"])
            .status
            .success()
    );
    let source = project.join("src/main.aru");
    fs::write(
        &source,
        "func main(): int { return 1; }\nfunc unused(): int { return 9; }\n",
    )
    .unwrap();
    assert!(run_cli_in(&project, &["build", "-v"]).status.success());

    fs::write(&source, "func main(): int { return 1; }\n").unwrap();
    let rebuilt = run_cli_in(&project, &["build", "-v"]);
    assert!(
        rebuilt.status.success(),
        "relink after CGU removal failed: {}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rebuilt.stderr).contains("[cgu] 1 units: 1 cached, 0 recompiled")
    );
    assert!(String::from_utf8_lossy(&rebuilt.stdout).contains("backend=cranelift-dev"));

    let state_path = files_named(&project.join("target/dev"), "build-state.json")[0].clone();
    let state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    let executable = state_path
        .parent()
        .unwrap()
        .join(state["artifact"].as_str().unwrap());
    assert_eq!(Command::new(executable).status().unwrap().code(), Some(1));

    let _ = fs::remove_dir_all(tmp);
}

#[test]
fn cas_clean_build_reuses_cgu() {
    let tmp = common::temp_dir("arandu_cas_clean_reuse").unwrap();
    let project = tmp.join("cas_app");
    let cas_dir = tmp.join("global_cache");
    fs::create_dir_all(&cas_dir).unwrap();
    assert!(
        run_cli_in(&tmp, &["new", "cas_app", "--bin", "--vcs=none"])
            .status
            .success()
    );
    fs::write(
        project.join("src/main.aru"),
        "func helper(): int { return 40 }\nfunc main(): int { return helper() + 2 }\n",
    )
    .unwrap();
    let cache_flag = format!("--cache-dir={}", cas_dir.display());

    let cold = common::cli_command()
        .env("ARANDU_CAS", "1")
        .args(["build", "-v", &cache_flag])
        .current_dir(&project)
        .output()
        .expect("cold build");
    assert!(
        cold.status.success(),
        "cold build failed: {}",
        String::from_utf8_lossy(&cold.stderr)
    );

    fs::remove_dir_all(project.join("target")).expect("clean target");

    let warm = common::cli_command()
        .env("ARANDU_CAS", "1")
        .args(["build", "-v", &cache_flag])
        .current_dir(&project)
        .output()
        .expect("warm CAS build");
    assert!(
        warm.status.success(),
        "warm CAS build failed: {}",
        String::from_utf8_lossy(&warm.stderr)
    );
    let warm_stderr = String::from_utf8_lossy(&warm.stderr);
    assert!(
        warm_stderr.contains("0 recompiled"),
        "expected CAS hit with 0 recompiled, got: {warm_stderr}"
    );

    let inspect = common::cli_command()
        .args(["cache", "cas-inspect", &cache_flag])
        .current_dir(&project)
        .output()
        .expect("cas-inspect");
    assert!(
        inspect.status.success(),
        "cas-inspect failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspect_stdout = String::from_utf8_lossy(&inspect.stdout);
    let entries: usize = inspect_stdout
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("entries="))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    assert!(
        entries >= 1,
        "expected entries >= 1 in cas-inspect output: {inspect_stdout}"
    );
    assert!(
        inspect_stdout.contains("invalid=0"),
        "expected invalid=0 in cas-inspect output: {inspect_stdout}"
    );

    let _ = fs::remove_dir_all(tmp);
}

fn files_named(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                files.extend(files_named(&path, name));
            } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
                files.push(path);
            }
        }
    }
    files
}
