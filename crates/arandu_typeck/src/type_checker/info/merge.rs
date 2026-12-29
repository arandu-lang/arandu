use std::sync::Arc;

use smallvec::SmallVec;

use crate::SymbolId;
use arandu_middle::layout::{StructFieldInfo, StructFields};
use arandu_parser::ast_pool::ExprId;

use super::super::types;
use super::translate::reintern_type_cached;
use super::{
    Adjustment, ClosureCaptureField, ClosureParam, ClosureRecipe, ConcreteHeader, EnumPayloadShape,
    InterfaceConstraint, OwningCode, TypeInfo,
};
use arandu_middle::types::TypeId;

/// Maps item-relative body local IDs (`body_from + i`) back to their file's
/// dense `SymbolId` (`file_local_ids[i]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyLocalPlacement {
    pub file_id: u32,
    pub body_from: u32,
    pub file_local_ids: Arc<[u32]>,
}

impl BodyLocalPlacement {
    #[must_use]
    pub fn map_symbol(&self, sym: SymbolId) -> SymbolId {
        if sym.file_id == self.file_id && !sym.is_synthetic() && sym.local_id.0 >= self.body_from {
            let rel = (sym.local_id.0 - self.body_from) as usize;
            if let Some(&file_local) = self.file_local_ids.get(rel) {
                return SymbolId::new(self.file_id, file_local);
            }
        }
        sym
    }
}

/// Where an item-local typing shard sits in its file (RFC 0042): its
/// expression IDs start at `exprs` in the file arena and its spans in
/// `file_id` at `offset`. The default places a shard already in file
/// coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemPlacement {
    pub file_id: u32,
    pub exprs: u32,
    pub offset: u32,
    /// Other items whose AST the shard's program appends after its own: the
    /// field defaults it lowers.
    pub segments: Arc<[PlacedSegment]>,
    /// Remaps item-relative body local symbols back to file-wide `SymbolId`s.
    pub body_locals: Option<BodyLocalPlacement>,
}

/// One appended item of a local program and where it sits in its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacedSegment {
    pub file_id: u32,
    /// Spans of the segment start at `local_offset` in the local program
    /// and cover `len` bytes.
    pub local_offset: u32,
    pub len: u32,
    /// Its expressions start at `local_exprs` and are `exprs_len` long.
    pub local_exprs: u32,
    pub exprs_len: u32,
    /// Start of the item in its file.
    pub offset: u32,
    /// Its first expression in the arena of the placement's file; `None` for
    /// an item of another file, whose expressions have no slot there.
    pub exprs: Option<u32>,
}

impl ItemPlacement {
    /// The `Span::new(0, 0, 0)` placeholder of synthetic nodes is not a
    /// position and is never moved, as in `Program::append_item`.
    #[must_use]
    pub fn span(&self, span: arandu_middle::Span) -> arandu_middle::Span {
        if span == arandu_middle::Span::new(0, 0, 0) {
            return span;
        }
        for segment in self.segments.iter() {
            if span.file_id == segment.file_id
                && segment.local_offset <= span.start
                && span.end <= segment.local_offset + segment.len
            {
                return arandu_middle::Span::new(
                    span.file_id,
                    span.start - segment.local_offset + segment.offset,
                    span.end - segment.local_offset + segment.offset,
                );
            }
        }
        if span.file_id != self.file_id {
            return span;
        }
        arandu_middle::Span::new(
            span.file_id,
            span.start + self.offset,
            span.end + self.offset,
        )
    }

    #[must_use]
    pub fn expr(&self, expr: ExprId) -> ExprId {
        ExprId::new(expr.as_usize() + self.exprs as usize)
    }

    /// Maps an item-relative symbol ID back to file coordinates when `body_locals`
    /// is attached; leaves all other symbols unchanged.
    #[must_use]
    pub fn symbol(&self, sym: SymbolId) -> SymbolId {
        match &self.body_locals {
            Some(body_locals) => body_locals.map_symbol(sym),
            None => sym,
        }
    }

