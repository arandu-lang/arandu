//! Content-addressed session fingerprint for CLI incremental builds.
//!
//! Persistent state is treated as untrusted: paths are constrained to the
//! profile directory and both inputs and final artifacts are verified by
//! BLAKE3 before an early cutoff is accepted.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use arandu_lexer::TokenKind;
use arandu_query::{CompilerArtifactKind, decode_compiler_artifact};
use serde::{Deserialize, Serialize};

use crate::artifact::{self, NativeProfile};
use crate::cli_error::CliFailure;
use crate::incremental::compiler_artifacts::compiler_artifact_path;

const SCHEMA_VERSION: u32 = 9;
const FINGERPRINT_FILENAME: &str = "session-fingerprint.json";

/// One external input participating in the end-to-end build closure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncrementalInput {
    pub key: String,
    pub path: PathBuf,
    /// Whether trivia and documentation-only changes may use semantic cutoff.
    pub semantic_source: bool,
}

/// Fingerprint of an individual build input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub mtime_nanos: Option<u128>,
    pub size: u64,
    pub content_hash: String,
    pub semantic_hash: Option<String>,
}

impl FileFingerprint {
    pub fn from_path(path: &Path, semantic_source: bool) -> Result<Self, std::io::Error> {
        let metadata = fs::metadata(path)?;
        let content = fs::read(path)?;
        Ok(Self {
            mtime_nanos: metadata_mtime_nanos(&metadata),
            size: metadata.len(),
            content_hash: blake3::hash(&content).to_hex().to_string(),
            semantic_hash: semantic_source_hash(&content, semantic_source),
        })
    }

    pub fn matches_metadata(&self, metadata: &Metadata) -> bool {
        self.mtime_nanos.is_some()
            && metadata_mtime_nanos(metadata) == self.mtime_nanos
            && metadata.len() == self.size
    }
}

pub fn metadata_mtime_nanos(metadata: &Metadata) -> Option<u128> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
}

/// Project-wide incremental session state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFingerprint {
    pub schema_version: u32,
    pub compiler_version: String,
    pub package: String,
    pub version: String,
    pub profile: String,
    pub backend: String,
    pub target: String,
    pub cpu_config: String,
    pub pointer_width: u64,
    pub ctfe_limits: [u64; 3],
    pub opt: bool,
    pub debug_info: bool,
    pub contracts_mode: String,
    /// First line of `clang --version` for LLVM sessions. Empty for other backends.
    pub toolchain: String,
    pub artifact_relative: String,
    pub artifact_digest: String,
    pub compiler_artifacts: CompilerArtifactFingerprints,
    pub source_files: BTreeMap<String, FileFingerprint>,
}

/// Integrity identities for the three compiler sidecar namespaces.
///
/// Fixed fields keep the persistent schema typed and avoid string-keyed kind
/// dispatch in the cache validation path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerArtifactFingerprints {
    pub air: String,
    pub amir: String,
    pub ameta: String,
}

impl CompilerArtifactFingerprints {
    fn digest_for(&self, kind: CompilerArtifactKind) -> &str {
        match kind {
            CompilerArtifactKind::Air => &self.air,
            CompilerArtifactKind::Amir => &self.amir,
            CompilerArtifactKind::Ameta => &self.ameta,
            CompilerArtifactKind::Proof
            | CompilerArtifactKind::CguObject
            | CompilerArtifactKind::TestResult => "",
        }
    }
}

/// Result of checking whether an existing session fingerprint is still valid.
#[derive(Debug)]
pub enum IncrementalCheck {
    UpToDate {
        artifact_path: PathBuf,
    },
    NeedsRebuild {
        reason: &'static str,
        /// Current input fingerprints captured after a safe cache miss.
        ///
        /// The caller may move these into the replacement session instead of
        /// reading unchanged toolchain, runtime and source inputs again.
        reusable_input_fingerprints: Option<BTreeMap<String, FileFingerprint>>,
    },
}

