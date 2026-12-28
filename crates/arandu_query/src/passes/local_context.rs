//! Typing context of one item in its own coordinates (RFC 0042, step C): what
//! lowering an item body reads, without a position of any other item.

use crate::db::HashEq;
use crate::{ArandCompilerDb, SourceFile};
use arandu_base::AstId;
use arandu_middle::{Span, SymbolId};
use arandu_resolve::ResolvedNames;
use arandu_typeck::type_checker::info::ItemPlacement;
use arandu_typeck::TypeCheckResult;
use std::sync::Arc;

/// [`super::declaration_signatures`] without positions: the tables keyed by
/// source position are empty, the symbols of this file carry the
/// `Span::new(0, 0, 0)` placeholder, and the declaration diagnostics are left
/// to [`item_context`]. Non-synthetic body locals (`>= body_from`) are also
/// stripped so adding or removing `let` bindings in any body preserves early
/// cutoff for this query and sibling items (RFC 0042 §8.13).
#[salsa::tracked]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "signature_context", file = ?file.file_id(db),
))]
pub fn signature_context(db: &dyn ArandCompilerDb, file: SourceFile) -> HashEq<TypeCheckResult> {
    let body_from = crate::passes::resolved_headers(db, file)
        .declarations
        .symbols
        .iter_own()
        .filter(|symbol| !symbol.id.is_synthetic())
        .count() as u32;
    let file_id = *file.file_id(db);
    let mut result = without_positions(super::signatures::declaration_signatures(db, file));
    let is_body_local =
        |id: SymbolId| id.file_id == file_id && !id.is_synthetic() && id.local_id.0 >= body_from;
    result.symbols = Arc::new(result.symbols.declaration_surface_copy(body_from));
    Arc::make_mut(&mut result.resolved)
        .mutable_symbols
        .retain(|&id| !is_body_local(id));
    result
        .type_info_mut()
        .decl_types
        .retain(|&id, _| !is_body_local(id));
    HashEq::new(result)
}

/// The symbols the typing of `item_sym` reaches in its file's signature
/// context: what it names, closed over what their entries name, plus the
/// lang items. `None` when a type cannot be walked or the item does not type
/// locally; consumers then read the whole file.
#[salsa::tracked(returns(ref))]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "item_reach", file = ?file.file_id(db), item = ?item_sym,
))]
pub fn item_reach(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> Option<std::collections::BTreeSet<SymbolId>> {
    let (local, _) = super::local_typing::item_local_typing(db, file, item_sym).as_ref()?;
    let context = signature_context(db, file);
    let roots = item_roots(item_sym, local)?;
    Some(
        context
            .type_info
            .reachable_from(&context.symbols, roots)?
            .into_iter()
            .collect(),
    )
}

/// The symbols an item's local typing names: its definitions and references,
/// the symbols of its expression types, and its own declaration. `None` when
/// a type cannot be walked.
fn item_roots(
    item_sym: SymbolId,
    local: &super::local_typing::LocalTyping,
) -> Option<Vec<SymbolId>> {
    let resolved = &local.resolved;
    let mut roots = vec![item_sym];
    roots.extend(resolved.definitions.values().copied());
    roots.extend(resolved.value_refs.values().copied());
    roots.extend(resolved.type_refs.values().copied());
    roots.extend(resolved.expr_symbols.iter().flatten().copied());
    let interner = &local.type_info.type_interner;
    let types = local
        .type_info
        .expr_types
        .iter()
        .flatten()
        .chain(local.type_info.decl_types.values());
    for &ty in types {
        arandu_middle::types::TypeShape::from_id(ty, interner)
            .ok()?
            .for_each_symbol(|symbol| roots.push(symbol))
            .ok()?;
    }
    roots.extend(local.type_info.decl_types.keys().copied());
    Some(roots)
}

/// `result` without the positions of its file: the tables keyed by source
/// position are empty, the file's symbols carry the `Span::new(0, 0, 0)`
/// placeholder and there are no diagnostics.
pub(crate) fn without_positions(result: &TypeCheckResult) -> TypeCheckResult {
    let ResolvedNames {
        deferred_comptime_functions,
        deferred_loop_bodies: _,
        comptime_branches: _,
        comptime_loops: _,
        comptime_arguments: _,
        typed_comptime_arguments: _,
        definitions: _,
        expr_symbols: _,
        value_refs: _,
        type_refs: _,
        mutable_symbols,
        hole_scopes: _,
    } = result.resolved.as_ref();
    let resolved = ResolvedNames {
        deferred_comptime_functions: deferred_comptime_functions.clone(),
        mutable_symbols: mutable_symbols.clone(),
        ..ResolvedNames::default()
    };
    let mut type_info = result.type_info.as_ref().clone();
    type_info.expr_types = Vec::new();
    type_info.ctfe_roots = Vec::new();
    type_info.ctfe_values = Default::default();
    type_info.header_requests = Default::default();
    type_info.struct_field_defaults = Default::default();
    type_info
        .func_param_defaults
        .retain(|_, default| !matches!(default, arandu_typeck::ParamDefault::LocalExpr { .. }));
    type_info.closures = Default::default();
    TypeCheckResult {
        symbols: Arc::new(result.symbols.map_spans(|_| Span::new(0, 0, 0))),
        resolved: Arc::new(resolved),
        type_info: Arc::new(type_info),
        diagnostics: Vec::new(),
    }
}

/// The spans of the file's imports; `None` when the file does not parse. A
/// query of its own so that a body edit leaves it equal.
#[salsa::tracked]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "import_spans", file = ?file.file_id(db),
))]
fn import_spans(db: &dyn ArandCompilerDb, file: SourceFile) -> Option<Arc<[Span]>> {
    match &**super::resolution::parse(db, file) {
        Ok(program) => Some(program.imports.iter().map(|import| import.span()).collect()),
        Err(_) => None,
    }
}

