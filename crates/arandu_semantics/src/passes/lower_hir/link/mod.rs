//! Multi-file HIR linking: append one module's HIR pool into another with ID
//! and TypeId remapping so imported function bodies participate in mono/codegen.

use arandu_middle::hir::{
    HirBlockId, HirDecl, HirDeclId, HirExprId, HirFieldPatternId, HirMatchArm, HirMatchArmBody,
    HirPatternId, HirPlace, HirPlaceSuffix, HirProgram, HirStmtId, IndexRange,
};

mod remap_expr;
mod remap_pattern;
mod remap_stmt;

use arandu_middle::types::{TypeId, TypeInterner};
use arandu_typeck::{TypeCheckResult, reintern_type_cached};
use remap_expr::remap_expr;
use remap_pattern::remap_pattern;
use remap_stmt::remap_stmt;

/// Offsets for every dense arena and list storage in [`HirPool`].
#[derive(Debug, Clone, Copy)]
struct PoolOffsets {
    expr: u32,
    stmt: u32,
    block: u32,
    decl: u32,
    pattern: u32,
    field_pattern: u32,
    params: u32,
    struct_fields: u32,
    enum_variants: u32,
    func_signatures: u32,
    bindings: u32,
    places: u32,
    for_bindings: u32,
    match_arms: u32,
    field_inits: u32,
    lambda_params: u32,
    expr_ids: u32,
    stmt_ids: u32,
    pattern_ids: u32,
    field_pattern_ids: u32,
}

impl PoolOffsets {
    fn capture(dest: &HirProgram) -> Self {
        let p = &dest.pool;
        Self {
            expr: p.exprs.len() as u32,
            stmt: p.stmts.len() as u32,
            block: p.blocks.len() as u32,
            decl: p.decls.len() as u32,
            pattern: p.patterns.len() as u32,
            field_pattern: p.field_patterns.len() as u32,
            params: p.params.len() as u32,
            struct_fields: p.struct_fields.len() as u32,
            enum_variants: p.enum_variants.len() as u32,
            func_signatures: p.func_signatures.len() as u32,
            bindings: p.bindings.len() as u32,
            places: p.places.len() as u32,
            for_bindings: p.for_bindings.len() as u32,
            match_arms: p.match_arms.len() as u32,
            field_inits: p.field_inits.len() as u32,
            lambda_params: p.lambda_params.len() as u32,
            expr_ids: p.expr_ids.len() as u32,
            stmt_ids: p.stmt_ids.len() as u32,
            pattern_ids: p.pattern_ids.len() as u32,
            field_pattern_ids: p.field_pattern_ids.len() as u32,
        }
    }

    fn range(&self, r: IndexRange, list_off: u32) -> IndexRange {
        if r.is_empty() {
            return IndexRange::empty();
        }
        IndexRange {
            start: r.start.saturating_add(list_off),
            len: r.len,
        }
    }

    fn expr_id(&self, id: HirExprId) -> HirExprId {
        HirExprId::from_usize(id.as_usize() + self.expr as usize)
    }

    fn stmt_id(&self, id: HirStmtId) -> HirStmtId {
        HirStmtId::from_usize(id.as_usize() + self.stmt as usize)
    }

    fn block_id(&self, id: HirBlockId) -> HirBlockId {
        HirBlockId::from_usize(id.as_usize() + self.block as usize)
    }

    fn decl_id(&self, id: HirDeclId) -> HirDeclId {
        HirDeclId::from_usize(id.as_usize() + self.decl as usize)
    }

    fn pattern_id(&self, id: HirPatternId) -> HirPatternId {
        HirPatternId::from_usize(id.as_usize() + self.pattern as usize)
    }

    fn field_pattern_id(&self, id: HirFieldPatternId) -> HirFieldPatternId {
        HirFieldPatternId::from_usize(id.as_usize() + self.field_pattern as usize)
    }
}

/// Re-intern a `TypeId` from `from` into `to`, backed by a dense cache sized to `from.len()`.
#[inline]
pub(super) fn map_type(
    id: TypeId,
    from: &TypeInterner,
    to: &mut TypeInterner,
    cache: &mut [Option<TypeId>],
) -> TypeId {
    reintern_type_cached(to, from, id, cache)
}