    /// File arena slot of a local expression; `None` when it belongs to an
    /// item of another file.
    #[must_use]
    pub fn slot(&self, local: usize) -> Option<usize> {
        for segment in self.segments.iter() {
            let start = segment.local_exprs as usize;
            if (start..start + segment.exprs_len as usize).contains(&local) {
                return segment.exprs.map(|base| base as usize + local - start);
            }
        }
        Some(self.exprs as usize + local)
    }
}

impl TypeInfo {
    pub fn merge_from(&mut self, other: &TypeInfo) {
        self.merge_context(
            other,
            |symbol| symbol,
            false,
            true,
            &ItemPlacement::default(),
        );
    }

    /// Merge `other` into `self` using a caller-supplied `TypeId` translation
    /// cache sized to `other.type_interner.len()`.
    pub fn merge_from_with_cache(&mut self, other: &TypeInfo, cache: &mut [Option<TypeId>]) {
        self.merge_context_with_cache(
            other,
            |symbol| symbol,
            false,
            true,
            &ItemPlacement::default(),
            cache,
        );
    }

    /// Moves the expression tables and spans of an item-local shard to `at`,
    /// in place: the inverse of making them local.
    pub fn place_at(&mut self, at: &ItemPlacement) {
        if at.segments.is_empty() {
            let mut expr_types = vec![None; at.exprs as usize];
            expr_types.append(&mut self.expr_types);
            self.expr_types = expr_types;
        } else {
            let mut expr_types = vec![None; at.exprs as usize];
            for (local, slot) in std::mem::take(&mut self.expr_types).into_iter().enumerate() {
                let (Some(ty), Some(index)) = (slot, at.slot(local)) else {
                    continue;
                };
                if expr_types.len() <= index {
                    expr_types.resize(index + 1, None);
                }
                expr_types[index].get_or_insert(ty);
            }
            self.expr_types = expr_types;
        }
        for root in &mut self.ctfe_roots {
            *root = at.expr(*root);
        }
        self.ctfe_values = std::mem::take(&mut self.ctfe_values)
            .into_iter()
            .map(|(span, value)| (at.span(span), value))
            .collect();
        for span in self.header_requests.values_mut() {
            *span = at.span(*span);
        }
        // A default of another file has no slot in this one.
        self.struct_field_defaults = std::mem::take(&mut self.struct_field_defaults)
            .into_iter()
            .filter_map(|(key, expr)| Some((key, ExprId::new(at.slot(expr.as_usize())?))))
            .collect();
        self.func_param_defaults = std::mem::take(&mut self.func_param_defaults)
            .into_iter()
            .filter_map(|(key, default)| {
                let updated = match default {
                    super::ParamDefault::LocalExpr { expr, ty } => super::ParamDefault::LocalExpr {
                        expr: ExprId::new(at.slot(expr.as_usize())?),
                        ty,
                    },
                    other => other,
                };
                Some((key, updated))
            })
            .collect();
        for recipe in self.derived_methods.values_mut() {
            recipe.span = at.span(recipe.span);
        }
        if at.body_locals.is_some() {
            self.decl_types = std::mem::take(&mut self.decl_types)
                .into_iter()
                .map(|(sym, ty)| (at.symbol(sym), ty))
                .collect();
            self.closure_temporaries = std::mem::take(&mut self.closure_temporaries)
                .into_iter()
                .map(|(span, mut temp)| {
                    temp.local = at.symbol(temp.local);
                    (span, temp)
                })
                .collect();
        }
    }

    /// Merge an item shard recorded in item-local coordinates, placing its
    /// expression tables and spans at `at`. Thread captures are never item
    /// local: their recipes and synthetic names carry file positions.
    pub fn merge_item_from(&mut self, item: &TypeInfo, at: &ItemPlacement) {
        self.merge_context(item, |symbol| at.symbol(symbol), false, true, at);
    }
    /// Compose units from one revision without cloning their interners or
    /// translating identical source-owned headers for every body. Only
    /// functions/parameters/locals may be rebased; nominal metadata is shared
    /// by source identity. Not suitable for merging metadata across revisions.
    pub fn merge_codegen_context(
        &mut self,
        other: &TypeInfo,
        remap: impl Fn(SymbolId) -> SymbolId,
        include_expressions: bool,
    ) {
        self.merge_codegen_context_at(other, remap, include_expressions, &ItemPlacement::default());
    }

