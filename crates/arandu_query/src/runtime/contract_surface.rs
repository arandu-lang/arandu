//! Hash-stable, span-free contract surface queries (RFC 0044 / Wave 3 Slice B1).
//!
//! Editing a function body shifts byte offsets of sibling items and changes
//! `parse(db, file)`, but leaves the normalized contract surface identical so
//! Salsa backdates `item_contract_surface` and callers keep their memos.

use arandu_base::lang::ContractKind;
use arandu_middle::{NodeKey, SymbolId};
use arandu_parser::{
    AstPool, BinaryOp, Block, BlockId, CatchHandler, Condition, ContractClause, DeclId, ExprId,
    ExprKind, FuncName, LambdaBody, MatchArmBody, Param, Pattern, PatternId, ResultType, Stmt,
    StringPart, TopLevelDecl, TypeExpr, TypeExprId, TypeName, TypeRangeConstraint, UnaryOp,
};
use arandu_resolve::ResolvedNames;
use rustc_hash::FxHashMap;

use crate::db::HashEq;
use crate::stable_hash::StableHash;
use crate::{ArandCompilerDb, SourceFile};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedContractClause {
    pub kind: ContractKind,
    pub canonical_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedTypeRange {
    pub low_bytes: Vec<u8>,
    pub high_bytes: Vec<u8>,
    pub inclusive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemContractSurface {
    pub symbol: SymbolId,
    pub clauses: Vec<NormalizedContractClause>,
    pub type_range: Option<NormalizedTypeRange>,
    pub fingerprint: blake3::Hash,
}

impl StableHash for ItemContractSurface {
    fn stable_hash(&self) -> blake3::Hash {
        self.fingerprint
    }
}

/// Computes the span-free normalized contract surface of `symbol` in `file`.
#[salsa::tracked]
#[tracing::instrument(
    level = "trace",
    target = "arandu_query",
    skip(db),
    fields(query = "item_contract_surface", file = ?file.file_id(db), symbol = ?symbol)
)]
pub fn item_contract_surface(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    symbol: SymbolId,
) -> HashEq<ItemContractSurface> {
    if *file.file_id(db) != symbol.file_id {
        if let Some(foreign) = db.source_file_by_id(symbol.file_id) {
            return item_contract_surface(db, foreign, symbol).clone();
        }
    }
    let parsed = crate::passes::parse(db, file);
    let headers = crate::passes::resolved_headers(db, file);
    let resolved = &headers.declarations.resolved;

    let mut clauses = Vec::new();
    let mut type_range = None;

    if let Ok(program) = &**parsed {
        let mut found = false;
        program.for_each_decl_recursive(|_decl_id: DeclId, decl| {
            if found {
                return;
            }
            match decl {
                TopLevelDecl::Func(func) => {
                    let name_span = match &func.name {
                        FuncName::Free { span, .. } | FuncName::Method { span, .. } => *span,
                    };
                    if resolved.definitions.get(&NodeKey::from(name_span)) == Some(&symbol) {
                        found = true;
                        let param_slots = collect_param_slots(&func.params, resolved);
                        clauses = normalize_clauses(
                            &program.pool,
                            &func.contracts,
                            resolved,
                            &param_slots,
                        );
                    }
                }
                TopLevelDecl::Extern(ext) => {
                    for member in &ext.members {
                        if resolved.definitions.get(&NodeKey::from(member.span)) == Some(&symbol) {
                            found = true;
                            let param_slots = collect_param_slots(&member.params, resolved);
                            clauses = normalize_clauses(
                                &program.pool,
                                &member.contracts,
                                resolved,
                                &param_slots,
                            );
                            break;
                        }
                    }
                }
                TopLevelDecl::Interface(iface) => {
                    for member in &iface.members {
                        if resolved.definitions.get(&NodeKey::from(member.span)) == Some(&symbol) {
                            found = true;
                            let param_slots = collect_param_slots(&member.params, resolved);
                            clauses = normalize_clauses(
                                &program.pool,
                                &member.contracts,
                                resolved,
                                &param_slots,
                            );
                            break;
                        }
                    }
                }
                TopLevelDecl::TypeAlias(alias)
                    if resolved.definitions.get(&NodeKey::from(alias.span)) == Some(&symbol) =>
                {
                    found = true;
                    type_range = alias
                        .range
                        .as_ref()
                        .map(|range| normalize_type_range(&program.pool, range, resolved));
                }
                _ => {}
            }
        });
    }

    let fingerprint = hash_contract_surface(symbol, &clauses, type_range.as_ref());
    HashEq::new(ItemContractSurface {
        symbol,
        clauses,
        type_range,
        fingerprint,
    })
}

