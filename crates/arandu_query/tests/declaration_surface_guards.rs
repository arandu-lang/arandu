#![allow(clippy::unwrap_used, clippy::expect_used)]
//! What importers observe of a file is its declarations: a body edit that
//! allocates new local symbols leaves the declaration surface equal, so no
//! importer is lowered again, while a signature change still reaches them.

use arandu_query::manifest::ProjectManifest;
use arandu_query::passes::lower_amir;
use arandu_query::vfs::{DirectoryListing, ModuleRoots};
use arandu_query::{scan_aru_entries, DatabaseImpl, RebuildLog, SourceFile, StableHash};
use salsa::Setter;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const MAIN: &str = "import app.lib as lib\n\nfunc twice(value: int): int {\n    return lib.api(value) * 2\n}\n\nfunc main(): int {\n    return twice(1)\n}\n";

/// `helper` gains `locals` new `let` bindings; `other` is public when
/// `exported`.
fn library(locals: usize, exported: bool) -> String {
    let mut helper = String::from("func helper(value: int): int {\n    let mut acc = value\n");
    for local in 1..=locals {
        helper.push_str(&format!(
            "    let extra_{local} = acc + {local}\n    acc = extra_{local}\n"
        ));
    }
    helper.push_str("    return acc\n}\n");
    let visibility = if exported { "public " } else { "" };
    format!(
        "{helper}\n{visibility}func other(value: int): int {{\n    let doubled = value * 2\n    return doubled\n}}\n\npublic func api(value: int): int {{\n    return helper(value) + other(1)\n}}\n"
    )
}

struct Package {
    db: DatabaseImpl,
    files: BTreeMap<String, SourceFile>,
    root: PathBuf,
}

impl Package {
    fn new(label: &str, db: DatabaseImpl, library: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "arandu-surface-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("main.aru"), MAIN).unwrap();
        fs::write(src.join("lib.aru"), library).unwrap();
        let mut db = db;
        let entries = scan_aru_entries(&src);
        let mut files = BTreeMap::new();
        for relative in &entries {
            let path = src.join(relative);
            let file = db.new_file(
                path.to_string_lossy().into_owned(),
                fs::read_to_string(&path).unwrap(),
            );
            files.insert(relative.clone(), file);
        }
        let listing = DirectoryListing::new(&db, Arc::new(src.clone()), Arc::new(entries));
        let roots = ModuleRoots::new(&db, "app".to_string(), Arc::new(src), None, listing);
        db.set_module_roots(roots);
        let manifest = ProjectManifest::new(
            &db,
            "app".to_string(),
            "0.0.1".to_string(),
            "src/main.aru".to_string(),
            String::new(),
            Arc::new(root.join("Arandu.toml")),
        );
        db.set_project_manifest(manifest);
        Self { db, files, root }
    }

    fn main(&self) -> SourceFile {
        self.files["main.aru"]
    }

    fn set_library(&mut self, text: String) {
        let file = self.files["lib.aru"];
        file.set_text(&mut self.db).to(Arc::from(text));
    }

    /// The lowered program, with its diagnostics.
    fn lower(&self) -> (blake3::Hash, Vec<String>) {
        let main = self.main();
        let hash = lower_amir(&self.db, main).value.stable_hash();
        let diagnostics =
            lower_amir::accumulated::<arandu_middle::db::DiagnosticsAccumulator>(&self.db, main)
                .into_iter()
                .map(|diagnostic| diagnostic.0.message.clone())
                .collect();
        (hash, diagnostics)
    }
}

