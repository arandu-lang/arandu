//! Regression coverage for the ownership holes reported by the drop/borrow audit.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn temp_path(name: &str, ext: &str) -> std::path::PathBuf {
    let id = FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "arandu_ownership_{name}_{}_{id}.{ext}",
        std::process::id()
    ))
}

fn check(source: &str, name: &str) -> String {
    let file = temp_path(name, "aru");
    fs::write(&file, source).expect("write regression source");
    let output = Command::new(env!("CARGO_BIN_EXE_arandu_cli"))
        .args(["check", file.to_str().expect("UTF-8 temp path")])
        .output()
        .expect("run compiler");
    let _ = fs::remove_file(&file);
    assert!(
        !output.status.success(),
        "unsafe ownership pattern compiled"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn check_passes(source: &str, name: &str) {
    let file = temp_path(name, "aru");
    fs::write(&file, source).expect("write regression source");
    let output = Command::new(env!("CARGO_BIN_EXE_arandu_cli"))
        .args(["check", file.to_str().expect("UTF-8 temp path")])
        .output()
        .expect("run compiler");
    let _ = fs::remove_file(&file);
    assert!(
        output.status.success(),
        "expected ownership pattern to compile, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run(source: &str, name: &str) -> String {
    let file = temp_path(name, "aru");
    fs::write(&file, source).expect("write regression source");
    let output = Command::new(env!("CARGO_BIN_EXE_arandu_cli"))
        .args(["run", file.to_str().expect("UTF-8 temp path")])
        .output()
        .expect("run compiler");
    let _ = fs::remove_file(&file);
    assert!(
        output.status.success(),
        "expected program to execute without memory failure (status {}), stdout: {}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn emit_c(source: &str, name: &str) -> String {
    let file = temp_path(name, "aru");
    fs::write(&file, source).expect("write regression source");
    let output = Command::new(env!("CARGO_BIN_EXE_arandu_cli"))
        .args(["emit-c", file.to_str().expect("UTF-8 temp path")])
        .output()
        .expect("emit C");
    let _ = fs::remove_file(&file);
    assert!(
        output.status.success(),
        "C emission failed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn run_emitted_c_with_asan(c_source: &str, name: &str) {
    if !Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let c_file = temp_path(name, "c");
    let binary = temp_path(
        &format!("{name}_bin"),
        if cfg!(windows) { "exe" } else { "out" },
    );
    fs::write(&c_file, c_source).expect("write emitted C");
    let output = Command::new("clang")
        .args(["-fsanitize=address", "-fno-omit-frame-pointer"])
        .arg(&c_file)
        .arg("-o")
        .arg(&binary)
        .output()
        .expect("compile emitted C with AddressSanitizer");
    assert!(
        output.status.success(),
        "emitted C must compile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // LeakSanitizer is not available in the macOS AddressSanitizer runtime.
    // Keep ASan's UAF/double-free checks enabled there; Linux additionally
    // checks leaks, which is the platform supported by this test suite's LSan.
    let detect_leaks = if cfg!(target_os = "linux") {
        "detect_leaks=1"
    } else {
        "detect_leaks=0"
    };
    let mut command = Command::new(&binary);
    command.env("ASAN_OPTIONS", detect_leaks);
    if cfg!(windows) {
        add_clang_asan_runtime_to_path(&mut command);
    }
    let execution = command
        .output()
        .expect("run emitted C with AddressSanitizer");
    assert!(
        execution.status.success(),
        "emitted C must clean up all owned values (status {}), stdout: {}; stderr: {}",
        execution.status,
        String::from_utf8_lossy(&execution.stdout),
        String::from_utf8_lossy(&execution.stderr)
    );
    let _ = fs::remove_file(binary);
    let _ = fs::remove_file(c_file);
}

fn add_clang_asan_runtime_to_path(command: &mut Command) {
    // Clang's Windows ASan runtime DLL is under its resource directory, which
    // is not necessarily on PATH even when clang.exe itself is.
    let Ok(output) = Command::new("clang").arg("-print-resource-dir").output() else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let resource_dir = String::from_utf8_lossy(&output.stdout);
    let runtime_dir = std::path::PathBuf::from(resource_dir.trim())
        .join("lib")
        .join("windows");
    if !runtime_dir.is_dir() {
        return;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::split_paths(&path)
        .chain(std::iter::once(runtime_dir))
        .collect::<Vec<_>>();
    let Ok(path) = std::env::join_paths(path) else {
        return;
    };
    command.env("PATH", path);
}

#[test]
fn moving_owned_field_through_shared_reference_is_rejected() {
    let stderr = check(
        r#"
module tests.cli.ownership.borrowed_field
import std.alloc.string as strings
struct FileItem { path: strings.String }
func steal(item: ref FileItem): strings.String { return item.path }
func main(): int { return 0 }
"#,
        "borrowed_field",
    );
    assert!(stderr.contains("O002"), "expected O002, got: {stderr}");
}

#[test]
fn struct_pattern_cannot_bind_owned_field_from_shared_reference() {
    let stderr = check(
        r#"
module tests.cli.ownership.borrowed_pattern
import std.alloc.string as strings
struct FileItem { path: strings.String }
func steal(item: ref FileItem): strings.String {
    match item {
        FileItem { path } => { return path }
    }
}
func main(): int { return 0 }
"#,
        "borrowed_pattern",
    );
    assert!(stderr.contains("O002"), "expected O002, got: {stderr}");
}

#[test]
fn moving_owned_index_through_shared_reference_is_rejected() {
    let stderr = check(
        r#"
module tests.cli.ownership.borrowed_index
import std.alloc.string as strings
import std.alloc.vec as vec
struct Holder { items: vec.Vec<strings.String> }
func first(item: ref Holder): strings.String { return item.items[0] }
func main(): int { return 0 }
"#,
        "borrowed_index",
    );
    assert!(
        stderr.contains("O015") || stderr.contains("O002") || stderr.contains("T025"),
        "expected a move/Copy rejection, got: {stderr}"
    );
}

#[test]
fn string_view_keeps_its_owner_borrow_live() {
    let stderr = check(
        r#"
module tests.cli.ownership.string_view
import std.alloc.string as strings
import std.core.io as io
func main(): int {
    let mut owner = strings.String.from("before")
    let view: str = owner.asStr()
    owner.pushStr("-may-reallocate")
    io.println(view)
    return 0
}
"#,
        "string_view",
    );
    assert!(
        stderr.contains("O003"),
        "expected mutable-borrow conflict, got: {stderr}"
    );
}

#[test]
fn string_view_borrow_ends_after_its_last_use() {
    check_passes(
        r#"
module tests.cli.ownership.string_view_nll
import std.alloc.string as strings
import std.core.io as io
func main(): int {
    let mut owner = strings.String.from("before")
    let view: str = owner.asStr()
    io.println(view)
    owner.pushStr("-after-last-use")
    return 0
}
"#,
        "string_view_nll",
    );
}

#[test]
fn borrowed_value_cannot_satisfy_owned_function_parameter() {
    let stderr = check(
        r#"
module tests.cli.ownership.own_argument
import std.alloc.string as strings
struct Resource { value: strings.String }
func consume(resource: own Resource): int { return 1 }
func main(): int {
    let resource = Resource { value: strings.String.new() }
    return consume(&resource)
}
"#,
        "own_argument",
    );
    assert!(
        stderr.contains("T003"),
        "expected incompatible argument, got: {stderr}"
    );
}

#[test]
fn moved_noncopy_field_cannot_be_destroyed_again() {
    let stderr = check(
        r#"
module tests.cli.ownership.field_move
import std.alloc.string as strings
struct Pair { first: strings.String, second: strings.String }
func consume(s: strings.String): void {}
func main(): int {
    let mut pair = Pair { first: strings.String.new(), second: strings.String.new() }
    let moved = pair.first
    consume(moved)
    consume(pair.first)
    return 0
}

"#,
        "field_move",
    );
    assert!(
        stderr.contains("O001"),
        "expected use-after-move, got: {stderr}"
    );
}

#[test]
fn option_payload_pattern_drops_only_the_active_payload() {
    let stdout = run(
        r#"
module tests.cli.ownership.option_payload_drop
import std.alloc.string as strings
import std.core.io as io
func classify(value: Option<strings.String>): int {
    match value {
        Some(payload) => {
            io.println(payload.asStr())
            if payload.len() > 2 { return 7 }
            return 1
        }
        None => { return 0 }
    }
}

func main(): int {
    let mut index = 0
    while index < 4 {
        if index % 2 == 0 {
            io.println(classify(Option.Some(strings.String.from("payload-abc"))))
        } else {
            io.println(classify(Option.None))
        }
        index = index + 1
    }
    return 0
}
"#,
        "option_payload_drop",
    );
    assert!(stdout.contains("payload-abc"));
    assert!(stdout.lines().filter(|line| *line == "7").count() >= 2);
    assert!(stdout.lines().filter(|line| *line == "0").count() >= 2);
}

#[test]
fn nested_option_pattern_failure_falls_through_to_next_match_arm() {
    let stdout = run(
        r#"
module tests.cli.ownership.nested_option_pattern_fallback
import std.core.io as io
func classify(value: Option<Option<int>>): int {
    match value {
        Some(Some(7)) => { return 1 }
        Some(_) => { return 2 }
        None => { return 3 }
    }
}
func main(): int {
    io.println(classify(Option.Some(Option.Some(8))))
    io.println(classify(Option.Some(Option.None)))
    io.println(classify(Option.None))
    return 0
}
"#,
        "nested_option_pattern_fallback",
    );
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["2", "2", "3"]);
}

#[test]
fn false_match_guard_keeps_noncopy_scrutinee_available_to_later_arm() {
    let stdout = run(
        r#"
module tests.cli.ownership.match_guard_transaction
import std.alloc.string as strings
import std.core.io as io
func classify(value: Option<strings.String>): int {
    match value {
        Some(payload) if false => { return 1 }
        Some(_) => { return 2 }
        None => { return 3 }
    }
}
func main(): int {
    io.println(classify(Option.Some(strings.String.from("still-owned"))))
    io.println(classify(Option.None))
    return 0
}
"#,
        "match_guard_transaction",
    );
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["2", "3"]);
}

#[test]
fn nested_match_guard_tests_and_borrows_payload_before_committing_move() {
    let source = r#"
module tests.cli.ownership.nested_match_guard_transaction
import std.alloc.string as strings
import std.core.io as io
func noneString(): Option<strings.String> { return Option.None }
func classify(value: Option<Option<strings.String>>): int {
    match value {
        Some(Some(payload)) if false => { return 0 }
        Some(Some(payload)) if payload.len() > 0 => { return 1 }
        Some(Some(_)) => { return 2 }
        Some(None) => { return 3 }
        None => { return 4 }
    }
}
func main(): int {
    io.println(classify(Option.Some(Option.Some(strings.String.from("guarded")))))
    io.println(classify(Option.Some(noneString())))
    io.println(classify(Option.None))
    return 0
}
"#;
    let stdout = run(source, "nested_match_guard_transaction");
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["1", "3", "4"]);
    let c_source = emit_c(source, "nested_match_guard_transaction");
    run_emitted_c_with_asan(&c_source, "nested_match_guard_transaction");
}

#[test]
fn nested_custom_enum_pattern_falls_through_after_payload_test_fails() {
    let stdout = run(
        r#"
module tests.cli.ownership.nested_custom_enum_patterns
import std.core.io as io
enum Inner { Number(int, int), End }
enum Outer { Wrapped(Inner), End }
func classify(value: Outer): int {
    return match value {
        Outer.Wrapped(Inner.Number(7, 9)) => 1
        Outer.Wrapped(_) => 2
        Outer.End => 3
    }
}

func main(): int {
    io.println(classify(Outer.Wrapped(Inner.Number(8, 9))))
    io.println(classify(Outer.Wrapped(Inner.Number(7, 8))))
    io.println(classify(Outer.Wrapped(Inner.End)))
    io.println(classify(Outer.End))
    return 0
}
"#,
        "nested_custom_enum_patterns",
    );
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["2", "2", "2", "3"]);
}

#[test]
fn nested_multi_field_enum_guard_keeps_payload_until_fallback_arm() {
    let source = r#"
module tests.cli.ownership.nested_multi_field_enum_guard
import std.alloc.string as strings
import std.core.io as io
enum Inner { Data(strings.String, int), Empty }
enum Outer { Wrapped(Inner), End }
func classify(value: Outer): int {
    return match value {
        Outer.Wrapped(Inner.Data(payload, 9)) if false => 1
        Outer.Wrapped(Inner.Data(payload, _)) => {
            let length = payload.len()
            length as int
        }
        Outer.Wrapped(_) => 3
        Outer.End => 4
    }
}
func main(): int {
    io.println(classify(Outer.Wrapped(Inner.Data(strings.String.from("retained"), 9))))
    io.println(classify(Outer.Wrapped(Inner.Data(strings.String.from("different"), 8))))
    io.println(classify(Outer.Wrapped(Inner.Empty)))
    return 0
}
"#;
    let stdout = run(source, "nested_multi_field_enum_guard");
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["8", "9", "3"]);
    let c_source = emit_c(source, "nested_multi_field_enum_guard_c");
    run_emitted_c_with_asan(&c_source, "nested_multi_field_enum_guard_asan");
}

#[test]
fn custom_enum_drop_is_expanded_by_amir_for_active_variant_only() {
    let source = r#"
module tests.cli.ownership.custom_enum_drop_glue
import std.alloc.string as strings
enum Resource { Open(strings.String, strings.String), Closed }
func consume(value: Resource): int { return 0 }
func main(): int {
    let open = Resource.Open(strings.String.from("first"), strings.String.from("second"))
    let closed = Resource.Closed
    consume(open)
    consume(closed)
    return 0
}
"#;
    run(source, "custom_enum_drop_glue");
    let c_source = emit_c(source, "custom_enum_drop_glue_c");
    run_emitted_c_with_asan(&c_source, "custom_enum_drop_glue_asan");
}

#[test]
fn result_guard_moves_only_selected_payload_and_drops_other_variant() {
    let source = r#"
module tests.cli.ownership.result_match_guard_transaction
import std.alloc.string as strings
import std.core.io as io
func classify(value: Result<strings.String, strings.String>): int {
    match value {
        Result.Ok(payload) if false => { return 0 }
        Result.Ok(payload) if payload.len() > 0 => { return 1 }
        Result.Ok(_) => { return 3 }
        Result.Err(_) => { return 2 }
    }
}
func main(): int {
    io.println(classify(Result.Ok(strings.String.from("ok"))))
    io.println(classify(Result.Err(strings.String.from("err"))))
    return 0
}
"#;
    let stdout = run(source, "result_match_guard_transaction");
    assert_eq!(stdout.lines().collect::<Vec<_>>(), ["1", "2"]);
    let c_source = emit_c(source, "result_match_guard_transaction");
    run_emitted_c_with_asan(&c_source, "result_match_guard_transaction");
}

#[test]
fn result_match_can_move_success_payload_and_inspect_noncopy_error_arm() {
    let source = r#"
module tests.cli.ownership.result_noncopy_error_arm
import std.fs as fs
import std.alloc.string as strings
import std.core.io as io
func main(): int {
    let mut code = 0
    match fs.readToString("missing") {
        Result.Ok(content) => {
            if content.len == 0 { code = 5 }
        }
        Result.Err(_) => { code = 6 }
    }
    match Result.Ok(strings.String.from("owned")) {
        Result.Ok(_) => {}
        Result.Err(_) => { code = 7 }
    }
    io.println(code)
    return 0
}
"#;
    check_passes(source, "result_noncopy_error_arm_check");
    assert_eq!(run(source, "result_noncopy_error_arm_run").trim(), "6");
    let c_source = emit_c(source, "result_noncopy_error_arm_c");
    run_emitted_c_with_asan(&c_source, "result_noncopy_error_arm_asan");
}

#[test]
fn loop_iteration_locals_drop_on_backedge_continue_and_break() {
    let c_source = emit_c(
        r#"
module tests.cli.ownership.loop_scope_drops
import std.alloc.string as strings
func main(): int {
    let mut index = 0
    while index < 4 {
        index = index + 1
        let owned = strings.String.from("iteration-owned")
        if index == 1 { continue }
        if index == 3 { break }
    }
    return 0
}
"#,
        "loop_scope_drops",
    );
    run_emitted_c_with_asan(&c_source, "loop_scope_drops");
}

#[test]
fn static_branch_owned_locals_drop_at_scope_exit_and_loop_jumps() {
    let source = r#"
import std.alloc.string as strings
func main(): int {
    let mut index = 0
    while index < 4 {
        comptime if true {
            let owned = strings.String.from("static-scope-owned")
            index = index + 1
            if index == 1 { continue }
            if index == 3 { break }
        } else { unavailable() }
    }
    comptime if true { let owned = strings.String.from("end-of-scope") } else { missing() }
    return 0
}
"#;
    check_passes(source, "static_scope_drops_check");
    run(source, "static_scope_drops_run");
    let c_source = emit_c(source, "static_scope_drops_c");
    run_emitted_c_with_asan(&c_source, "static_scope_drops_asan");
}

#[test]
fn static_iteration_owned_locals_drop_once_on_each_structured_exit() {
    let source = r#"
import std.alloc.string as strings
func main(): int {
    comptime for index in 0..4 {
        let owned = strings.String.from("static-iteration-owned")
        if index == 1 { continue }
        if index == 3 { break }
    }
    return 0
}
"#;
    check_passes(source, "static_iteration_drops_check");
    run(source, "static_iteration_drops_run");
    let emitted = emit_c(source, "static_iteration_drops_c");
    run_emitted_c_with_asan(&emitted, "static_iteration_drops_asan");
}

#[test]
fn c_drop_in_place_uses_opaque_struct_layout_not_member_access() {
    let c_source = emit_c(
        r#"
module tests.cli.ownership.c_drop_opaque
import std.alloc.string as strings
import std.alloc.vec as vec
struct FileItem { path: strings.String, size: usize }
func main(): int {
    let mut files = vec.Vec<FileItem>.new()
    files.push(FileItem { path: strings.String.from("payload"), size: 7 })
    let mut optional = vec.Vec<Option<strings.String>>.new()
    optional.push(Option.Some(strings.String.from("optional")))
    optional.push(Option.None)
    return 0
}
"#,
        "c_drop_opaque",
    );
    run_emitted_c_with_asan(&c_source, "c_drop_opaque");
}

#[test]
fn vec_get_method_preserves_the_element_borrow_until_its_last_use() {
    let stderr = check(
        r#"
module tests.cli.ownership.vec_get_method
import std.alloc.string as strings
import std.alloc.vec as vec
import std.core.io as io
func main(): int {
    let mut values = vec.Vec<strings.String>.new()
    values.push(strings.String.from("held"))
    let item = values.get(0)
    values.push(strings.String.from("reallocate"))
    match item {
        Some(value) => { io.println(value.asStr()) }
        None => {}
    }
    return 0
}
"#,
        "vec_get_method",
    );
    assert!(
        stderr.contains("O003"),
        "expected reallocation conflict with method element borrow, got: {stderr}"
    );
}

#[test]
fn vec_get_borrows_owned_values_and_blocks_reallocation() {
    let stderr = check(
        r#"
module tests.cli.ownership.vec_get_noncopy
import std.alloc.string as strings
import std.alloc.vec as vec
import std.core.io as io
func main(): int {
    let mut values = vec.Vec<strings.String>.new()
    values.push(strings.String.from("held"))
    let item = values.get(0)
    values.push(strings.String.from("reallocate"))
    match item {
        Some(value) => { io.println(value.asStr()) }
        None => {}
    }
    return 0
}
"#,
        "vec_get_noncopy",
    );
    assert!(
        stderr.contains("O003"),
        "expected reallocation conflict with live element reference, got: {stderr}"
    );
}

#[test]
fn vec_put_cannot_invalidate_a_live_element_reference() {
    let stderr = check(
        r#"
module tests.cli.ownership.vec_put_live_reference
import std.alloc.string as strings
import std.alloc.vec as vec
import std.core.io as io
func main(): int {
    let mut values = vec.Vec<strings.String>.new()
    values.push(strings.String.from("held"))
    let item = values.get(0)
    let _ = values.set(0, strings.String.from("replacement"))
    match item {
        Some(value) => { io.println(value.asStr()) }
        None => {}
    }
    return 0
}
"#,
        "vec_put_live_reference",
    );
    assert!(
        stderr.contains("O003"),
        "expected set to conflict with a live element reference, got: {stderr}"
    );
}

#[test]
fn vec_put_drops_replaced_owned_value_once() {
    let c_source = emit_c(
        r#"
module tests.cli.ownership.vec_put_drop
import std.alloc.string as strings
import std.alloc.vec as vec
func main(): int {
    let mut values = vec.Vec<strings.String>.new()
    values.push(strings.String.from("old"))
    let _ = values.set(0, strings.String.from("new"))
    return 0
}
"#,
        "vec_put_drop",
    );
    run_emitted_c_with_asan(&c_source, "vec_put_drop");
}

#[test]
fn vec_take_some_moves_noncopy_payload_and_leaves_empty_slot() {
    let source = r#"
module tests.cli.ownership.vec_take_some
import std.alloc.string as strings
import std.alloc.vec as vec
import std.core.io as io
func main(): int {
    let mut values = vec.Vec<Option<strings.String>>.new()
    values.push(Option.Some(strings.String.from("moved")))
    let taken = values.takeSome(0)
    match taken {
        Some(value) => { io.println(value.asStr()) }
        None => { return 1 }
    }
    return 0
}

"#;
    let stdout = run(source, "vec_take_some");
    assert_eq!(stdout.trim(), "moved");
    let c_source = emit_c(source, "vec_take_some_c");
    run_emitted_c_with_asan(&c_source, "vec_take_some_asan");
}

#[test]
fn smallvec_moves_owned_payloads_through_inline_spill_clear_and_destroy() {
    let source = r#"
module tests.cli.ownership.smallvec_owned_lifecycle
import std.alloc.smallvec as smallvec
import std.alloc.string as strings
func main(): int {
    let mut values = smallvec.SmallVec4<strings.String>.new()
    values.push(strings.String.from("inline-0"))
    values.push(strings.String.from("inline-1"))
    values.push(strings.String.from("inline-2"))
    values.push(strings.String.from("inline-3"))
    values.push(strings.String.from("spill-4"))
    values.push(strings.String.from("spill-5"))
    values.clear()
    values.push(strings.String.from("again-0"))
    values.push(strings.String.from("again-1"))
    values.push(strings.String.from("again-2"))
    values.push(strings.String.from("again-3"))
    values.push(strings.String.from("again-4"))
    return 0
}

"#;
    run(source, "smallvec_owned_lifecycle");
    let c_source = emit_c(source, "smallvec_owned_lifecycle_c");
    run_emitted_c_with_asan(&c_source, "smallvec_owned_lifecycle_asan");
}

#[test]
fn vec_drops_owned_string_elements_via_drop_in_place() {
    let source = r#"
module tests.cli.ownership.vec_owned_string_drop
import std.alloc.string as strings
import std.alloc.vec as vec
func main(): int {
    let mut values = vec.Vec<Option<strings.String>>.new()
    values.push(Option.Some(strings.String.from("owned-0")))
    values.push(Option.Some(strings.String.from("owned-1")))
    values.push(Option.None)
    return 0
}
"#;
    run(source, "vec_owned_string_drop");
    let c_source = emit_c(source, "vec_owned_string_drop_c");
    run_emitted_c_with_asan(&c_source, "vec_owned_string_drop_asan");
}

#[test]
fn owned_option_array_elements_are_dropped_by_amir_places() {
    let source = r#"
module tests.cli.ownership.option_array_drops
import std.alloc.string as strings
func main(): int {
    let values = [
        Option.Some(strings.String.from("first")),
        Option.None,
        Option.Some(strings.String.from("third")),
        Option.None,
    ]
    return 0
}
"#;
    run(source, "option_array_drops");
    let c_source = emit_c(source, "option_array_drops_c");
    run_emitted_c_with_asan(&c_source, "option_array_drops_asan");
}

#[test]
fn assigning_owned_struct_field_drops_only_the_replaced_field() {
    let source = r#"
module tests.cli.ownership.field_reassignment_drop
import std.alloc.string as strings
struct Holder { value: strings.String, marker: int }
func main(): int {
    let mut holder = Holder { value: strings.String.from("old"), marker: 7 }
    holder.value = strings.String.from("new")
    return 0
}
"#;
    check_passes(source, "field_reassignment_drop_check");
    run(source, "field_reassignment_drop_run");
    let c_source = emit_c(source, "field_reassignment_drop_c");
    run_emitted_c_with_asan(&c_source, "field_reassignment_drop_asan");
}

#[test]
fn owned_array_elements_are_dropped_by_amir_element_places() {
    let source = r#"
module tests.cli.ownership.array_element_drops
import std.alloc.string as strings
func main(): int {
    let values = [strings.String.from("first"), strings.String.from("second")]
    return 0
}
"#;
    check_passes(source, "array_element_drops_check");
    run(source, "array_element_drops_run");
    let c_source = emit_c(source, "array_element_drops_c");
    run_emitted_c_with_asan(&c_source, "array_element_drops_asan");
}

#[test]
fn noncopy_value_parameter_can_be_moved_into_a_mutable_local() {
    check_passes(
        r#"
module tests.cli.ownership.rebind_noncopy_param
import std.alloc.string as strings
func rebind(value: strings.String): strings.String {
    let mut current = value
    return current
}
func main(): int {
    let result = rebind(strings.String.from("value"))
    return 0
}
"#,
        "rebind_noncopy_param",
    );
}

#[test]
fn smallvec_get_cannot_shallow_copy_owned_values() {
    let stderr = check(
        r#"
module tests.cli.ownership.smallvec_get_noncopy
import std.alloc.string as strings
import std.alloc.smallvec as smallvec
import std.core.io as io
func main(): int {
    let values = smallvec.SmallVec4<strings.String>.new()
    let copied = values.get(0)
    return 0
}
"#,
        "smallvec_get_noncopy",
    );
    assert!(
        stderr.contains("T025"),
        "expected Copy-bound error, got: {stderr}"
    );
}

#[test]
fn smallvec_push_transfers_noncopy_option_payload_ownership() {
    let source = r#"
module tests.cli.ownership.smallvec_push_noncopy
import std.alloc.string as strings
import std.alloc.smallvec as smallvec
func main(): int {
    let mut values = smallvec.SmallVec4<strings.String>.new()
    values.push(strings.String.from("one"))
    values.push(strings.String.from("two"))
    values.push(strings.String.from("three"))
    values.push(strings.String.from("four"))
    values.push(strings.String.from("spill"))
    return 0
}
"#;
    let c_source = emit_c(source, "smallvec_push_noncopy_c");
    run_emitted_c_with_asan(&c_source, "smallvec_push_noncopy_asan");
}

#[test]
fn hashmap_moves_noncopy_keys_and_values_through_growth_lookup_remove_and_clear() {
    let source = r#"
module tests.cli.ownership.hashmap_noncopy_value
import std.alloc.string as strings
import std.alloc.hash_map as maps
func main(): int {
    let mut map = maps.HashMap<strings.String, strings.String>.new()
    let first = map.put(strings.String.from("first-key"), strings.String.from("first-value"))
    let second = map.put(strings.String.from("second-key"), strings.String.from("second-value"))
    let third = map.put(strings.String.from("third-key"), strings.String.from("third-value"))
    let fourth = map.put(strings.String.from("fourth-key"), strings.String.from("fourth-value"))
    let fifth = map.put(strings.String.from("fifth-key"), strings.String.from("fifth-value"))
    let sixth = map.put(strings.String.from("sixth-key"), strings.String.from("sixth-value"))
    // The seventh insertion crosses the 75% threshold of eight buckets.
    // Unlike initial allocation, rehash must move a live nonempty buffer
    // through `mut ref self` without dropping it on field replacement.
    let seventh = map.put(strings.String.from("seventh-key"), strings.String.from("seventh-value"))
    if map.capacity() != 16 as usize || map.len() != 7 as usize {
        return 3
    }
    let query = strings.String.from("third-key")
    if !map.contains(ref query) {
        return 1
    }
    match map.remove(ref query) {
        Some(_) => {}
        None => { return 2 }
    }
    let replacement = map.put(strings.String.from("replacement-key"), strings.String.from("replacement-value"))
    map.clear()
    return 0
}
"#;
    let stdout = run(source, "hashmap_noncopy_value");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "hashmap_noncopy_value_c");
    run_emitted_c_with_asan(&c_source, "hashmap_noncopy_value_asan");
}

#[test]
fn bitset_returned_from_a_callee_drops_its_nested_generic_buffer() {
    let source = r#"
import std.alloc.bitset as bitset
func make(): bitset.BitSet { return bitset.BitSet.withCapacity(512 as usize) }
func main(): int {
    let mut flags = make()
    flags.insert(129)
    if !flags.contains(129) { return 1 }
    return 0
}
"#;
    let stdout = run(source, "bitset_nested_drop");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "bitset_nested_drop_c");
    run_emitted_c_with_asan(&c_source, "bitset_nested_drop_asan");
}