    /// [`Self::merge_codegen_context`] of a unit context in item-local
    /// coordinates, placed at `at` as it is merged: the same result as
    /// [`Self::place_at`] followed by the merge, without copying the context.
    pub fn merge_codegen_context_at(
        &mut self,
        other: &TypeInfo,
        remap: impl Fn(SymbolId) -> SymbolId,
        include_expressions: bool,
        at: &ItemPlacement,
    ) {
        self.merge_context(other, remap, true, include_expressions, at);
    }

    fn merge_context(
        &mut self,
        other: &TypeInfo,
        remap: impl Fn(SymbolId) -> SymbolId,
        shared_headers: bool,
        include_expressions: bool,
        at: &ItemPlacement,
    ) {
        let mut cache = vec![None; other.type_interner.len()];
        self.merge_context_with_cache(
            other,
            remap,
            shared_headers,
            include_expressions,
            at,
            &mut cache,
        );
    }

    fn merge_context_with_cache(
        &mut self,
        other: &TypeInfo,
        remap: impl Fn(SymbolId) -> SymbolId,
        shared_headers: bool,
        include_expressions: bool,
        at: &ItemPlacement,
        cache: &mut [Option<TypeId>],
    ) {
        self.merge_symbol_contracts(other, &remap, at);
        self.merge_concrete_headers(other, &remap, shared_headers, cache);
        self.merge_closures(other, &remap, cache);
        for (span, adjustment) in &other.adjustments {
            let kind = match &adjustment.kind {
                super::AdjustmentKind::Call {
                    function,
                    type_args,
                } => super::AdjustmentKind::Call {
                    function: remap(*function),
                    type_args: type_args
                        .iter()
                        .map(|&ty| {
                            reintern_type_cached(
                                &mut self.type_interner,
                                &other.type_interner,
                                ty,
                                cache,
                            )
                        })
                        .collect(),
                },
                super::AdjustmentKind::Unsize => super::AdjustmentKind::Unsize,
                super::AdjustmentKind::TextView => super::AdjustmentKind::TextView,
                super::AdjustmentKind::VecView => super::AdjustmentKind::VecView,
            };
            let adjusted = Adjustment {
                kind,
                from: reintern_type_cached(
                    &mut self.type_interner,
                    &other.type_interner,
                    adjustment.from,
                    cache,
                ),
                to: reintern_type_cached(
                    &mut self.type_interner,
                    &other.type_interner,
                    adjustment.to,
                    cache,
                ),
            };
            self.adjustments.insert(*span, adjusted);
        }
        for (span, temporary) in &other.closure_temporaries {
            let temporary = super::ClosureTemporary {
                local: remap(temporary.local),
                ty: reintern_type_cached(
                    &mut self.type_interner,
                    &other.type_interner,
                    temporary.ty,
                    cache,
                ),
            };
            self.closure_temporaries.insert(*span, temporary);
        }
        // Fast path: empty body shards / empty import stubs.
        if context_shard_is_empty(other) {
            return;
        }
        self.merge_nominal_tables(other, &remap, shared_headers, at, cache);
        self.merge_expression_tables(other, include_expressions, at, cache);
    }