/// Compilation configuration for incremental session tracking.
#[derive(Clone, Copy, Debug)]
pub struct SessionConfig<'a> {
    pub project_root: &'a Path,
    pub package: &'a str,
    pub version: &'a str,
    pub profile: NativeProfile,
    pub backend: &'a str,
    pub pointer_width: u64,
    pub ctfe_limits: arandu_query::ctfe::CtfeLimits,
    pub opt: bool,
    pub debug_info: bool,
    pub contracts_mode: &'a str,
    pub cpu_config: &'a str,
    pub toolchain: &'a str,
    pub manifest_path: &'a Path,
    pub extra_inputs: &'a [IncrementalInput],
    pub target_triple: Option<&'a str>,
}

struct SessionIdentity<'a> {
    schema_version: u32,
    compiler_version: &'a str,
    package: &'a str,
    version: &'a str,
    profile: &'a str,
    backend: &'a str,
    target: &'a str,
    cpu_config: &'a str,
    pointer_width: u64,
    ctfe_limits: [u64; 3],
    opt: bool,
    debug_info: bool,
    contracts_mode: &'a str,
    toolchain: &'a str,
}

fn session_configuration_changed(
    session: &SessionFingerprint,
    current: &SessionIdentity<'_>,
) -> bool {
    session.schema_version != current.schema_version
        || session.compiler_version != current.compiler_version
        || session.package != current.package
        || session.version != current.version
        || session.profile != current.profile
        || session.backend != current.backend
        || session.target != current.target
        || session.cpu_config != current.cpu_config
        || session.pointer_width != current.pointer_width
        || session.ctfe_limits != current.ctfe_limits
        || session.opt != current.opt
        || session.debug_info != current.debug_info
        || session.contracts_mode != current.contracts_mode
        || session.toolchain != current.toolchain
}

fn budget_key(limits: arandu_query::ctfe::CtfeLimits) -> [u64; 3] {
    let budget = limits.budget();
    [budget.fuel, u64::from(budget.frames), budget.values]
}

