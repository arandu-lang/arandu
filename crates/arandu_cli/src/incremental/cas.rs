//! Global content-addressed store (CAS) for persistent compiler artifacts (`CACHE.1–4`, RFC 0019).
//!
//! Stores verified [`arandu_query::artifact_cache`] envelopes under
//! `<cache_root>/cas/objects/<shard>/<digest>.<ext>` using `<cache_root>/cas/staging/`
//! for atomic write-and-rename publication. Corruption, truncation, wrong kind,
//! or mismatched input digests fail closed by returning `None` (cache miss).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use arandu_package::cache::resolve_cache_layout;
use arandu_query::{
    ArtifactDigest, CacheLayout, CompilerArtifactKind, decode_compiler_artifact,
    encode_compiler_artifact,
};

use crate::cli_error::CliFailure;

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Summary produced by [`GlobalCas::inspect`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CasInspectReport {
    pub entries: usize,
    pub bytes: u64,
    pub invalid: usize,
}

/// Summary produced by [`GlobalCas::prune`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CasPruneReport {
    pub removed: usize,
    pub bytes: u64,
    pub dry_run: bool,
}

/// Filesystem-backed global content-addressed artifact store.
#[derive(Debug, Clone)]
pub struct GlobalCas {
    root: PathBuf,
}

impl GlobalCas {
    /// Opens the CAS at `<root>`.
    #[cfg(test)]
    #[must_use]
    pub fn at_root(root: PathBuf) -> Self {
        Self { root }
    }

    /// Opens the CAS inside an already-resolved package [`CacheLayout`].
    #[must_use]
    pub fn at_layout(layout: &CacheLayout) -> Self {
        Self {
            root: layout.root().join("cas"),
        }
    }

    /// Resolves the global CAS from an optional `--cache-dir` override.
    ///
    /// Returns `None` when `ARANDU_CAS=0` or when the cache root cannot be resolved.
    #[must_use]
    pub fn from_cache_dir(cache_dir: Option<&Path>) -> Option<Self> {
        if std::env::var_os("ARANDU_CAS").as_deref() == Some(std::ffi::OsStr::new("0")) {
            return None;
        }
        let layout = resolve_cache_layout(cache_dir).ok()?;
        Some(Self::at_layout(&layout))
    }

    fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    fn staging_dir(&self) -> PathBuf {
        self.root.join("staging")
    }

    fn entry_path(&self, kind: CompilerArtifactKind, input_digest: ArtifactDigest) -> PathBuf {
        let hex = blake3::Hash::from_bytes(input_digest.bytes())
            .to_hex()
            .to_string();
        let shard = &hex[..2];
        self.objects_dir()
            .join(shard)
            .join(format!("{hex}.{}", kind.extension()))
    }

    /// Fetches and cryptographically verifies an artifact from the CAS.
    ///
    /// Returns `None` on missing, truncated, corrupt, wrong-kind, or mismatched
    /// input-digest entries.
    #[must_use]
    pub fn get(&self, kind: CompilerArtifactKind, input_digest: ArtifactDigest) -> Option<Vec<u8>> {
        let path = self.entry_path(kind, input_digest);
        let bytes = fs::read(&path).ok()?;
        let verified = decode_compiler_artifact(&bytes, kind).ok()?;
        if verified.input_digest != input_digest {
            return None;
        }
        Some(verified.payload.to_vec())
    }