/// [`signature_context`] with the local typing of `item_sym` placed at the
/// start of its item, and the symbols and declaration diagnostics of that item
/// relative to it. Symbols of other items carry the placeholder. `None` when
/// the item does not type locally, or lowering it reads a position outside
/// it (import diagnostics).
#[salsa::tracked]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "item_context", file = ?file.file_id(db), item = ?item_sym,
))]
pub fn item_context(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> Option<(HashEq<TypeCheckResult>, AstId)> {
    let (local, at) = super::local_typing::item_local_typing(db, file, item_sym).as_ref()?;
    let signatures = super::signatures::declaration_signatures(db, file);
    if signatures
        .resolved
        .deferred_comptime_functions
        .contains(&item_sym)
    {
        return None;
    }
    let id = *super::items::item_ast_ids(db, file).get(&item_sym)?;
    let extent = super::items::item_positions(db, file).item_span(id)?;
    let own = *super::typing::item_source_spans(db, file).get(&item_sym)?;
    let relative = |span: Span| {
        (span.file_id == extent.file_id && extent.start <= span.start && span.end <= extent.end)
            .then(|| {
                Span::new(
                    span.file_id,
                    span.start - extent.start,
                    span.end - extent.start,
                )
            })
    };
    // A function body takes the declaration diagnostics inside its item and
    // those of the imports, which lie outside every body.
    let imports = import_spans(db, file).as_ref()?;
    let contains = |outer: Span, span: Span| {
        span.file_id == outer.file_id && outer.start <= span.start && span.end <= outer.end
    };
    let mut diagnostics = Vec::new();
    for diagnostic in &signatures.diagnostics {
        if imports
            .iter()
            .any(|&import| contains(import, diagnostic.span))
        {
            return None;
        }
        if !contains(own, diagnostic.span) {
            continue;
        }
        let mut diagnostic = diagnostic.clone();
        let mut ok = true;
        super::local_typing::for_each_span(&mut diagnostic, |span| {
            if span.file_id != own.file_id || *span == Span::new(0, 0, 0) {
                return;
            }
            match relative(*span) {
                Some(local) => *span = local,
                None => ok = false,
            }
        });
        if !ok {
            return None;
        }
        diagnostics.push(diagnostic);
    }
    let context = signature_context(db, file);
    let mut checked = (**context).clone();
    let input = if at.body_locals.is_some() {
        super::local_typing::item_typing_input(db, file, item_sym).as_ref()
    } else {
        None
    };
    // The item reads only what its own typing names and what that reaches
    // (INC.3a): a signature of the file or its imports that the item never
    // reaches leaves its context equal.
    let reached = item_reach(db, file, item_sym);
    // The typing input already holds the same symbol view.
    checked.symbols = match input {
        Some(input) => Arc::clone(&input.symbols),
        None => Arc::new(
            signatures
                .symbols
                .map_spans(|symbol| relative(symbol.span).unwrap_or(Span::new(0, 0, 0))),
        ),
    };
    if let Some(reached) = &reached {
        checked.type_info = Arc::new(context.type_info.view_of(|symbol| reached.contains(symbol)));
        let symbols = Arc::make_mut(&mut checked.symbols);
        Arc::make_mut(&mut symbols.imported_symbols).retain(|symbol, _| reached.contains(symbol));
    }
    // The local names are the item's whole resolution: the symbol sets plus
    // every position inside its declaration.
    Arc::make_mut(&mut checked.type_info).merge_item_from(
        &local.type_info,
        &ItemPlacement {
            file_id: at.file_id,
            ..ItemPlacement::default()
        },
    );
    checked.resolved = Arc::new(local.resolved.clone());
    // Field defaults are expressions of the item program.
    let mut defaults = false;
    if let Some(program) = super::programs::defaults_program(db, file, item_sym)? {
        if !program.defaults.is_empty() {
            checked.type_info_mut().struct_field_defaults = program.defaults.clone();
            defaults = true;
        }
    }
    checked
        .diagnostics
        .extend(local.diagnostics.iter().cloned());
    // Without defaults or declaration diagnostics, the context is a function
    // of the signature context, the typing input (which covers its symbols)
    // and the local typing: their digests identify it without hashing the
    // whole result for every item a body edit moves.
    let identity = match input {
        Some(input) if reached.is_none() && !defaults && diagnostics.is_empty() => {
            let mut h = blake3::Hasher::new();
            h.update(b"ItemContext/v1");
            h.update(crate::StableHash::stable_hash(context).as_bytes());
            h.update(crate::StableHash::stable_hash(input).as_bytes());
            h.update(crate::StableHash::stable_hash(local).as_bytes());
            h.update(&at.file_id.to_le_bytes());
            Some(h.finalize())
        }
        _ => None,
    };
    checked.diagnostics.extend(diagnostics);
    let context = match identity {
        Some(identity) => HashEq::with_identity(Arc::new(checked), identity),
        None => HashEq::new(checked),
    };
    Some((context, id))
}