/// Check if an incremental build can be skipped entirely (early cutoff).
pub fn check_incremental(config: &SessionConfig<'_>) -> IncrementalCheck {
    let layout = match config.target_triple {
        Some(triple) => {
            artifact::layout_for_target(config.project_root, config.profile.directory(), triple)
        }
        None => artifact::layout(config.project_root, config.profile.directory()),
    };
    let fingerprint_path = layout.incremental.join(FINGERPRINT_FILENAME);
    let bytes = match fs::read(&fingerprint_path) {
        Ok(bytes) => bytes,
        Err(_) => return rebuild("no previous incremental session found"),
    };
    let session: SessionFingerprint = match serde_json::from_slice(&bytes) {
        Ok(session) => session,
        Err(_) => return rebuild("corrupted or incompatible incremental session fingerprint"),
    };

    if session_configuration_changed(
        &session,
        &SessionIdentity {
            schema_version: SCHEMA_VERSION,
            compiler_version: crate::project::ARANDU_VERSION,
            package: config.package,
            version: config.version,
            profile: config.profile.directory(),
            backend: config.backend,
            target: &layout.triple,
            cpu_config: config.cpu_config,
            pointer_width: config.pointer_width,
            ctfe_limits: budget_key(config.ctfe_limits),
            opt: config.opt,
            debug_info: config.debug_info,
            contracts_mode: config.contracts_mode,
            toolchain: config.toolchain,
        },
    ) {
        return rebuild("compilation configuration or compiler version changed");
    }

    let Some(relative_artifact) = validated_relative_path(&session.artifact_relative) else {
        return rebuild("incremental session contains an unsafe artifact path");
    };
    let artifact_full = layout.profile_root.join(relative_artifact);
    let current_files = collect_project_file_paths(config);
    if current_files.len() != session.source_files.len() {
        return rebuild_with_inputs(
            "build input count changed",
            capture_input_fingerprints(&current_files, &session.source_files).ok(),
        );
    }
    for (key, input) in &current_files {
        let Some(saved) = session.source_files.get(key) else {
            return rebuild_with_inputs(
                "new build input detected",
                capture_input_fingerprints(&current_files, &session.source_files).ok(),
            );
        };
        let metadata = match fs::metadata(&input.path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => return rebuild("cannot stat a required build input"),
        };
        if saved.matches_metadata(&metadata) {
            continue;
        }
        let current = match FileFingerprint::from_path(&input.path, input.semantic_source) {
            Ok(current) => current,
            Err(_) => return rebuild("cannot read a modified build input"),
        };
        if current.content_hash == saved.content_hash {
            continue;
        }
        if saved.semantic_hash.is_some() && saved.semantic_hash == current.semantic_hash {
            continue;
        }
        return rebuild_with_inputs(
            "build input content modified",
            capture_input_fingerprints(&current_files, &session.source_files).ok(),
        );
    }

    for kind in compiler_artifact_kinds() {
        let path = compiler_artifact_path(&layout.incremental, kind);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                return rebuild_with_inputs(
                    "cached compiler artifact missing on disk",
                    capture_input_fingerprints(&current_files, &session.source_files).ok(),
                );
            }
        };
        if decode_compiler_artifact(&bytes, kind).is_err()
            || blake3::hash(&bytes).to_hex().as_str() != session.compiler_artifacts.digest_for(kind)
        {
            return rebuild_with_inputs(
                "cached compiler artifact failed its schema or BLAKE3 integrity check",
                capture_input_fingerprints(&current_files, &session.source_files).ok(),
            );
        }
    }

    // The artifact is usable only after the complete input closure cut off.
    // Defer its potentially large read and digest so a known source/configuration
    // change takes the rebuild path without hashing an artifact that will be replaced.
    let artifact_bytes = match fs::read(&artifact_full) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => {
            return rebuild_with_inputs(
                "cached native artifact missing or empty on disk",
                capture_input_fingerprints(&current_files, &session.source_files).ok(),
            );
        }
    };
    if digest_bytes(&artifact_bytes).to_hex().as_str() != session.artifact_digest {
        return rebuild_with_inputs(
            "cached native artifact failed its BLAKE3 integrity check",
            capture_input_fingerprints(&current_files, &session.source_files).ok(),
        );
    }

    IncrementalCheck::UpToDate {
        artifact_path: artifact_full,
    }
}

