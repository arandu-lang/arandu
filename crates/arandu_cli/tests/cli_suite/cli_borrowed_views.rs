//! BV.3 product regressions for safe Slice/String views.
#![allow(clippy::expect_used)]

use std::fs;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn workspace_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn invoke(mode: &str, source: &str) -> Output {
    invoke_with_args(mode, source, &[])
}

fn invoke_with_args(mode: &str, source: &str, extra_args: &[&str]) -> Output {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "arandu-borrowed-view-{}-{id}.aru",
        std::process::id()
    ));
    fs::write(&path, source).expect("write borrowed-view fixture");
    let mut command = Command::new(env!("CARGO_BIN_EXE_arandu_cli"));
    command
        .current_dir(workspace_root())
        .args([mode, path.to_str().expect("UTF-8 temp path")])
        .args(extra_args);
    let output = command.output().expect("run Arandu check");
    let _ = fs::remove_file(path);
    output
}

fn check(source: &str) -> Output {
    invoke("check", source)
}

#[cfg(unix)]
#[test]
fn directory_name_bytes_preserve_non_utf8_host_names() {
    use std::os::unix::ffi::OsStringExt;

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let directory =
        std::env::temp_dir().join(format!("arandu-non-utf8-dir-{}-{id}", std::process::id()));
    fs::create_dir(&directory).expect("create non-UTF-8 name test directory");
    if let Err(err) = fs::write(
        directory.join(std::ffi::OsString::from_vec(vec![0xff])),
        b"",
    ) {
        let _ = fs::remove_dir_all(&directory);
        // APFS/HFS+ on macOS rejects invalid UTF-8 filenames at the kernel level (EILSEQ = 92).
        if cfg!(target_os = "macos") && err.raw_os_error() == Some(92) {
            return;
        }
        panic!("create non-UTF-8 filename: {err:?}");
    }
    let directory = directory.to_str().expect("UTF-8 temp directory");
    let source = format!(
        r#"module tests.borrowed_views.non_utf8_directory_name
import std.core.mem as mem
import std.core.slice as slice
import std.fs as fs

@Effects(FileRead, Foreign)
func main(): int {{
    match fs.readDir("{directory}") {{
        Ok(listing) => {{
            if listing.len() != 1 as usize {{ return 1 }}
            let name = listing.name(0 as usize)
            if slice.len<u8>(name) != 1 as usize {{ return 2 }}
            let first = unsafe {{ mem.ptrRead<u8>(slice.asPtr<u8>(name)) }}
            if first as int != 255 {{ return 3 }}
            let text = listing.nameStr(0 as usize)
            if *text != "�" {{ return 4 }}
            return 0
        }}
        Err(_) => {{ return 5 }}
    }}
}}
"#
    );
    let output = invoke("run", &source);
    let _ = fs::remove_dir_all(directory);
    assert_eq!(
        output.status.code(),
        Some(0),
        "directory listing did not preserve raw name bytes: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    if !Command::new("gcc")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    fs::create_dir(directory).expect("recreate non-UTF-8 name test directory");
    fs::write(
        std::path::Path::new(directory).join(std::ffi::OsString::from_vec(vec![0xff])),
        b"",
    )
    .expect("recreate non-UTF-8 filename");
    let emitted = invoke_with_args("emit-c", &source, &["--layout=host"]);
    assert!(
        emitted.status.success(),
        "C emission failed: {}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let stem = std::env::temp_dir().join(format!("arandu-non-utf8-c-{}-{id}", std::process::id()));
    let c_file = stem.with_extension("c");
    fs::write(&c_file, &emitted.stdout).expect("write generated C");
    let compiled = Command::new("gcc")
        .arg(&c_file)
        .arg("-o")
        .arg(&stem)
        .args(arandu_middle::TargetSpec::for_host().cc_link_args())
        .output()
        .expect("compile generated C");
    assert!(
        compiled.status.success(),
        "C compilation failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let executed = Command::new(&stem)
        .current_dir(workspace_root())
        .output()
        .expect("run generated C");
    let _ = fs::remove_file(c_file);
    let _ = fs::remove_file(stem);
    assert_eq!(
        executed.status.code(),
        Some(0),
        "C directory listing did not preserve raw name bytes: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
}

#[test]
fn top_level_write_rejects_absolute_paths_outside_its_directory_capability() {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "arandu-absolute-write-rejected-{}-{id}",
        std::process::id()
    ));
    let path_text = path.to_str().expect("UTF-8 temp path").replace('\\', "/");
    let source = format!(
        r#"module tests.borrowed_views.absolute_write_rejected
import std.fs as fs

@Effects(FileWrite, Foreign)
func main(): int {{
    match fs.write("{path_text}", "must not be written") {{
        Ok(_) => {{ return 1 }}
        Err(_) => {{ return 0 }}
    }}
}}
"#
    );
    let output = invoke("run", &source);
    assert_eq!(
        output.status.code(),
        Some(0),
        "absolute path unexpectedly escaped the current-directory capability: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!path.exists(), "absolute output path was created");
}

const DIRECTORY_NAME_VIEWS_SOURCE: &str = r#"module tests.borrowed_views.directory_multiple_names
import std.fs as fs

@Effects(FileRead, Foreign)
func main(): int {
    match fs.readDir(".") {
        Ok(listing) => {
            if listing.len() < 2 { return 1 }
            let first = listing.nameStr(0)
            let second = listing.nameStr(1)
            if *first == *second { return 2 }
            return 0
        }
        Err(_) => { return 3 }
    }
}
"#;

#[test]
fn vec_slice_is_a_zero_copy_borrowed_view() {
    let output = check(
        r#"module tests.borrowed_views.valid
import std.alloc.vec as vec
import std.core.slice as slice

func main(): int {
    let mut values = vec.Vec<int>.new()
    values.push(7)
    let view = values.asSlice()
    return slice.len<int>(view) as int
}
"#,
    );
    assert!(
        output.status.success(),
        "valid borrowed slice rejected: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jit_executes_slice_len_through_the_public_api() {
    let output = invoke(
        "run",
        r#"module tests.borrowed_views.run
import std.alloc.vec as vec
import std.core.slice as slice

func main(): int {
    let mut values = vec.Vec<int>.new()
    values.push(7)
    let view = values.asSlice()
    return slice.len<int>(view) as int
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "JIT slice execution failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn tcp_zero_length_raw_io_does_not_call_the_host() {
    let output = invoke(
        "run",
        r#"module tests.borrowed_views.tcp_zero_length
import std.net as net

func main(): int {
    let mut stream = net.RawTcpStream.connect(0)
    let nilbuf: ptr[u8] = nil
    unsafe { stream.read(nilbuf, 0) }
    unsafe { stream.write(nilbuf, 0) }
    unsafe { stream.readAsync(nilbuf, 0) }
    unsafe { stream.writeAsync(nilbuf, 0) }
    stream.close()
    match net.TcpListener.bind(0) {
        Ok(mut listener) => {
            listener.close()
            listener.close()
            return 0
        }
        Err(_) => { return 5 }
    }
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "zero-length TCP I/O should not consult the invalid host handle: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A `mut []T` field read through a reference is reborrowed, as Rust
/// reborrows `&mut *self.buf`, instead of being moved out of it (O016).
#[test]
fn mut_slice_field_is_reborrowed_through_a_reference() {
    let output = invoke(
        "run",
        r#"module tests.views.reborrow
import std.alloc.vec as vec

struct Buf { data: mut []int, len: int }

func total(view: []int): int {
    let mut sum = 0
    let mut i: usize = 0
    while i < view.len() {
        sum = sum + view[i]
        i = i + 1
    }
    return sum
}

func Buf.sum(self: ref Buf): int { return total(self.data) + total(self.data) }

func Buf.bump(self: mut ref Buf): void { self.data[0] = self.data[0] + 1 }

func main(): int {
    let mut storage = vec.Vec<int>.new()
    storage.push(1)
    storage.push(2)
    let mut b = Buf { data: storage.asMutSlice(), len: 2 }
    b.bump()
    return b.sum() - 8
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jit_formatter_writes_string_bytes_and_rejects_partial_write() {
    let output = invoke(
        "run",
        r#"module tests.formatter.write_string
import std.core.fmt as fmt
import std.alloc.vec as vec

func main(): int {
    let mut storage = vec.Vec<u8>.new()
    let mut i: uint = 0
    while i < 5 {
        storage.push(0 as u8)
        i = i + 1
    }
    let mut writer = fmt.Formatter.new(storage.asMutSlice())
    match writer.writeStr("hey") {
        Ok(3) => {}
        _ => { return 1 }
    }
    let view = writer.asSlice()
    if view[0] != (104 as u8) || view[1] != (101 as u8) || view[2] != (121 as u8) {
        return 2
    }
    if writer.len() != 3 { return 3 }
    match writer.writeStr("bye") {
        Err(_) => {}
        _ => { return 4 }
    }
    let view2 = writer.asSlice()
    if writer.len() != 3 || view2[0] != (104 as u8) { return 5 }
    return 0
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "JIT formatter string write failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jit_string_truncate_preserves_utf8_boundaries() {
    let output = invoke(
        "run",
        r#"module tests.string.truncate_utf8
import std.alloc.string as strings

func main(): int {
    let mut value = strings.String.from("aéz")
    value.truncate(2)
    if value.len() != 4 { return 1 }
    value.truncate(3)
    if value.len() != 3 || value.asStr() != "aé" { return 2 }
    value.truncate(0)
    if value.len() != 0 { return 3 }
    return 0
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "JIT UTF-8 truncate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jit_interpolates_borrowed_str_without_explicit_dereference() {
    let output = invoke(
        "run",
        r#"module tests.string.interpolate_borrowed_str
import std.alloc.string as strings
import std.core.io as io

func main(): int {
    let owner = strings.String.from("borrowed-view")
    let view = owner.asStr()
    io.println("value=${view}")
    return 0
}
"#,
    );

    assert_eq!(
        output.status.code(),
        Some(0),
        "interpolation of `ref str` should compile and run without `*`: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "value=borrowed-view\n"
    );
}

#[test]
fn jit_executes_borrowed_element_and_subslice() {
    let output = invoke("run", include_str!("../fixtures/borrowed_views_bv3.aru"));
    assert_eq!(
        output.status.code(),
        Some(8),
        "JIT borrowed element/subslice failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jit_strided_view_rejects_offsets_outside_ptr_offset_range() {
    let output = invoke(
        "run",
        r#"module tests.borrowed_views.stride_overflow
import std.alloc.vec as vec
import std.core.slice as slice
import std.math.view as view

func main(): int {
    let mut backing = vec.Vec<int>.new()
    backing.push(1)
    let raw = slice.asPtr<int>(backing.asSlice())
    let matrix = unsafe { view.ArrayView.fromRaw<int>(raw, 2, 2, 2147483647, 1) }
    let result = matrix.ptrAt(1, 1)
    let nullp: ptr[int] = nil
    if result == nullp { return 0 }
    if matrix.get(1, 1) is Option.Some(_) { return 2 }
    if matrix.slice(1, 1, 1, 1) is Option.Some(_) { return 3 }
    let huge = unsafe { view.ArrayView.fromRaw<int>(raw, 4294967295 as uint, 2, 1, 1) }
    if huge.len() != (4294967295 as uint) { return 4 }
    let mut writable = unsafe { view.ArrayViewMut.fromRaw<int>(raw, 2, 2, 2147483647, 1) }
    if writable.set(1, 1, 9) { return 5 }
    if writable.sliceMut(1, 1, 1, 1) is Option.Some(_) { return 6 }
    return 1
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "JIT strided view overflow check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn jit_indexes_a_slice_stored_in_a_struct_field() {
    for optimized in [false, true] {
        let extra_args = if optimized { &["--opt"][..] } else { &[] };
        let output = invoke_with_args(
            "run",
            include_str!("../fixtures/struct_slice_field.aru"),
            extra_args,
        );
        assert_eq!(
            output.status.code(),
            Some(7),
            "optimized={optimized}: JIT struct slice indexing failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn live_slice_blocks_owner_reallocation() {
    let output = check(
        r#"module tests.borrowed_views.reallocation
import std.alloc.vec as vec
import std.core.slice as slice

func main(): int {
    let mut values = vec.Vec<int>.new()
    values.push(1)
    let view = values.asSlice()
    values.push(2)
    return slice.len<int>(view) as int
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "reallocation with live view passed"
    );
    assert!(
        stderr.contains("O002") || stderr.contains("O003"),
        "expected ownership conflict, got: {stderr}"
    );
}

#[test]
fn slice_of_local_owner_cannot_escape() {
    let output = check(
        r#"module tests.borrowed_views.escape
import std.alloc.vec as vec

func escape(): []int {
    let mut values = vec.Vec<int>.new()
    values.push(1)
    return values.asSlice()
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "dangling slice escaped");
    assert!(stderr.contains("O010"), "expected O010, got: {stderr}");
}

#[test]
fn jit_consumes_string_from_free_and_associated_ctor() {
    // `from` is a soft keyword: it must work as both a local free function
    // and the associated constructor (`strings.String.from`).
    let output = invoke(
        "run",
        r#"module tests.borrowed_views.string_from
import std.alloc.string as strings

func from(s: str): strings.String {
    return strings.String.from(s)
}

func main(): int {
    let a = from("free")
    let b = strings.String.from("associated")
    let lenA = a.len()
    let lenB = b.len()
    if lenA != 4 {
        return 10
    }
    if lenB != 10 {
        return 11
    }
    return 12
}
"#,
    );
    let code = output.status.code();
    assert_eq!(
        code,
        Some(12),
        "JIT String.from (free/associated) failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn string_views_block_mutation() {
    let output = check(
        r#"module tests.borrowed_views.string
import std.alloc.string as strings
import std.core.slice as slice

func main(): int {
    let mut text = strings.String.new()
    let bytes = text.asBytes()
    text.pushScalar('a')
    return slice.len<u8>(bytes) as int
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "String mutated with a live byte view"
    );
    assert!(
        stderr.contains("O002") || stderr.contains("O003"),
        "expected ownership conflict, got: {stderr}"
    );
}

#[test]
fn method_autoref_rejects_an_immutable_value_receiver() {
    let output = check(
        r#"module tests.borrowed_views.immutable_method_receiver
import std.alloc.string as strings

func main(): int {
    let text = strings.String.new()
    text.pushScalar('a')
    return 0
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "immutable receiver was mutably borrowed"
    );
    assert!(
        stderr.contains("T026") && stderr.contains("cannot mutably borrow"),
        "expected exclusive receiver diagnostic, got: {stderr}"
    );
}

#[test]
fn generic_method_autoref_rejects_an_immutable_value_receiver() {
    let output = check(
        r#"module tests.borrowed_views.immutable_generic_method_receiver
import std.alloc.vec as vec

func main(): int {
    let values = vec.Vec<int>.new()
    values.push<int>(1)
    return 0
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "immutable generic receiver was mutably borrowed"
    );
    assert!(
        stderr.contains("T026") && stderr.contains("cannot mutably borrow"),
        "expected exclusive receiver diagnostic, got: {stderr}"
    );
}

#[test]
fn method_autoref_accepts_a_mutable_value_receiver() {
    let output = check(
        r#"module tests.borrowed_views.mutable_method_receiver
import std.alloc.string as strings

func main(): int {
    let mut text = strings.String.new()
    text.pushScalar('a')
    return 0
}
"#,
    );
    assert!(
        output.status.success(),
        "mutable receiver was rejected: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn method_receiver_accepts_an_immutable_exclusive_reference_binding() {
    let output = check(
        r#"module tests.borrowed_views.exclusive_reference_receiver
import std.alloc.string as strings

func main(): int {
    let mut text = strings.String.new()
    let alias = &mut text
    alias.pushScalar('a')
    return 0
}
"#,
    );
    assert!(
        output.status.success(),
        "exclusive reference receiver was rejected: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn owned_path_join_runs_and_destroys_its_buffer() {
    let output = invoke(
        "run",
        r#"module tests.borrowed_views.owned_path_join
import std.path as path
import std.alloc.string as strings

func main(): int {
    let base = path.Path.from("/tmp")
    let joined: strings.String = base.joinOwned("owned")
    let s: str = joined.asStr()
    let leaf = path.Path.from(s).fileName()
    if leaf.asStr() != "owned" {
        return 1
    }
    return 0
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "owned path join failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn directory_name_views_coexist_without_mutating_the_listing() {
    let output = invoke("run", DIRECTORY_NAME_VIEWS_SOURCE);
    assert_eq!(
        output.status.code(),
        Some(0),
        "two directory name views failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn c_backend_directory_name_views_coexist() {
    if !Command::new("gcc")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    let emitted = invoke_with_args("emit-c", DIRECTORY_NAME_VIEWS_SOURCE, &["--layout=host"]);
    assert!(
        emitted.status.success(),
        "C emission failed: {}",
        String::from_utf8_lossy(&emitted.stderr)
    );
    let generated_c = String::from_utf8_lossy(&emitted.stdout);
    assert!(
        generated_c.contains("names_total_len > SIZE_MAX - additional_names")
            && generated_c.contains("blob_len > INT32_MAX")
            && generated_c.contains("entries_cap * 2 > SIZE_MAX / sizeof(ArHostDirEntry)")
            && generated_c.contains("readdir_error = errno")
            && generated_c.contains("ar_pal_readdir_open")
            && generated_c.contains("if (ferror(f))")
            && generated_c.contains("int extra = fgetc(f)"),
        "C std.fs host runtime must guard buffer bounds and report read failures"
    );
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let stem = std::env::temp_dir().join(format!(
        "arandu-directory-names-{}-{id}",
        std::process::id()
    ));
    let c_file = stem.with_extension("c");
    fs::write(&c_file, &emitted.stdout).expect("write C source");
    let compiled = Command::new("gcc")
        .arg(&c_file)
        .arg("-o")
        .arg(&stem)
        .args(arandu_middle::TargetSpec::for_host().cc_link_args())
        .output()
        .expect("compile emitted C");
    assert!(
        compiled.status.success(),
        "C compilation failed: {}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let executed = Command::new(&stem)
        .current_dir(workspace_root())
        .output()
        .expect("run emitted C");
    let _ = fs::remove_file(c_file);
    let _ = fs::remove_file(stem);
    assert_eq!(
        executed.status.code(),
        Some(0),
        "C directory name views failed: {}",
        String::from_utf8_lossy(&executed.stderr)
    );
}

#[test]
fn directory_name_view_blocks_listing_destruction() {
    let output = check(
        r#"module tests.borrowed_views.directory
import io
import std.fs as fs

@Effects(FileRead, Foreign)
func main(): int {
    match fs.readDir(".") {
        Ok(mut listing) => {
            let name = listing.nameStr(0)
            let _, _ = listing.close()
            io.println(*name)
        }
        Err(_) => {}
    }
    return 0
}
"#,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "dangling directory name view passed"
    );
    assert!(
        stderr.contains("O002") || stderr.contains("O003"),
        "expected ownership conflict, got: {stderr}"
    );
}

#[test]
fn jit_appends_utf8_and_reads_string_view() {
    let output = invoke(
        "run",
        r#"module tests.borrowed_views.string_run
import std.alloc.string as strings
import std.core.result as core_result

func main(): int {
    let mut value = strings.String.new()
    if !value.tryPushStr("olá").isOk() {
        return 1
    }
    let view = value.asStr()
    if view == "olá" {
        return value.len() as int
    }
    return 2
}
"#,
    );
    assert_eq!(
        output.status.code(),
        Some(4),
        "JIT String.pushStr/asStr failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn c_backend_erases_view_intrinsics_to_the_ptr_len_abi() {
    let output = invoke(
        "emit-c",
        r#"module tests.borrowed_views.c_backend
import std.alloc.vec as vec
import std.core.slice as slice

func main(): int {
    let mut values = vec.Vec<int>.new()
    values.push(5)
    let view = values.asSlice()
    return slice.len<int>(view) as int
}
"#,
    );
    assert!(
        output.status.success(),
        "C emission failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let c = String::from_utf8_lossy(&output.stdout);
    assert!(
        c.matches("sliceFromRaw").count() <= 1,
        "slice constructor remained as a runtime call"
    );
    assert!(
        c.contains("ArType_Slice_"),
        "slice ABI type was not emitted"
    );
    assert!(
        !c.contains("*(T**)((uint8_t*)"),
        "generic field templates leaked into a monomorphic C function"
    );
}

#[test]
fn byte_views_of_static_literals_may_be_returned() {
    // A literal materialized in a local only holds a descriptor of static
    // bytes; returning `asBytes("")` from a match arm is not a stack escape.
    let output = check(
        r#"module tests.borrowed_views.static_literal
import std.core.slice as slice
import std.core.str as strings

func lineSlice(h: []u8, start: usize, n: usize): []u8 {
    match slice.subslice<u8>(h, start, n) {
        Option.Some(s) => { return s }
        Option.None => { return strings.asBytes("") }
    }
}

func main(): int { return slice.len<u8>(lineSlice(strings.asBytes("abc"), 1, 1)) as int - 1 }
"#,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn byte_views_of_owned_strings_still_cannot_escape() {
    // Built text is an owned `String`: its view cannot outlive the function
    // (O010), and it cannot be stored where a `str` view lives (T002).
    for (source, code) in [
        (
            "import std.core.str as strings\nfunc f(n: int): []u8 {\n    let s = \"v=${n}\"\n    return strings.asBytes(s)\n}\nfunc main(): int { return 0 }\n",
            "O010",
        ),
        (
            "import std.core.str as strings\nfunc f(flag: bool, n: int): []u8 {\n    let mut s = \"static\"\n    if flag { s = \"v=${n}\" }\n    return strings.asBytes(s)\n}\nfunc main(): int { return 0 }\n",
            "T002",
        ),
    ] {
        let output = check(source);
        assert!(!output.status.success(), "owned view escaped:\n{source}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(code));
    }
}

#[test]
fn vec_as_mut_slice_indexed_write_persists_under_release_optimization() {
    let source = r#"module tests.borrowed_views.mut_slice_release
import std.alloc.vec as vec

func writeAt(v: mut ref vec.Vec<int>, idx: usize, val: int): void {
    let mut sl = v.asMutSlice()
    sl[idx] = val
    sl[0 as usize] = val + 5
}

func main(): int {
    let mut v = vec.Vec<int>.new()
    v.push(1)
    v.push(2)
    v.push(3)
    writeAt(mut ref v, 2 as usize, 37)
    let a = v.getCopy(0 as usize) ?? -1
    let b = v.getCopy(2 as usize) ?? -1
    if a == 42 && b == 37 { return 0 }
    return 1
}
"#;
    let output = invoke_with_args("run", source, &["--opt"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "asMutSlice write in --opt JIT must persist: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let proj =
        std::env::temp_dir().join(format!("arandu_cli_mut_slice_rel_{}", std::process::id()));
    let _ = fs::remove_dir_all(&proj);
    fs::create_dir_all(proj.join("src")).expect("create temp pkg");
    fs::write(
        proj.join("arandu.toml"),
        "name = \"mut_slice_rel\"\nversion = \"0.1.0\"\nentry = \"src/main.aru\"\n",
    )
    .expect("write manifest");
    fs::write(
        proj.join("src/main.aru"),
        source.replacen("tests.borrowed_views.mut_slice_release", "mut_slice_rel", 1),
    )
    .expect("write main.aru");
    let build = Command::new(env!("CARGO_BIN_EXE_arandu_cli"))
        .current_dir(&proj)
        .env("ARANDU_STDLIB", workspace_root().join("stdlib"))
        .args(["build", "--release", "--no-daemon"])
        .output()
        .expect("run release build");
    assert!(
        build.status.success(),
        "release build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let mut stack = vec![proj.join("target/release")];
    let mut state_file = None;
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) == Some("build-state.json") {
                state_file = Some(p);
                break;
            }
        }
        if state_file.is_some() {
            break;
        }
    }
    let state_path = state_file.expect("locate release build-state.json");
    let state: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&state_path).expect("read release build-state.json"),
    )
    .expect("parse release build-state.json");
    let bin = state_path
        .parent()
        .expect("state dir")
        .join(state["artifact"].as_str().expect("artifact path"));
    let run_bin = Command::new(&bin).output().expect("execute release binary");
    let _ = fs::remove_dir_all(&proj);
    assert_eq!(
        run_bin.status.code(),
        Some(0),
        "asMutSlice write in AOT --release must persist"
    );
}
