#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Wave 3 Slice B1 tests: `item_contract_surface` early-cutoff and warm
//! database invalidation when toggling `ContractMode`.

use std::sync::Arc;

use arandu_middle::amir::{AmirStmt, AmirTerminator, TrapKind};
use arandu_query::db::DatabaseImpl;
use arandu_query::passes::{declaration_signatures, lower_amir, type_check};
use arandu_query::runtime::{declaration_surface, item_contract_surface, symbol_surface};
use arandu_query::ContractMode;
use salsa::Setter;

fn find_func_symbol(
    db: &DatabaseImpl,
    file: arandu_query::SourceFile,
    name: &str,
) -> arandu_middle::SymbolId {
    let sigs = declaration_signatures(db, file);
    sigs.symbols
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.id)
        .unwrap_or_else(|| panic!("function `{name}` not found"))
}

#[test]
fn editing_function_body_preserves_contract_surface_and_cuts_off_caller() {
    let (mut db, log) = DatabaseImpl::with_rebuild_log();
    let lib = db.new_file(
        "lib.aru".into(),
        "module lib\npublic func clamped(x: int): int\n    requires x >= 0\n    ensures result >= x\n{\n    return x + 1\n}\n".into(),
    );
    let caller = db.new_file(
        "caller.aru".into(),
        "import lib\nfunc main(): int {\n    return lib.clamped(5)\n}\n".into(),
    );

    let clamped = find_func_symbol(&db, lib, "clamped");
    let c0 = item_contract_surface(&db, lib, clamped).fingerprint;
    let s0 = symbol_surface(&db, lib, clamped).fingerprint;
    let d0 = declaration_surface(&db, lib).surface_hash();
    let _ = type_check(&db, caller);

    // Edit ONLY the body of `clamped` (changes length and internal statements).
    log.clear();
    lib.set_text(&mut db).to(Arc::from(
        "module lib\npublic func clamped(x: int): int\n    requires x >= 0\n    ensures result >= x\n{\n    let y = x + 2\n    return y\n}\n",
    ));
    let c1 = item_contract_surface(&db, lib, clamped).fingerprint;
    let s1 = symbol_surface(&db, lib, clamped).fingerprint;
    let d1 = declaration_surface(&db, lib).surface_hash();
    let _ = type_check(&db, caller);

    assert_eq!(c0, c1, "body edit must not change item_contract_surface");
    assert_eq!(s0, s1, "body edit must not change symbol_surface");
    assert_eq!(d0, d1, "body edit must not change declaration_surface");
    assert_eq!(
        log.count_executions_matching("type_check"),
        0,
        "body edit on lib.clamped must not re-execute caller type_check; log: {}",
        log.format_summary(true, 30)
    );

    // Edit the `requires` contract clause: surfaces MUST change.
    lib.set_text(&mut db).to(Arc::from(
        "module lib\npublic func clamped(x: int): int\n    requires x >= 10\n    ensures result >= x\n{\n    let y = x + 2\n    return y\n}\n",
    ));
    let c2 = item_contract_surface(&db, lib, clamped).fingerprint;
    let s2 = symbol_surface(&db, lib, clamped).fingerprint;
    let d2 = declaration_surface(&db, lib).surface_hash();

    assert_ne!(c0, c2, "requires edit must change item_contract_surface");
    assert_ne!(s0, s2, "requires edit must change symbol_surface");
    assert_ne!(d0, d2, "requires edit must change declaration_surface");
}

#[test]
fn toggling_contract_mode_invalidates_lower_amir_on_warm_database() {
    let mut db = DatabaseImpl::new();
    let file = db.new_file(
        "contracts_mode.aru".into(),
        "func positive(x: int): int\n    requires x > 0\n{\n    return x\n}\nfunc main(): int {\n    return positive(1)\n}\n".into(),
    );

    let has_trap = |db: &DatabaseImpl, kind: TrapKind| {
        let artifacts = lower_amir(db, file);
        artifacts.amir.funcs.iter().any(|f| {
            f.blocks
                .iter()
                .any(|b| matches!(b.terminator, AmirTerminator::Trap(k) if k == kind))
        })
    };
    let has_observe = |db: &DatabaseImpl| {
        let artifacts = lower_amir(db, file);
        artifacts.amir.funcs.iter().any(|f| {
            f.stmts
                .payloads
                .iter()
                .any(|s| matches!(s, AmirStmt::ObserveContractViolation))
        })
    };

    db.set_contract_mode(ContractMode::Enforce);
    assert!(has_trap(&db, TrapKind::ContractViolation));
    assert!(!has_observe(&db));

    db.set_contract_mode(ContractMode::QuickEnforce);
    assert!(has_trap(&db, TrapKind::ContractViolationQuick));
    assert!(!has_trap(&db, TrapKind::ContractViolation));

    db.set_contract_mode(ContractMode::Observe);
    assert!(has_observe(&db));
    assert!(!has_trap(&db, TrapKind::ContractViolation));
    assert!(!has_trap(&db, TrapKind::ContractViolationQuick));

    db.set_contract_mode(ContractMode::Ignore);
    assert!(!has_observe(&db));
    assert!(!has_trap(&db, TrapKind::ContractViolation));
    assert!(!has_trap(&db, TrapKind::ContractViolationQuick));
}