/// Record a successful build session into the incremental cache directory.
pub fn record_session(
    config: &SessionConfig<'_>,
    artifact_full_path: &Path,
    published_artifact_digest: Option<String>,
    reusable_input_fingerprints: Option<BTreeMap<String, FileFingerprint>>,
) -> Result<(), CliFailure> {
    let layout = match config.target_triple {
        Some(triple) => {
            artifact::layout_for_target(config.project_root, config.profile.directory(), triple)
        }
        None => artifact::layout(config.project_root, config.profile.directory()),
    };
    let relative = artifact_full_path.strip_prefix(&layout.profile_root);
    let Ok(relative) = relative else {
        // `-o` may point outside the profile tree. Such an artifact is still
        // published, but the incremental session cannot own it: there is no
        // profile-relative name to replay the cutoff against. Skipping the
        // record keeps a successful build successful instead of turning a
        // valid explicit output path into an operational failure.
        return Ok(());
    };
    if !is_safe_relative_path(relative) {
        return Err(CliFailure::operational(
            "record incremental artifact",
            Some(artifact_full_path.to_path_buf()),
            "artifact path is not a safe profile-relative path",
        ));
    }
    let artifact_relative = relative.to_string_lossy().into_owned();
    fs::create_dir_all(&layout.incremental).map_err(|error| {
        CliFailure::operational(
            "create incremental cache directory",
            Some(layout.incremental.clone()),
            error.to_string(),
        )
    })?;
    // Publication already hashed the exact staged bytes to derive the
    // content-addressed filename. Move that digest into the session rather
    // than reading the executable again; every future cutoff still re-hashes
    // the artifact before accepting it.
    let artifact_digest = match published_artifact_digest {
        Some(digest) => digest,
        None => content_digest(artifact_full_path)?,
    };

    let source_files = if let Some(fingerprints) = reusable_input_fingerprints {
        fingerprints
    } else {
        capture_input_fingerprints(&collect_project_file_paths(config), &BTreeMap::new()).map_err(
            |(path, error)| {
                CliFailure::operational("fingerprint build input", Some(path), error.to_string())
            },
        )?
    };
    let compiler_artifacts = fingerprint_compiler_artifacts(&layout.incremental)?;

    let session = SessionFingerprint {
        schema_version: SCHEMA_VERSION,
        compiler_version: crate::project::ARANDU_VERSION.to_owned(),
        package: config.package.to_owned(),
        version: config.version.to_owned(),
        profile: config.profile.directory().to_owned(),
        backend: config.backend.to_owned(),
        target: layout.triple,
        cpu_config: config.cpu_config.to_owned(),
        pointer_width: config.pointer_width,
        ctfe_limits: budget_key(config.ctfe_limits),
        opt: config.opt,
        debug_info: config.debug_info,
        contracts_mode: config.contracts_mode.to_owned(),
        toolchain: config.toolchain.to_owned(),
        artifact_relative,
        artifact_digest,
        compiler_artifacts,
        source_files,
    };
    let mut encoded = serde_json::to_vec_pretty(&session).map_err(|error| {
        CliFailure::operational("serialize session fingerprint", None, error.to_string())
    })?;
    encoded.push(b'\n');
    artifact::replace_derived(&layout.incremental.join(FINGERPRINT_FILENAME), &encoded)
}

const fn compiler_artifact_kinds() -> [CompilerArtifactKind; 3] {
    [
        CompilerArtifactKind::Air,
        CompilerArtifactKind::Amir,
        CompilerArtifactKind::Ameta,
    ]
}

fn fingerprint_compiler_artifacts(
    incremental_dir: &Path,
) -> Result<CompilerArtifactFingerprints, CliFailure> {
    let fingerprint = |kind| {
        let path = compiler_artifact_path(incremental_dir, kind);
        let bytes = fs::read(&path).map_err(|error| {
            CliFailure::operational(
                "fingerprint compiler artifact",
                Some(path.clone()),
                error.to_string(),
            )
        })?;
        decode_compiler_artifact(&bytes, kind).map_err(|error| {
            CliFailure::operational(
                "fingerprint compiler artifact",
                Some(path),
                error.to_string(),
            )
        })?;
        Ok::<_, CliFailure>(blake3::hash(&bytes).to_hex().to_string())
    };
    Ok(CompilerArtifactFingerprints {
        air: fingerprint(CompilerArtifactKind::Air)?,
        amir: fingerprint(CompilerArtifactKind::Amir)?,
        ameta: fingerprint(CompilerArtifactKind::Ameta)?,
    })
}

/// Compute a BLAKE3 digest for a required build input with a descriptive error.
pub fn content_digest(path: &Path) -> Result<String, CliFailure> {
    let bytes = fs::read(path).map_err(|error| {
        CliFailure::operational(
            "fingerprint build input",
            Some(path.to_path_buf()),
            error.to_string(),
        )
    })?;
    Ok(digest_bytes(&bytes).to_hex().to_string())
}