    /// Atomically publishes a verified artifact envelope into the CAS.
    pub fn put(
        &self,
        kind: CompilerArtifactKind,
        input_digest: ArtifactDigest,
        payload: &[u8],
    ) -> Result<(), CliFailure> {
        let dest = self.entry_path(kind, input_digest);
        if let Ok(existing) = fs::read(&dest)
            && let Ok(verified) = decode_compiler_artifact(&existing, kind)
            && verified.input_digest == input_digest
            && verified.payload == payload
        {
            return Ok(());
        }

        let staging = self.staging_dir();
        fs::create_dir_all(&staging).map_err(|error| {
            CliFailure::operational(
                "create CAS staging directory",
                Some(staging.clone()),
                error.to_string(),
            )
        })?;
        let Some(parent) = dest.parent() else {
            return Err(CliFailure::operational(
                "compute CAS shard directory",
                Some(dest),
                "CAS entry path has no parent directory",
            ));
        };
        fs::create_dir_all(parent).map_err(|error| {
            CliFailure::operational(
                "create CAS shard directory",
                Some(parent.to_path_buf()),
                error.to_string(),
            )
        })?;

        let encoded = encode_compiler_artifact(kind, input_digest, payload);
        let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = staging.join(format!("tmp-{}-{seq}.part", std::process::id()));
        fs::write(&tmp, &encoded).map_err(|error| {
            CliFailure::operational(
                "write CAS staging artifact",
                Some(tmp.clone()),
                error.to_string(),
            )
        })?;
        if let Err(error) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(CliFailure::operational(
                "publish CAS artifact",
                Some(dest),
                error.to_string(),
            ));
        }
        Ok(())
    }

    /// Publishes a serialized Layer-1 bounds proof certificate under `CompilerArtifactKind::Proof`.
    pub fn put_proof(
        &self,
        input_digest: ArtifactDigest,
        cert: &arandu_mir::bounds_check_elim::BoundsProofCertificate,
    ) -> Result<(), CliFailure> {
        self.put(
            CompilerArtifactKind::Proof,
            input_digest,
            &cert.encode_bytes(),
        )
    }

    /// Fetches and verifies a Layer-1 bounds proof certificate from `ARANCAS`.
    #[allow(dead_code)]
    #[must_use]
    pub fn get_proof(
        &self,
        input_digest: ArtifactDigest,
    ) -> Option<arandu_mir::bounds_check_elim::BoundsProofCertificate> {
        let bytes = self.get(CompilerArtifactKind::Proof, input_digest)?;
        arandu_mir::bounds_check_elim::BoundsProofCertificate::decode_bytes(&bytes)
    }

    /// Scans all entries under `<root>/objects/` and verifies their envelopes.
    pub fn inspect(&self) -> Result<CasInspectReport, CliFailure> {
        let mut report = CasInspectReport::default();
        for path in self.collect_object_files()? {
            let metadata = match fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => {
                    report.invalid += 1;
                    continue;
                }
            };
            let Some(kind) = kind_from_extension(&path) else {
                report.invalid += 1;
                continue;
            };
            let Ok(bytes) = fs::read(&path) else {
                report.invalid += 1;
                continue;
            };
            if decode_compiler_artifact(&bytes, kind).is_ok() {
                report.entries += 1;
                report.bytes = report.bytes.saturating_add(metadata.len());
            } else {
                report.invalid += 1;
            }
        }
        Ok(report)
    }

    /// Removes oldest CAS entries by modification time until total size is `<= max_bytes`.
    pub fn prune(&self, max_bytes: u64, dry_run: bool) -> Result<CasPruneReport, CliFailure> {
        let mut items: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
        let mut total_bytes: u64 = 0;
        for path in self.collect_object_files()? {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let len = meta.len();
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            total_bytes = total_bytes.saturating_add(len);
            items.push((modified, path, len));
        }

        let mut report = CasPruneReport {
            removed: 0,
            bytes: 0,
            dry_run,
        };
        if total_bytes <= max_bytes {
            return Ok(report);
        }

        items.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        for (_, path, len) in items {
            if total_bytes <= max_bytes {
                break;
            }
            if dry_run {
                total_bytes = total_bytes.saturating_sub(len);
                report.removed += 1;
                report.bytes = report.bytes.saturating_add(len);
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => {
                        total_bytes = total_bytes.saturating_sub(len);
                        report.removed += 1;
                        report.bytes = report.bytes.saturating_add(len);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(CliFailure::operational(
                            "prune CAS entry",
                            Some(path),
                            error.to_string(),
                        ));
                    }
                }
            }
        }
        Ok(report)
    }

    fn collect_object_files(&self) -> Result<Vec<PathBuf>, CliFailure> {
        let objects = self.objects_dir();
        if !objects.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        let shards = fs::read_dir(&objects).map_err(|error| {
            CliFailure::operational(
                "scan CAS objects directory",
                Some(objects.clone()),
                error.to_string(),
            )
        })?;
        for shard in shards {
            let shard = shard.map_err(|error| {
                CliFailure::operational(
                    "read CAS shard entry",
                    Some(objects.clone()),
                    error.to_string(),
                )
            })?;
            let shard_path = shard.path();
            if !shard_path.is_dir() {
                continue;
            }
            let entries = fs::read_dir(&shard_path).map_err(|error| {
                CliFailure::operational(
                    "scan CAS shard directory",
                    Some(shard_path.clone()),
                    error.to_string(),
                )
            })?;
            for entry in entries {
                let entry = entry.map_err(|error| {
                    CliFailure::operational(
                        "read CAS object entry",
                        Some(shard_path.clone()),
                        error.to_string(),
                    )
                })?;
                let path = entry.path();
                if path.is_file() {
                    files.push(path);
                }
            }
        }
        files.sort();
        Ok(files)
    }
}

