//! Project graph discovery, manifest validation, and Salsa context initialization.

use crate::output::errln;
use std::fs;
use std::path::{Path, PathBuf};

use arandu_query::{
    DirectoryListing, LocalPackageGraph, MANIFEST_FILENAME, ManifestError, ManifestSpelling,
    ModuleRoots, ProjectManifest, StdlibResolveOpts, StdlibRoot, ensure_toolchain_compatible,
    register_manifest, resolve_stdlib_root, scan_aru_entries,
};

use super::lock::synchronize_lockfile;
use super::module_map::install_package_module_map;
use crate::manifest_io::{find_manifest, load_manifest};

/// CLI version string (mirrors package version).
pub const ARANDU_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Canonical root target kind used in stable tooling identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Bin,
    Lib,
    Component,
}

impl TargetKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bin => "bin",
            Self::Lib => "lib",
            Self::Component => "component",
        }
    }
}

impl std::fmt::Display for TargetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved package context for project-mode commands.
pub struct ProjectContext {
    pub root: PathBuf,
    pub manifest_path: PathBuf,
    /// Live Salsa input — kept so dependents can re-query fingerprint/entry.
    pub manifest: ProjectManifest,
    pub entry_path: PathBuf,
    /// Resolved stdlib root (cascade); available for doctor/logs.
    pub stdlib: StdlibRoot,
    /// Platform-native, verified global package cache.
    pub cache: arandu_query::CacheLayout,
    pub lockfile: arandu_query::Lockfile,
    pub name: String,
    pub version: String,
    pub entry_rel: String,
    /// Canonical root target kind used in stable tooling identities.
    pub target_kind: TargetKind,
    /// Root directories of every package in the local graph (root + path deps).
    pub package_roots: Vec<PathBuf>,
    /// Deterministic filesystem closure consumed by native compilation.
    pub build_inputs: Vec<crate::incremental::IncrementalInput>,
}

/// Explicit CLI target selection (`--lib`, `--bin`, or `--bin=<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSelection {
    Lib,
    Bin(Option<String>),
}

/// Explicit LLVM LTO mode for multi-CGU host builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlvmLtoMode {
    None,
    Thin,
}

impl LlvmLtoMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Thin => "thin",
        }
    }
}

/// Shared flags for project / doctor commands.
#[derive(Debug, Clone, Default)]
pub struct ProjectFlags {
    pub ctfe_limits: arandu_query::ctfe::CtfeLimits,
    pub stdlib_path: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub release: bool,
    pub size: bool,
    pub freestanding: bool,
    pub verbose: bool,
    pub locked: bool,
    pub offline: bool,
    /// Promote warnings to errors at the driver boundary (like rustc `-D warnings`).
    pub warnings_as_errors: bool,
    /// Explicit authority to publish a changed graph containing remote code.
    pub accept_lock: bool,
    pub color: crate::args::ColorChoice,
    pub target: Option<String>,
    /// Target CPU preset or microarchitecture (`baseline`, `native`, `x86-64-v2`, `x86-64-v3`, `x86-64-v4`, ...).
    pub cpu: Option<String>,
    /// Comma-separated target ISA feature overrides (`+avx2,+fma,-bmi1`).
    pub target_feature: Option<String>,
    /// Number of LLVM codegen units for host `-b llvm` executable builds.
    pub codegen_units: Option<usize>,
    /// LTO mode for multi-CGU host `-b llvm` executable builds.
    pub lto: Option<LlvmLtoMode>,
    pub quiet: bool,
    /// `obj` or `llvm-ir`. Bare-metal LLVM builds default to an object file.
    pub emit: Option<String>,
    /// `staticlib` archives the object. The compiler does not guess an ELF.
    pub crate_type: Option<String>,
    /// User-supplied linker script. Absent means no final ELF is produced.
    pub linker_script: Option<PathBuf>,
    /// Explicit `-o` path for the selected artifact.
    pub output: Option<PathBuf>,
    /// Explicit target override when a package defines multiple targets (`--lib` / `--bin`).
    pub target_selection: Option<TargetSelection>,
    /// Explicit runtime contract evaluation mode (`--contracts=<mode>`).
    pub contracts: Option<arandu_base::lang::ContractMode>,
}