#[test]
fn hashmap_get_ref_borrows_a_noncopy_value_without_cloning() {
    let source = r#"
module tests.cli.ownership.hashmap_get_ref
import std.alloc.string as strings
import std.alloc.hash_map as maps
func main(): int {
    let mut map = maps.HashMap<strings.String, strings.String>.new()
    let _ = map.put(strings.String.from("key"), strings.String.from("value"))
    let key = strings.String.from("key")
    let expected = strings.String.from("value")
    match map.getRef(ref key) {
        Some(value) => {
            if value.eq(ref expected) {
                return 0
            }
            return 1
        }
        None => { return 2 }
    }
}
"#;
    let stdout = run(source, "hashmap_get_ref");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "hashmap_get_ref_c");
    run_emitted_c_with_asan(&c_source, "hashmap_get_ref_asan");
}

#[test]
fn hashmap_get_ref_blocks_clear_while_the_borrow_is_live() {
    let stderr = check(
        r#"
module tests.cli.ownership.hashmap_get_ref_live
import std.alloc.string as strings
import std.alloc.hash_map as maps
import std.core.io as io
func main(): int {
    let mut map = maps.HashMap<strings.String, strings.String>.new()
    let _ = map.put(strings.String.from("key"), strings.String.from("value"))
    let key = strings.String.from("key")
    let found = map.getRef(ref key)
    map.clear()
    match found {
        Some(value) => { io.println(value.asStr()) }
        None => {}
    }
    return 0
}
"#,
        "hashmap_get_ref_live",
    );
    assert!(
        stderr.contains("O003"),
        "expected clear to conflict with a live value reference, got: {stderr}"
    );
}