impl Drop for Package {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn runs(log: &RebuildLog, query: &str) -> usize {
    log.count_executions_matching(&format!("{query}("))
}

#[test]
fn a_new_local_in_a_private_body_relowers_no_importer() {
    let (db, log) = DatabaseImpl::with_rebuild_log();
    let mut package = Package::new("local", db, &library(0, false));
    let (_, diagnostics) = package.lower();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    log.clear();

    package.set_library(library(2, false));
    let (incremental, diagnostics) = package.lower();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    // The units of the importing file keep theirs, its declaration context is
    // not linked again, and sibling units in the edited library reuse their
    // cached lowering thanks to item-relative body locals (RFC 0042 §8.13).
    assert_eq!(runs(&log, "runtime_unit"), 1, "{}", log.format_chain(false));
    assert_eq!(runs(&log, "local_declaration_context"), 0);
    // Units link the headers they reach (INC.3b), not the file's shared
    // import map.
    assert_eq!(runs(&log, "linked_imports"), 0);

    let cold = Package::new("local-cold", DatabaseImpl::new(), &library(2, false));
    assert_eq!(
        incremental,
        cold.lower().0,
        "warm lowering equals a cold one"
    );
}

/// The control: a declaration change still reaches the importer.
#[test]
fn a_signature_change_still_relowers_the_importer() {
    let (db, log) = DatabaseImpl::with_rebuild_log();
    let mut package = Package::new("signature", db, &library(0, false));
    let _ = package.lower();
    log.clear();

    package.set_library(library(0, true));
    let (incremental, _) = package.lower();
    assert!(
        runs(&log, "runtime_unit") >= 3,
        "{}",
        log.format_chain(false)
    );
    let cold = Package::new("signature-cold", DatabaseImpl::new(), &library(0, true));
    assert_eq!(incremental, cold.lower().0);
}

/// Repeated local edits keep the warm result equal to a cold build: what the
/// surface leaves out is never read stale.
#[test]
fn successive_local_edits_lower_to_the_bytes_of_a_cold_build() {
    let mut package = Package::new("successive", DatabaseImpl::new(), &library(0, false));
    let _ = package.lower();
    for locals in [3, 1, 4, 0] {
        package.set_library(library(locals, false));
        let (incremental, diagnostics) = package.lower();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let cold = Package::new(
            "successive-cold",
            DatabaseImpl::new(),
            &library(locals, false),
        );
        assert_eq!(incremental, cold.lower().0, "{locals} locals");
    }
}

/// Regression: item-relative body locals calling a generic function that
/// returns a struct must keep `decl_type_id` on every composed instance symbol.
#[test]
fn body_locals_calling_generic_struct_return_preserve_instance_decl_types() {
    let source = r#"
struct Pair<T> {
    first: T,
    second: T,
}

func make_pair<T>(x: T, y: T): Pair<T> {
    let a = x
    let b = y
    return Pair { first: a, second: b }
}

func prelude(n: int): int {
    let x = n + 1
    let y = x + 2
    return y
}

func main(): int {
    let p = make_pair<int>(10, 20)
    return p.first + p.second + prelude(1)
}
"#;
    let mut db = DatabaseImpl::new();
    let file = db.new_file("generic_pair.aru".to_string(), source.to_string());
    let program = arandu_query::runtime::runtime_program(&db, file);
    assert!(
        program.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        program.diagnostics
    );
    assert!(
        !program.instances.is_empty(),
        "expected instantiated generic function"
    );
    for (sym, key) in &program.instances {
        assert!(
            program
                .artifacts
                .type_check
                .type_info
                .decl_type_id(*sym)
                .is_some(),
            "missing decl_type_id for instance {sym:?} ({key:?})"
        );
    }
}

/// Regression: a function with `comptime` (falling back to file coordinates)
/// must not use a truncated item-relative `SymbolTable` that collides with
/// monomorphized instances allocated during lowering.
#[test]
fn comptime_body_with_locals_does_not_collide_with_generic_instances() {
    let source = r#"
struct Entry {
    code: int,
}

const TABLE: [3]Entry = [Entry { code: 1 }, Entry { code: 2 }, Entry { code: 3 }]

func wrap<T>(x: T): T {
    let kept = x
    return kept
}

func earlier(v: int): int {
    let a = v + 1
    let b = a + 2
    return b
}

func main(): int {
    let v = comptime TABLE[1..3]
    let total = earlier(v[0].code) + v[1].code
    return wrap<int>(total)
}
"#;
    let mut db = DatabaseImpl::new();
    let file = db.new_file("comptime_locals.aru".to_string(), source.to_string());
    let program = arandu_query::runtime::runtime_program(&db, file);
    assert!(
        program.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        program.diagnostics
    );
    let main_funcs: Vec<_> = program
        .artifacts
        .amir
        .funcs
        .iter()
        .filter(|func| {
            program
                .artifacts
                .type_check
                .symbols
                .try_get(func.symbol)
                .is_some_and(|sym| sym.name == "main")
        })
        .collect();
    assert_eq!(main_funcs.len(), 1, "expected a single main function");
    for (sym, key) in &program.instances {
        let info = program
            .artifacts
            .type_check
            .symbols
            .try_get(*sym)
            .expect("instance symbol registered");
        assert!(
            matches!(info.kind, arandu_middle::SymbolKind::Func),
            "instance {sym:?} ({key:?}) collided with non-function symbol {info:?}"
        );
    }
}

/// Regression: an imported module whose functions each carry their own
/// item-relative body locals exercises repeated `file_view` composition and
/// `assert_registered_like` in `compose.rs`.
#[test]
fn imported_module_with_multiple_body_local_functions_composes_cleanly() {
    let lib = r#"
public func first(value: int): int {
    let a = value + 1
    let b = a * 2
    let c = b - 3
    return c
}

public func second(value: int): int {
    let x = value * 3
    let y = x + 4
    let z = y - 1
    return z
}

public func api(value: int): int {
    return first(value) + second(value)
}
"#;
    let package = Package::new("multi-locals", DatabaseImpl::new(), lib);
    let program = arandu_query::runtime::runtime_program(&package.db, package.main());
    assert!(
        program.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        program.diagnostics
    );
    assert!(
        program.artifacts.amir.funcs.len() >= 4,
        "expected main, twice, api, first, second to be composed"
    );
}