impl ProjectFlags {
    /// Effective runtime contract evaluation mode for this invocation:
    /// defaults to `Enforce` in dev/test and neutral `Ignore` in release/size.
    #[must_use]
    pub fn effective_contract_mode(
        &self,
        is_release_profile: bool,
    ) -> arandu_base::lang::ContractMode {
        self.contracts.unwrap_or(if is_release_profile {
            arandu_base::lang::ContractMode::Ignore
        } else {
            arandu_base::lang::ContractMode::Enforce
        })
    }
}

fn missing_option_value(args: &[String], index: usize) -> bool {
    match args.get(index + 1).map(String::as_str) {
        None | Some("") => true,
        Some(value) => value.starts_with('-'),
    }
}

/// Parse `--stdlib-path=…` / `--stdlib-path …` / `--release` / `-v` from leftover args.
pub fn parse_project_flags(args: &[String]) -> Result<(ProjectFlags, Vec<String>), String> {
    let mut flags = ProjectFlags::default();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--stdlib-path=") {
            if v.is_empty() {
                return Err("--stdlib-path requires a directory argument".into());
            }
            flags.stdlib_path = Some(PathBuf::from(v));
        } else if a == "--stdlib-path" {
            if missing_option_value(args, i) {
                return Err("--stdlib-path requires a directory argument".into());
            }
            i += 1;
            flags.stdlib_path = Some(PathBuf::from(&args[i]));
        } else if let Some(v) = a.strip_prefix("--cache-dir=") {
            if v.is_empty() {
                return Err("--cache-dir requires a directory argument".into());
            }
            flags.cache_dir = Some(PathBuf::from(v));
        } else if a == "--cache-dir" {
            if missing_option_value(args, i) {
                return Err("--cache-dir requires a directory argument".into());
            }
            i += 1;
            flags.cache_dir = Some(PathBuf::from(&args[i]));
        } else if a == "--release" {
            flags.release = true;
        } else if a == "--size" || a == "-Oz" {
            flags.size = true;
        } else if a == "--freestanding" {
            flags.freestanding = true;
        } else if a == "-v" || a == "--verbose" {
            flags.verbose = true;
        } else if a == "--locked" {
            flags.locked = true;
        } else if a == "--offline" {
            flags.offline = true;
        } else if a == "--frozen" {
            flags.locked = true;
            flags.offline = true;
        } else if a == "--accept" {
            flags.accept_lock = true;
        } else if a == "-Werror" || a == "--warnings-as-errors" {
            flags.warnings_as_errors = true;
        } else if a == "--no-color" {
            flags.color = crate::args::ColorChoice::Never;
        } else if a == "--color=always" {
            flags.color = crate::args::ColorChoice::Always;
        } else if a == "--color=never" {
            flags.color = crate::args::ColorChoice::Never;
        } else if a == "--color=auto" {
            flags.color = crate::args::ColorChoice::Auto;
        } else if a == "--color" {
            if missing_option_value(args, i) {
                return Err("--color requires an argument (use auto|always|never)".into());
            }
            i += 1;
            match args[i].as_str() {
                "always" => flags.color = crate::args::ColorChoice::Always,
                "never" => flags.color = crate::args::ColorChoice::Never,
                "auto" => flags.color = crate::args::ColorChoice::Auto,
                other => {
                    return Err(format!(
                        "unknown --color option: '{other}' (use auto|always|never)"
                    ));
                }
            }
        } else if let Some(v) = a.strip_prefix("--color=") {
            return Err(format!(
                "unknown --color option: '{v}' (use auto|always|never)"
            ));
        } else if let Some(v) = a.strip_prefix("--cpu=") {
            if v.is_empty() {
                return Err("--cpu requires a CPU or ISA level".into());
            }
            flags.cpu = Some(v.to_string());
        } else if a == "--cpu" {
            if missing_option_value(args, i) {
                return Err("--cpu requires a CPU or ISA level".into());
            }
            i += 1;
            flags.cpu = Some(args[i].clone());
        } else if let Some(v) = a.strip_prefix("--target-feature=") {
            if v.is_empty() {
                return Err("--target-feature requires comma-separated features".into());
            }
            flags.target_feature = Some(v.to_string());
        } else if a == "--target-feature" {
            if i + 1 >= args.len() || args[i + 1].is_empty() {
                return Err("--target-feature requires comma-separated features".into());
            }
            i += 1;
            flags.target_feature = Some(args[i].clone());
        } else if let Some(v) = a.strip_prefix("--codegen-units=") {
            let parsed = v
                .parse::<usize>()
                .ok()
                .filter(|&n| (1..=256).contains(&n))
                .ok_or("--codegen-units requires an integer between 1 and 256")?;
            flags.codegen_units = Some(parsed);
        } else if a == "--codegen-units" {
            if missing_option_value(args, i) {
                return Err("--codegen-units requires an integer between 1 and 256".into());
            }
            i += 1;
            let parsed = args[i]
                .parse::<usize>()
                .ok()
                .filter(|&n| (1..=256).contains(&n))
                .ok_or("--codegen-units requires an integer between 1 and 256")?;
            flags.codegen_units = Some(parsed);
        } else if let Some(v) = a.strip_prefix("--lto=") {
            flags.lto = Some(match v {
                "thin" => LlvmLtoMode::Thin,
                "none" => LlvmLtoMode::None,
                _ => return Err("--lto accepts thin or none".into()),
            });
        } else if a == "--lto" {
            if missing_option_value(args, i) {
                return Err("--lto accepts thin or none".into());
            }
            i += 1;
            flags.lto = Some(match args[i].as_str() {
                "thin" => LlvmLtoMode::Thin,
                "none" => LlvmLtoMode::None,
                _ => return Err("--lto accepts thin or none".into()),
            });
        } else if let Some(v) = a.strip_prefix("--target=") {
            if v.is_empty() {
                return Err("--target requires a target triple argument".into());
            }
            flags.target = Some(v.to_string());
        } else if a == "--target" {
            if missing_option_value(args, i) {
                return Err("--target requires a target triple argument".into());
            }
            i += 1;
            flags.target = Some(args[i].clone());
        } else if let Some(v) = a.strip_prefix("--contracts=") {
            let mode = arandu_base::lang::ContractMode::parse(v)
                .ok_or("--contracts requires one of: enforce, quick_enforce, observe, ignore")?;
            flags.contracts = Some(mode);
        } else if a == "--contracts" {
            if missing_option_value(args, i) {
                return Err(
                    "--contracts requires one of: enforce, quick_enforce, observe, ignore".into(),
                );
            }
            i += 1;
            let mode = arandu_base::lang::ContractMode::parse(&args[i])
                .ok_or("--contracts requires one of: enforce, quick_enforce, observe, ignore")?;
            flags.contracts = Some(mode);
        } else if let Some(v) = a.strip_prefix("--emit=") {
            if v.is_empty() {
                return Err("--emit requires obj or llvm-ir".into());
            }
            flags.emit = Some(v.to_string());
        } else if a == "--emit" {
            if missing_option_value(args, i) {
                return Err("--emit requires obj or llvm-ir".into());
            }
            i += 1;
            flags.emit = Some(args[i].clone());
        } else if let Some(v) = a.strip_prefix("--crate-type=") {
            if v.is_empty() {
                return Err("--crate-type requires staticlib".into());
            }
            flags.crate_type = Some(v.to_string());
        } else if a == "--crate-type" {
            if missing_option_value(args, i) {
                return Err("--crate-type requires staticlib".into());
            }
            i += 1;
            flags.crate_type = Some(args[i].clone());
        } else if let Some(v) = a.strip_prefix("--linker-script=") {
            if v.is_empty() {
                return Err("--linker-script requires a path".into());
            }
            flags.linker_script = Some(PathBuf::from(v));
        } else if a == "--linker-script" {
            if missing_option_value(args, i) {
                return Err("--linker-script requires a path".into());
            }
            i += 1;
            flags.linker_script = Some(PathBuf::from(&args[i]));
        } else if a == "--lib" {
            if matches!(flags.target_selection, Some(TargetSelection::Bin(_))) {
                return Err("--lib and --bin cannot be combined; choose one target".into());
            }
            flags.target_selection = Some(TargetSelection::Lib);
        } else if a == "--bin" {
            if matches!(flags.target_selection, Some(TargetSelection::Lib)) {
                return Err("--lib and --bin cannot be combined; choose one target".into());
            }
            flags.target_selection = Some(TargetSelection::Bin(None));
        } else if let Some(v) = a.strip_prefix("--bin=") {
            if v.is_empty() {
                return Err("--bin=<name> requires a non-empty binary target name".into());
            }
            if matches!(flags.target_selection, Some(TargetSelection::Lib)) {
                return Err("--lib and --bin cannot be combined; choose one target".into());
            }
            flags.target_selection = Some(TargetSelection::Bin(Some(v.to_string())));
        } else if let Some(v) = a.strip_prefix("-o=") {
            if v.is_empty() {
                return Err("-o requires an output path".into());
            }
            flags.output = Some(PathBuf::from(v));
        } else if a == "-o" {
            if missing_option_value(args, i) {
                return Err("-o requires an output path".into());
            }
            i += 1;
            flags.output = Some(PathBuf::from(&args[i]));
        } else {
            rest.push(a.clone());
        }
        i += 1;
    }
    if flags.release && flags.size {
        return Err("--release and --size select different profiles; choose one".to_owned());
    }
    Ok((flags, rest))
}

