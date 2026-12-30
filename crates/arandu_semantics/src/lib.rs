#![allow(clippy::result_large_err)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::format_push_string,
    clippy::match_same_arms,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::needless_pass_by_value,
    clippy::return_self_not_must_use,
    clippy::trivially_copy_pass_by_ref,
    clippy::unused_self,
    clippy::used_underscore_binding
)]

pub(crate) use arandu_middle::{
    DiagCode, Diagnostic, NodeKey, ScopeId, Severity, SmolStr, SymbolId, SymbolKind, SymbolTable,
    amir, amir_validate, cfg, diagnostics, hir, layout, literal_pool, ops, symbol_table, types,
};
pub(crate) use arandu_resolve::ResolvedNames;
pub(crate) use arandu_typeck::{TypeCheckResult, TypeInfo, item_source_span, primary_def_key};

pub mod attributes;
pub mod passes;
pub mod testing;

pub use passes::lower_amir::{
    ComposedUnits, ContextualFunctionUnit, FunctionUnit, UnitPlacement, append_function_unit,
    check_program_contract_purity, check_units_contract_purity, collect_contract_callees,
    compose_function_units, finalize_function_unit, lower_block_unit, lower_borrow_interfaces,
    lower_expression_unit, lower_function_unit, lower_function_unit_with_contracts, lower_to_amir,
    lower_to_amir_with_interfaces, lower_to_amir_with_layout,
    lower_to_amir_with_layout_and_contracts,
};
pub use passes::lower_hir::{
    MaterializationError, link_hir_module, lower_block_to_hir, lower_closure_hir,
    lower_ctfe_declarations_to_hir, lower_ctfe_function_to_hir, lower_declarations_to_hir,
    lower_derived_method_hir, lower_export_thunk_hir, lower_expression_to_hir, lower_extern_to_hir,
    lower_function_to_hir, lower_to_hir, materialize_ctfe_scalar, materialize_ctfe_value,
};
pub use passes::monomorphize::monomorphize_program;