    fn merge_symbol_contracts<F>(&mut self, other: &TypeInfo, remap: &F, at: &ItemPlacement)
    where
        F: Fn(SymbolId) -> SymbolId,
    {
        // Symbol safety contracts are independent of expression-type shards.
        self.unsafe_functions
            .extend(other.unsafe_functions.iter().copied().map(&remap));
        self.spec_functions
            .extend(other.spec_functions.iter().copied().map(&remap));
        self.ghost_symbols
            .extend(other.ghost_symbols.iter().copied().map(&remap));
        self.exported_functions
            .extend(other.exported_functions.iter().copied().map(&remap));
        self.cold_functions
            .extend(other.cold_functions.iter().copied().map(&remap));
        for (symbol, features) in &other.target_feature_functions {
            self.target_feature_functions
                .insert(remap(*symbol), features.clone());
        }
        self.variadic_functions
            .extend(other.variadic_functions.iter().copied().map(&remap));
        for (&symbol, &effects) in &other.function_effects {
            self.function_effects.insert(remap(symbol), effects);
        }

        self.deferred_headers
            .extend(other.deferred_headers.iter().copied().map(&remap));
        self.header_requests.extend(
            other
                .header_requests
                .iter()
                .map(|(key, &span)| (key.clone(), at.span(span))),
        );
    }