/// Load project from `start` (file, dir, or cwd) and register Salsa inputs.
pub fn load_project(
    db: &mut arandu_query::DatabaseImpl,
    start: &Path,
    flags: &ProjectFlags,
) -> Result<ProjectContext, String> {
    db.set_ctfe_limits(flags.ctfe_limits);
    if let Some(triple) = &flags.target {
        let identity =
            arandu_middle::db::TargetIdentity::from_triple(triple).map_err(str::to_owned)?;
        db.set_target_identity(identity);
    }
    let discovery = find_manifest(start)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "no {MANIFEST_FILENAME} found from {} — run `arandu new <name>` or pass a path to a package",
                start.display()
            )
        })?;
    if discovery.spelling == ManifestSpelling::Legacy {
        errln!(
            "warning: `{}` is deprecated; rename it to `{MANIFEST_FILENAME}`",
            arandu_query::LEGACY_MANIFEST_FILENAME
        );
    }
    let manifest_path = discovery.path;

    let (data, hash, _bytes) =
        load_manifest(&manifest_path).map_err(|e: ManifestError| e.to_string())?;
    ensure_toolchain_compatible(&manifest_path, &data, ARANDU_VERSION)
        .map_err(|error| error.to_string())?;

    let root = manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let canonical_root = fs::canonicalize(&root).map_err(|error| {
        format!(
            "cannot canonicalize project root {}: {error}",
            root.display()
        )
    })?;

    let cache = arandu_package::cache::resolve_cache_layout(flags.cache_dir.as_deref())?;
    let remote_packages = arandu_package::resolver::materialize_remote_graph(
        &canonical_root,
        &manifest_path,
        &data,
        &cache,
        arandu_package::resolver::ResolutionPolicy {
            locked: flags.locked,
            offline: flags.offline,
        },
    )?;
    let package_graph = LocalPackageGraph::discover_materialized(
        &canonical_root,
        &manifest_path,
        &data,
        &remote_packages,
    )?;
    let lockfile = package_graph.lockfile(&data);
    synchronize_lockfile(&canonical_root, lockfile.clone(), flags)?;

    let (entry_rel, target_kind) = match &flags.target_selection {
        Some(TargetSelection::Lib) => {
            let lib = data.library_target.as_ref().ok_or_else(|| {
                format!(
                    "package `{}` in {} has no `[targets.lib]`",
                    data.name,
                    manifest_path.display()
                )
            })?;
            (lib.root.clone(), TargetKind::Lib)
        }
        Some(TargetSelection::Bin(requested_name)) => {
            let bin = data.binary_target.as_ref().ok_or_else(|| {
                format!(
                    "package `{}` in {} has no `[targets.bin]`",
                    data.name,
                    manifest_path.display()
                )
            })?;
            if let Some(expected) = requested_name
                && bin.name != *expected
            {
                return Err(format!(
                    "binary target `{expected}` not found in {} (available: `{}`)",
                    manifest_path.display(),
                    bin.name
                ));
            }
            (bin.root.clone(), TargetKind::Bin)
        }
        None => {
            let kind = if data.kind == arandu_query::PackageKind::Component
                || data.target_type.as_deref() == Some("component")
                || data.component_target.is_some()
            {
                TargetKind::Component
            } else if data.binary_target.is_some() {
                TargetKind::Bin
            } else {
                TargetKind::Lib
            };
            (data.entry.clone(), kind)
        }
    };

    let entry_candidate = canonical_root.join(&entry_rel);
    let entry_path = fs::canonicalize(&entry_candidate).map_err(|error| {
        format!(
            "entry `{}` from {} does not exist (resolved to {}): {error}",
            entry_rel,
            manifest_path.display(),
            entry_candidate.display()
        )
    })?;
    if !entry_path.starts_with(&canonical_root) || !entry_path.is_file() {
        return Err(format!(
            "entry `{}` from {} escapes the project root or is not a file (resolved to {})",
            entry_rel,
            manifest_path.display(),
            entry_path.display(),
        ));
    }

    let stdlib = resolve_stdlib_root(StdlibResolveOpts {
        explicit: flags.stdlib_path.clone(),
        ..Default::default()
    })
    .map_err(|e| e.to_string())?;
    db.set_stdlib_root(stdlib.path.clone());
    crate::pipeline::register_stdlib_sources(db, &stdlib.path);
    let package_roots = package_graph
        .packages
        .iter()
        .map(|package| package.root.clone())
        .collect();
    let build_inputs = collect_build_inputs(&package_graph, &stdlib.path);

    // Package source root = directory containing the entry file (usually `src/`).
    let package_src = entry_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.clone());
    let entries = scan_aru_entries(&package_src);
    for relative in &entries {
        let path = package_src.join(relative);
        let key = path.to_string_lossy().into_owned();
        if db.source_file_by_path(&key).is_none() {
            let text = fs::read_to_string(&path)
                .map_err(|error| format!("cannot read module {}: {error}", path.display()))?;
            db.new_file(key, text);
        }
    }
    let listing = DirectoryListing::new(
        db,
        std::sync::Arc::new(package_src.clone()),
        std::sync::Arc::new(entries),
    );
    let roots = ModuleRoots::new(
        db,
        data.name.clone(),
        std::sync::Arc::new(package_src),
        Some(std::sync::Arc::new(stdlib.path.clone())),
        listing,
    );
    db.set_module_roots(roots);
    install_package_module_map(db, &package_graph, &entry_path)?;

    let name = data.name.clone();
    let version = data.version.clone();

    let manifest = register_manifest(db, manifest_path.clone(), data, hash);
    // Touch tracked fingerprint so the input is live in the Salsa graph.
    let _fp = arandu_query::manifest_fingerprint(db, manifest);
    db.set_project_manifest(manifest);

    Ok(ProjectContext {
        root: canonical_root,
        manifest_path,
        manifest,
        entry_path,
        stdlib,
        cache,
        lockfile,
        name,
        version,
        entry_rel,
        target_kind,
        package_roots,
        build_inputs,
    })
}

