//! Body typing of one item in the coordinates of its top-level item
//! (RFC 0042, step B). File views place it back through [`ItemPlacement`].

use crate::db::HashEq;
use crate::{ArandCompilerDb, SourceFile};
use arandu_middle::{Diagnostic, NodeKey, Span, SymbolId};
use arandu_resolve::ResolvedNames;
use arandu_typeck::type_checker::info::ItemPlacement;
use arandu_typeck::{TypeCheckResult, TypeInfo};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;

/// What the body typing of one item adds to its file's declaration
/// signatures. Expression tables index the arena of its top-level item, and
/// spans and [`NodeKey`]s are relative to that item's start. Entries outside
/// the declaration, which only repeat the signatures, are left out. Symbol
/// positions belong to the file and are not part of it.
#[derive(Clone)]
pub struct LocalTyping {
    pub resolved: ResolvedNames,
    pub type_info: TypeInfo,
    pub diagnostics: Vec<Diagnostic>,
}

/// [`crate::ctfe::item_staged_typing`] of `item_sym` in local coordinates, with
/// where it sits in the file. `None` when the file AST is not composed from
/// its items, or when the typing holds a position that cannot be made local:
/// a file position outside the item that the signatures do not hold, or a
/// thread capture, whose synthetic names derive from file positions.
#[salsa::tracked]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "item_local_typing", file = ?file.file_id(db), item = ?item_sym,
))]
pub fn item_local_typing(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> Option<(HashEq<LocalTyping>, ItemPlacement)> {
    let id = *super::items::item_ast_ids(db, file).get(&item_sym)?;
    let bases = (*super::items::item_bases(db, file, id))?;
    let own = *super::typing::item_source_spans(db, file).get(&item_sym)?;
    let item = super::items::item_ast(db, file, id);
    let Ok(item) = &*item.value else {
        return None;
    };
    let at = ItemPlacement {
        file_id: *file.file_id(db),
        exprs: bases.exprs,
        offset: bases.offset,
        segments: Arc::default(),
        body_locals: None,
    };
    if let Some(local) = item_direct_typing(db, file, item_sym) {
        let mut at = placement(db, file, item_sym, at)?;
        at.body_locals = item_body_local_placement(db, file, item_sym);
        return Some((local.clone(), at));
    }
    let signatures = super::signatures::declaration_signatures(db, file);
    let frame = Frame {
        at: at.clone(),
        own,
        exprs: at.exprs as usize..at.exprs as usize + item.pool.exprs.len(),
        expr_spans: &item.pool.expr_spans,
    };
    let local = frame.localize(
        crate::ctfe::item_staged_typing(db, file, item_sym),
        signatures,
    )?;
    let hash = crate::stable_hash::local_typing_hash(&local, &signatures.symbols);
    Some((HashEq::with_identity(Arc::new(local), hash), at))
}

/// `at` with the appended items of the item's program placed in their files.
fn placement(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
    at: ItemPlacement,
) -> Option<ItemPlacement> {
    let Some(program) = super::programs::defaults_program(db, file, item_sym)? else {
        return Some(at);
    };
    if program.segments.is_empty() {
        return Some(at);
    }
    let mut segments = Vec::with_capacity(program.segments.len());
    for segment in &program.segments {
        let owner = segment.owner;
        let source = db.source_file_by_id(owner.file_id)?;
        let offset = super::items::item_positions(db, source)
            .item_span(owner)?
            .start;
        let exprs = if owner.file_id == at.file_id {
            Some((*super::items::item_bases(db, file, owner))?.exprs)
        } else {
            None
        };
        segments.push(arandu_typeck::type_checker::info::PlacedSegment {
            file_id: owner.file_id,
            local_offset: segment.local_offset,
            len: segment.len,
            local_exprs: segment.local_exprs,
            exprs_len: segment.exprs_len,
            offset,
            exprs,
        });
    }
    Some(ItemPlacement {
        segments: segments.into(),
        ..at
    })
}

/// What typing `item_sym` reads, in the coordinates of its top-level item:
/// [`super::signature_context`] with the signature entries inside the item
/// made local, and the item's symbols relative to it. Symbols of other items
/// carry the `Span::new(0, 0, 0)` placeholder, so moving the item leaves it
/// equal. `None` when the file AST is not composed from its items, or the
/// signatures hold thread captures.
#[salsa::tracked]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "item_typing_input", file = ?file.file_id(db), item = ?item_sym,
))]
pub(crate) fn item_typing_input(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> Option<HashEq<TypeCheckResult>> {
    let id = *super::items::item_ast_ids(db, file).get(&item_sym)?;
    let bases = (*super::items::item_bases(db, file, id))?;
    let extent = super::items::item_positions(db, file).item_span(id)?;
    let own = *super::typing::item_source_spans(db, file).get(&item_sym)?;
    let item = super::items::item_ast(db, file, id);
    let Ok(item) = &*item.value else {
        return None;
    };
    let signatures = super::signatures::declaration_signatures(db, file);
    let declared = &signatures.type_info;
    if !declared.closures.is_empty() {
        return None;
    }
    let item_program = super::programs::defaults_program(db, file, item_sym)?;
    let defaults = item_program.map(|program| &program.defaults);
    let file_id = *file.file_id(db);
    let body_from = super::resolution::resolved_headers(db, file)
        .declarations
        .symbols
        .iter_own()
        .filter(|symbol| !symbol.id.is_synthetic())
        .count() as u32;
    let frame = Frame {
        at: ItemPlacement {
            file_id,
            exprs: bases.exprs,
            offset: bases.offset,
            segments: Arc::default(),
            body_locals: None,
        },
        own,
        exprs: bases.exprs as usize..bases.exprs as usize + item.pool.exprs.len(),
        expr_spans: &item.pool.expr_spans,
    };
    let context = super::local_context::signature_context(db, file);
    let mut input = (**context).clone();
    let mut local_resolved = frame.resolved(&signatures.resolved, &signatures.resolved)?;
    let (file_local_ids, sym_remap) = compute_body_local_map(file_id, body_from, &local_resolved)?;
    remap_resolved_body_locals(
        &mut local_resolved,
        file_id,
        body_from,
        &sym_remap,
        &signatures.resolved.mutable_symbols,
    );
    input.resolved = Arc::new(local_resolved);
    // Most items have no positional signature entry; the context's tables
    // are then shared rather than copied with their interner.
    let expr_types = frame.slice(&declared.expr_types, &declared.expr_types)?;
    let ctfe_roots: Vec<_> = declared
        .ctfe_roots
        .iter()
        .filter_map(|root| frame.expr(root.as_usize()))
        .map(arandu_parser::ast_pool::ExprId::new)
        .collect();
    let ctfe_values = frame.spans(&declared.ctfe_values, &declared.ctfe_values)?;
    if !expr_types.is_empty()
        || !ctfe_roots.is_empty()
        || !ctfe_values.is_empty()
        || defaults.is_some_and(|defaults| !defaults.is_empty())
    {
        let info = input.type_info_mut();
        info.expr_types = expr_types;
        info.ctfe_roots = ctfe_roots;
        info.ctfe_values = ctfe_values;
        info.struct_field_defaults = defaults.cloned().unwrap_or_default();
    }
    let inside = |span: Span| {
        span.file_id == extent.file_id && extent.start <= span.start && span.end <= extent.end
    };
    let own_body_symbols: Vec<&arandu_middle::Symbol> = file_local_ids
        .iter()
        .map(|&fl| signatures.symbols.try_get(SymbolId::new(file_id, fl)))
        .collect::<Option<Vec<_>>>()?;
    let mut own = Vec::new();
    let header_syms = signatures
        .symbols
        .declaration_surface_copy(body_from)
        .map_spans(|symbol| {
            if inside(symbol.span) {
                let span = Span::new(
                    symbol.span.file_id,
                    symbol.span.start - bases.offset,
                    symbol.span.end - bases.offset,
                );
                own.push((symbol.id, span));
                span
            } else {
                Span::new(0, 0, 0)
            }
        });
    let combined = header_syms.with_item_body_locals(body_from, &own_body_symbols, |symbol| {
        if inside(symbol.span) {
            Span::new(
                symbol.span.file_id,
                symbol.span.start - bases.offset,
                symbol.span.end - bases.offset,
            )
        } else {
            Span::new(0, 0, 0)
        }
    });
    for (idx, _fl) in file_local_ids.iter().enumerate() {
        let rel_id = SymbolId::new(file_id, body_from + idx as u32);
        if let Some(sym) = combined.try_get(rel_id) {
            if sym.span != Span::new(0, 0, 0) {
                own.push((rel_id, sym.span));
            }
        }
    }
    input.symbols = Arc::new(combined);
    let mut hash = blake3::Hasher::new();
    hash.update(
        crate::stable_hash::typing_input_hash(
            crate::StableHash::stable_hash(context),
            &input,
            &own,
        )
        .as_bytes(),
    );
    // The defaults the program reads are part of its identity.
    if let Some(item_program) = item_program {
        hash.update(crate::StableHash::stable_hash(item_program).as_bytes());
    }
    Some(HashEq::with_identity(Arc::new(input), hash.finalize()))
}

/// Body typing of `item_sym` run on its item AST with [`item_typing_input`],
/// so its output is local by construction and a move does not run it again.
/// `None` sends the item to the file typing: staging, deferred templates and
/// headers, CTFE globals, and any typing that reports a diagnostic, whose
/// labels may point into other items.
/// It reads no position, so it is not run again when the item only moves.
#[salsa::tracked]
#[tracing::instrument(level = "trace", target = "arandu_query", skip(db), fields(
    query = "item_direct_typing", file = ?file.file_id(db), item = ?item_sym,
))]
pub(crate) fn item_direct_typing(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> Option<HashEq<LocalTyping>> {
    let signatures = super::local_context::signature_context(db, file);
    if crate::runtime::item_staging(db, file, item_sym).0
        || signatures
            .resolved
            .deferred_comptime_functions
            .contains(&item_sym)
        || signatures.type_info.deferred_headers.contains(&item_sym)
        || signatures
            .type_info
            .ctfe_global_values
            .contains_key(&item_sym)
    {
        return None;
    }
    let input = item_typing_input(db, file, item_sym).as_ref()?;
    let id = *super::items::item_ast_ids(db, file).get(&item_sym)?;
    let item = super::items::item_ast(db, file, id);
    let program = match super::programs::defaults_program(db, file, item_sym)? {
        Some(program) => &program.program,
        None => match &*item.value {
            Ok(program) => program,
            Err(_) => return None,
        },
    };
    let typed = crate::ctfe::contracts::check_body(
        db,
        input,
        program,
        item_sym,
        &arandu_middle::types::GenericSubst::new(),
        &crate::ctfe::DependencyContext::default(),
    );
    if !typed.diagnostics.is_empty()
        || !typed.type_info.ctfe_roots.is_empty()
        || !typed.type_info.closures.is_empty()
        || !typed.type_info.adjustments.is_empty()
        || !typed.type_info.closure_temporaries.is_empty()
    {
        return None;
    }
    let mut resolved = typed.resolved.as_ref().clone();
    trim(&mut resolved.expr_symbols);
    let mut type_info = typed.type_info.as_ref().clone();
    trim(&mut type_info.expr_types);
    without_signatures(&mut type_info, &signatures.type_info);
    let local = LocalTyping {
        resolved,
        type_info,
        diagnostics: Vec::new(),
    };
    let hash = crate::stable_hash::local_typing_hash(&local, &signatures.symbols);
    Some(HashEq::with_identity(Arc::new(local), hash))
}

fn trim<T>(table: &mut Vec<Option<T>>) {
    while table.last().is_some_and(Option::is_none) {
        table.pop();
    }
}

fn is_file_body_local(sym: SymbolId, file_id: u32, body_from: u32) -> bool {
    sym.file_id == file_id && !sym.is_synthetic() && sym.local_id.0 >= body_from
}

/// Computes the deterministic item-relative body-local mapping (`file_local -> body_from + i`)
/// for an item's local `ResolvedNames`. Fails closed (`None`) if any reference points to a
/// non-synthetic body local not defined inside the item itself.
fn compute_body_local_map(
    file_id: u32,
    body_from: u32,
    resolved: &ResolvedNames,
) -> Option<(Vec<u32>, FxHashMap<SymbolId, SymbolId>)> {
    let mut file_locals: Vec<u32> = resolved
        .definitions
        .values()
        .copied()
        .filter(|&sym| is_file_body_local(sym, file_id, body_from))
        .map(|sym| sym.local_id.0)
        .collect();
    file_locals.sort_unstable();
    file_locals.dedup();
    let mut remap = FxHashMap::default();
    for (idx, &file_local) in file_locals.iter().enumerate() {
        let rel = body_from.checked_add(u32::try_from(idx).ok()?)?;
        remap.insert(
            SymbolId::new(file_id, file_local),
            SymbolId::new(file_id, rel),
        );
    }
    for &sym in resolved
        .value_refs
        .values()
        .chain(resolved.type_refs.values())
        .chain(resolved.expr_symbols.iter().flatten())
    {
        if is_file_body_local(sym, file_id, body_from) && !remap.contains_key(&sym) {
            return None;
        }
    }
    Some((file_locals, remap))
}

fn remap_resolved_body_locals(
    resolved: &mut ResolvedNames,
    file_id: u32,
    body_from: u32,
    remap: &FxHashMap<SymbolId, SymbolId>,
    sig_mutables: &FxHashSet<SymbolId>,
) {
    let map = |sym: SymbolId| remap.get(&sym).copied().unwrap_or(sym);
    for sym in resolved.definitions.values_mut() {
        *sym = map(*sym);
    }
    for sym in resolved.value_refs.values_mut() {
        *sym = map(*sym);
    }
    for sym in resolved.type_refs.values_mut() {
        *sym = map(*sym);
    }
    for sym in resolved.expr_symbols.iter_mut().flatten() {
        *sym = map(*sym);
    }
    let mut mutable_symbols: FxHashSet<SymbolId> = sig_mutables
        .iter()
        .copied()
        .filter(|&sym| !is_file_body_local(sym, file_id, body_from))
        .collect();
    for (&file_sym, &rel_sym) in remap {
        if sig_mutables.contains(&file_sym) {
            mutable_symbols.insert(rel_sym);
        }
    }
    resolved.mutable_symbols = mutable_symbols;
}

fn item_body_local_placement(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> Option<arandu_typeck::type_checker::info::BodyLocalPlacement> {
    let id = *super::items::item_ast_ids(db, file).get(&item_sym)?;
    let bases = (*super::items::item_bases(db, file, id))?;
    let own = *super::typing::item_source_spans(db, file).get(&item_sym)?;
    let item = super::items::item_ast(db, file, id);
    let Ok(item) = &*item.value else {
        return None;
    };
    let signatures = super::signatures::declaration_signatures(db, file);
    let file_id = *file.file_id(db);
    let body_from = super::resolution::resolved_headers(db, file)
        .declarations
        .symbols
        .iter_own()
        .filter(|symbol| !symbol.id.is_synthetic())
        .count() as u32;
    let frame = Frame {
        at: ItemPlacement {
            file_id,
            exprs: bases.exprs,
            offset: bases.offset,
            segments: Arc::default(),
            body_locals: None,
        },
        own,
        exprs: bases.exprs as usize..bases.exprs as usize + item.pool.exprs.len(),
        expr_spans: &item.pool.expr_spans,
    };
    let local_resolved = frame.resolved(&signatures.resolved, &signatures.resolved)?;
    let (file_local_ids, _) = compute_body_local_map(file_id, body_from, &local_resolved)?;
    Some(arandu_typeck::type_checker::info::BodyLocalPlacement {
        file_id,
        body_from,
        file_local_ids: file_local_ids.into(),
    })
}

/// Merge a local typing into a file view at `at`: the inverse of
/// [`item_local_typing`] for everything a file view takes from an item.
pub(super) fn place(
    info: &mut TypeInfo,
    names: &mut ResolvedNames,
    diagnostics: &mut Vec<Diagnostic>,
    local: &LocalTyping,
    at: &ItemPlacement,
) {
    info.merge_item_from(&local.type_info, at);
    let key = |key: &NodeKey| NodeKey {
        start: key.start + at.offset,
        end: key.end + at.offset,
    };
    let resolved = &local.resolved;
    names.value_refs.extend(
        resolved
            .value_refs
            .iter()
            .map(|(k, &v)| (key(k), at.symbol(v))),
    );
    names.type_refs.extend(
        resolved
            .type_refs
            .iter()
            .map(|(k, &v)| (key(k), at.symbol(v))),
    );
    for (index, slot) in resolved.expr_symbols.iter().enumerate() {
        let Some(value) = *slot else { continue };
        let index = at.exprs as usize + index;
        if names.expr_symbols.len() <= index {
            names.expr_symbols.resize(index + 1, None);
        }
        names.expr_symbols[index] = Some(at.symbol(value));
    }
    names.typed_comptime_arguments.extend(
        resolved
            .typed_comptime_arguments
            .iter()
            .map(|(k, v)| (key(k), v.clone())),
    );
    names.comptime_arguments.extend(
        resolved
            .comptime_arguments
            .iter()
            .map(|(k, &v)| (key(k), v)),
    );
    diagnostics.extend(local.diagnostics.iter().map(|diagnostic| {
        let mut diagnostic = diagnostic.clone();
        for_each_span(&mut diagnostic, |span| *span = at.span(*span));
        diagnostic
    }));
}

/// The item a typing is made local to, in file coordinates.
struct Frame<'a> {
    at: ItemPlacement,
    /// Declaration span; only what lies inside it belongs to the item.
    own: Span,
    /// The item's slice of the file expression arena.
    exprs: std::ops::Range<usize>,
    /// Spans of the item's expressions, relative to the item.
    expr_spans: &'a [Span],
}

impl Frame<'_> {
    fn inside(&self, start: u32, end: u32) -> bool {
        self.own.start <= start && end <= self.own.end
    }

    fn key(&self, key: NodeKey) -> Option<NodeKey> {
        self.inside(key.start, key.end).then(|| NodeKey {
            start: key.start - self.at.offset,
            end: key.end - self.at.offset,
        })
    }

    fn span(&self, span: Span) -> Option<Span> {
        (span.file_id == self.at.file_id && self.inside(span.start, span.end)).then(|| {
            Span::new(
                span.file_id,
                span.start - self.at.offset,
                span.end - self.at.offset,
            )
        })
    }

    /// Local index of a file expression that belongs to the item.
    fn expr(&self, index: usize) -> Option<usize> {
        let local = index.checked_sub(self.exprs.start)?;
        let span = *self.expr_spans.get(local)?;
        // The file span of the expression, as composition places it.
        let (start, end) = if span == Span::new(0, 0, 0) {
            (0, 0)
        } else {
            (span.start + self.at.offset, span.end + self.at.offset)
        };
        (self.exprs.contains(&index) && self.inside(start, end)).then_some(local)
    }

    fn keys<V: Clone + PartialEq>(
        &self,
        map: &FxHashMap<NodeKey, V>,
        signatures: &FxHashMap<NodeKey, V>,
    ) -> Option<FxHashMap<NodeKey, V>> {
        let mut local = FxHashMap::default();
        for (&key, value) in map {
            match self.key(key) {
                Some(key) => {
                    local.insert(key, value.clone());
                }
                None if signatures.get(&key) == Some(value) => {}
                None => return None,
            }
        }
        Some(local)
    }

    fn key_set(
        &self,
        set: &FxHashSet<NodeKey>,
        signatures: &FxHashSet<NodeKey>,
    ) -> Option<FxHashSet<NodeKey>> {
        let mut local = FxHashSet::default();
        for &key in set {
            match self.key(key) {
                Some(key) => {
                    local.insert(key);
                }
                None if signatures.contains(&key) => {}
                None => return None,
            }
        }
        Some(local)
    }

    fn spans<V: Clone + PartialEq>(
        &self,
        map: &FxHashMap<Span, V>,
        signatures: &FxHashMap<Span, V>,
    ) -> Option<FxHashMap<Span, V>> {
        let mut local = FxHashMap::default();
        for (&span, value) in map {
            match self.span(span) {
                Some(span) => {
                    local.insert(span, value.clone());
                }
                None if signatures.get(&span) == Some(value) => {}
                None => return None,
            }
        }
        Some(local)
    }

    /// The item's slice of a table indexed by the file expression arena,
    /// without trailing empty slots.
    fn slice<T: Copy + PartialEq>(
        &self,
        table: &[Option<T>],
        signatures: &[Option<T>],
    ) -> Option<Vec<Option<T>>> {
        let mut local = Vec::new();
        for (index, slot) in table.iter().enumerate() {
            let Some(value) = slot else { continue };
            match self.expr(index) {
                Some(local_index) => {
                    if local.len() <= local_index {
                        local.resize(local_index + 1, None);
                    }
                    local[local_index] = Some(*value);
                }
                None if signatures.get(index).copied().flatten() == Some(*value) => {}
                None => return None,
            }
        }
        Some(local)
    }

    fn localize(
        &self,
        typed: &TypeCheckResult,
        signatures: &TypeCheckResult,
    ) -> Option<LocalTyping> {
        Some(LocalTyping {
            resolved: self.resolved(&typed.resolved, &signatures.resolved)?,
            type_info: self.type_info(&typed.type_info, &signatures.type_info)?,
            diagnostics: typed
                .diagnostics
                .iter()
                .map(|diagnostic| self.diagnostic(diagnostic))
                .collect::<Option<_>>()?,
        })
    }

    fn resolved(&self, typed: &ResolvedNames, signatures: &ResolvedNames) -> Option<ResolvedNames> {
        let ResolvedNames {
            deferred_comptime_functions,
            deferred_loop_bodies,
            comptime_branches,
            comptime_loops,
            comptime_arguments,
            typed_comptime_arguments,
            definitions,
            expr_symbols,
            value_refs,
            type_refs,
            mutable_symbols,
            hole_scopes,
        } = typed;
        // A hole's scope belongs to the whole-file resolution; an item with
        // one is checked on the full path.
        if !hole_scopes.is_empty() {
            return None;
        }
        Some(ResolvedNames {
            deferred_comptime_functions: deferred_comptime_functions.clone(),
            deferred_loop_bodies: self
                .key_set(deferred_loop_bodies, &signatures.deferred_loop_bodies)?,
            comptime_branches: self.keys(comptime_branches, &signatures.comptime_branches)?,
            comptime_loops: self.keys(comptime_loops, &signatures.comptime_loops)?,
            comptime_arguments: self.keys(comptime_arguments, &signatures.comptime_arguments)?,
            typed_comptime_arguments: self.keys(
                typed_comptime_arguments,
                &signatures.typed_comptime_arguments,
            )?,
            definitions: self.keys(definitions, &signatures.definitions)?,
            expr_symbols: self.slice(expr_symbols, &signatures.expr_symbols)?,
            value_refs: self.keys(value_refs, &signatures.value_refs)?,
            type_refs: self.keys(type_refs, &signatures.type_refs)?,
            mutable_symbols: mutable_symbols.clone(),
            hole_scopes: rustc_hash::FxHashMap::default(),
        })
    }

    fn type_info(&self, typed: &TypeInfo, signatures: &TypeInfo) -> Option<TypeInfo> {
        // Every field is named so that a new positional table cannot be
        // copied in file coordinates unnoticed. The rest are keyed by symbol
        // or by type and carry no position.
        let TypeInfo {
            target_identity: _,
            target_pointer_width: _,
            target_layout: _,
            type_interner: _,
            expr_types,
            ctfe_roots,
            ctfe_values,
            ctfe_global_values: _,
            decl_types: _,
            deferred_headers: _,
            concrete_headers: _,
            header_requests,
            return_borrow_summaries: _,
            struct_fields: _,
            private_fields: _,
            interior_mutable_types: _,
            non_copy_types: _,
            non_send_types: _,
            non_sync_types: _,
            unsafe_send_types: _,
            unsafe_sync_types: _,
            non_null_types: _,
            enum_variants: _,
            enum_variant_tags: _,
            empty_enums: _,
            destructors: _,
            destructor_instances: _,
            generic_params: _,
            generic_defaults: _,
            callback_bounds: _,
            param_constraints: _,
            interfaces: _,
            variant_instantiations: _,
            function_effects: _,
            unsafe_functions: _,
            spec_functions: _,
            ghost_symbols: _,
            variadic_functions: _,
            exported_functions: _,
            cold_functions: _,
            target_feature_functions: _,
            struct_repr_c: _,
            struct_unions: _,
            struct_field_defaults,
            func_param_defaults,
            derived_methods: _,
            closures,
            adjustments,
            closure_temporaries,
        } = typed;
        if !closures.is_empty()
            || !adjustments.is_empty()
            || !closure_temporaries.is_empty()
            || *struct_field_defaults != signatures.struct_field_defaults
            || *func_param_defaults != signatures.func_param_defaults
        {
            return None;
        }
        let mut local = typed.clone();
        local.expr_types = self.slice(expr_types, &signatures.expr_types)?;
        local.ctfe_roots = Vec::new();
        for root in ctfe_roots {
            match self.expr(root.as_usize()) {
                Some(index) => local
                    .ctfe_roots
                    .push(arandu_parser::ast_pool::ExprId::new(index)),
                None if signatures.ctfe_roots.contains(root) => {}
                None => return None,
            }
        }
        local.ctfe_values = self.spans(ctfe_values, &signatures.ctfe_values)?;
        local.header_requests = FxHashMap::default();
        for (key, &span) in header_requests {
            match self.span(span) {
                Some(span) => {
                    local.header_requests.insert(key.clone(), span);
                }
                None if signatures.header_requests.get(key) == Some(&span) => {}
                None => return None,
            }
        }
        local.struct_field_defaults = FxHashMap::default();
        local
            .func_param_defaults
            .retain(|_, default| !matches!(default, arandu_typeck::ParamDefault::LocalExpr { .. }));
        without_signatures(&mut local, signatures);
        Some(local)
    }

    /// Every position of the diagnostic in this file must lie in the item.
    fn diagnostic(&self, diagnostic: &Diagnostic) -> Option<Diagnostic> {
        let mut local = diagnostic.clone();
        let mut ok = true;
        for_each_span(&mut local, |span| {
            if span.file_id != self.at.file_id || *span == Span::new(0, 0, 0) {
                return;
            }
            match self.span(*span) {
                Some(relative) => *span = relative,
                None => ok = false,
            }
        });
        ok.then_some(local)
    }
}