    fn merge_concrete_headers<F>(
        &mut self,
        other: &TypeInfo,
        remap: &F,
        shared_headers: bool,
        cache: &mut [Option<TypeId>],
    ) where
        F: Fn(SymbolId) -> SymbolId,
    {
        for (key, header) in &other.concrete_headers {
            if shared_headers && self.concrete_headers.contains_key(key) {
                continue;
            }
            let signature = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                header.signature,
                cache,
            );
            let fields = header.fields.as_ref().map(|fields| {
                Arc::new(StructFields::from_entries(fields.iter().map(|field| {
                    StructFieldInfo {
                        name: field.name.clone(),
                        symbol: field.symbol.map(&remap),
                        index: field.index,
                        ty: reintern_type_cached(
                            &mut self.type_interner,
                            &other.type_interner,
                            field.ty,
                            cache,
                        ),
                    }
                })))
            });
            let variants = header
                .variants
                .iter()
                .map(|(symbol, tag, payload)| {
                    (
                        remap(*symbol),
                        *tag,
                        match payload {
                            EnumPayloadShape::Unit => EnumPayloadShape::Unit,
                            EnumPayloadShape::Tuple(items) => EnumPayloadShape::Tuple(
                                items
                                    .iter()
                                    .map(|&id| {
                                        reintern_type_cached(
                                            &mut self.type_interner,
                                            &other.type_interner,
                                            id,
                                            cache,
                                        )
                                    })
                                    .collect(),
                            ),
                        },
                    )
                })
                .collect();
            let mut key = key.clone();
            key.definition = remap(key.definition);
            self.concrete_headers.insert(
                key,
                Arc::new(ConcreteHeader {
                    signature,
                    fields,
                    variants,
                }),
            );
        }
    }

    pub(super) fn merge_closures<F>(
        &mut self,
        other: &TypeInfo,
        remap: &F,
        cache: &mut [Option<TypeId>],
    ) where
        F: Fn(SymbolId) -> SymbolId,
    {
        for (span, recipe) in &other.closures {
            let fields = recipe
                .fields
                .iter()
                .map(|field| ClosureCaptureField {
                    name: field.name.clone(),
                    symbol: remap(field.symbol),
                    source: remap(field.source),
                    ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        field.ty,
                        cache,
                    ),
                    field_ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        field.field_ty,
                        cache,
                    ),
                    span: field.span,
                    mode: field.mode,
                })
                .collect();
            let params = recipe
                .params
                .iter()
                .map(|param| ClosureParam {
                    symbol: remap(param.symbol),
                    ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        param.ty,
                        cache,
                    ),
                })
                .collect();
            let return_type = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                recipe.return_type,
                cache,
            );
            let owning = recipe.owning.as_ref().map(|code| OwningCode {
                symbol: remap(code.symbol),
                env_param: remap(code.env_param),
                params: code.params.iter().copied().map(remap).collect(),
                host_name: code.host_name.clone(),
                closure_ty: reintern_type_cached(
                    &mut self.type_interner,
                    &other.type_interner,
                    code.closure_ty,
                    cache,
                ),
            });
            self.closures.insert(
                *span,
                ClosureRecipe {
                    lambda_span: recipe.lambda_span,
                    struct_symbol: remap(recipe.struct_symbol),
                    struct_name: recipe.struct_name.clone(),
                    method_symbol: remap(recipe.method_symbol),
                    method_name: recipe.method_name.clone(),
                    self_param: remap(recipe.self_param),
                    params,
                    fields,
                    return_type,
                    host_name: recipe.host_name.clone(),
                    adapts: recipe.adapts.map(remap),
                    owning,
                },
            );
        }
    }

    fn merge_nominal_tables<F>(
        &mut self,
        other: &TypeInfo,
        remap: &F,
        shared_headers: bool,
        at: &ItemPlacement,
        cache: &mut [Option<TypeId>],
    ) where
        F: Fn(SymbolId) -> SymbolId,
    {
        for (&symbol, &other_type_id) in &other.decl_types {
            let mapped = remap(symbol);
            if shared_headers && mapped == symbol && self.decl_types.contains_key(&mapped) {
                continue;
            }
            let id = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                other_type_id,
                cache,
            );
            self.record_decl_type(mapped, id);
        }
        self.return_borrow_summaries.extend(
            other
                .return_borrow_summaries
                .iter()
                .map(|(&symbol, summary)| (remap(symbol), summary.clone())),
        );
        for (symbol, fields) in &other.struct_fields {
            if shared_headers && self.struct_fields.contains_key(symbol) {
                continue;
            }
            let translated: StructFields =
                StructFields::from_entries(fields.iter().map(|f| StructFieldInfo {
                    name: f.name.clone(),
                    symbol: f.symbol,
                    ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        f.ty,
                        cache,
                    ),
                    index: f.index,
                }));
            self.struct_fields.insert(*symbol, Arc::new(translated));
        }
        self.private_fields
            .extend(other.private_fields.iter().copied());
        for (symbol, (enum_id, shape)) in &other.enum_variants {
            if shared_headers && self.enum_variants.contains_key(symbol) {
                continue;
            }
            let translated_shape = match shape {
                EnumPayloadShape::Unit => EnumPayloadShape::Unit,
                EnumPayloadShape::Tuple(tids) => {
                    let mut new_tids = Vec::with_capacity(tids.len());
                    for &tid in tids {
                        new_tids.push(reintern_type_cached(
                            &mut self.type_interner,
                            &other.type_interner,
                            tid,
                            cache,
                        ));
                    }
                    EnumPayloadShape::Tuple(new_tids)
                }
            };
            self.enum_variants
                .insert(*symbol, (*enum_id, translated_shape));
        }
        for (&symbol, &tag) in &other.enum_variant_tags {
            self.enum_variant_tags.insert(symbol, tag);
        }
        for (&type_symbol, &destructor) in &other.destructors {
            self.destructors.insert(type_symbol, destructor);
        }
        for (&other_type, &destructor) in &other.destructor_instances {
            let concrete = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                other_type,
                cache,
            );
            self.destructor_instances
                .insert(concrete, remap(destructor));
        }
        for (symbol, params) in &other.generic_params {
            self.generic_params.insert(*symbol, Arc::clone(params));
        }
        for (symbol, &def_tid) in &other.generic_defaults {
            if shared_headers && self.generic_defaults.contains_key(symbol) {
                continue;
            }
            let id = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                def_tid,
                cache,
            );
            self.generic_defaults.insert(*symbol, id);
        }
        for (symbol, &bound) in &other.callback_bounds {
            if shared_headers && self.callback_bounds.contains_key(symbol) {
                continue;
            }
            let id =
                reintern_type_cached(&mut self.type_interner, &other.type_interner, bound, cache);
            self.callback_bounds.insert(*symbol, id);
        }
        for (symbol, constraints) in &other.param_constraints {
            if shared_headers && self.param_constraints.contains_key(symbol) {
                continue;
            }
            let mut translated_constraints = Vec::with_capacity(constraints.len());
            for c in constraints.iter() {
                let mut new_args = SmallVec::with_capacity(c.type_args.len());
                for &arg in &c.type_args {
                    new_args.push(reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        arg,
                        cache,
                    ));
                }
                translated_constraints.push(InterfaceConstraint {
                    iface_sym: c.iface_sym,
                    type_args: new_args,
                });
            }
            self.param_constraints
                .insert(*symbol, Arc::new(translated_constraints));
        }
        for (symbol, interface_info) in &other.interfaces {
            if shared_headers && self.interfaces.contains_key(symbol) {
                continue;
            }
            let mut translated_methods = Vec::with_capacity(interface_info.methods.len());
            for m in &interface_info.methods {
                let sig_id = reintern_type_cached(
                    &mut self.type_interner,
                    &other.type_interner,
                    m.sig_id,
                    cache,
                );
                translated_methods.push(types::InterfaceMethod {
                    name: m.name.clone(),
                    sig_id,
                    generic_params: m.generic_params.clone(),
                });
            }
            self.interfaces.insert(
                *symbol,
                types::InterfaceInfo {
                    self_param: interface_info.self_param,
                    sealed: interface_info.sealed,
                    methods: translated_methods,
                },
            );
        }
        self.struct_repr_c.extend(&other.struct_repr_c);
        self.struct_unions.extend(&other.struct_unions);
        for ((sym, name), &expr_id) in &other.struct_field_defaults {
            // A default of another file has no slot in this one.
            if let Some(slot) = at.slot(expr_id.as_usize()) {
                self.struct_field_defaults
                    .insert((remap(*sym), name.clone()), ExprId::new(slot));
            }
        }
        for ((sym, index), default) in &other.func_param_defaults {
            let translated = match default {
                super::ParamDefault::LocalExpr { expr, ty } => {
                    let Some(slot) = at.slot(expr.as_usize()) else {
                        continue;
                    };
                    super::ParamDefault::LocalExpr {
                        expr: ExprId::new(slot),
                        ty: reintern_type_cached(
                            &mut self.type_interner,
                            &other.type_interner,
                            *ty,
                            cache,
                        ),
                    }
                }
                super::ParamDefault::Int { raw, ty } => super::ParamDefault::Int {
                    raw: raw.clone(),
                    ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        *ty,
                        cache,
                    ),
                },
                super::ParamDefault::Float { raw, ty } => super::ParamDefault::Float {
                    raw: raw.clone(),
                    ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        *ty,
                        cache,
                    ),
                },
                super::ParamDefault::Bool(b) => super::ParamDefault::Bool(*b),
                super::ParamDefault::Str(s) => super::ParamDefault::Str(s.clone()),
                super::ParamDefault::Char(c) => super::ParamDefault::Char(c.clone()),
                super::ParamDefault::Nil { ty } => super::ParamDefault::Nil {
                    ty: reintern_type_cached(
                        &mut self.type_interner,
                        &other.type_interner,
                        *ty,
                        cache,
                    ),
                },
            };
            self.func_param_defaults
                .insert((remap(*sym), *index), translated);
        }
        for (&sym, recipe) in &other.derived_methods {
            let mapped = remap(sym);
            let self_param_ty = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                recipe.self_param_ty,
                cache,
            );
            let explicit_param_tys = recipe
                .explicit_param_tys
                .iter()
                .map(|&ty| {
                    reintern_type_cached(&mut self.type_interner, &other.type_interner, ty, cache)
                })
                .collect();
            let return_ty = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                recipe.return_ty,
                cache,
            );
            self.derived_methods.insert(
                mapped,
                super::DeriveRecipe {
                    type_symbol: remap(recipe.type_symbol),
                    method_symbol: remap(recipe.method_symbol),
                    kind: recipe.kind,
                    self_param_ty,
                    explicit_param_tys,
                    return_ty,
                    param_symbols: recipe.param_symbols.iter().map(|&p| remap(p)).collect(),
                    is_copy: recipe.is_copy,
                    span: at.span(recipe.span),
                },
            );
        }
        self.interior_mutable_types
            .extend(other.interior_mutable_types.iter().copied().map(&remap));
        self.non_copy_types
            .extend(other.non_copy_types.iter().copied().map(&remap));
        self.empty_enums
            .extend(other.empty_enums.iter().copied().map(&remap));
        self.non_send_types
            .extend(other.non_send_types.iter().copied().map(&remap));
        self.non_sync_types
            .extend(other.non_sync_types.iter().copied().map(&remap));
        self.unsafe_send_types
            .extend(other.unsafe_send_types.iter().copied().map(&remap));
        self.unsafe_sync_types
            .extend(other.unsafe_sync_types.iter().copied().map(&remap));
        self.non_null_types
            .extend(other.non_null_types.iter().copied().map(&remap));
    }

    fn merge_expression_tables(
        &mut self,
        other: &TypeInfo,
        include_expressions: bool,
        at: &ItemPlacement,
        cache: &mut [Option<TypeId>],
    ) {
        // Expr types (body typeck shards): re-intern TypeIds into `self`.
        if include_expressions {
            for &expr in &other.ctfe_roots {
                let expr = at.expr(expr);
                if !self.ctfe_roots.contains(&expr) {
                    self.ctfe_roots.push(expr);
                }
            }
            self.ctfe_values.extend(
                other
                    .ctfe_values
                    .iter()
                    .map(|(&span, value)| (at.span(span), value.clone())),
            );
        }
        self.ctfe_global_values.extend(
            other
                .ctfe_global_values
                .iter()
                .map(|(&symbol, value)| (symbol, value.clone())),
        );
        // Signature-only TypeInfos leave this empty — skip the O(n) scan.
        if !include_expressions || other.expr_types.iter().all(|s| s.is_none()) {
            return;
        }
        if at.segments.is_empty() {
            let end = at.exprs as usize + other.expr_types.len();
            if end > self.expr_types.len() {
                self.expr_types.resize(end, None);
            }
        }
        for (idx, slot) in other.expr_types.iter().enumerate() {
            let Some(other_id) = slot else {
                continue;
            };
            let Some(idx) = at.slot(idx) else {
                continue;
            };
            if self.expr_types.len() <= idx {
                self.expr_types.resize(idx + 1, None);
            }
            if self.expr_types[idx].is_some() {
                continue; // keep first writer (signatures / earlier merge)
            }
            let id = reintern_type_cached(
                &mut self.type_interner,
                &other.type_interner,
                *other_id,
                cache,
            );
            self.expr_types[idx] = Some(id);
        }
    }
}