#[inline]
fn map_type_opt(
    id: Option<TypeId>,
    from: &TypeInterner,
    to: &mut TypeInterner,
    cache: &mut [Option<TypeId>],
) -> Option<TypeId> {
    id.map(|t| map_type(t, from, to, cache))
}

/// Append `src` HIR into `dest`, remapping every pool id and TypeId.
///
/// Also merges type maps and registers `src` symbols into `dest_tc` so AMIR
/// lowering can resolve locals/params from imported modules.
pub fn link_hir_module(
    dest_tc: &mut TypeCheckResult,
    dest: &mut HirProgram,
    src_tc: &TypeCheckResult,
    src: &HirProgram,
) {
    let offs = PoolOffsets::capture(dest);
    let from = &src_tc.type_info.type_interner;
    let mut ty_cache: Vec<Option<TypeId>> = vec![None; from.len()];
    let dest_ti = dest_tc.type_info_mut();

    // Reserve target arenas up front so multi-file linking avoids repeated reallocs.
    dest.pool.params.reserve(src.pool.params.len());
    dest.pool
        .struct_fields
        .reserve(src.pool.struct_fields.len());
    dest.pool
        .enum_variants
        .reserve(src.pool.enum_variants.len());
    dest.pool
        .func_signatures
        .reserve(src.pool.func_signatures.len());
    dest.pool.bindings.reserve(src.pool.bindings.len());
    dest.pool.places.reserve(src.pool.places.len());
    dest.pool.for_bindings.reserve(src.pool.for_bindings.len());
    dest.pool.match_arms.reserve(src.pool.match_arms.len());
    dest.pool.field_inits.reserve(src.pool.field_inits.len());
    dest.pool
        .lambda_params
        .reserve(src.pool.lambda_params.len());
    dest.pool.expr_ids.reserve(src.pool.expr_ids.len());
    dest.pool.stmt_ids.reserve(src.pool.stmt_ids.len());
    dest.pool.pattern_ids.reserve(src.pool.pattern_ids.len());
    dest.pool
        .field_pattern_ids
        .reserve(src.pool.field_pattern_ids.len());
    dest.pool.exprs.raw.reserve(src.pool.exprs.len());
    dest.pool.stmts.raw.reserve(src.pool.stmts.len());
    dest.pool.blocks.raw.reserve(src.pool.blocks.len());
    dest.pool.patterns.raw.reserve(src.pool.patterns.len());
    dest.pool
        .field_patterns
        .raw
        .reserve(src.pool.field_patterns.len());
    dest.pool.decls.raw.reserve(src.pool.decls.len());
    dest.decls.reserve(src.decls.len());

    {
        let to = &mut dest_ti.type_interner;
        // --- list storages (values with nested ids / types) ---
        for p in &src.pool.params {
            let mut p = p.clone();
            p.ty = map_type(p.ty, from, to, &mut ty_cache);
            dest.pool.params.push(p);
        }
        for f in &src.pool.struct_fields {
            let mut f = f.clone();
            f.ty = map_type(f.ty, from, to, &mut ty_cache);
            dest.pool.struct_fields.push(f);
        }
        for v in &src.pool.enum_variants {
            let mut v = v.clone();
            v.payload = map_type_opt(v.payload, from, to, &mut ty_cache);
            dest.pool.enum_variants.push(v);
        }
        for s in &src.pool.func_signatures {
            let mut s = s.clone();
            s.params = offs.range(s.params, offs.params);
            s.return_type = map_type(s.return_type, from, to, &mut ty_cache);
            for clause in &mut s.contracts {
                clause.expr = offs.expr_id(clause.expr);
            }
            dest.pool.func_signatures.push(s);
        }
        for b in &src.pool.bindings {
            let mut b = b.clone();
            b.ty = map_type(b.ty, from, to, &mut ty_cache);
            dest.pool.bindings.push(b);
        }
        for place in &src.pool.places {
            dest.pool
                .places
                .push(remap_place(place, &offs, from, to, &mut ty_cache));
        }
        for b in &src.pool.for_bindings {
            let mut b = b.clone();
            b.ty = map_type(b.ty, from, to, &mut ty_cache);
            dest.pool.for_bindings.push(b);
        }
        for arm in &src.pool.match_arms {
            dest.pool.match_arms.push(remap_match_arm(arm, &offs));
        }
        for fi in &src.pool.field_inits {
            let mut fi = fi.clone();
            fi.value = offs.expr_id(fi.value);
            dest.pool.field_inits.push(fi);
        }
        for lp in &src.pool.lambda_params {
            let mut lp = lp.clone();
            lp.ty = map_type(lp.ty, from, to, &mut ty_cache);
            dest.pool.lambda_params.push(lp);
        }

        // --- id lists ---
        for &id in &src.pool.expr_ids {
            dest.pool.expr_ids.push(offs.expr_id(id));
        }
        for &id in &src.pool.stmt_ids {
            dest.pool.stmt_ids.push(offs.stmt_id(id));
        }
        for &id in &src.pool.pattern_ids {
            dest.pool.pattern_ids.push(offs.pattern_id(id));
        }
        for &id in &src.pool.field_pattern_ids {
            dest.pool.field_pattern_ids.push(offs.field_pattern_id(id));
        }

        // --- dense nodes ---
        for expr in src.pool.exprs.iter() {
            dest.pool
                .exprs
                .push(remap_expr(expr, &offs, from, to, &mut ty_cache));
        }
        for stmt in src.pool.stmts.iter() {
            dest.pool.stmts.push(remap_stmt(stmt, &offs));
        }
        for block in src.pool.blocks.iter() {
            let mut block = block.clone();
            block.statements = offs.range(block.statements, offs.stmt_ids);
            dest.pool.blocks.push(block);
        }
        for pat in src.pool.patterns.iter() {
            dest.pool.patterns.push(remap_pattern(pat, &offs));
        }
        for fp in src.pool.field_patterns.iter() {
            let mut fp = fp.clone();
            fp.pattern = fp.pattern.map(|id| offs.pattern_id(id));
            dest.pool.field_patterns.push(fp);
        }
        for decl in src.pool.decls.iter() {
            dest.pool
                .decls
                .push(remap_decl(decl, &offs, from, to, &mut ty_cache));
        }
    }

    // Top-level decl list
    for &id in &src.decls {
        dest.decls.push(offs.decl_id(id));
    }

    // Reuse `ty_cache` accumulated during HIR pool remapping across TypeInfo merge.
    dest_ti.merge_from_with_cache(&src_tc.type_info, &mut ty_cache);

    // Symbols (params/locals) so AMIR can resolve ids from the imported file.
    // Check immutably first and acquire `dest_tc.symbols_mut()` at most once
    // across all symbol maps, preserving CoW sharing when maps are already up to date.
    let needs_symbols = src_tc
        .symbols
        .iter()
        .any(|sym| dest_tc.symbols.try_get(sym.id).is_none())
        || src_tc
            .symbols
            .module_members
            .iter()
            .any(|(key, member_id)| dest_tc.symbols.module_members.get(key) != Some(member_id))
        || src_tc
            .symbols
            .associated_members
            .iter()
            .any(|(key, member_id)| dest_tc.symbols.associated_members.get(key) != Some(member_id))
        || src_tc
            .symbols
            .host_function_names
            .iter()
            .any(|(symbol, name)| dest_tc.symbols.host_function_names.get(symbol) != Some(name))
        || !src_tc.symbols.tooling_entrypoints.is_empty()
        || src_tc
            .symbols
            .type_params
            .iter()
            .any(|(type_id, _)| !dest_tc.symbols.type_params.contains_key(type_id));
    if needs_symbols {
        let dest_syms = dest_tc.symbols_mut();
        for sym in src_tc.symbols.iter() {
            if dest_syms.try_get(sym.id).is_none() {
                dest_syms.ensure_visible(sym.clone());
            }
        }
        // Module membership remains available after whole-program linking for
        // namespace lookup and diagnostics. Keys retain the source SymbolId,
        // matching the imported symbols registered above.
        // Writes only what differs, so tables that share the maps keep them.
        for (key, member_id) in src_tc.symbols.module_members.iter() {
            if dest_syms.module_members.get(key) != Some(member_id) {
                dest_syms
                    .module_members_mut()
                    .insert(key.clone(), *member_id);
            }
        }
        // Associated methods (type symbol → member) so method dispatch can resolve
        // statically across modules (`self.total.add(...)` → `Stats.add`). Without
        // this map the merged table degrades an `obj.field.method(...)` call to an
        // indirect function call, which neither backend implements.
        for (key, member_id) in src_tc.symbols.associated_members.iter() {
            if dest_syms.associated_members.get(key) != Some(member_id) {
                dest_syms
                    .associated_members_mut()
                    .insert(key.clone(), *member_id);
            }
        }
        for (symbol, name) in &src_tc.symbols.host_function_names {
            if dest_syms.host_function_names.get(symbol) != Some(name) {
                dest_syms.host_function_names.insert(*symbol, name.clone());
            }
        }
        if !src_tc.symbols.tooling_entrypoints.is_empty() {
            dest_syms
                .tooling_entrypoints
                .extend(src_tc.symbols.tooling_entrypoints.iter().copied());
        }
        for (type_id, params) in src_tc.symbols.type_params.iter() {
            if !dest_syms.type_params.contains_key(type_id) {
                dest_syms.type_params_mut().insert(*type_id, params.clone());
            }
        }
    }
}