#[test]
fn smallvec_get_ref_borrows_noncopy_values_inline_and_after_spill() {
    let source = r#"
module tests.cli.ownership.smallvec_get_ref
import std.alloc.smallvec as smallvec
import std.alloc.string as strings
func main(): int {
    let mut values = smallvec.SmallVec4<strings.String>.new()
    values.push(strings.String.from("inline"))
    let expected_inline = strings.String.from("inline")
    match values.getRef(0 as usize) {
        Some(value) => { if !value.eq(ref expected_inline) { return 1 } }
        None => { return 2 }
    }
    values.push(strings.String.from("two"))
    values.push(strings.String.from("three"))
    values.push(strings.String.from("four"))
    values.push(strings.String.from("heap"))
    let expected_heap = strings.String.from("heap")
    match values.getRef(4 as usize) {
        Some(value) => { if !value.eq(ref expected_heap) { return 3 } }
        None => { return 4 }
    }
    return 0
}
"#;
    let stdout = run(source, "smallvec_get_ref");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "smallvec_get_ref_c");
    run_emitted_c_with_asan(&c_source, "smallvec_get_ref_asan");
}

#[test]
fn smallvec_get_ref_blocks_spill_while_the_borrow_is_live() {
    let stderr = check(
        r#"
module tests.cli.ownership.smallvec_get_ref_live
import std.alloc.smallvec as smallvec
import std.alloc.string as strings
import std.core.io as io
func main(): int {
    let mut values = smallvec.SmallVec4<strings.String>.new()
    values.push(strings.String.from("one"))
    let held = values.getRef(0 as usize)
    values.push(strings.String.from("two"))
    values.push(strings.String.from("three"))
    values.push(strings.String.from("four"))
    values.push(strings.String.from("fifth"))
    match held {
        Some(value) => { io.println(value.asStr()) }
        None => {}
    }
    return 0
}
"#,
        "smallvec_get_ref_live",
    );
    assert!(
        stderr.contains("O003"),
        "expected spill to conflict with a live element reference, got: {stderr}"
    );
}

