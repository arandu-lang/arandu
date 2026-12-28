//! Persistent cross-build canonical item identity.
//!
//! Generalizes the identity rule decided for `TypeDesc` in RFC 0013: raw
//! `FileId` and dense per-file `SymbolId` values vary between hot and cold
//! builds and must never leak into persistent caches (`ARANCAS`, SMT-LIB2 VCs,
//! or cross-build manifests). This module provides a single versioned,
//! byte-deterministic identity envelope without adding hashing dependencies to
//! `arandu_middle`.

use smol_str::SmolStr;

/// Format version tag for [`CanonicalItemId::canonical_bytes`].
pub const CANONICAL_ITEM_ID_VERSION: u8 = 1;

/// Position-free, build-stable identifier for an item or monomorphic instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalItemId {
    /// Fully-qualified canonical definition path (e.g. `std.core.slice.get`).
    pub canonical_path: SmolStr,
    /// Canonical byte encoding of type/const arguments (empty when monomorphic).
    pub canonical_args: Vec<u8>,
    /// 64-bit fingerprint of the item's public surface.
    pub public_fingerprint: u64,
}

impl CanonicalItemId {
    #[must_use]
    pub fn new(
        canonical_path: impl Into<SmolStr>,
        canonical_args: Vec<u8>,
        public_fingerprint: u64,
    ) -> Self {
        Self {
            canonical_path: canonical_path.into(),
            canonical_args,
            public_fingerprint,
        }
    }

    /// Deterministic little-endian byte serialization suitable as input to
    /// content-addressed cache keys (for example `BLAKE3` in `arandu_query`).
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let path_bytes = self.canonical_path.as_bytes();
        let mut out =
            Vec::with_capacity(1 + 8 + 8 + path_bytes.len() + 8 + self.canonical_args.len());
        out.push(CANONICAL_ITEM_ID_VERSION);
        out.extend_from_slice(&self.public_fingerprint.to_le_bytes());
        out.extend_from_slice(&(path_bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(path_bytes);
        out.extend_from_slice(&(self.canonical_args.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.canonical_args);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_bytes_are_deterministic_and_sensitive_to_all_fields() {
        let a = CanonicalItemId::new("std.core.slice.get", vec![1, 2, 3], 0xDEAD_BEEF);
        let b = CanonicalItemId::new("std.core.slice.get", vec![1, 2, 3], 0xDEAD_BEEF);
        assert_eq!(a.canonical_bytes(), b.canonical_bytes());
        assert_eq!(a.canonical_bytes()[0], CANONICAL_ITEM_ID_VERSION);

        let diff_path = CanonicalItemId::new("std.core.slice.set", vec![1, 2, 3], 0xDEAD_BEEF);
        let diff_args = CanonicalItemId::new("std.core.slice.get", vec![1, 2, 4], 0xDEAD_BEEF);
        let diff_fp = CanonicalItemId::new("std.core.slice.get", vec![1, 2, 3], 0xCAFE_BABE);
        assert_ne!(a.canonical_bytes(), diff_path.canonical_bytes());
        assert_ne!(a.canonical_bytes(), diff_args.canonical_bytes());
        assert_ne!(a.canonical_bytes(), diff_fp.canonical_bytes());
    }
}
