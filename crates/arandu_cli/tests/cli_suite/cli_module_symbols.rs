//! SYM.1: equal function names in package modules without a `module`
//! declaration are distinct symbols on the native AOT and JIT paths.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common;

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

#[test]
fn same_named_functions_in_undeclared_modules_link_and_run() {
    let tmp = common::temp_dir("arandu_module_symbols").unwrap();
    let init = common::cli_command()
        .args(["new", "app", "--bin", "--vcs=none"])
        .current_dir(&tmp)
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let project = tmp.join("app");
    fs::write(
        project.join("src/main.aru"),
        "import app.left as left\nimport app.right as right\n\nfunc helper(value: int): int {\n    return value + 100\n}\n\nfunc main(): int {\n    return left.api(1) + right.api(2) + helper(0)\n}\n",
    )
    .unwrap();
    // Different signatures under one name used to fail Cranelift with
    // `IncompatibleSignature`; equal ones failed the link with duplicates.
    fs::write(
        project.join("src/left.aru"),
        "func helper(value: int): int {\n    return value + 10\n}\n\npublic func api(value: int): int {\n    return helper(value)\n}\n",
    )
    .unwrap();
    fs::write(
        project.join("src/right.aru"),
        "func helper(value: int, scale: int): int {\n    return value * scale\n}\n\npublic func api(value: int): int {\n    return helper(value, 3)\n}\n",
    )
    .unwrap();

    let build = common::cli_command()
        .args(["build"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let states = files_named(&project.join("target/dev"), "build-state.json");
    assert_eq!(states.len(), 1);
    let state: serde_json::Value = serde_json::from_slice(&fs::read(&states[0]).unwrap()).unwrap();
    let executable = states[0]
        .parent()
        .unwrap()
        .join(state["artifact"].as_str().unwrap());
    assert_eq!(
        Command::new(&executable).status().unwrap().code(),
        Some(117)
    );

    let run = common::cli_command()
        .args(["run"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert_eq!(
        run.status.code(),
        Some(117),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn submodule_parse_error_surfaces_before_cascading_m002() {
    let tmp = common::temp_dir("arandu_submodule_parse_diag").unwrap();
    let init = common::cli_command()
        .args(["new", "app", "--bin", "--vcs=none"])
        .current_dir(&tmp)
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    let project = tmp.join("app");
    fs::write(
        project.join("src/main.aru"),
        "import self.sub as sub\n\nfunc main(): int {\n    return sub.answer()\n}\n",
    )
    .unwrap();
    fs::write(
        project.join("src/sub.aru"),
        "public func answer(): int {\n    let broken = \n    return 42\n}\n",
    )
    .unwrap();

    for subcmd in ["check", "build"] {
        let out = common::cli_command()
            .args([subcmd, project.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "`arandu {subcmd}` unexpectedly succeeded"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("P001") || stderr.contains("P005"),
            "expected submodule parse error code (P001/P005) in `arandu {subcmd}` stderr, got:\n{stderr}"
        );
        assert!(
            stderr.contains("sub.aru"),
            "expected `sub.aru` path in `arandu {subcmd}` stderr, got:\n{stderr}"
        );
    }
}

#[test]
fn package_amir_and_emit_llvm_resolve_self_submodules() {
    let tmp = common::temp_dir("arandu_pkg_inspect").unwrap();
    let init = common::cli_command()
        .args(["new", "app", "--bin", "--vcs=none"])
        .current_dir(&tmp)
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    let project = tmp.join("app");
    fs::write(
        project.join("src/main.aru"),
        "import self.helper as helper\n\nfunc main(): int {\n    return helper.compute(20)\n}\n",
    )
    .unwrap();
    fs::write(
        project.join("src/helper.aru"),
        "public func compute(x: int): int {\n    return x * 2 + 2\n}\n",
    )
    .unwrap();

    let amir_out = common::cli_command()
        .args(["amir", project.to_str().unwrap(), "--release"])
        .output()
        .unwrap();
    assert!(
        amir_out.status.success(),
        "arandu amir <pkg> failed:\n{}",
        String::from_utf8_lossy(&amir_out.stderr)
    );
    let amir_stdout = String::from_utf8_lossy(&amir_out.stdout);
    assert!(
        amir_stdout.contains("--- AMIR for") && amir_stdout.contains("compute"),
        "unexpected `arandu amir <pkg>` output:\n{amir_stdout}"
    );

    let llvm_out = common::cli_command()
        .args(["emit-llvm", project.to_str().unwrap(), "--release"])
        .output()
        .unwrap();
    assert!(
        llvm_out.status.success(),
        "arandu emit-llvm <pkg> failed:\n{}",
        String::from_utf8_lossy(&llvm_out.stderr)
    );
    let llvm_stdout = String::from_utf8_lossy(&llvm_out.stdout);
    assert!(
        llvm_stdout.contains("define ") && llvm_stdout.contains("main"),
        "unexpected `arandu emit-llvm <pkg>` output:\n{llvm_stdout}"
    );
}