fn kind_from_extension(path: &Path) -> Option<CompilerArtifactKind> {
    match path.extension().and_then(|ext| ext.to_str())? {
        "air" => Some(CompilerArtifactKind::Air),
        "amir" => Some(CompilerArtifactKind::Amir),
        "ameta" => Some(CompilerArtifactKind::Ameta),
        "proof" => Some(CompilerArtifactKind::Proof),
        "o" => Some(CompilerArtifactKind::CguObject),
        "testres" => Some(CompilerArtifactKind::TestResult),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "arandu-cas-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cas_put_get_round_trip_and_dedup() {
        let tmp = TestTempDir::new("round-trip");
        let cas = GlobalCas::at_root(tmp.path().join("cas"));
        let key = ArtifactDigest::of(b"cgu-v1\0abc123");
        let payload = b"relocatable object bytes";

        assert_eq!(cas.get(CompilerArtifactKind::CguObject, key), None);
        cas.put(CompilerArtifactKind::CguObject, key, payload)
            .expect("put");
        assert_eq!(
            cas.get(CompilerArtifactKind::CguObject, key).as_deref(),
            Some(payload.as_slice())
        );

        // Second identical put succeeds without duplicating entries.
        cas.put(CompilerArtifactKind::CguObject, key, payload)
            .expect("dedup put");
        let report = cas.inspect().expect("inspect");
        assert_eq!(report.entries, 1);
        assert_eq!(report.invalid, 0);

        // Wrong kind or wrong digest misses cleanly.
        assert_eq!(cas.get(CompilerArtifactKind::Amir, key), None);
        assert_eq!(
            cas.get(
                CompilerArtifactKind::CguObject,
                ArtifactDigest::of(b"other")
            ),
            None
        );
    }

    #[test]
    fn cas_corrupt_entry_fails_closed() {
        let tmp = TestTempDir::new("corrupt");
        let cas = GlobalCas::at_root(tmp.path().join("cas"));
        let key = ArtifactDigest::of(b"cgu-v1\0corrupt");
        cas.put(CompilerArtifactKind::CguObject, key, b"valid bytes")
            .expect("put");

        let path = cas.entry_path(CompilerArtifactKind::CguObject, key);
        let mut bytes = fs::read(&path).expect("read");
        *bytes.last_mut().expect("non-empty") ^= 0xAA;
        fs::write(&path, bytes).expect("corrupt");

        assert_eq!(cas.get(CompilerArtifactKind::CguObject, key), None);
        let report = cas.inspect().expect("inspect");
        assert_eq!(report.entries, 0);
        assert_eq!(report.invalid, 1);
    }

    #[test]
    fn cas_inspect_and_prune_respects_budget() {
        let tmp = TestTempDir::new("prune");
        let cas = GlobalCas::at_root(tmp.path().join("cas"));
        let k1 = ArtifactDigest::of(b"cgu-1");
        let k2 = ArtifactDigest::of(b"cgu-2");
        let p1 = vec![1u8; 64];
        let p2 = vec![2u8; 64];

        cas.put(CompilerArtifactKind::CguObject, k1, &p1)
            .expect("put 1");
        std::thread::sleep(std::time::Duration::from_millis(20));
        cas.put(CompilerArtifactKind::CguObject, k2, &p2)
            .expect("put 2");

        let before = cas.inspect().expect("inspect before");
        assert_eq!(before.entries, 2);
        assert_eq!(before.invalid, 0);
        assert!(before.bytes > 200);

        let one_entry_bytes = before.bytes / 2;
        let dry = cas.prune(one_entry_bytes, true).expect("dry prune");
        assert!(dry.dry_run);
        assert_eq!(dry.removed, 1);
        assert_eq!(cas.inspect().expect("inspect after dry").entries, 2);

        let pruned = cas.prune(one_entry_bytes, false).expect("prune");
        assert!(!pruned.dry_run);
        assert_eq!(pruned.removed, 1);
        assert_eq!(cas.inspect().expect("inspect after prune").entries, 1);
        assert_eq!(
            cas.get(CompilerArtifactKind::CguObject, k2).as_deref(),
            Some(p2.as_slice()),
            "newest entry must survive pruning"
        );
    }

    #[test]
    fn proof_certificate_round_trips_and_fails_closed_on_corruption() {
        use arandu_mir::bounds_check_elim::{BoundsProofCertificate, BoundsWitness};
        let tmp = TestTempDir::new("proof-roundtrip");
        let cas = GlobalCas::at_root(tmp.path().join("cas"));
        let key = ArtifactDigest::of(b"proof-input");
        let cert = BoundsProofCertificate {
            proven_checks: 1,
            witnesses: vec![(3, BoundsWitness::ConstInArray { k: 2, arr_len: 8 })],
        };
        assert_eq!(cas.get_proof(key), None);
        cas.put_proof(key, &cert).expect("put_proof");
        assert_eq!(cas.get_proof(key), Some(cert));

        let path = cas.entry_path(CompilerArtifactKind::Proof, key);
        let mut bytes = fs::read(&path).expect("read proof");
        if let Some(last) = bytes.last_mut() {
            *last ^= 0xFF;
        }
        fs::write(&path, &bytes).expect("corrupt proof");
        assert_eq!(cas.get_proof(key), None);
    }
}