#[test]
fn hashmap_supports_structural_user_defined_hash_keys() {
    let stdout = run(
        r#"
module tests.cli.ownership.hashmap_user_hash
import std.alloc.hash_map as maps
import std.core.hash as hash
struct Key { value: int }
public func Key.eq(self: ref Key, other: ref Key): bool {
    return self.value == other.value
}

public func Key.hash<H: hash.Hasher>(self: ref Key, state: mut ref H): void {
    state.writeInt(self.value)
}
func main(): int {
    let mut values = maps.HashMap<Key, int>.new()
    let key = Key { value: 7 }
    let _ = values.put(Key { value: 7 }, 42)
    match values.get(ref key) {
        Some(value) => { if value == 42 { return 0 } }
        None => {}
    }
    return 1
}
"#,
        "hashmap_user_hash",
    );
    assert!(stdout.is_empty());
}

#[test]
fn owned_string_implements_structural_hash_without_copying() {
    let source = r#"
module tests.cli.ownership.hash_string
import std.alloc.string as strings
import std.core.hash as hash
func main(): int {
    let left = strings.String.from("same")
    let right = strings.String.from("same")
    let different = strings.String.from("different")
    let mut left_hash = hash.FnvHasher.new()
    let mut right_hash = hash.FnvHasher.new()
    left.hash(mut ref left_hash)
    right.hash(mut ref right_hash)
    if !left.eq(ref right) { return 1 }
    if left_hash.finish() != right_hash.finish() { return 2 }
    if left.eq(ref different) { return 3 }
    return 0
}
"#;
    let stdout = run(source, "hash_string");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "hash_string_c");
    run_emitted_c_with_asan(&c_source, "hash_string_asan");
}