/// Deterministic combined hash of all contract clauses and type ranges declared
/// in `file`. Changes only when a contract clause or range changes; body edits
/// leave it identical so Salsa backdates `declaration_signatures` and
/// `declaration_surface`.
#[salsa::tracked]
#[tracing::instrument(
    level = "trace",
    target = "arandu_query",
    skip(db),
    fields(query = "module_contract_surfaces_hash", file = ?file.file_id(db))
)]
pub(crate) fn module_contract_surfaces_hash(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
) -> blake3::Hash {
    let parsed = crate::passes::parse(db, file);
    let headers = crate::passes::resolved_headers(db, file);
    let resolved = &headers.declarations.resolved;

    let mut symbols = Vec::new();
    if let Ok(program) = &**parsed {
        program.for_each_decl_recursive(|_decl_id: DeclId, decl| match decl {
            TopLevelDecl::Func(func) => {
                if !func.contracts.is_empty() {
                    let name_span = match &func.name {
                        FuncName::Free { span, .. } | FuncName::Method { span, .. } => *span,
                    };
                    if let Some(&sym) = resolved.definitions.get(&NodeKey::from(name_span)) {
                        symbols.push(sym);
                    }
                }
            }
            TopLevelDecl::Extern(ext) => {
                for member in &ext.members {
                    if !member.contracts.is_empty() {
                        if let Some(&sym) = resolved.definitions.get(&NodeKey::from(member.span)) {
                            symbols.push(sym);
                        }
                    }
                }
            }
            TopLevelDecl::Interface(iface) => {
                for member in &iface.members {
                    if !member.contracts.is_empty() {
                        if let Some(&sym) = resolved.definitions.get(&NodeKey::from(member.span)) {
                            symbols.push(sym);
                        }
                    }
                }
            }
            TopLevelDecl::TypeAlias(alias) if alias.range.is_some() => {
                if let Some(&sym) = resolved.definitions.get(&NodeKey::from(alias.span)) {
                    symbols.push(sym);
                }
            }
            _ => {}
        });
    }

    symbols.sort_unstable_by_key(|sym| (sym.file_id, sym.local_id.0));
    symbols.dedup();

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ModuleContractSurfaces/v1");
    hasher.update(&(symbols.len() as u64).to_le_bytes());
    for sym in symbols {
        let surface = item_contract_surface(db, file, sym);
        hasher.update(&sym.file_id.to_le_bytes());
        hasher.update(&sym.local_id.0.to_le_bytes());
        hasher.update(surface.fingerprint.as_bytes());
    }
    hasher.finalize()
}

fn hash_contract_surface(
    symbol: SymbolId,
    clauses: &[NormalizedContractClause],
    type_range: Option<&NormalizedTypeRange>,
) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ItemContractSurface/v1");
    hasher.update(&symbol.file_id.to_le_bytes());
    hasher.update(&symbol.local_id.0.to_le_bytes());
    hasher.update(&(clauses.len() as u64).to_le_bytes());
    for clause in clauses {
        hasher.update(&[contract_kind_tag(clause.kind)]);
        hasher.update(&(clause.canonical_bytes.len() as u64).to_le_bytes());
        hasher.update(&clause.canonical_bytes);
    }
    match type_range {
        Some(range) => {
            hasher.update(&[1, u8::from(range.inclusive)]);
            hasher.update(&(range.low_bytes.len() as u64).to_le_bytes());
            hasher.update(&range.low_bytes);
            hasher.update(&(range.high_bytes.len() as u64).to_le_bytes());
            hasher.update(&range.high_bytes);
        }
        None => {
            hasher.update(&[0]);
        }
    }
    hasher.finalize()
}

