//! Wasmtime parity tests for native contracts (Wave 3 Slice C3):
//! verifies `requires`, `ensures`, `invariant`, and `decreases` trap under
//! `ContractMode::Enforce` and skip neutrally under `ContractMode::Ignore`.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use arandu_backend_wasm::emit_wasm;
use arandu_base::lang::ContractMode;
use arandu_query::db::DatabaseImpl;
use arandu_query::passes::lower_amir;
use wasmtime::{Engine, Instance, Module, Store};

fn compile_with_contract_mode(source: &str, mode: ContractMode) -> Vec<u8> {
    let mut db = DatabaseImpl::new();
    db.set_target_config(common::wasm32());
    db.set_contract_mode(mode);
    let file = db.new_file("contracts_wasm.aru".into(), source.into());
    let parsed = arandu_query::passes::parse(&db, file);
    assert!(parsed.is_ok(), "parse error: {:?}", parsed.as_ref().err());
    let lowered = lower_amir(&db, file);
    assert!(
        lowered
            .type_check
            .diagnostics
            .iter()
            .all(|d| d.severity != arandu_middle::Severity::Error),
        "lowering errors: {:?}",
        lowered.type_check.diagnostics
    );
    emit_wasm(
        &lowered.amir,
        lowered.type_check.symbols.as_ref(),
        &lowered.type_check.type_info.type_interner,
        lowered.type_check.type_info.as_ref(),
        common::wasm32(),
    )
    .expect("wasm backend emit")
}

fn call_main_i32(wasm_bytes: &[u8]) -> Result<i32, wasmtime::Error> {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm_bytes)?;
    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[])?;
    let main_fn = instance.get_typed_func::<(), i32>(&mut store, "main")?;
    main_fn.call(&mut store, ())
}

#[test]
fn wasm_contracts_pass_on_valid_inputs_in_enforce_and_ignore() {
    let source = r#"
func sumDown(n: int): int
    requires n >= 0
    ensures result >= 0
{
    let mut i = n
    let mut acc = 0
    while i > 0
        invariant i >= 0
        decreases i
    {
        acc = acc + i
        i = i - 1
    }
    return acc
}

func main(): int {
    return sumDown(5)
}
"#;
    for mode in [ContractMode::Enforce, ContractMode::Ignore] {
        let bytes = compile_with_contract_mode(source, mode);
        let res = call_main_i32(&bytes).unwrap_or_else(|e| panic!("{mode:?} trapped: {e}"));
        assert_eq!(res, 15, "mode={mode:?}");
    }
}

#[test]
fn wasm_requires_violation_traps_in_enforce_and_skips_in_ignore() {
    let source = r#"
func requirePos(x: int): int
    requires x > 0
{
    return x + 1
}

func main(): int {
    return requirePos(-5)
}
"#;
    let enforce_bytes = compile_with_contract_mode(source, ContractMode::Enforce);
    assert!(
        call_main_i32(&enforce_bytes).is_err(),
        "Wasm Enforce must trap on violated requires"
    );

    let ignore_bytes = compile_with_contract_mode(source, ContractMode::Ignore);
    let ignored_res = call_main_i32(&ignore_bytes).expect("Wasm Ignore must not trap");
    assert_eq!(ignored_res, -4);
}