/// RFC 0043 Dual-Locus: a borrow stored in memory typed as a reference promotes
/// the borrowed local's Storage Locus (`lambda_store`) to `TaskArena` while
/// keeping its Reference Locus (`lambda_ref`) as a native pointer (`DirectPtr`),
/// unless `@NoFallback` rejects it.
#[test]
fn promotable_borrows_stored_in_memory_are_rejected_not_miscompiled() {
    for (name, source, no_fallback_source) in [
        (
            "through_reference",
            r#"
struct Holder { value: &int }
func store(holder: mut ref Holder, seed: int): int {
    let value = seed
    set holder.value = &value
    return *holder.value
}
func main(): int {
    let start = 0
    let mut holder = Holder { value: &start }
    if store(mut ref holder, 5) != 5 { return 1 }
    if *holder.value != 5 { return 2 }
    return 0
}
"#,
            r#"
struct Holder { value: &int }
@NoFallback
func store(holder: mut ref Holder, seed: int): int {
    let value = seed
    set holder.value = &value
    return *holder.value
}
func main(): int {
    let start = 0
    let mut holder = Holder { value: &start }
    return store(mut ref holder, 5)
}
"#,
        ),
        (
            "local_aggregate",
            r#"
struct Holder { value: &int }
func main(): int {
    let start = 5
    let holder = Holder { value: &start }
    if *holder.value != 5 { return 1 }
    return 0
}
"#,
            r#"
struct Holder { value: &int }
@NoFallback
func main(): int {
    let start = 5
    let holder = Holder { value: &start }
    return *holder.value
}
"#,
        ),
    ] {
        let stdout = run(source, name);
        assert!(stdout.is_empty());
        let c_source = emit_c(source, &format!("{name}_c"));
        run_emitted_c_with_asan(&c_source, &format!("{name}_asan"));

        let stderr = check(no_fallback_source, &format!("{name}_no_fallback"));
        assert!(
            stderr.contains("O004"),
            "{name}: expected O004 rejection under @NoFallback, got: {stderr}"
        );
    }
}