fn collect_build_inputs(
    graph: &LocalPackageGraph,
    stdlib_root: &Path,
) -> Vec<crate::incremental::IncrementalInput> {
    let mut inputs = std::collections::BTreeMap::new();
    for package in &graph.packages {
        let manifest = [MANIFEST_FILENAME, arandu_query::LEGACY_MANIFEST_FILENAME]
            .into_iter()
            .map(|name| package.root.join(name))
            .find(|path| path.is_file());
        if let Some(path) = manifest {
            let key = format!("package/{}/manifest", package.source);
            inputs.insert(
                key.clone(),
                crate::incremental::IncrementalInput {
                    key,
                    path,
                    semantic_source: false,
                },
            );
        }
        for relative in scan_aru_entries(&package.root) {
            let key = format!("package/{}/source/{relative}", package.source);
            inputs.insert(
                key.clone(),
                crate::incremental::IncrementalInput {
                    key,
                    path: package.root.join(relative),
                    semantic_source: true,
                },
            );
        }
    }
    for relative in scan_aru_entries(stdlib_root) {
        let key = format!("stdlib/{relative}");
        inputs.insert(
            key.clone(),
            crate::incremental::IncrementalInput {
                key,
                path: stdlib_root.join(relative),
                semantic_source: true,
            },
        );
    }
    inputs.into_values().collect()
}