/// Drops the entries the item typing copied from the signatures; merging them
/// onto a file view that starts from the signatures changes nothing. Types
/// are compared by `TypeId` only when the item interner extends theirs.
fn without_signatures(local: &mut TypeInfo, signatures: &TypeInfo) {
    fn same_map<K: Eq + std::hash::Hash, V: PartialEq>(
        map: &mut FxHashMap<K, V>,
        base: &FxHashMap<K, V>,
    ) {
        map.retain(|key, value| base.get(key) != Some(value));
    }
    fn same_arc<K: Eq + std::hash::Hash, V>(
        map: &mut FxHashMap<K, Arc<V>>,
        base: &FxHashMap<K, Arc<V>>,
    ) {
        map.retain(|key, value| !base.get(key).is_some_and(|base| Arc::ptr_eq(value, base)));
    }
    fn same_set<K: Eq + std::hash::Hash>(set: &mut FxHashSet<K>, base: &FxHashSet<K>) {
        set.retain(|key| !base.contains(key));
    }
    if local.type_interner.extends(&signatures.type_interner) {
        same_map(&mut local.decl_types, &signatures.decl_types);
        same_map(&mut local.generic_defaults, &signatures.generic_defaults);
        same_map(&mut local.callback_bounds, &signatures.callback_bounds);
    }
    same_map(
        &mut local.ctfe_global_values,
        &signatures.ctfe_global_values,
    );
    same_map(
        &mut local.return_borrow_summaries,
        &signatures.return_borrow_summaries,
    );
    same_map(&mut local.enum_variant_tags, &signatures.enum_variant_tags);
    same_map(&mut local.destructors, &signatures.destructors);
    same_map(&mut local.function_effects, &signatures.function_effects);
    same_arc(&mut local.concrete_headers, &signatures.concrete_headers);
    same_arc(&mut local.struct_fields, &signatures.struct_fields);
    same_arc(&mut local.generic_params, &signatures.generic_params);
    same_arc(&mut local.param_constraints, &signatures.param_constraints);
    same_set(&mut local.deferred_headers, &signatures.deferred_headers);
    same_set(&mut local.private_fields, &signatures.private_fields);
    same_set(
        &mut local.interior_mutable_types,
        &signatures.interior_mutable_types,
    );
    same_set(&mut local.non_copy_types, &signatures.non_copy_types);
    same_set(&mut local.empty_enums, &signatures.empty_enums);
    same_set(&mut local.non_send_types, &signatures.non_send_types);
    same_set(&mut local.non_sync_types, &signatures.non_sync_types);
    same_set(&mut local.unsafe_send_types, &signatures.unsafe_send_types);
    same_set(&mut local.unsafe_sync_types, &signatures.unsafe_sync_types);
    same_set(&mut local.non_null_types, &signatures.non_null_types);
    same_set(&mut local.unsafe_functions, &signatures.unsafe_functions);
    same_set(
        &mut local.exported_functions,
        &signatures.exported_functions,
    );
    same_set(&mut local.cold_functions, &signatures.cold_functions);
    same_map(
        &mut local.target_feature_functions,
        &signatures.target_feature_functions,
    );
    same_set(
        &mut local.variadic_functions,
        &signatures.variadic_functions,
    );
    same_set(&mut local.struct_repr_c, &signatures.struct_repr_c);
    same_set(&mut local.struct_unions, &signatures.struct_unions);
    same_map(
        &mut local.func_param_defaults,
        &signatures.func_param_defaults,
    );
    same_map(&mut local.derived_methods, &signatures.derived_methods);
}