#[test]
fn dual_locus_returned_aggregate_carrier_and_projected_field_borrow_work_end_to_end() {
    let source = r#"
struct Par {
    x: &int
    y: &int
}

struct Holder {
    value: &int
}

struct Pair {
    left: int
    right: int
}

func criar_par(base: int): Par {
    let a = base + 10
    let b = base + 20
    return Par { x: &a, y: &b }
}

func store_projected(holder: mut ref Holder, base: int): int {
    let pair = Pair { left: base + 40, right: base + 7 }
    set holder.value = &pair.left
    return *holder.value
}

func loop_arena_rewind(): int {
    let mut acc = 0
    let mut i = 0
    while i < 5000 {
        let val = i + 1
        let holder = Holder { value: &val }
        set acc = acc + *holder.value
        set i = i + 1
    }
    return acc
}

func main(): int {
    let p = criar_par(5)
    if *p.x != 15 { return 1 }
    if *p.y != 25 { return 2 }

    let seed = 0
    let mut holder = Holder { value: &seed }
    if store_projected(mut ref holder, 2) != 42 { return 3 }
    if *holder.value != 42 { return 4 }

    if loop_arena_rewind() != 12502500 { return 5 }
    return 0
}
"#;
    let stdout = run(source, "dual_locus_e2e");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "dual_locus_e2e_c");
    run_emitted_c_with_asan(&c_source, "dual_locus_e2e_asan");
}

#[test]
fn dual_locus_branched_loop_and_export_aggregate_indirect_work_end_to_end() {
    let source = r#"
struct Holder {
    value: &int
}

@Repr("C")
struct Pair {
    a: int
    b: int
}

@Export("export_pair_fn")
public func addPair(p: Pair): Pair {
    return Pair { a: p.a + 1, b: p.b + 2 }
}

func loop_branched_rewind(): int {
    let mut acc = 0
    let mut i = 0
    while i < 100000 {
        let mut cur = 0
        if i % 2 == 0 {
            let v = i + 1
            let h = Holder { value: &v }
            set cur = *h.value
        } else {
            let v = i + 2
            let h = Holder { value: &v }
            set cur = *h.value
        }
        set acc = acc + (cur % 7)
        set i = i + 1
    }
    return acc
}

func main(): int {
    let f = addPair
    let res = f(Pair { a: 10, b: 20 })
    if res.a != 11 || res.b != 22 { return 1 }
    if loop_branched_rewind() != 299999 { return 2 }
    return 0
}
"#;
    let stdout = run(source, "dual_locus_branch_export_e2e");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "dual_locus_branch_export_e2e_c");
    run_emitted_c_with_asan(&c_source, "dual_locus_branch_export_e2e_asan");
}

#[test]
fn untagged_union_pointer_indexing_and_null_optimization_work_end_to_end() {
    let source = r#"
@Repr("C")
public union Value {
    public i: i64
    public f: f64
    public p: ptr[u8]?
}

@Export
public func maybe_offset(p: ptr[i64]?, idx: usize): ptr[i64]? {
    if let raw = p {
        unsafe {
            let mut cursor: ptr[i64] = raw
            cursor += 1
            cursor[idx] = 42
            let read_back: i64 = cursor[idx]
            let next: ptr[i64] = cursor + 2
            let diff: isize = next - cursor
            if diff == 2 && read_back == 42 {
                return next
            }
        }
    }
    return nil
}

public func test_union(): i64 {
    let mut v = Value { i: 0 }
    unsafe {
        v.f = 1.0
        return v.i
    }
}

public func main(): int {
    let mut arr: [4]i64 = [10, 20, 30, 40]
    unsafe {
        let base: ptr[i64] = (&mut arr[0]) as ptr[i64]
        let res = maybe_offset(base, 1)
        let bits = test_union()
        if res != nil && arr[2] == 42 && bits == 4607182418800017408 {
            return 0
        }
    }
    return 1
}
"#;
    let stdout = run(source, "union_pointer_npo_e2e");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "union_pointer_npo_e2e_c");
    run_emitted_c_with_asan(&c_source, "union_pointer_npo_e2e_asan");
}

