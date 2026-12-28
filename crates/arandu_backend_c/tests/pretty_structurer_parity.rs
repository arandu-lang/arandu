#![cfg(target_pointer_width = "64")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use arandu_backend_c::{CStyle, emit_c_with_style};
use arandu_middle::layout::DataLayout;
use arandu_resolve::resolve_for_test;
use arandu_semantics::{lower_to_amir_with_interfaces, lower_to_hir};
use arandu_typeck::type_check;

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

fn temp_path(ext: &str) -> std::path::PathBuf {
    let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("arandu-c-pretty-{}-{id}.{ext}", std::process::id()))
}

fn emit_both(src: &str) -> (String, String) {
    let program = arandu_parser::parse(src).expect("parse failed");
    let mut resolution = resolve_for_test(0, &program);
    std::sync::Arc::make_mut(&mut resolution.symbols).trusted_stdlib = true;
    let mut tc = type_check(
        resolution,
        &program,
        arandu_typeck::type_checker::TargetInfo { pointer_width: 64 },
    );
    assert!(
        tc.diagnostics.is_empty(),
        "type check failed: {:?}",
        tc.diagnostics
    );
    let hir = lower_to_hir(&mut tc, &program).expect("HIR lowering failed");
    let (amir, _) = lower_to_amir_with_interfaces(&mut tc, &hir, 8).expect("AMIR lowering failed");

    let flat = emit_c_with_style(
        &amir,
        &tc.symbols,
        &*tc.type_info,
        DataLayout::host(),
        CStyle::Flat,
    )
    .expect("Flat C emission failed");
    let pretty = emit_c_with_style(
        &amir,
        &tc.symbols,
        &*tc.type_info,
        DataLayout::host(),
        CStyle::Pretty,
    )
    .expect("Pretty C emission failed");
    (flat, pretty)
}

fn compile_and_run_c(c_src: &str) -> Option<i32> {
    let cc = ["cc", "clang", "gcc"]
        .into_iter()
        .find(|cand| Command::new(cand).arg("--version").output().is_ok())?;
    let c_path = temp_path("c");
    let bin_path = temp_path("out");
    fs::write(&c_path, c_src).expect("write C source");
    let comp = Command::new(cc)
        .args(["-O2", "-fwrapv", "-w"])
        .arg(&c_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("invoke C compiler");
    let _ = fs::remove_file(&c_path);
    assert!(
        comp.status.success(),
        "C compilation failed:\n{}\nSource:\n{c_src}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let status = Command::new(&bin_path).status().expect("execute C binary");
    let _ = fs::remove_file(&bin_path);
    Some(status.code().expect("terminated by signal"))
}

#[test]
fn pretty_c_structures_branches_loops_switch_and_preserves_exit_parity() {
    let src = r#"
struct Counter {
    val: int,
    step: int,
}

func classify(n: int): int {
    return match n {
        0 => 10,
        1 => 20,
        _ => 30,
    }
}

func main(): int {
    let mut counter = Counter { val: 0, step: 2 }
    let mut i: int = 0
    while i < 8 {
        i = i + 1
        if i == 3 {
            continue
        }
        if i == 7 {
            break
        }
        if i % 2 == 0 {
            counter.val = counter.val + counter.step + classify(0)
        } else {
            counter.val = counter.val + classify(1)
        }
    }
    return counter.val % 100
}
"#;
    let (flat, pretty) = emit_both(src);
    assert!(
        pretty.contains("while (1) {"),
        "expected structured loop:\n{pretty}"
    );
    assert!(
        pretty.contains("if ("),
        "expected structured branch:\n{pretty}"
    );
    assert!(
        pretty.contains("switch ("),
        "expected structured switch:\n{pretty}"
    );
    assert!(
        pretty.contains("Counter counter;") || pretty.contains("counter"),
        "expected source local name `counter` in pretty C:\n{pretty}"
    );
    assert!(
        !pretty.contains("goto bb"),
        "expected zero `goto bb` on reducible structured program:\n{pretty}"
    );

    if let (Some(flat_exit), Some(pretty_exit)) =
        (compile_and_run_c(&flat), compile_and_run_c(&pretty))
    {
        assert_eq!(pretty_exit, flat_exit);
        assert_eq!(pretty_exit, 76);
    }
}

#[test]
fn pretty_c_handles_nested_loops_and_switch_inside_loop_with_break() {
    let src = r#"
func main(): int {
    let mut acc: int = 0
    let mut outer: int = 0
    while outer < 4 {
        let mut inner: int = 0
        while inner < 5 {
            inner = inner + 1
            match inner {
                2 => {
                    continue
                }
                4 => {
                    break
                }
                _ => {
                    acc = acc + outer + inner
                }
            }
        }
        outer = outer + 1
    }
    return acc
}
"#;
    let (flat, pretty) = emit_both(src);
    assert!(pretty.contains("while (1) {"), "{pretty}");
    if let (Some(flat_exit), Some(pretty_exit)) =
        (compile_and_run_c(&flat), compile_and_run_c(&pretty))
    {
        assert_eq!(pretty_exit, flat_exit);
    }
}