fn remap_place(
    place: &HirPlace,
    offs: &PoolOffsets,
    from: &TypeInterner,
    to: &mut TypeInterner,
    ty_cache: &mut [Option<TypeId>],
) -> HirPlace {
    let mut place = place.clone();
    place.ty = map_type(place.ty, from, to, ty_cache);
    for suffix in &mut place.suffixes {
        match suffix {
            HirPlaceSuffix::Field { ty, .. } | HirPlaceSuffix::Deref { ty, .. } => {
                *ty = map_type(*ty, from, to, ty_cache);
            }
            HirPlaceSuffix::Index { expr, ty, .. } => {
                *expr = offs.expr_id(*expr);
                *ty = map_type(*ty, from, to, ty_cache);
            }
        }
    }
    place
}

fn remap_match_arm(arm: &HirMatchArm, offs: &PoolOffsets) -> HirMatchArm {
    HirMatchArm {
        span: arm.span,
        pattern: offs.pattern_id(arm.pattern),
        guard: arm.guard.map(|g| offs.expr_id(g)),
        body: match &arm.body {
            HirMatchArmBody::Expr(e) => HirMatchArmBody::Expr(offs.expr_id(*e)),
            HirMatchArmBody::Block(b) => HirMatchArmBody::Block(offs.block_id(*b)),
        },
    }
}

