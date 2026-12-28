#![allow(clippy::unwrap_used, clippy::expect_used)]
//! MemoryPolicyConfig tracks `--no-generational-fallback` inside Salsa so
//! toggling it on a warm database deterministically invalidates O004.

use arandu_middle::{DiagCode, Severity};
use arandu_query::dataflow::file_ide_diagnostics;
use arandu_query::db::DatabaseImpl;

const ESCAPE_SRC: &str = r#"
struct Holder {
    value: ref int
}

struct Pair {
    left: int,
    right: int
}

func store(holder: mut ref Holder): int {
    let pair = Pair { left: 42, right: 7 }
    set holder.value = &pair.left
    return *holder.value
}

func main(): int {
    let value = 0
    let mut holder = Holder { value: &value }
    return store(mut ref holder)
}
"#;

fn o004_severities(db: &DatabaseImpl, file: arandu_query::SourceFile) -> Vec<u8> {
    file_ide_diagnostics(db, file)
        .iter()
        .filter(|d| d.code == DiagCode::O004GenerationalFallback.as_str())
        .map(|d| d.severity)
        .collect()
}

#[test]
fn toggling_no_generational_fallback_invalidates_warm_database() {
    let mut db = DatabaseImpl::new();
    let file = db.new_file("memory_policy.aru".into(), ESCAPE_SRC.into());

    let initial = o004_severities(&db, file);
    assert!(
        initial.contains(&(Severity::Note as u8)),
        "expected O004 Note by default, got {initial:?}"
    );
    assert!(
        !initial.contains(&(Severity::Error as u8)),
        "unexpected O004 Error by default, got {initial:?}"
    );

    db.set_no_generational_fallback(true);
    let strict = o004_severities(&db, file);
    assert!(
        strict.contains(&(Severity::Error as u8)),
        "expected O004 Error when no_generational_fallback=true on warm db, got {strict:?}"
    );

    db.set_no_generational_fallback(false);
    let restored = o004_severities(&db, file);
    assert!(
        restored.contains(&(Severity::Note as u8)) && !restored.contains(&(Severity::Error as u8)),
        "expected O004 Note after restoring no_generational_fallback=false, got {restored:?}"
    );
}