/// Every position a diagnostic carries.
pub(crate) fn for_each_span(diagnostic: &mut Diagnostic, mut f: impl FnMut(&mut Span)) {
    let Diagnostic {
        code: _,
        severity: _,
        kind: _,
        message: _,
        span,
        primary_label: _,
        labels,
        notes: _,
        hints,
    } = diagnostic;
    f(span);
    for label in labels {
        f(&mut label.span);
    }
    for hint in hints {
        if let Some(replacement) = &mut hint.replacement {
            f(&mut replacement.span);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::typing::compose_items;
    use crate::{DatabaseImpl, StableHash};
    use std::path::{Path, PathBuf};

    fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                collect(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "aru") {
                files.push(path);
            }
        }
    }

    fn normalized(result: &arandu_typeck::TypeCheckResult) -> blake3::Hash {
        let mut result = result.clone();
        let types = &mut result.type_info_mut().expr_types;
        while types.last() == Some(&None) {
            types.pop();
        }
        result.stable_hash()
    }

    /// The typing run on the item AST equals the file typing made local, for
    /// every item that takes it.
    #[test]
    fn direct_typing_equals_the_file_typing_made_local() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["examples", "stdlib", "tests"] {
            collect(&root.join(dir), &mut files);
        }
        files.sort();
        let (mut items, mut direct) = (0, 0);
        for path in files {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut db = DatabaseImpl::new();
            let file = db.new_file(path.display().to_string(), text);
            let parsed = super::super::parse(&db, file);
            let Ok(program) = &**parsed else { continue };
            let signatures = super::super::declaration_signatures(&db, file);
            for symbol in arandu_typeck::body_item_symbols(program, &signatures.resolved) {
                items += 1;
                let Some(local) = super::item_direct_typing(&db, file, symbol) else {
                    continue;
                };
                direct += 1;
                let id = super::super::items::item_ast_ids(&db, file)[&symbol];
                let bases = super::super::items::item_bases(&db, file, id).expect("composed");
                let item = super::super::items::item_ast(&db, file, id);
                let Ok(item) = &*item.value else {
                    panic!("item parse")
                };
                let body_locals = super::item_body_local_placement(&db, file, symbol);
                let at = super::ItemPlacement {
                    file_id: *file.file_id(&db),
                    exprs: bases.exprs,
                    offset: bases.offset,
                    segments: Default::default(),
                    body_locals,
                };
                let exprs = at.exprs as usize..at.exprs as usize + item.pool.exprs.len();
                let frame = super::Frame {
                    at: at.clone(),
                    own: super::super::typing::item_source_spans(&db, file)[&symbol],
                    exprs,
                    expr_spans: &item.pool.expr_spans,
                };
                let mut converted = frame
                    .localize(
                        crate::ctfe::item_staged_typing(&db, file, symbol),
                        signatures,
                    )
                    .unwrap_or_else(|| panic!("{} {symbol:?}: not local", path.display()));
                let file_id = *file.file_id(&db);
                let body_from = super::super::resolution::resolved_headers(&db, file)
                    .declarations
                    .symbols
                    .iter_own()
                    .filter(|s| !s.id.is_synthetic())
                    .count() as u32;
                let own_defs: rustc_hash::FxHashSet<_> =
                    converted.resolved.definitions.values().copied().collect();
                converted.resolved.mutable_symbols.retain(|&sym| {
                    !super::is_file_body_local(sym, file_id, body_from) || own_defs.contains(&sym)
                });
                let mut placed_direct = (**local).clone();
                if let Some(body_locals) = &at.body_locals {
                    let map = |sym: &mut arandu_middle::SymbolId| {
                        *sym = body_locals.map_symbol(*sym);
                    };
                    for sym in placed_direct.resolved.definitions.values_mut() {
                        map(sym);
                    }
                    for sym in placed_direct.resolved.value_refs.values_mut() {
                        map(sym);
                    }
                    for sym in placed_direct.resolved.type_refs.values_mut() {
                        map(sym);
                    }
                    for sym in placed_direct.resolved.expr_symbols.iter_mut().flatten() {
                        map(sym);
                    }
                    placed_direct.resolved.mutable_symbols = placed_direct
                        .resolved
                        .mutable_symbols
                        .into_iter()
                        .map(|mut sym| {
                            map(&mut sym);
                            sym
                        })
                        .collect();
                    placed_direct.type_info.decl_types = placed_direct
                        .type_info
                        .decl_types
                        .into_iter()
                        .map(|(mut sym, ty)| {
                            map(&mut sym);
                            (sym, ty)
                        })
                        .collect();
                }
                assert_eq!(
                    crate::stable_hash::local_typing_hash(&placed_direct, &signatures.symbols),
                    crate::stable_hash::local_typing_hash(&converted, &signatures.symbols),
                    "{} {symbol:?}",
                    path.display()
                );
            }
        }
        assert!(
            items > 500 && direct * 100 >= items * 80,
            "{direct} of {items} items typed directly"
        );
    }

    /// A struct literal that takes field defaults is typed on its item program,
    /// and the file views it places equal those of the file typing.
    #[test]
    fn field_defaults_place_back_into_the_file_views() {
        let source = "struct Point {\n    x: int = 5\n    y: int = 7 + 1\n}\n\nfunc make(): int {\n    let p = Point { x: 1 }\n    return p.x + p.y\n}\n\nfunc main(): int {\n    return make()\n}\n";
        let mut db = DatabaseImpl::new();
        let file = db.new_file("defaults.aru".into(), source.into());
        let signatures = super::super::declaration_signatures(&db, file);
        let make = signatures
            .symbols
            .iter()
            .find(|symbol| symbol.name == "make")
            .expect("make")
            .id;
        let program = super::super::programs::item_program(&db, file, make)
            .as_ref()
            .expect("item program");
        assert_eq!(program.segments.len(), 1);
        assert_eq!(program.defaults.len(), 2);
        assert!(super::item_direct_typing(&db, file, make).is_some());
        for declarations_only in [true, false] {
            assert_eq!(
                normalized(&compose_items(&db, file, declarations_only, true)),
                normalized(&compose_items(&db, file, declarations_only, false)),
                "declarations only: {declarations_only}"
            );
        }
    }

    /// File views placed from local typings equal the views merged in file
    /// coordinates, except for empty slots past the last typed expression.
    #[test]
    fn local_placement_rebuilds_the_file_views() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        for dir in ["examples", "stdlib", "tests"] {
            collect(&root.join(dir), &mut files);
        }
        files.sort();
        let (mut items, mut local) = (0, 0);
        for path in files {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut db = DatabaseImpl::new();
            let file = db.new_file(path.display().to_string(), text);
            let parsed = super::super::parse(&db, file);
            let Ok(program) = &**parsed else { continue };
            let signatures = super::super::declaration_signatures(&db, file);
            for symbol in arandu_typeck::body_item_symbols(program, &signatures.resolved) {
                items += 1;
                local += usize::from(super::item_local_typing(&db, file, symbol).is_some());
            }
            for declarations_only in [true, false] {
                let placed = compose_items(&db, file, declarations_only, true);
                let merged = compose_items(&db, file, declarations_only, false);
                assert_eq!(
                    normalized(&placed),
                    normalized(&merged),
                    "{} (declarations only: {declarations_only})",
                    path.display()
                );
            }
        }
        assert!(
            items > 500 && local * 100 >= items * 95,
            "{local} of {items} items typed locally"
        );
    }
}