fn digest_bytes(bytes: &[u8]) -> blake3::Hash {
    const PARALLEL_HASH_THRESHOLD: usize = 1024 * 1024;
    if bytes.len() < PARALLEL_HASH_THRESHOLD {
        return blake3::hash(bytes);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_rayon(bytes);
    hasher.finalize()
}

fn semantic_source_hash(content: &[u8], enabled: bool) -> Option<String> {
    if !enabled {
        return None;
    }
    let source = std::str::from_utf8(content).ok()?;
    let lexed = arandu_lexer::lex_recovering(source);
    if !lexed.diagnostics.is_empty() {
        return None;
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"arandu-semantic-source-v1\0");
    for token in &lexed.tokens {
        if matches!(token.kind, TokenKind::DocComment | TokenKind::Eof) {
            continue;
        }
        let index = u16::try_from(token.kind.index()).ok()?;
        hash.update(&index.to_le_bytes());
        hash.update(&[u8::from(token.inserted)]);
        let lexeme = token.lexeme(source).as_bytes();
        hash.update(&u64::try_from(lexeme.len()).ok()?.to_le_bytes());
        hash.update(lexeme);
    }
    Some(hash.finalize().to_hex().to_string())
}

fn collect_project_file_paths(config: &SessionConfig<'_>) -> BTreeMap<String, IncrementalInput> {
    let mut files = BTreeMap::new();
    files.insert(
        "manifest".to_owned(),
        IncrementalInput {
            key: "manifest".to_owned(),
            path: config.manifest_path.to_path_buf(),
            semantic_source: false,
        },
    );
    if let Some(parent) = config.manifest_path.parent() {
        let lockfile = parent.join(arandu_query::LOCK_FILENAME);
        if lockfile.is_file() {
            files.insert(
                "lockfile".to_owned(),
                IncrementalInput {
                    key: "lockfile".to_owned(),
                    path: lockfile,
                    semantic_source: false,
                },
            );
        }
    }
    for input in config.extra_inputs {
        files.insert(input.key.clone(), input.clone());
    }
    files
}

/// The fingerprints a build records for its inputs: the ones its up-to-date
/// check captured, or the current ones. An input whose file no longer holds
/// the text `compiled` says the build read is recorded with that text and
/// without a timestamp, so the next check reads the file and rebuilds rather
/// than pairing the artifact with content it was not built from.
pub fn compiled_input_fingerprints(
    config: &SessionConfig<'_>,
    captured: Option<BTreeMap<String, FileFingerprint>>,
    compiled: &dyn Fn(&Path) -> Option<std::sync::Arc<str>>,
) -> Result<BTreeMap<String, FileFingerprint>, CliFailure> {
    let inputs = collect_project_file_paths(config);
    let mut fingerprints = match captured {
        Some(fingerprints) => fingerprints,
        None => {
            capture_input_fingerprints(&inputs, &BTreeMap::new()).map_err(|(path, error)| {
                CliFailure::operational("fingerprint build input", Some(path), error.to_string())
            })?
        }
    };
    for (key, input) in &inputs {
        let Some(text) = compiled(&input.path) else {
            continue;
        };
        let content_hash = blake3::hash(text.as_bytes()).to_hex().to_string();
        if fingerprints
            .get(key)
            .is_some_and(|fingerprint| fingerprint.content_hash == content_hash)
        {
            continue;
        }
        fingerprints.insert(
            key.clone(),
            FileFingerprint {
                mtime_nanos: None,
                size: text.len() as u64,
                content_hash,
                semantic_hash: semantic_source_hash(text.as_bytes(), input.semantic_source),
            },
        );
    }
    Ok(fingerprints)
}

fn capture_input_fingerprints(
    inputs: &BTreeMap<String, IncrementalInput>,
    saved: &BTreeMap<String, FileFingerprint>,
) -> Result<BTreeMap<String, FileFingerprint>, (PathBuf, std::io::Error)> {
    let mut fingerprints = BTreeMap::new();
    for (key, input) in inputs {
        let metadata = fs::metadata(&input.path).map_err(|error| (input.path.clone(), error))?;
        let fingerprint = if let Some(saved) = saved.get(key)
            && saved.matches_metadata(&metadata)
        {
            saved.clone()
        } else {
            FileFingerprint::from_path(&input.path, input.semantic_source)
                .map_err(|error| (input.path.clone(), error))?
        };
        fingerprints.insert(key.clone(), fingerprint);
    }
    Ok(fingerprints)
}

fn validated_relative_path(value: &str) -> Option<&Path> {
    let path = Path::new(value);
    is_safe_relative_path(path).then_some(path)
}

fn is_safe_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn rebuild(reason: &'static str) -> IncrementalCheck {
    rebuild_with_inputs(reason, None)
}

fn rebuild_with_inputs(
    reason: &'static str,
    reusable_input_fingerprints: Option<BTreeMap<String, FileFingerprint>>,
) -> IncrementalCheck {
    IncrementalCheck::NeedsRebuild {
        reason,
        reusable_input_fingerprints,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that changed on disk after the build read it is recorded with
    /// the text the build compiled and no timestamp; the others keep theirs.
    #[test]
    fn recorded_inputs_are_the_texts_the_build_compiled() {
        let root = std::env::temp_dir().join(format!(
            "arandu-compiled-inputs-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let manifest = root.join("Arandu.toml");
        fs::write(&manifest, "manifest").unwrap();
        let [edited, kept] = ["edited.aru", "kept.aru"].map(|name| {
            let path = root.join(name);
            fs::write(&path, "func main(): int { return 1 }\n").unwrap();
            path
        });
        let inputs = [&edited, &kept].map(|path| IncrementalInput {
            key: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: path.clone(),
            semantic_source: true,
        });
        let config = SessionConfig {
            project_root: &root,
            package: "app",
            version: "0.0.1",
            profile: NativeProfile::Dev,
            backend: "cranelift",
            pointer_width: 8,
            ctfe_limits: arandu_query::ctfe::CtfeLimits::default(),
            opt: false,
            debug_info: false,
            contracts_mode: "enforce",
            toolchain: "test",
            cpu_config: "cpu=baseline;features=",
            manifest_path: &manifest,
            extra_inputs: &inputs,
            target_triple: None,
        };
        let compiled = "func main(): int { return 2 }\n";
        let fingerprints = compiled_input_fingerprints(&config, None, &|path| {
            (path == edited)
                .then(|| std::sync::Arc::from(compiled))
                .or_else(|| {
                    (path == kept).then(|| std::sync::Arc::from(fs::read_to_string(path).unwrap()))
                })
        })
        .unwrap();
        let edited = &fingerprints["edited.aru"];
        assert_eq!(
            edited.content_hash,
            blake3::hash(compiled.as_bytes()).to_hex().to_string()
        );
        assert_eq!(edited.mtime_nanos, None);
        assert_eq!(
            edited.semantic_hash,
            semantic_source_hash(compiled.as_bytes(), true)
        );
        assert!(fingerprints["kept.aru"].mtime_nanos.is_some());
        assert!(fingerprints["manifest"].mtime_nanos.is_some());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn changing_contracts_mode_invalidates_session_configuration() {
        let base = SessionFingerprint {
            schema_version: SCHEMA_VERSION,
            compiler_version: "0.5.0".to_owned(),
            package: "app".to_owned(),
            version: "0.0.1".to_owned(),
            profile: "dev".to_owned(),
            backend: "cranelift".to_owned(),
            target: "host".to_owned(),
            cpu_config: "cpu=baseline;features=".to_owned(),
            pointer_width: 8,
            ctfe_limits: [1, 1, 1],
            opt: false,
            debug_info: false,
            contracts_mode: "enforce".to_owned(),
            toolchain: String::new(),
            artifact_relative: "app".to_owned(),
            artifact_digest: "abc".to_owned(),
            compiler_artifacts: CompilerArtifactFingerprints {
                air: String::new(),
                amir: String::new(),
                ameta: String::new(),
            },
            source_files: BTreeMap::new(),
        };
        let same = SessionIdentity {
            schema_version: SCHEMA_VERSION,
            compiler_version: "0.5.0",
            package: "app",
            version: "0.0.1",
            profile: "dev",
            backend: "cranelift",
            target: "host",
            cpu_config: "cpu=baseline;features=",
            pointer_width: 8,
            ctfe_limits: [1, 1, 1],
            opt: false,
            debug_info: false,
            contracts_mode: "enforce",
            toolchain: "",
        };
        let ignored = SessionIdentity {
            contracts_mode: "ignore",
            ..same
        };
        assert!(!session_configuration_changed(&base, &same));
        assert!(session_configuration_changed(&base, &ignored));
    }

    #[test]
    fn semantic_hash_ignores_docs_and_trivia_but_not_code() {
        let first = semantic_source_hash(b"/// one\nfunc main(): int { return 1 }\n", true);
        let docs = semantic_source_hash(b"/// two\n\nfunc main(): int {  return 1 }\n", true);
        let code = semantic_source_hash(b"/// two\nfunc main(): int { return 2 }\n", true);
        assert_eq!(first, docs);
        assert_ne!(first, code);
    }

    #[test]
    fn rejects_absolute_and_parent_artifact_paths() {
        assert!(validated_relative_path("bin/app").is_some());
        assert!(validated_relative_path("../outside").is_none());
        assert!(validated_relative_path("/outside").is_none());
        assert!(validated_relative_path("").is_none());
    }

    fn sample_session(backend: &str, toolchain: &str) -> SessionFingerprint {
        SessionFingerprint {
            schema_version: SCHEMA_VERSION,
            compiler_version: "test".to_owned(),
            package: "pkg".to_owned(),
            version: "0.0.0".to_owned(),
            profile: "debug".to_owned(),
            backend: backend.to_owned(),
            target: "x86_64-unknown-linux-gnu".to_owned(),
            cpu_config: "cpu=baseline;features=".to_owned(),
            pointer_width: 8,
            ctfe_limits: [1, 2, 3],
            opt: false,
            debug_info: false,
            contracts_mode: "enforce".to_owned(),
            toolchain: toolchain.to_owned(),
            artifact_relative: "bin/app".to_owned(),
            artifact_digest: "00".to_owned(),
            compiler_artifacts: CompilerArtifactFingerprints {
                air: String::new(),
                amir: String::new(),
                ameta: String::new(),
            },
            source_files: BTreeMap::new(),
        }
    }

    fn identity_for<'a>(
        session: &'a SessionFingerprint,
        backend: &'a str,
        toolchain: &'a str,
    ) -> SessionIdentity<'a> {
        SessionIdentity {
            schema_version: session.schema_version,
            compiler_version: &session.compiler_version,
            package: &session.package,
            version: &session.version,
            profile: &session.profile,
            backend,
            target: &session.target,
            cpu_config: &session.cpu_config,
            pointer_width: session.pointer_width,
            ctfe_limits: session.ctfe_limits,
            opt: session.opt,
            debug_info: session.debug_info,
            contracts_mode: &session.contracts_mode,
            toolchain,
        }
    }

    #[test]
    fn session_identity_distinguishes_backend_and_clang_toolchain() {
        let llvm = sample_session("llvm", "clang version 18.1.0");
        assert!(session_configuration_changed(
            &llvm,
            &identity_for(&llvm, "cranelift", "")
        ));
        assert!(session_configuration_changed(
            &llvm,
            &identity_for(&llvm, "llvm", "clang version 19.1.0")
        ));
        assert!(!session_configuration_changed(
            &llvm,
            &identity_for(&llvm, "llvm", "clang version 18.1.0")
        ));
        let mut stale = llvm.clone();
        stale.schema_version = 7;
        assert!(session_configuration_changed(
            &stale,
            &identity_for(&llvm, "llvm", "clang version 18.1.0")
        ));
        let mut diff_cpu = llvm.clone();
        diff_cpu.cpu_config = "cpu=x86-64-v3;features=+avx2".to_owned();
        assert!(session_configuration_changed(
            &diff_cpu,
            &identity_for(&llvm, "llvm", "clang version 18.1.0")
        ));
    }
}