fn contract_kind_tag(kind: ContractKind) -> u8 {
    match kind {
        ContractKind::Requires => 0,
        ContractKind::Ensures => 1,
        ContractKind::Invariant => 2,
        ContractKind::Decreases => 3,
    }
}

fn collect_param_slots(params: &[Param], resolved: &ResolvedNames) -> FxHashMap<SymbolId, u32> {
    let mut slots = FxHashMap::default();
    for (index, param) in params.iter().enumerate() {
        if let Some(&sym) = resolved.definitions.get(&NodeKey::from(param.span)) {
            if let Ok(slot) = u32::try_from(index) {
                slots.insert(sym, slot);
            }
        }
    }
    slots
}

fn normalize_clauses(
    pool: &AstPool,
    clauses: &[ContractClause],
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
) -> Vec<NormalizedContractClause> {
    clauses
        .iter()
        .map(|clause| {
            let result_sym = (clause.kind == ContractKind::Ensures)
                .then(|| {
                    resolved
                        .definitions
                        .get(&NodeKey::from(clause.span))
                        .copied()
                })
                .flatten();
            let mut canonical_bytes = Vec::new();
            normalize_contract_expr(
                pool,
                clause.expr,
                resolved,
                param_slots,
                result_sym,
                &mut canonical_bytes,
            );
            NormalizedContractClause {
                kind: clause.kind,
                canonical_bytes,
            }
        })
        .collect()
}