/// Backend selection convention (roadmap 4.1 dual backend).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    /// Fast host path — Cranelift JIT for `run`, AOT object/link for `build`.
    CraneliftDev,
    /// Speed-oriented Cranelift AOT path used by `build --release`.
    CraneliftRelease,
}

impl BackendChoice {
    #[must_use]
    pub fn from_release_flag(release: bool) -> Self {
        if release {
            BackendChoice::CraneliftRelease
        } else {
            BackendChoice::CraneliftDev
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            BackendChoice::CraneliftDev => "cranelift-dev",
            BackendChoice::CraneliftRelease => "cranelift-release",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_project_flags;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn target_selection_flags_parse_and_reject_conflicts() {
        let (flags, rest) = parse_project_flags(&args(&["--lib", "."])).unwrap();
        assert_eq!(flags.target_selection, Some(super::TargetSelection::Lib));
        assert_eq!(rest, vec!["."]);

        let (flags, rest) = parse_project_flags(&args(&["--bin", "."])).unwrap();
        assert_eq!(
            flags.target_selection,
            Some(super::TargetSelection::Bin(None))
        );
        assert_eq!(rest, vec!["."]);

        let (flags, rest) = parse_project_flags(&args(&["--bin=sabia", "."])).unwrap();
        assert_eq!(
            flags.target_selection,
            Some(super::TargetSelection::Bin(Some("sabia".to_string())))
        );
        assert_eq!(rest, vec!["."]);

        assert!(parse_project_flags(&args(&["--lib", "--bin"])).is_err());
        assert!(parse_project_flags(&args(&["--bin="])).is_err());
    }

    #[test]
    fn valued_flags_do_not_consume_the_following_option() {
        for (flag, message) in [
            (
                "--stdlib-path",
                "--stdlib-path requires a directory argument",
            ),
            ("--cache-dir", "--cache-dir requires a directory argument"),
            (
                "--color",
                "--color requires an argument (use auto|always|never)",
            ),
            ("--target", "--target requires a target triple argument"),
            ("--emit", "--emit requires obj or llvm-ir"),
            ("--crate-type", "--crate-type requires staticlib"),
            ("--linker-script", "--linker-script requires a path"),
            ("-o", "-o requires an output path"),
        ] {
            let error = parse_project_flags(&args(&[flag, "--release"])).expect_err(flag);
            assert_eq!(error, message, "{flag}");
            let error = parse_project_flags(&args(&[flag])).expect_err(flag);
            assert_eq!(error, message, "{flag} at end");
        }
        assert!(parse_project_flags(&args(&["--stdlib-path="])).is_err());
        let (flags, rest) = parse_project_flags(&args(&[
            "--stdlib-path",
            "stdlib",
            "--cache-dir",
            "cache",
            "--color",
            "never",
            "--target",
            "wasm32-wasip1",
            "--release",
        ]))
        .expect("complete flags");
        assert_eq!(flags.stdlib_path.unwrap().as_os_str(), "stdlib");
        assert_eq!(flags.cache_dir.unwrap().as_os_str(), "cache");
        assert!(flags.release);
        assert_eq!(flags.target.as_deref(), Some("wasm32-wasip1"));
        assert!(rest.is_empty());
        let (flags, rest) = parse_project_flags(&args(&[
            "--target=thumbv7em-none-eabihf",
            "--emit=obj",
            "--crate-type=staticlib",
            "--linker-script=memory.ld",
            "-o",
            "firmware.a",
        ]))
        .expect("embedded emit flags");
        assert_eq!(flags.target.as_deref(), Some("thumbv7em-none-eabihf"));
        assert_eq!(flags.emit.as_deref(), Some("obj"));
        assert_eq!(flags.crate_type.as_deref(), Some("staticlib"));
        assert_eq!(
            flags.linker_script.as_deref(),
            Some(std::path::Path::new("memory.ld"))
        );
        assert_eq!(
            flags.output.as_deref(),
            Some(std::path::Path::new("firmware.a"))
        );
        assert!(rest.is_empty());
    }

    #[test]
    fn parses_codegen_units_and_lto_flags() {
        let (flags, rest) =
            parse_project_flags(&args(&["--codegen-units=4", "--lto=thin", "."])).unwrap();
        assert_eq!(flags.codegen_units, Some(4));
        assert_eq!(flags.lto, Some(super::LlvmLtoMode::Thin));
        assert_eq!(rest, vec!["."]);

        let (flags, rest) =
            parse_project_flags(&args(&["--codegen-units", "1", "--lto", "none"])).unwrap();
        assert_eq!(flags.codegen_units, Some(1));
        assert_eq!(flags.lto, Some(super::LlvmLtoMode::None));
        assert!(rest.is_empty());

        for bad in [
            vec!["--codegen-units=0"],
            vec!["--codegen-units=257"],
            vec!["--codegen-units=abc"],
            vec!["--codegen-units"],
            vec!["--codegen-units", "--release"],
        ] {
            let err = parse_project_flags(&args(&bad)).unwrap_err();
            assert_eq!(err, "--codegen-units requires an integer between 1 and 256");
        }
        for bad in [
            vec!["--lto=fat"],
            vec!["--lto=full"],
            vec!["--lto"],
            vec!["--lto", "--release"],
        ] {
            let err = parse_project_flags(&args(&bad)).unwrap_err();
            assert_eq!(err, "--lto accepts thin or none");
        }
    }
}