#[test]
fn indexed_array_in_struct_reference_does_not_copy_container() {
    let source = r#"
public struct BtreePage {
    keys: [256]i64,
}

public func binsearch(page: ref BtreePage, target: i64): int {
    let mut low = 0
    let mut high = 255
    while low <= high {
        let mid = (low + high) >> 1
        let k = page.keys[mid]
        if k == target { return mid }
        if k < target { low = mid + 1 } else { high = mid - 1 }
    }
    return -1
}

public func main(): int {
    let mut page = BtreePage { keys: [0; 256] }
    let mut i = 0
    while i < 256 {
        page.keys[i] = (i as i64) * 10
        i = i + 1
    }
    let idx = binsearch(&page, 420)
    if idx == 42 {
        return 0
    }
    return 1
}
"#;
    let stdout = run(source, "indexed_array_in_struct_no_copy");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "indexed_array_in_struct_no_copy_c");
    assert!(
        !c_source.contains("= *((ArType_Array_256_int64_t*)"),
        "AMIR não deve gerar rvalue copy do array de 2KB!"
    );
    run_emitted_c_with_asan(&c_source, "indexed_array_in_struct_no_copy_asan");
}

/// Moving a value into a `let` and then using the binding across a branch is
/// one move: the binding's value reaches the join as the binding's own, not
/// as a second move of where it came from. Using the source after the move is
/// still rejected.
#[test]
fn a_value_moved_into_a_let_crosses_branches_as_that_binding() {
    let prelude = "struct Res { v: int }\n@Destructor\nfunc Res.destroy(self: own Res): void {}\nfunc look(r: ref Res): int { return r.v }\n";
    check_passes(
        &format!(
            "{prelude}func f(name: Res, c: bool): Res {{\n    let mut owned = name\n    if c {{ let k = look(ref owned) }} else {{ owned.v = 2 }}\n    return owned\n}}\nfunc g(c: bool): Res {{\n    let first = Res {{ v: 1 }}\n    let second = first\n    while c {{ let k = look(ref second) }}\n    return second\n}}\nfunc main(): int {{ return f(Res {{ v: 1 }}, true).v + g(false).v }}\n"
        ),
        "let_across_branch",
    );
    let stderr = check(
        &format!(
            "{prelude}func f(name: Res, c: bool): Res {{\n    let mut owned = name\n    if c {{ let k = look(ref owned) }}\n    let again = name\n    return owned\n}}\nfunc main(): int {{ return 0 }}\n"
        ),
        "let_then_source_reuse",
    );
    assert!(stderr.contains("use of moved value `name`"), "{stderr}");
}

/// Moving a non-Copy value out of a reference is O016 wherever the value
/// goes: the return register, a block's value, or a closure body that
/// consumes a capture it only borrows or that may run again. Only an
/// `own once` closure owns its captures for its single call.
#[test]
fn moving_out_of_a_reference_is_rejected_in_every_position() {
    let pair = "import std.alloc.string as strings\nstruct Pair { a: strings.String, b: strings.String }\n";
    for (name, body) in [
        (
            "return_field",
            "func take(p: mut ref Pair): strings.String { return p.a }\n",
        ),
        (
            "return_deref",
            "func take(p: ref strings.String): strings.String { return *p }\n",
        ),
        (
            "block_value",
            "func pick(p: mut ref Pair, c: bool): strings.String {\n    let x = if c { p.a } else { p.b }\n    return x\n}\n",
        ),
        (
            "owning_closure",
            "func make(text: strings.String): own () -> strings.String { return () => text }\n",
        ),
        (
            "callback",
            "func apply(f: () -> strings.String): strings.String { return f() }\nfunc cb(text: strings.String): strings.String { return apply(() => text) }\n",
        ),
    ] {
        let stderr = check(
            &format!("{pair}{body}func main(): int {{ return 0 }}\n"),
            name,
        );
        assert!(stderr.contains("O016"), "{name}: {stderr}");
    }
    check_passes(
        &format!(
            "{pair}func make(text: strings.String): own once () -> strings.String {{ return () => text }}\nfunc main(): int {{ return 0 }}\n"
        ),
        "once_closure_consumes",
    );
}

/// `+` on local `str` values frees every intermediate string exactly once.
/// A concatenation that is reassigned or escapes its function leaks like
/// the same interpolation does: `str` is a view without a destructor
/// (recorded in the campaign as an open memory-model decision).
#[test]
fn local_string_concatenation_frees_each_string_once() {
    let source = "func main(): int {\n    let n = 7\n    let a = \"n=\" + \"${n}\" + \"!\"\n    let b = a + \"y\"\n    return b.len() as int - 5\n}\n";
    let c_source = emit_c(source, "string_concat_local");
    run_emitted_c_with_asan(&c_source, "string_concat_local");
}

/// A part moved out of a value with a `@Destructor` is O018 wherever it
/// goes; reading, borrowing, moving the whole value and `mem.replace` pass.
#[test]
fn moving_a_part_out_of_a_destructor_type_is_rejected_in_every_position() {
    let guard = "import std.alloc.string as strings\nstruct Guard { name: strings.String, id: int }\n@Destructor\nfunc Guard.destroy(self: own Guard) { }\nstruct Outer { g: Guard, n: int }\nfunc eat(s: strings.String) { }\n";
    for (name, body) in [
        (
            "return_field",
            "func take(g: Guard): strings.String { return g.name }\n",
        ),
        ("let_field", "func take(g: Guard) { let n = g.name }\n"),
        ("argument", "func take(g: Guard) { eat(g.name) }\n"),
        (
            "pattern",
            "func take(g: Guard): int { return match g { Guard { name, id } => id } }\n",
        ),
        (
            "nested",
            "func take(o: Outer): strings.String { return o.g.name }\n",
        ),
    ] {
        let stderr = check(
            &format!("{guard}{body}func main(): int {{ return 0 }}\n"),
            name,
        );
        assert!(stderr.contains("O018"), "{name}: {stderr}");
    }
    check_passes(
        &format!(
            "{guard}func read(g: Guard): int {{ return g.id + g.name.len() as int }}\nfunc whole(o: Outer): Guard {{ return o.g }}\nfunc main(): int {{ return 0 }}\n"
        ),
        "destructor_parts_read",
    );
}

/// `mem.replace`, `mem.swap` and `mem.take` move values with destructors
/// through references without destroying any of them twice.
#[test]
fn mem_replace_moves_owned_values_once() {
    let source = include_str!("../../../../tests/corpus/mem_replace_owned.aru");
    let c_source = emit_c(source, "mem_replace_owned");
    run_emitted_c_with_asan(&c_source, "mem_replace_owned");
}

/// Owned text that is appended in a loop, reassigned, returned or viewed as a
/// `str` is freed exactly once, with nothing left behind.
#[test]
fn owned_text_is_freed_on_every_path() {
    let source = include_str!("../../../../tests/corpus/string_concat.aru");
    let c_source = emit_c(source, "string_concat_owned");
    run_emitted_c_with_asan(&c_source, "string_concat_owned");
}

/// A `const` view read from static storage and returned from a function
/// stays in bounds: its elements outlive every frame.
#[test]
fn const_views_read_in_bounds() {
    let source = include_str!("../../../../tests/corpus/const_views.aru");
    let c_source = emit_c(source, "const_views");
    run_emitted_c_with_asan(&c_source, "const_views");
}

