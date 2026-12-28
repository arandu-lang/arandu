//! `arandu semver-check` v1 — structural public surface and `@Effects` compatibility check.
//!
//! Snapshots every exported symbol of a package using [`CanonicalItemId`],
//! its rendered type signature, and its declared `@Effects(...)` guarantees.
//! Comparing a current snapshot against a saved baseline flags:
//! - removed public items (`RemovedPublicItem`),
//! - changed public signatures (`SignatureChanged`), and
//! - weakened effect guarantees (`EffectConstraintWeakened`, e.g. dropping `Pure`/`NoAlloc`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use arandu_middle::Visibility;
use arandu_middle::canonical_id::CanonicalItemId;
use arandu_middle::type_context::CodegenTypeContext;
use arandu_query::{DatabaseImpl, SourceFile};
use serde::{Deserialize, Serialize};

use crate::cli_error::{CliFailure, CliResult, CliSuccess};
use crate::output::{errln, outln};
use crate::project::{self, ProjectFlags};

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedItemSurface {
    pub kind: String,
    pub signature: String,
    pub effects: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSurfaceSnapshot {
    pub schema_version: u32,
    pub items: BTreeMap<String, ExportedItemSurface>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemverBreakingChange {
    RemovedPublicItem {
        id: String,
    },
    SignatureChanged {
        id: String,
        before: String,
        after: String,
    },
    EffectConstraintWeakened {
        id: String,
        removed_guarantees: Vec<String>,
    },
}

/// Extracts the deterministic public surface snapshot for `file` under `package_name`.
#[must_use]
pub fn extract_public_surface(
    db: &DatabaseImpl,
    file: SourceFile,
    package_name: &str,
) -> PublicSurfaceSnapshot {
    let checked = arandu_query::passes::type_check(db, file);
    let interner = &checked.type_info.type_interner;
    let symbols = checked.symbols.as_ref();
    let mut items = BTreeMap::new();

    for sym in symbols.iter_own() {
        let sym_id = sym.id;
        if sym.visibility != Visibility::Public {
            continue;
        }
        let kind = match sym.kind {
            arandu_middle::SymbolKind::Func => "func",
            arandu_middle::SymbolKind::Struct => "struct",
            arandu_middle::SymbolKind::Enum => "enum",
            arandu_middle::SymbolKind::Interface => "interface",
            arandu_middle::SymbolKind::Const => "const",
            arandu_middle::SymbolKind::TypeAlias => "type",
            _ => continue,
        };
        let signature = checked
            .type_info
            .decl_type_id(sym_id)
            .map(|ty| interner.resolve(ty).display(symbols, interner))
            .unwrap_or_else(|| kind.to_owned());
        let mut effects: Vec<String> = checked
            .type_info
            .function_effects(sym_id)
            .to_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        effects.sort();
        effects.dedup();

        let canonical_path = format!("{package_name}.{}", sym.name);
        let fp_input = format!("{kind}:{signature}:{}", effects.join(","));
        let fp_bytes = *blake3::hash(fp_input.as_bytes()).as_bytes();
        let fp = u64::from_le_bytes([
            fp_bytes[0],
            fp_bytes[1],
            fp_bytes[2],
            fp_bytes[3],
            fp_bytes[4],
            fp_bytes[5],
            fp_bytes[6],
            fp_bytes[7],
        ]);
        let id = CanonicalItemId::new(canonical_path, Vec::new(), fp);
        items.insert(
            id.canonical_path.to_string(),
            ExportedItemSurface {
                kind: kind.to_owned(),
                signature,
                effects,
            },
        );
    }

    PublicSurfaceSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        items,
    }
}

/// Compares `baseline` against `current` and reports every breaking change deterministically.
#[must_use]
pub fn compare_surfaces(
    baseline: &PublicSurfaceSnapshot,
    current: &PublicSurfaceSnapshot,
) -> Vec<SemverBreakingChange> {
    let mut changes = Vec::new();
    for (id, old) in &baseline.items {
        let Some(new) = current.items.get(id) else {
            changes.push(SemverBreakingChange::RemovedPublicItem { id: id.clone() });
            continue;
        };
        if old.kind != new.kind || old.signature != new.signature {
            changes.push(SemverBreakingChange::SignatureChanged {
                id: id.clone(),
                before: format!("{} {}", old.kind, old.signature),
                after: format!("{} {}", new.kind, new.signature),
            });
        }
        let new_set: BTreeSet<&str> = new.effects.iter().map(String::as_str).collect();
        let removed_guarantees: Vec<String> = old
            .effects
            .iter()
            .filter(|g| !new_set.contains(g.as_str()))
            .cloned()
            .collect();
        if !removed_guarantees.is_empty() {
            changes.push(SemverBreakingChange::EffectConstraintWeakened {
                id: id.clone(),
                removed_guarantees,
            });
        }
    }
    changes
}

pub fn cmd_semver_check(
    start: &Path,
    flags: &ProjectFlags,
    baseline_path: Option<&Path>,
    write_baseline_path: Option<&Path>,
) -> CliResult {
    let mut db = DatabaseImpl::new();
    let ctx = project::load_project(&mut db, start, flags)
        .map_err(|msg| CliFailure::operational("load project", Some(start.to_path_buf()), msg))?;
    let key = ctx.entry_path.to_string_lossy().into_owned();
    let text = fs::read_to_string(&ctx.entry_path).map_err(|err| {
        CliFailure::operational(
            "read entry file",
            Some(ctx.entry_path.clone()),
            err.to_string(),
        )
    })?;
    let file = db.new_file(key, text);
    let current = extract_public_surface(&db, file, &ctx.name);

    if let Some(out_path) = write_baseline_path {
        let json = serde_json::to_string_pretty(&current).map_err(|err| {
            CliFailure::operational("serialize surface snapshot", None, err.to_string())
        })?;
        fs::write(out_path, format!("{json}\n")).map_err(|err| {
            CliFailure::operational(
                "write semver baseline",
                Some(out_path.to_path_buf()),
                err.to_string(),
            )
        })?;
        outln!("wrote public surface baseline to {}", out_path.display());
        if baseline_path.is_none() {
            return Ok(CliSuccess::Done);
        }
    }

    let Some(base_path) = baseline_path else {
        let json = serde_json::to_string_pretty(&current).map_err(|err| {
            CliFailure::operational("serialize surface snapshot", None, err.to_string())
        })?;
        outln!("{json}");
        return Ok(CliSuccess::Done);
    };

    let raw = fs::read_to_string(base_path).map_err(|err| {
        CliFailure::operational(
            "read semver baseline",
            Some(base_path.to_path_buf()),
            err.to_string(),
        )
    })?;
    let baseline: PublicSurfaceSnapshot = serde_json::from_str(&raw).map_err(|err| {
        CliFailure::operational(
            "parse semver baseline",
            Some(base_path.to_path_buf()),
            err.to_string(),
        )
    })?;
    let breaking = compare_surfaces(&baseline, &current);
    if breaking.is_empty() {
        outln!("semver-check: ok (no breaking changes detected)");
        return Ok(CliSuccess::Done);
    }
    for change in &breaking {
        match change {
            SemverBreakingChange::RemovedPublicItem { id } => {
                errln!("breaking: removed public item `{id}`");
            }
            SemverBreakingChange::SignatureChanged { id, before, after } => {
                errln!("breaking: signature changed for `{id}`: `{before}` -> `{after}`");
            }
            SemverBreakingChange::EffectConstraintWeakened {
                id,
                removed_guarantees,
            } => {
                errln!(
                    "breaking: effect guarantee weakened for `{id}` (removed: {})",
                    removed_guarantees.join(", ")
                );
            }
        }
    }
    Err(CliFailure::operational(
        "semver-check",
        Some(base_path.to_path_buf()),
        format!("{} breaking change(s) detected", breaking.len()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(src: &str) -> PublicSurfaceSnapshot {
        let mut db = DatabaseImpl::new();
        let file = db.new_file("lib.aru".into(), src.into());
        extract_public_surface(&db, file, "demo")
    }

    #[test]
    fn detects_compatible_addition_removal_signature_and_effect_regression() {
        let base = snapshot(
            r#"
@Effects(Pure, NoAlloc)
public func add(a: int, b: int): int { return a + b }
public func greet(): int { return 1 }
"#,
        );
        assert!(base.items.contains_key("demo.add"), "{base:?}");
        assert!(base.items.contains_key("demo.greet"), "{base:?}");

        // Compatible addition: no breaking changes.
        let added = snapshot(
            r#"
@Effects(Pure, NoAlloc)
public func add(a: int, b: int): int { return a + b }
public func greet(): int { return 1 }
public func extra(): bool { return true }
"#,
        );
        assert!(compare_surfaces(&base, &added).is_empty());

        // Removed public item.
        let removed = snapshot(
            r#"
@Effects(Pure, NoAlloc)
public func add(a: int, b: int): int { return a + b }
"#,
        );
        assert!(compare_surfaces(&base, &removed).iter().any(|c| matches!(
            c,
            SemverBreakingChange::RemovedPublicItem { id } if id == "demo.greet"
        )));

        // Signature changed.
        let sig_changed = snapshot(
            r#"
@Effects(Pure, NoAlloc)
public func add(a: int, b: i64): i64 { return a as i64 + b }
public func greet(): int { return 1 }
"#,
        );
        assert!(
            compare_surfaces(&base, &sig_changed)
                .iter()
                .any(|c| matches!(
                    c,
                    SemverBreakingChange::SignatureChanged { id, .. } if id == "demo.add"
                ))
        );

        // Effect constraint weakened.
        let effect_weakened = snapshot(
            r#"
public func add(a: int, b: int): int { return a + b }
public func greet(): int { return 1 }
"#,
        );
        assert!(
            compare_surfaces(&base, &effect_weakened)
                .iter()
                .any(|c| matches!(
                    c,
                    SemverBreakingChange::EffectConstraintWeakened { id, removed_guarantees }
                        if id == "demo.add" && !removed_guarantees.is_empty()
                ))
        );
    }
}
