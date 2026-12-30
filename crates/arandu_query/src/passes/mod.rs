use crate::ArandCompilerDb;
use arandu_typeck::type_checker::TargetInfo;
use arandu_typeck::TypeCheckResult;

use std::sync::Arc;

#[derive(Clone)]
pub struct ModuleSignatures {
    value: Arc<TypeCheckResult>,
    hash: blake3::Hash,
}

impl ModuleSignatures {
    fn new(value: TypeCheckResult) -> Self {
        Self::from_arc(Arc::new(value))
    }

    fn with_contracts(value: TypeCheckResult, contracts_hash: blake3::Hash) -> Self {
        Self::with_contracts_arc(Arc::new(value), contracts_hash)
    }

    fn with_contracts_arc(value: Arc<TypeCheckResult>, contracts_hash: blake3::Hash) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"ModuleSignatures/contracts/v1");
        h.update(crate::stable_hash::type_signature_hash(&value).as_bytes());
        h.update(contracts_hash.as_bytes());
        Self {
            value,
            hash: h.finalize(),
        }
    }

    fn from_arc(value: Arc<TypeCheckResult>) -> Self {
        let hash = crate::stable_hash::type_signature_hash(&value);
        Self { value, hash }
    }

    /// The digest Salsa compares this output by, for input fingerprints.
    pub(crate) fn identity(&self) -> blake3::Hash {
        self.hash
    }
}

impl PartialEq for ModuleSignatures {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
    }
}

impl Eq for ModuleSignatures {}

impl std::ops::Deref for ModuleSignatures {
    type Target = TypeCheckResult;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

/// Explicit type-check target read from the Salsa [`crate::db::TargetConfig`]
/// input (CLI `--layout=`, default host). Keeps typeck pure: the pointer width
/// never hard-codes a 64-bit assumption inside a query.
pub(crate) fn database_target_info(db: &dyn ArandCompilerDb) -> TargetInfo {
    let layout = db.target_config().data_layout(db);
    TargetInfo {
        // `DataLayout` stores byte widths; `TargetInfo` expects bits.
        pointer_width: (layout.pointer_width() * 8) as u8,
    }
}

mod items;
mod local_context;
mod local_typing;
mod lower;
mod programs;
mod resolution;
mod signatures;
mod symbols;
mod typing;

pub(crate) use items::item_text;
pub use items::{item_ast, item_ast_ids, item_positions, AstIdMap};
pub(crate) use local_context::without_positions;
pub use local_context::{item_context, item_reach, signature_context};
pub(crate) use local_typing::{for_each_span, item_typing_input};
pub use local_typing::{item_local_typing, LocalTyping};
pub use lower::{
    borrow_interfaces, lower_amir, module_dependency_graph, prepare_hir, BorrowInterfaces,
    LowerAmirArtifacts, PreparedHir,
};
pub(crate) use programs::defaults_program;
pub use resolution::{
    cycle_recover, parse, parse_diagnostics, resolve, resolved_headers, symbol_span, syntax_tree,
};
pub(crate) use resolution::{importable_symbols, importable_type_info, signatures_from_program};
pub(crate) use signatures::module_import_edges;
pub use signatures::{
    cycle_recover_module_signatures, declaration_signatures, header_signatures, module_signatures,
    seed_header_signatures,
};
pub use symbols::{
    cycle_recover_exported_symbols, cycle_recover_internal_symbols, exported_symbols,
    internal_symbols, local_symbols,
};
pub(crate) use typing::item_source_spans;
pub use typing::{
    file_typeck_view, file_typing, ide_type_check, item_body_typeck, item_source_input,
    item_typing, type_check, FuncBodyInput, ItemSourceInput,
};