/// A static data image with pointers reads in bounds: every pointer word
/// holds the address of its object.
#[test]
fn static_text_images_read_in_bounds() {
    let source = include_str!("../../../../tests/corpus/static_text.aru");
    let c_source = emit_c(source, "static_text");
    run_emitted_c_with_asan(&c_source, "static_text");
}

/// A value moved on one path and not on another is destroyed exactly once
/// on every path: `if c { consume(s) }` used to leak `s` when `c` was false.
#[test]
fn conditionally_moved_values_are_destroyed_once() {
    let source = include_str!("../../../../tests/corpus/conditional_moves.aru");
    let c_source = emit_c(source, "conditional_moves");
    run_emitted_c_with_asan(&c_source, "conditional_moves");
}

/// The alternatives of `p1 | p2` bind one variable; only the alternative
/// that matched reads its payload, and an owned payload is destroyed once.
#[test]
fn or_pattern_bindings_are_destroyed_once() {
    let source = include_str!("../../../../tests/corpus/guarded_or_patterns.aru");
    let c_source = emit_c(source, "guarded_or_patterns");
    run_emitted_c_with_asan(&c_source, "guarded_or_patterns");
}

/// A range value is a plain struct: storing one allocates nothing.
#[test]
fn range_values_allocate_nothing() {
    let source = include_str!("../../../../tests/corpus/range_values.aru");
    let c_source = emit_c(source, "range_values");
    run_emitted_c_with_asan(&c_source, "range_values");
}

/// A tuple owns its elements: each is destroyed once, whether the tuple is
/// read in place, destructured or returned.
#[test]
fn tuple_elements_are_destroyed_once() {
    let source = include_str!("../../../../tests/corpus/tuples.aru");
    let c_source = emit_c(source, "tuples");
    run_emitted_c_with_asan(&c_source, "tuples");
}

/// An owned closure passed as a trailing block is freed exactly once.
#[test]
fn trailing_block_closures_are_freed_once() {
    let source = include_str!("../../../../tests/corpus/trailing_blocks.aru");
    let c_source = emit_c(source, "trailing_blocks");
    run_emitted_c_with_asan(&c_source, "trailing_blocks");
}

/// A borrowed temporary (`ref String.from(..)`) is destroyed exactly once.
#[test]
fn borrowed_temporaries_are_destroyed_once() {
    let source = include_str!("../../../../tests/corpus/rvalue_borrows.aru");
    let c_source = emit_c(source, "rvalue_borrows");
    run_emitted_c_with_asan(&c_source, "rvalue_borrows");
}

#[test]
fn swisstable_tombstone_churn_utf8_and_checked_i32_i64() {
    let source = r#"
module tests.cli.ownership.swisstable_churn
import std.alloc.hash_map as maps
import std.core.hash as hash
import std.core.simd as simd
import std.core.str as text

struct ChurnKey {
    id: int
}

public func ChurnKey.eq(self: ref ChurnKey, other: ref ChurnKey): bool {
    return self.id == other.id
}

public func ChurnKey.hash<H: hash.Hasher>(self: ref ChurnKey, state: mut ref H): void {
    state.writeInt(self.id)
}

func main(): int {
    // 1) SwissTable tombstone churn at capacity == 16 must clean tombstones in-place without doubling.
    let mut map = maps.HashMap<ChurnKey, int>.withCapacity(16 as usize)
    if map.capacity() != (16 as usize) { return 1 }
    let mut i: int = 0
    while i < 80 {
        let k = ChurnKey { id: i }
        let _old = map.put(k, i * 10)
        if i >= 10 {
            let dead = ChurnKey { id: i - 10 }
            let _rem = map.remove(ref dead)
        }
        i = i + 1
    }
    if map.capacity() != (16 as usize) || map.len() != (10 as usize) { return 2 }
    let mut j: int = 70
    while j < 80 {
        let query = ChurnKey { id: j }
        match map.get(ref query) {
            Some(v) => { if v != j * 10 { return 3 } }
            None => { return 4 }
        }
        j = j + 1
    }

    // 2) str SIMD + isValidUtf8 RFC 3629 matrix.
    if !text.isAscii("0123456789abcdef_0123456789abcdef") { return 5 }
    if text.isAscii("0123456789abcdefá") { return 6 }
    if !text.eq("0123456789abcdef_0123456789abcdef", "0123456789abcdef_0123456789abcdef") { return 7 }
    if text.eq("0123456789abcdef_0123456789abcdef", "0123456789abcdef_0123456789abcdeX") { return 8 }
    if !text.isValidUtf8(text.asBytes(ref "0123456789abcdef_olá_€_🚀")) { return 9 }
    if text.isValidUtf8(b"0123456789abcdef\x80") { return 10 }
    if text.isValidUtf8(b"\xC0\xAF") { return 11 }
    if text.isValidUtf8(b"\xE0\x80\xAF") { return 12 }
    if text.isValidUtf8(b"\xED\xA0\x80") { return 13 }
    if text.isValidUtf8(b"\xF4\x90\x80\x80") { return 14 }

    // 3) Inherent i32 / i64 checked arithmetic smoke test.
    let s32: i32 = (10 as i32)
    match s32.checkedAdd(20 as i32) {
        Some(v) => { if v != (30 as i32) { return 15 } }
        None => { return 16 }
    }
    let s64: i64 = (9223372036854775807 as i64)
    match s64.checkedAdd(1 as i64) {
        Some(_) => { return 17 }
        None => {}
    }

    // 4) Mask8x16 bitmask methods.
    let a = simd.U8x16.splat(42 as u8)
    let m = a.eq(simd.U8x16.splat(42 as u8))
    if m.bitmask() != (65535 as u32) || !m.allTrue() { return 18 }
    return 0
}
"#;
    let stdout = run(source, "swisstable_churn_utf8_checked");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "swisstable_churn_utf8_checked_c");
    run_emitted_c_with_asan(&c_source, "swisstable_churn_utf8_checked_asan");
}

#[test]
fn async_suspend_with_owned_destructor_drops_once_under_asan() {
    let source = r#"
static mut DROPS: int = 0

struct Guard {
    id: int
}

@Destructor
func Guard.destroy(self: own Guard): void {
    unsafe {
        DROPS = DROPS + 1
    }
}

async func tick(x: int): int {
    return x + 10
}

async func hold_across_await(seed: int): int {
    let g = Guard { id: seed }
    let a = await tick(seed)
    let b = await tick(a)
    return b + g.id
}

func main(): int {
    let total = await hold_across_await(5)
    unsafe {
        if total != 30 {
            return 1
        }
        if DROPS != 1 {
            return 2
        }
    }
    return 0
}
"#;
    let stdout = run(source, "async_suspend_owned_drop_once");
    assert!(stdout.is_empty());
    let c_source = emit_c(source, "async_suspend_owned_drop_once_c");
    run_emitted_c_with_asan(&c_source, "async_suspend_owned_drop_once_asan");
}