fn remap_decl(
    decl: &HirDecl,
    offs: &PoolOffsets,
    from: &TypeInterner,
    to: &mut TypeInterner,
    ty_cache: &mut [Option<TypeId>],
) -> HirDecl {
    match decl {
        HirDecl::Const(c) => {
            let mut c = c.clone();
            c.ty = map_type(c.ty, from, to, ty_cache);
            c.value = offs.expr_id(c.value);
            HirDecl::Const(c)
        }
        HirDecl::TypeAlias(a) => {
            let mut a = a.clone();
            a.target = map_type(a.target, from, to, ty_cache);
            if let Some(range) = &mut a.range {
                range.low = offs.expr_id(range.low);
                range.high = offs.expr_id(range.high);
            }
            HirDecl::TypeAlias(a)
        }
        HirDecl::Func(f) => {
            let mut f = f.clone();
            f.params = offs.range(f.params, offs.params);
            f.return_type = map_type(f.return_type, from, to, ty_cache);
            f.body = f.body.map(|b| offs.block_id(b));
            for clause in &mut f.contracts {
                clause.expr = offs.expr_id(clause.expr);
            }
            HirDecl::Func(f)
        }
        HirDecl::Struct(s) => {
            let mut s = s.clone();
            s.fields = offs.range(s.fields, offs.struct_fields);
            HirDecl::Struct(s)
        }
        HirDecl::Enum(e) => {
            let mut e = e.clone();
            e.variants = offs.range(e.variants, offs.enum_variants);
            HirDecl::Enum(e)
        }
        HirDecl::Interface(i) => HirDecl::Interface(i.clone()),
        HirDecl::Extern(ex) => {
            let mut ex = ex.clone();
            ex.members = offs.range(ex.members, offs.func_signatures);
            HirDecl::Extern(ex)
        }
    }
}