fn context_shard_is_empty(other: &TypeInfo) -> bool {
    other.decl_types.is_empty()
        && other.return_borrow_summaries.is_empty()
        && other.struct_fields.is_empty()
        && other.private_fields.is_empty()
        && other.interior_mutable_types.is_empty()
        && other.enum_variants.is_empty()
        && other.enum_variant_tags.is_empty()
        && other.destructors.is_empty()
        && other.destructor_instances.is_empty()
        && other.generic_params.is_empty()
        && other.unsafe_functions.is_empty()
        && other.spec_functions.is_empty()
        && other.ghost_symbols.is_empty()
        && other.exported_functions.is_empty()
        && other.cold_functions.is_empty()
        && other.target_feature_functions.is_empty()
        && other.variadic_functions.is_empty()
        && other.generic_defaults.is_empty()
        && other.callback_bounds.is_empty()
        && other.param_constraints.is_empty()
        && other.interfaces.is_empty()
        && other.struct_repr_c.is_empty()
        && other.struct_unions.is_empty()
        && other.non_copy_types.is_empty()
        && other.empty_enums.is_empty()
        && other.non_send_types.is_empty()
        && other.non_sync_types.is_empty()
        && other.unsafe_send_types.is_empty()
        && other.unsafe_sync_types.is_empty()
        && other.non_null_types.is_empty()
        && other.expr_types.iter().all(|s| s.is_none())
}