fn normalize_type_range(
    pool: &AstPool,
    range: &TypeRangeConstraint,
    resolved: &ResolvedNames,
) -> NormalizedTypeRange {
    let empty_params = FxHashMap::default();
    let mut low_bytes = Vec::new();
    normalize_contract_expr(
        pool,
        range.low,
        resolved,
        &empty_params,
        None,
        &mut low_bytes,
    );
    let mut high_bytes = Vec::new();
    normalize_contract_expr(
        pool,
        range.high,
        resolved,
        &empty_params,
        None,
        &mut high_bytes,
    );
    NormalizedTypeRange {
        low_bytes,
        high_bytes,
        inclusive: range.inclusive,
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Strictly span-free recursive normalizer for contract expressions.
/// Never writes any `Span`, byte offset, or AST arena ID.
fn normalize_contract_expr(
    pool: &AstPool,
    expr_id: ExprId,
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    let span = pool.expr_span(expr_id);
    match pool.expr(expr_id) {
        ExprKind::Layout { query, ty } => {
            out.push(0);
            write_str(out, query.name());
            match ty {
                Some(ty) => {
                    out.push(1);
                    normalize_type_expr(pool, *ty, resolved, param_slots, result_sym, out);
                }
                None => out.push(0),
            }
        }
        ExprKind::Path { path } => {
            out.push(1);
            if let Some(sym) = resolved
                .expr_symbol(expr_id)
                .or_else(|| resolved.value_refs.get(&NodeKey::from(span)).copied())
                .or_else(|| resolved.type_refs.get(&NodeKey::from(span)).copied())
            {
                out.push(1);
                write_canonical_sym(sym, param_slots, result_sym, out);
            } else {
                out.push(0);
                out.extend_from_slice(&(path.len() as u64).to_le_bytes());
                for seg in path {
                    write_str(out, seg);
                }
            }
        }
        ExprKind::TypePath { type_name, member } => {
            out.push(2);
            normalize_type_name(type_name, resolved, out);
            write_str(out, member);
        }
        ExprKind::VariantSugar { name, args } => {
            out.push(3);
            write_str(out, name);
            let items = pool.expr_list(*args);
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for &arg in items {
                normalize_contract_expr(pool, arg, resolved, param_slots, result_sym, out);
            }
        }
        ExprKind::Generic { callee, args } => {
            out.push(4);
            normalize_contract_expr(pool, *callee, resolved, param_slots, result_sym, out);
            let items = pool.type_expr_list(*args);
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for &arg in items {
                normalize_type_expr(pool, arg, resolved, param_slots, result_sym, out);
            }
        }
        ExprKind::Field { base, field } => {
            out.push(5);
            if let Some(sym) = resolved
                .expr_symbol(expr_id)
                .or_else(|| resolved.value_refs.get(&NodeKey::from(span)).copied())
            {
                out.push(1);
                write_canonical_sym(sym, param_slots, result_sym, out);
            } else {
                out.push(0);
                normalize_contract_expr(pool, *base, resolved, param_slots, result_sym, out);
                write_str(out, field);
            }
        }
        ExprKind::SafeField { base, field } => {
            out.push(6);
            normalize_contract_expr(pool, *base, resolved, param_slots, result_sym, out);
            write_str(out, field);
        }
        ExprKind::Index { base, index } => {
            out.push(7);
            normalize_contract_expr(pool, *base, resolved, param_slots, result_sym, out);
            normalize_contract_expr(pool, *index, resolved, param_slots, result_sym, out);
        }
        ExprKind::SafeIndex { base, index } => {
            out.push(8);
            normalize_contract_expr(pool, *base, resolved, param_slots, result_sym, out);
            normalize_contract_expr(pool, *index, resolved, param_slots, result_sym, out);
        }
        ExprKind::Try { expr } => {
            out.push(9);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
        }
        ExprKind::Call { callee, args } => {
            out.push(10);
            normalize_contract_expr(pool, *callee, resolved, param_slots, result_sym, out);
            let items = pool.expr_list(*args);
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for &arg in items {
                normalize_contract_expr(pool, arg, resolved, param_slots, result_sym, out);
            }
        }
        ExprKind::StructLiteral { ty, fields } => {
            out.push(11);
            normalize_type_expr(pool, *ty, resolved, param_slots, result_sym, out);
            let items = pool.field_init_list(*fields);
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for &field_id in items {
                let field = pool.field_init(field_id);
                write_str(out, &field.name);
                normalize_contract_expr(pool, field.value, resolved, param_slots, result_sym, out);
            }
        }
        ExprKind::Tuple { items } => {
            out.push(12);
            let list = pool.expr_list(*items);
            out.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for &item in list {
                normalize_contract_expr(pool, item, resolved, param_slots, result_sym, out);
            }
        }
        ExprKind::Array { items } => {
            out.push(13);
            let list = pool.expr_list(*items);
            out.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for &item in list {
                normalize_contract_expr(pool, item, resolved, param_slots, result_sym, out);
            }
        }
        ExprKind::ArrayRepeat { value, count } => {
            out.push(14);
            normalize_contract_expr(pool, *value, resolved, param_slots, result_sym, out);
            normalize_type_expr(pool, *count, resolved, param_slots, result_sym, out);
        }
        ExprKind::Lambda {
            params,
            body,
            is_move,
        } => {
            out.push(15);
            out.push(u8::from(*is_move));
            let plist = pool.lambda_param_list(*params);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &param_id in plist {
                let param = pool.lambda_param(param_id);
                write_str(out, &param.name);
                match param.ty {
                    Some(ty) => {
                        out.push(1);
                        normalize_type_expr(pool, ty, resolved, param_slots, result_sym, out);
                    }
                    None => out.push(0),
                }
            }
            match body {
                LambdaBody::Expr { expr, .. } => {
                    out.push(0);
                    normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
                }
                LambdaBody::Block { block, .. } => {
                    out.push(1);
                    normalize_block(pool, block, resolved, param_slots, result_sym, out);
                }
            }
        }
        ExprKind::Alloc { expr } => {
            out.push(16);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
        }
        ExprKind::AsyncBlock { block } => {
            out.push(17);
            normalize_block_id(pool, *block, resolved, param_slots, result_sym, out);
        }
        ExprKind::Comptime { body } => {
            out.push(18);
            match body {
                arandu_parser::ComptimeBody::Expression(expr) => {
                    out.push(0);
                    normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
                }
                arandu_parser::ComptimeBody::Block(block) => {
                    out.push(1);
                    normalize_block_id(pool, *block, resolved, param_slots, result_sym, out);
                }
            }
        }
        ExprKind::UnsafeBlock { block } => {
            out.push(19);
            normalize_block_id(pool, *block, resolved, param_slots, result_sym, out);
        }
        ExprKind::If {
            condition,
            then_block,
            else_block,
        } => {
            out.push(20);
            normalize_condition(pool, condition, resolved, param_slots, result_sym, out);
            normalize_block_id(pool, *then_block, resolved, param_slots, result_sym, out);
            normalize_block_id(pool, *else_block, resolved, param_slots, result_sym, out);
        }
        ExprKind::Match { value, arms } => {
            out.push(21);
            normalize_contract_expr(pool, *value, resolved, param_slots, result_sym, out);
            let arm_list = pool.match_arm_list(*arms);
            out.extend_from_slice(&(arm_list.len() as u64).to_le_bytes());
            for &arm_id in arm_list {
                let arm = pool.match_arm(arm_id);
                normalize_pattern(pool, arm.pattern, resolved, param_slots, result_sym, out);
                match arm.guard {
                    Some(guard) => {
                        out.push(1);
                        normalize_contract_expr(
                            pool,
                            guard,
                            resolved,
                            param_slots,
                            result_sym,
                            out,
                        );
                    }
                    None => out.push(0),
                }
                match &arm.body {
                    MatchArmBody::Expr { expr, .. } => {
                        out.push(0);
                        normalize_contract_expr(
                            pool,
                            *expr,
                            resolved,
                            param_slots,
                            result_sym,
                            out,
                        );
                    }
                    MatchArmBody::Block { block, .. } => {
                        out.push(1);
                        normalize_block(pool, block, resolved, param_slots, result_sym, out);
                    }
                }
            }
        }
        ExprKind::Catch { expr, handler } => {
            out.push(22);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
            let handler = pool.catch_handler(*handler);
            match handler {
                CatchHandler::Expr { expr, .. } => {
                    out.push(0);
                    normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
                }
                CatchHandler::Block { error, block, .. } => {
                    out.push(1);
                    write_str(out, error);
                    normalize_block(pool, block, resolved, param_slots, result_sym, out);
                }
            }
        }
        ExprKind::NullCoalesce { left, right } => {
            out.push(23);
            normalize_contract_expr(pool, *left, resolved, param_slots, result_sym, out);
            normalize_contract_expr(pool, *right, resolved, param_slots, result_sym, out);
        }
        ExprKind::Cast { expr, ty } => {
            out.push(24);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
            normalize_type_expr(pool, *ty, resolved, param_slots, result_sym, out);
        }
        ExprKind::Error => {
            out.push(25);
        }
        ExprKind::Group { expr } => {
            out.push(26);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
        }
        ExprKind::Unary { op, expr } => {
            out.push(27);
            out.push(unary_op_tag(*op));
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
        }
        ExprKind::Binary { op, left, right } => {
            out.push(28);
            out.push(binary_op_tag(*op));
            normalize_contract_expr(pool, *left, resolved, param_slots, result_sym, out);
            normalize_contract_expr(pool, *right, resolved, param_slots, result_sym, out);
        }
        ExprKind::Int { value } => {
            out.push(29);
            write_str(out, value);
        }
        ExprKind::Float { value } => {
            out.push(30);
            write_str(out, value);
        }
        ExprKind::Bool { value } => {
            out.push(31);
            out.push(u8::from(*value));
        }
        ExprKind::Char { value } => {
            out.push(32);
            write_str(out, value);
        }
        ExprKind::Byte { value } => {
            out.push(33);
            out.push(*value);
        }
        ExprKind::ByteString { bytes } => {
            out.push(34);
            write_bytes(out, bytes);
        }
        ExprKind::CString { bytes } => {
            out.push(35);
            write_bytes(out, bytes);
        }
        ExprKind::InterpolatedString { parts } => {
            out.push(36);
            let plist = pool.string_part_list(*parts);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &part_id in plist {
                match pool.string_part(part_id) {
                    StringPart::Text { text, .. } => {
                        out.push(0);
                        write_str(out, text);
                    }
                    StringPart::Expr { expr, fmt_spec, .. } => {
                        out.push(1);
                        normalize_contract_expr(
                            pool,
                            *expr,
                            resolved,
                            param_slots,
                            result_sym,
                            out,
                        );
                        match fmt_spec {
                            Some(spec) => {
                                out.push(1);
                                write_str(out, spec);
                            }
                            None => out.push(0),
                        }
                    }
                }
            }
        }
        ExprKind::Nil => {
            out.push(37);
        }
    }
}

fn write_canonical_sym(
    sym: SymbolId,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    if Some(sym) == result_sym {
        out.push(0);
    } else if let Some(&slot) = param_slots.get(&sym) {
        out.push(1);
        out.extend_from_slice(&slot.to_le_bytes());
    } else {
        out.push(2);
        out.extend_from_slice(&sym.file_id.to_le_bytes());
        out.extend_from_slice(&sym.local_id.0.to_le_bytes());
    }
}

fn normalize_type_name(type_name: &TypeName, resolved: &ResolvedNames, out: &mut Vec<u8>) {
    if let Some(&sym) = resolved.type_refs.get(&NodeKey::from(type_name.span)) {
        out.push(1);
        out.extend_from_slice(&sym.file_id.to_le_bytes());
        out.extend_from_slice(&sym.local_id.0.to_le_bytes());
    } else {
        out.push(0);
        out.extend_from_slice(&(type_name.path.len() as u64).to_le_bytes());
        for seg in &type_name.path {
            write_str(out, seg);
        }
    }
}

fn normalize_type_expr(
    pool: &AstPool,
    ty_id: TypeExprId,
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    match pool.type_expr(ty_id) {
        TypeExpr::Const { value, .. } => {
            out.push(0);
            write_str(out, value);
        }
        TypeExpr::ConstExpression { expression, .. } => {
            out.push(1);
            normalize_contract_expr(pool, *expression, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Primitive { name, .. } => {
            out.push(2);
            write_str(out, name);
        }
        TypeExpr::Named { name, args, .. } => {
            out.push(3);
            normalize_type_name(name, resolved, out);
            let list = pool.type_expr_list(*args);
            out.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for &arg in list {
                normalize_type_expr(pool, arg, resolved, param_slots, result_sym, out);
            }
        }
        TypeExpr::Nullable { inner, .. } => {
            out.push(4);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Pointer { inner, .. } => {
            out.push(5);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Ref { inner, .. } => {
            out.push(6);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::RefMut { inner, .. } => {
            out.push(7);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Slice { inner, .. } => {
            out.push(8);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::MutSlice { inner, .. } => {
            out.push(9);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Array {
            size,
            size_expression,
            elem,
            ..
        } => {
            out.push(10);
            write_str(out, size);
            match size_expression {
                Some(expr) => {
                    out.push(1);
                    normalize_type_expr(pool, *expr, resolved, param_slots, result_sym, out);
                }
                None => out.push(0),
            }
            normalize_type_expr(pool, *elem, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Func {
            params,
            result,
            is_bare_func,
            ..
        } => {
            out.push(11);
            out.push(u8::from(*is_bare_func));
            let plist = pool.type_expr_list(*params);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &p in plist {
                normalize_type_expr(pool, p, resolved, param_slots, result_sym, out);
            }
            match result {
                Some(ResultType::Single { ty, .. }) => {
                    out.push(1);
                    normalize_type_expr(pool, *ty, resolved, param_slots, result_sym, out);
                }
                Some(ResultType::Multi { types, .. }) => {
                    out.push(2);
                    let tlist = pool.type_expr_list(*types);
                    out.extend_from_slice(&(tlist.len() as u64).to_le_bytes());
                    for &t in tlist {
                        normalize_type_expr(pool, t, resolved, param_slots, result_sym, out);
                    }
                }
                None => out.push(0),
            }
        }
        TypeExpr::Group { inner, .. } => {
            out.push(12);
            normalize_type_expr(pool, *inner, resolved, param_slots, result_sym, out);
        }
        TypeExpr::Tuple { items, .. } => {
            out.push(13);
            let list = pool.type_expr_list(*items);
            out.extend_from_slice(&(list.len() as u64).to_le_bytes());
            for &item in list {
                normalize_type_expr(pool, item, resolved, param_slots, result_sym, out);
            }
        }
        TypeExpr::Never { .. } => {
            out.push(14);
        }
        TypeExpr::OwnFunc {
            func, bounds, once, ..
        } => {
            out.push(15);
            out.push(u8::from(*once));
            normalize_type_expr(pool, *func, resolved, param_slots, result_sym, out);
            let blist = pool.type_expr_list(*bounds);
            out.extend_from_slice(&(blist.len() as u64).to_le_bytes());
            for &b in blist {
                normalize_type_expr(pool, b, resolved, param_slots, result_sym, out);
            }
        }
    }
}

fn normalize_pattern(
    pool: &AstPool,
    pat_id: PatternId,
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    match pool.pattern(pat_id) {
        Pattern::Wildcard { .. } => out.push(0),
        Pattern::Bind { name, mutable, .. } => {
            out.push(1);
            out.push(u8::from(*mutable));
            write_str(out, name);
        }
        Pattern::Literal { expr, .. } => {
            out.push(2);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
        }
        Pattern::Enum {
            type_name,
            variant,
            payload,
            ..
        } => {
            out.push(3);
            normalize_type_name(type_name, resolved, out);
            write_str(out, variant);
            let plist = pool.pattern_list(*payload);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &p in plist {
                normalize_pattern(pool, p, resolved, param_slots, result_sym, out);
            }
        }
        Pattern::TypeTuple { name, payload, .. } => {
            out.push(4);
            write_str(out, name);
            let plist = pool.pattern_list(*payload);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &p in plist {
                normalize_pattern(pool, p, resolved, param_slots, result_sym, out);
            }
        }
        Pattern::Struct {
            type_name, fields, ..
        } => {
            out.push(5);
            normalize_type_name(type_name, resolved, out);
            let flist = pool.field_pattern_list(*fields);
            out.extend_from_slice(&(flist.len() as u64).to_le_bytes());
            for &fp_id in flist {
                let fp = pool.field_pattern(fp_id);
                write_str(out, &fp.name);
                match fp.pattern {
                    Some(p) => {
                        out.push(1);
                        normalize_pattern(pool, p, resolved, param_slots, result_sym, out);
                    }
                    None => out.push(0),
                }
            }
        }
        Pattern::Tuple { items, .. } => {
            out.push(6);
            let plist = pool.pattern_list(*items);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &p in plist {
                normalize_pattern(pool, p, resolved, param_slots, result_sym, out);
            }
        }
        Pattern::Range {
            start,
            inclusive,
            end,
            ..
        } => {
            out.push(7);
            out.push(u8::from(*inclusive));
            normalize_contract_expr(pool, *start, resolved, param_slots, result_sym, out);
            normalize_contract_expr(pool, *end, resolved, param_slots, result_sym, out);
        }
        Pattern::Or { alts, .. } => {
            out.push(8);
            let plist = pool.pattern_list(*alts);
            out.extend_from_slice(&(plist.len() as u64).to_le_bytes());
            for &p in plist {
                normalize_pattern(pool, p, resolved, param_slots, result_sym, out);
            }
        }
    }
}

fn normalize_condition(
    pool: &AstPool,
    cond: &Condition,
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    match cond {
        Condition::Expr { expr, .. } => {
            out.push(0);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
        }
        Condition::Is { expr, pattern, .. } => {
            out.push(1);
            normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
            normalize_pattern(pool, *pattern, resolved, param_slots, result_sym, out);
        }
        Condition::And { conditions, .. } => {
            out.push(2);
            out.extend_from_slice(&(conditions.len() as u64).to_le_bytes());
            for item in conditions {
                normalize_condition(pool, item, resolved, param_slots, result_sym, out);
            }
        }
    }
}

fn normalize_block_id(
    pool: &AstPool,
    block_id: BlockId,
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    normalize_block(
        pool,
        pool.block(block_id),
        resolved,
        param_slots,
        result_sym,
        out,
    );
}

fn normalize_block(
    pool: &AstPool,
    block: &Block,
    resolved: &ResolvedNames,
    param_slots: &FxHashMap<SymbolId, u32>,
    result_sym: Option<SymbolId>,
    out: &mut Vec<u8>,
) {
    let stmts = pool.stmt_list(block.statements);
    out.extend_from_slice(&(stmts.len() as u64).to_le_bytes());
    for &sid in stmts {
        match pool.stmt(sid) {
            Stmt::Expr { expr, has_semi, .. } => {
                out.push(0);
                out.push(u8::from(*has_semi));
                normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
            }
            Stmt::VarDecl {
                is_ghost,
                bindings,
                value,
                ..
            } => {
                out.push(1);
                out.push(u8::from(*is_ghost));
                out.extend_from_slice(&(bindings.len() as u64).to_le_bytes());
                for b in bindings {
                    write_str(out, &b.name);
                }
                normalize_contract_expr(pool, *value, resolved, param_slots, result_sym, out);
            }
            Stmt::Return { values, .. } => {
                out.push(2);
                out.extend_from_slice(&(values.len() as u64).to_le_bytes());
                for &v in values {
                    normalize_contract_expr(pool, v, resolved, param_slots, result_sym, out);
                }
            }
            Stmt::If {
                is_comptime,
                condition,
                then_block,
                else_block,
                ..
            } => {
                out.push(3);
                out.push(u8::from(*is_comptime));
                normalize_condition(pool, condition, resolved, param_slots, result_sym, out);
                normalize_block(pool, then_block, resolved, param_slots, result_sym, out);
                match else_block {
                    Some(eb) => {
                        out.push(1);
                        normalize_block(pool, eb, resolved, param_slots, result_sym, out);
                    }
                    None => out.push(0),
                }
            }
            Stmt::Match { expr, .. } => {
                out.push(4);
                normalize_contract_expr(pool, *expr, resolved, param_slots, result_sym, out);
            }
            Stmt::Set { .. } => out.push(5),
            Stmt::Break { .. } => out.push(6),
            Stmt::Continue { .. } => out.push(7),
            Stmt::Free { .. } => out.push(8),
            Stmt::For { .. } => out.push(9),
            Stmt::While { .. } => out.push(10),
            Stmt::Defer { .. } => out.push(11),
            Stmt::ErrDefer { .. } => out.push(12),
            Stmt::Unsafe { .. } => out.push(13),
            Stmt::Ghost { .. } => out.push(15),
            Stmt::Error(_) => out.push(14),
        }
    }
}

fn unary_op_tag(op: UnaryOp) -> u8 {
    match op {
        UnaryOp::Neg => 0,
        UnaryOp::Not => 1,
        UnaryOp::BitNot => 2,
        UnaryOp::Await => 3,
        UnaryOp::Ref => 4,
        UnaryOp::RefMut => 5,
        UnaryOp::Deref => 6,
    }
}

fn binary_op_tag(op: BinaryOp) -> u8 {
    match op {
        BinaryOp::Or => 0,
        BinaryOp::And => 1,
        BinaryOp::Equal => 2,
        BinaryOp::NotEqual => 3,
        BinaryOp::Lt => 4,
        BinaryOp::Gt => 5,
        BinaryOp::LtEqual => 6,
        BinaryOp::GtEqual => 7,
        BinaryOp::Add => 8,
        BinaryOp::Sub => 9,
        BinaryOp::Mul => 10,
        BinaryOp::Div => 11,
        BinaryOp::Mod => 12,
        BinaryOp::BitOr => 13,
        BinaryOp::BitXor => 14,
        BinaryOp::BitAnd => 15,
        BinaryOp::ShiftLeft => 16,
        BinaryOp::ShiftRight => 17,
        BinaryOp::NullCoalesce => 18,
        BinaryOp::RangeExclusive => 19,
        BinaryOp::RangeInclusive => 20,
    }
}
