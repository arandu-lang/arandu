//! Conservative transitive HIR contract purity checking (RFC 0044, `V006`).
//!
//! Runs inside `lower_program` regardless of `ContractMode` so `--release` /
//! `--contracts=ignore` can never bypass `V006ImpureContractExpression`.
//! Catches impure transitive callees (e.g. an unannotated helper calling
//! `std.io.println`) that per-item `typeck` cannot see in isolation.

use std::collections::{BTreeMap, BTreeSet};

use arandu_middle::hir::{
    HirBlockId, HirCondition, HirContractClause, HirDecl, HirExprId, HirExprKind, HirForClause,
    HirMatchArmBody, HirPlaceSuffix, HirProgram, HirSimpleStmt, HirStmtKind, HirStringPart,
};
use arandu_middle::ops::UnaryOp;
use arandu_middle::types::ArType;
use arandu_middle::{DiagCode, Diagnostic, EffectFlags, Span, SymbolId, SymbolKind};
use rustc_hash::FxHashSet;

use crate::TypeCheckResult;

#[derive(Default)]
struct FuncScan {
    direct_callees: Vec<SymbolId>,
    impure_reason: Option<&'static str>,
}

pub fn check_program_contract_purity(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    diagnostics: &mut Vec<Diagnostic>,
) {
    check_units_contract_purity(&[(tc, hir)], diagnostics);
}

/// Returns direct callee symbols referenced inside `@Spec` bodies or contract
/// clauses (`requires`, `ensures`, `invariant`, `decreases`). Used by
/// `runtime_program` to pull in cross-module contract callees even when
/// `ContractMode::Ignore` erases contracts from AMIR.
#[must_use]
pub fn collect_contract_callees(tc: &TypeCheckResult, hir: &HirProgram) -> Vec<SymbolId> {
    let mut out = Vec::new();
    let mut seen = FxHashSet::default();
    let mut push_callee = |sym: SymbolId| {
        if seen.insert(sym) {
            out.push(sym);
        }
    };
    let empty = FxHashSet::default();
    let noop_impure = |_: SymbolId| None;

    for &decl_id in &hir.decls {
        let HirDecl::Func(f) = hir.pool.decl(decl_id) else {
            continue;
        };
        if tc.type_info.generic_params.contains_key(&f.symbol) {
            continue;
        }
        if f.is_spec
            && let Some(body) = f.body
        {
            let mut scan = FuncScan::default();
            scan_block(tc, hir, body, &empty, true, &mut scan, &noop_impure);
            for c in scan.direct_callees {
                push_callee(c);
            }
        }
        for clause in &f.contracts {
            let mut scan = FuncScan::default();
            scan_expr(tc, hir, clause.expr, &empty, false, &mut scan, &noop_impure);
            for c in scan.direct_callees {
                push_callee(c);
            }
        }
        if let Some(body) = f.body {
            let mut loop_clauses = Vec::new();
            collect_loop_contracts(hir, body, &mut loop_clauses);
            for clause in loop_clauses {
                let mut scan = FuncScan::default();
                scan_expr(tc, hir, clause.expr, &empty, false, &mut scan, &noop_impure);
                for c in scan.direct_callees {
                    push_callee(c);
                }
            }
        }
    }
    out
}

/// Checks transitive contract purity across all `(tc, hir)` units in a program.
///
/// Deterministic, bounded, and independent of `ContractMode` so `--release` /
/// `--contracts=ignore` never bypasses `V006ImpureContractExpression`.
pub fn check_units_contract_purity(
    units: &[(&TypeCheckResult, &HirProgram)],
    diagnostics: &mut Vec<Diagnostic>,
) {
    // Fast path: zero overhead for programs with no contracts or `@Spec` functions.
    let mut has_any = false;
    for &(_, hir) in units {
        for &decl_id in &hir.decls {
            if let HirDecl::Func(f) = hir.pool.decl(decl_id) {
                if f.is_spec || !f.contracts.is_empty() {
                    has_any = true;
                    break;
                }
                if let Some(body) = f.body
                    && block_has_loop_contracts(hir, body)
                {
                    has_any = true;
                    break;
                }
            }
        }
        if has_any {
            break;
        }
    }
    if !has_any {
        return;
    }

    let mut scans: BTreeMap<(u32, u32), FuncScan> = BTreeMap::new();
    let mut impure: BTreeMap<(u32, u32), &'static str> = BTreeMap::new();
    let mut inherently_impure: BTreeMap<(u32, u32), &'static str> = BTreeMap::new();
    let mut declared_pure: BTreeSet<(u32, u32)> = BTreeSet::new();

    for &(tc, hir) in units {
        let is_declared_pure = |sym: SymbolId| -> bool {
            tc.type_info
                .function_effects
                .get(&sym)
                .is_some_and(|eff| eff.contains(EffectFlags::PURE))
        };
        let sym_is_inherently_impure = |sym: SymbolId| -> Option<&'static str> {
            if is_declared_pure(sym) {
                return None;
            }
            if let Some(def) = tc.symbols.try_get(sym)
                && matches!(
                    def.kind,
                    SymbolKind::ExternFunc | SymbolKind::NamespaceMember
                )
            {
                return Some("contract expression calls a foreign or impure function");
            }
            if let Some(&eff) = tc.type_info.function_effects.get(&sym)
                && (eff.0 & EffectFlags::SIDE_EFFECTS_MASK) != 0
            {
                return Some("contract expression calls a function with side effects");
            }
            if let Some(&ty_id) = tc.type_info.decl_types.get(&sym)
                && let ArType::Func(params_id, _) = tc.type_info.type_interner.resolve(ty_id)
            {
                for &p_id in tc.type_info.type_interner.type_args(params_id).iter() {
                    if matches!(
                        tc.type_info.type_interner.resolve(p_id),
                        ArType::RefMut(_) | ArType::MutSlice(_) | ArType::Ptr(_)
                    ) {
                        return Some(
                            "contract expression calls a function taking a mutable reference or raw pointer",
                        );
                    }
                }
            }
            None
        };

        for &decl_id in &hir.decls {
            let HirDecl::Func(f) = hir.pool.decl(decl_id) else {
                continue;
            };
            if tc.type_info.generic_params.contains_key(&f.symbol) {
                continue;
            }
            let Some(body) = f.body else {
                continue;
            };
            let key = sym_key(f.symbol);
            if is_declared_pure(f.symbol) {
                declared_pure.insert(key);
                continue;
            }
            if let Some(reason) = sym_is_inherently_impure(f.symbol) {
                inherently_impure.entry(key).or_insert(reason);
                impure.entry(key).or_insert(reason);
            }
            let param_syms: FxHashSet<SymbolId> = hir
                .pool
                .params_list(f.params)
                .iter()
                .map(|p| p.symbol)
                .collect();
            let mut scan = FuncScan::default();
            scan_block(
                tc,
                hir,
                body,
                &param_syms,
                true,
                &mut scan,
                &sym_is_inherently_impure,
            );
            for &callee in &scan.direct_callees {
                let ckey = sym_key(callee);
                if let Some(reason) = sym_is_inherently_impure(callee) {
                    inherently_impure.entry(ckey).or_insert(reason);
                }
            }
            if let Some(reason) = scan.impure_reason {
                impure.entry(key).or_insert(reason);
            }
            scans.insert(key, scan);
        }
    }

    // Deterministic fixpoint propagation over sorted symbol keys across all units.
    let mut changed = true;
    let seen_keys: Vec<(u32, u32)> = scans.keys().copied().collect();
    while changed {
        changed = false;
        for &key in &seen_keys {
            if impure.contains_key(&key) || declared_pure.contains(&key) {
                continue;
            }
            let Some(scan) = scans.get(&key) else {
                continue;
            };
            for &callee in &scan.direct_callees {
                let ckey = sym_key(callee);
                if declared_pure.contains(&ckey) {
                    continue;
                }
                if let Some(&reason) = inherently_impure.get(&ckey).or_else(|| impure.get(&ckey)) {
                    impure.insert(key, reason);
                    changed = true;
                    break;
                }
            }
        }
    }

    // Track already-emitted V006 spans to avoid duplicates with typeck.
    let mut emitted: BTreeSet<(u32, u32, u32)> = diagnostics
        .iter()
        .filter(|d| d.code == DiagCode::V006ImpureContractExpression)
        .map(|d| (d.span.file_id, d.span.start, d.span.end))
        .collect();

    let mut emit_v006 = |span: Span, reason: &'static str, diagnostics: &mut Vec<Diagnostic>| {
        if emitted.insert((span.file_id, span.start, span.end)) {
            diagnostics.push(
                Diagnostic::error(DiagCode::V006ImpureContractExpression, reason, span)
                    .with_primary_label("disallowed operation inside contract expression")
                    .with_hint(
                        "call only pure, side-effect-free functions inside contracts and `@Spec` functions",
                    ),
            );
        }
    };

    for &(tc, hir) in units {
        let sym_is_impure_final = |sym: SymbolId| -> Option<&'static str> {
            let k = sym_key(sym);
            if declared_pure.contains(&k) {
                return None;
            }
            if let Some(&r) = inherently_impure.get(&k).or_else(|| impure.get(&k)) {
                return Some(r);
            }
            if let Some(def) = tc.symbols.try_get(sym)
                && matches!(
                    def.kind,
                    SymbolKind::ExternFunc | SymbolKind::NamespaceMember
                )
            {
                return Some("contract expression calls a foreign or impure function");
            }
            if let Some(&eff) = tc.type_info.function_effects.get(&sym)
                && (eff.0 & EffectFlags::SIDE_EFFECTS_MASK) != 0
            {
                return Some("contract expression calls a function with side effects");
            }
            None
        };

        for &decl_id in &hir.decls {
            let HirDecl::Func(f) = hir.pool.decl(decl_id) else {
                continue;
            };
            if tc.type_info.generic_params.contains_key(&f.symbol) {
                continue;
            }
            if f.is_spec
                && let Some(&reason) = impure.get(&sym_key(f.symbol))
            {
                emit_v006(f.span, reason, diagnostics);
            }
            for clause in &f.contracts {
                if let Some(reason) =
                    check_clause_purity(tc, hir, clause, &impure, &sym_is_impure_final)
                {
                    emit_v006(clause.span, reason, diagnostics);
                }
            }
            if let Some(body) = f.body {
                let mut loop_clauses = Vec::new();
                collect_loop_contracts(hir, body, &mut loop_clauses);
                for clause in loop_clauses {
                    if let Some(reason) =
                        check_clause_purity(tc, hir, &clause, &impure, &sym_is_impure_final)
                    {
                        emit_v006(clause.span, reason, diagnostics);
                    }
                }
            }
        }
    }
}

fn sym_key(sym: SymbolId) -> (u32, u32) {
    (sym.file_id, sym.local_id.0)
}

fn check_clause_purity(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    clause: &HirContractClause,
    impure: &BTreeMap<(u32, u32), &'static str>,
    sym_is_inherently_impure: &dyn Fn(SymbolId) -> Option<&'static str>,
) -> Option<&'static str> {
    let mut scan = FuncScan::default();
    let empty = FxHashSet::default();
    scan_expr(
        tc,
        hir,
        clause.expr,
        &empty,
        false,
        &mut scan,
        sym_is_inherently_impure,
    );
    if let Some(reason) = scan.impure_reason {
        return Some(reason);
    }
    for callee in scan.direct_callees {
        if let Some(reason) =
            sym_is_inherently_impure(callee).or_else(|| impure.get(&sym_key(callee)).copied())
        {
            return Some(reason);
        }
    }
    None
}

fn block_has_loop_contracts(hir: &HirProgram, block_id: HirBlockId) -> bool {
    let mut out = Vec::new();
    collect_loop_contracts(hir, block_id, &mut out);
    !out.is_empty()
}

fn collect_loop_contracts(
    hir: &HirProgram,
    block_id: HirBlockId,
    out: &mut Vec<HirContractClause>,
) {
    for &sid in hir.pool.stmt_list(hir.pool.block(block_id).statements) {
        match &hir.pool.stmt(sid).kind {
            HirStmtKind::While {
                contracts, body, ..
            }
            | HirStmtKind::For {
                contracts, body, ..
            } => {
                out.extend(contracts.iter().cloned());
                collect_loop_contracts(hir, *body, out);
            }
            HirStmtKind::If {
                then_block,
                else_block,
                ..
            } => {
                collect_loop_contracts(hir, *then_block, out);
                if let Some(eb) = else_block {
                    collect_loop_contracts(hir, *eb, out);
                }
            }
            HirStmtKind::Match { arms, .. } => {
                for arm in hir.pool.match_arms_list(*arms) {
                    if let HirMatchArmBody::Block(b) = arm.body {
                        collect_loop_contracts(hir, b, out);
                    }
                }
            }
            HirStmtKind::Defer(b)
            | HirStmtKind::ErrDefer(b)
            | HirStmtKind::Unsafe(b)
            | HirStmtKind::Ghost(b)
            | HirStmtKind::Scope(b) => {
                collect_loop_contracts(hir, *b, out);
            }
            _ => {}
        }
    }
}

fn record_reason(scan: &mut FuncScan, reason: &'static str) {
    if scan.impure_reason.is_none() {
        scan.impure_reason = Some(reason);
    }
}

fn scan_block(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    block_id: HirBlockId,
    param_syms: &FxHashSet<SymbolId>,
    allow_local_mutation: bool,
    scan: &mut FuncScan,
    sym_is_inherently_impure: &dyn Fn(SymbolId) -> Option<&'static str>,
) {
    for &sid in hir.pool.stmt_list(hir.pool.block(block_id).statements) {
        scan_stmt(
            tc,
            hir,
            sid,
            param_syms,
            allow_local_mutation,
            scan,
            sym_is_inherently_impure,
        );
        if scan.impure_reason.is_some() {
            return;
        }
    }
}

fn scan_stmt(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    stmt_id: arandu_middle::hir::HirStmtId,
    param_syms: &FxHashSet<SymbolId>,
    allow_local_mutation: bool,
    scan: &mut FuncScan,
    sym_is_inherently_impure: &dyn Fn(SymbolId) -> Option<&'static str>,
) {
    match &hir.pool.stmt(stmt_id).kind {
        HirStmtKind::VarDecl { value, .. } => {
            scan_expr(
                tc,
                hir,
                *value,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirStmtKind::Set { places, value, .. } => {
            if !allow_local_mutation {
                record_reason(scan, "contract expression must not mutate state");
                return;
            }
            for place in hir.pool.places_list(*places) {
                let has_deref = place
                    .suffixes
                    .iter()
                    .any(|s| matches!(s, HirPlaceSuffix::Deref { .. }));
                let is_static_mut = tc
                    .symbols
                    .try_get(place.root_symbol)
                    .is_some_and(|s| s.kind == SymbolKind::StaticMut);
                if has_deref || is_static_mut || param_syms.contains(&place.root_symbol) {
                    record_reason(
                        scan,
                        "contract expression must not mutate parameters or external memory",
                    );
                    return;
                }
            }
            scan_expr(
                tc,
                hir,
                *value,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirStmtKind::Return { values } => {
            for &v in hir.pool.expr_list(*values) {
                scan_expr(
                    tc,
                    hir,
                    v,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
        HirStmtKind::Free(_) => {
            record_reason(scan, "contract expression must not free heap memory");
        }
        HirStmtKind::Expr(e) => {
            scan_expr(
                tc,
                hir,
                *e,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirStmtKind::If {
            condition,
            then_block,
            else_block,
        } => {
            scan_condition(
                tc,
                hir,
                condition,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            scan_block(
                tc,
                hir,
                *then_block,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            if let Some(eb) = else_block {
                scan_block(
                    tc,
                    hir,
                    *eb,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
        HirStmtKind::While {
            condition, body, ..
        } => {
            scan_condition(
                tc,
                hir,
                condition,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            scan_block(
                tc,
                hir,
                *body,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirStmtKind::For { clause, body, .. } => {
            match clause {
                HirForClause::In { iterable, .. } => {
                    scan_expr(
                        tc,
                        hir,
                        *iterable,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    );
                }
                HirForClause::CStyle {
                    init,
                    condition,
                    step,
                    ..
                } => {
                    if let Some(HirSimpleStmt::VarDecl { value, .. } | HirSimpleStmt::Expr(value)) =
                        init
                    {
                        scan_expr(
                            tc,
                            hir,
                            *value,
                            param_syms,
                            allow_local_mutation,
                            scan,
                            sym_is_inherently_impure,
                        );
                    }
                    if let Some(c) = condition {
                        scan_expr(
                            tc,
                            hir,
                            *c,
                            param_syms,
                            allow_local_mutation,
                            scan,
                            sym_is_inherently_impure,
                        );
                    }
                    if let Some(HirSimpleStmt::Set { value, .. } | HirSimpleStmt::Expr(value)) =
                        step
                    {
                        scan_expr(
                            tc,
                            hir,
                            *value,
                            param_syms,
                            allow_local_mutation,
                            scan,
                            sym_is_inherently_impure,
                        );
                    }
                }
            }
            scan_block(
                tc,
                hir,
                *body,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirStmtKind::Match { value, arms } => {
            scan_expr(
                tc,
                hir,
                *value,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            for arm in hir.pool.match_arms_list(*arms) {
                if let Some(g) = arm.guard {
                    scan_expr(
                        tc,
                        hir,
                        g,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    );
                }
                match arm.body {
                    HirMatchArmBody::Expr(e) => scan_expr(
                        tc,
                        hir,
                        e,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    ),
                    HirMatchArmBody::Block(b) => scan_block(
                        tc,
                        hir,
                        b,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    ),
                }
            }
        }
        HirStmtKind::Unsafe(_) => {
            record_reason(scan, "contract expression must not contain `unsafe` blocks");
        }
        HirStmtKind::Defer(b) | HirStmtKind::ErrDefer(b) | HirStmtKind::Scope(b) => {
            scan_block(
                tc,
                hir,
                *b,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirStmtKind::Ghost(_)
        | HirStmtKind::Break { .. }
        | HirStmtKind::Continue { .. }
        | HirStmtKind::Error => {}
    }
}

fn scan_condition(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    condition: &HirCondition,
    param_syms: &FxHashSet<SymbolId>,
    allow_local_mutation: bool,
    scan: &mut FuncScan,
    sym_is_inherently_impure: &dyn Fn(SymbolId) -> Option<&'static str>,
) {
    match condition {
        HirCondition::Expr(e) | HirCondition::Is { expr: e, .. } => {
            scan_expr(
                tc,
                hir,
                *e,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirCondition::And(cs) => {
            for c in cs.iter() {
                scan_condition(
                    tc,
                    hir,
                    c,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
    }
}

enum ResolvedCallee {
    Symbol(SymbolId),
    ReadonlyBuiltin(HirExprId),
    Indirect,
}

fn peel_callee(tc: &TypeCheckResult, hir: &HirProgram, callee: HirExprId) -> ResolvedCallee {
    let mut cur = callee;
    for _ in 0..8 {
        match &hir.pool.expr(cur).kind {
            HirExprKind::Path { symbol } => return ResolvedCallee::Symbol(*symbol),
            HirExprKind::TypePath { member_symbol, .. } => {
                return ResolvedCallee::Symbol(*member_symbol);
            }
            HirExprKind::Generic { callee, .. } => cur = *callee,
            HirExprKind::Field { base, field } | HirExprKind::SafeField { base, field } => {
                let mut ty = tc.type_info.type_interner.resolve(hir.pool.expr(*base).ty);
                for _ in 0..4 {
                    match ty {
                        ArType::Ref(inner) | ArType::RefMut(inner) | ArType::Ptr(inner) => {
                            ty = tc.type_info.type_interner.resolve(inner);
                        }
                        _ => break,
                    }
                }
                let owner = match ty {
                    ArType::Named(id, _) => Some(id),
                    ArType::Primitive(arandu_middle::types::Primitive::Str) => {
                        tc.symbols.builtins.str_type
                    }
                    ArType::Slice(_)
                    | ArType::MutSlice(_)
                    | ArType::Array(_, _)
                    | ArType::ConstArray(_, _) => tc.symbols.builtins.slice_type,
                    ArType::Option(_) => tc.symbols.builtins.option,
                    ArType::Result(_, _) => tc.symbols.builtins.result,
                    _ => None,
                };
                if let Some(owner_sym) = owner
                    && let Some(member) = tc.symbols.lookup_associated_member(owner_sym, field)
                {
                    return ResolvedCallee::Symbol(member);
                }
                if matches!(
                    field.as_str(),
                    "len" | "isEmpty" | "isSome" | "isNone" | "isOk" | "isErr"
                ) {
                    return ResolvedCallee::ReadonlyBuiltin(*base);
                }
                return ResolvedCallee::Indirect;
            }
            _ => return ResolvedCallee::Indirect,
        }
    }
    ResolvedCallee::Indirect
}

fn scan_expr(
    tc: &TypeCheckResult,
    hir: &HirProgram,
    expr_id: HirExprId,
    param_syms: &FxHashSet<SymbolId>,
    allow_local_mutation: bool,
    scan: &mut FuncScan,
    sym_is_inherently_impure: &dyn Fn(SymbolId) -> Option<&'static str>,
) {
    if scan.impure_reason.is_some() {
        return;
    }
    match &hir.pool.expr(expr_id).kind {
        HirExprKind::Alloc { .. } => {
            record_reason(scan, "contract expression must not allocate heap memory");
        }
        HirExprKind::UnsafeBlock { .. } => {
            record_reason(scan, "contract expression must not contain `unsafe` blocks");
        }
        HirExprKind::AsyncBlock { .. } => {
            record_reason(scan, "contract expression must not await or suspend");
        }
        HirExprKind::Unary { op, expr } => {
            if matches!(op, UnaryOp::Await) {
                record_reason(scan, "contract expression must not await or suspend");
            } else if matches!(op, UnaryOp::RefMut) {
                record_reason(
                    scan,
                    "contract expression must not take a mutable reference",
                );
            } else {
                scan_expr(
                    tc,
                    hir,
                    *expr,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
        HirExprKind::Path { symbol } => {
            if tc
                .symbols
                .try_get(*symbol)
                .is_some_and(|s| s.kind == SymbolKind::StaticMut)
            {
                record_reason(
                    scan,
                    "contract expression must not access mutable global state",
                );
            }
        }
        HirExprKind::Call { callee, args } => {
            match peel_callee(tc, hir, *callee) {
                ResolvedCallee::Symbol(sym) => {
                    if let Some(reason) = sym_is_inherently_impure(sym) {
                        record_reason(scan, reason);
                        return;
                    }
                    scan.direct_callees.push(sym);
                    if let HirExprKind::Field { base, .. } | HirExprKind::SafeField { base, .. } =
                        &hir.pool.expr(*callee).kind
                    {
                        scan_expr(
                            tc,
                            hir,
                            *base,
                            param_syms,
                            allow_local_mutation,
                            scan,
                            sym_is_inherently_impure,
                        );
                    }
                }
                ResolvedCallee::ReadonlyBuiltin(base) => {
                    scan_expr(
                        tc,
                        hir,
                        base,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    );
                }
                ResolvedCallee::Indirect => {
                    record_reason(scan, "contract expression must not perform indirect calls");
                    return;
                }
            }
            for &arg in hir.pool.expr_list(*args) {
                scan_expr(
                    tc,
                    hir,
                    arg,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
        HirExprKind::Generic { callee, .. } => {
            scan_expr(
                tc,
                hir,
                *callee,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirExprKind::Field { base, .. }
        | HirExprKind::SafeField { base, .. }
        | HirExprKind::Try { expr: base }
        | HirExprKind::Cast { expr: base, .. }
        | HirExprKind::ToStr { value: base }
        | HirExprKind::ResultCtor { value: base, .. }
        | HirExprKind::ArrayRepeat { value: base }
        | HirExprKind::ContractOld(base) => {
            scan_expr(
                tc,
                hir,
                *base,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirExprKind::Index { base, index }
        | HirExprKind::SafeIndex { base, index }
        | HirExprKind::NullCoalesce {
            left: base,
            right: index,
        }
        | HirExprKind::Binary {
            left: base,
            right: index,
            ..
        } => {
            scan_expr(
                tc,
                hir,
                *base,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            scan_expr(
                tc,
                hir,
                *index,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirExprKind::StructLiteral { fields, .. } => {
            for f in hir.pool.field_inits_list(*fields) {
                scan_expr(
                    tc,
                    hir,
                    f.value,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
        HirExprKind::Array { items } | HirExprKind::Tuple { items } => {
            for &item in hir.pool.expr_list(*items) {
                scan_expr(
                    tc,
                    hir,
                    item,
                    param_syms,
                    allow_local_mutation,
                    scan,
                    sym_is_inherently_impure,
                );
            }
        }
        HirExprKind::If {
            condition,
            then_block,
            else_block,
        } => {
            scan_condition(
                tc,
                hir,
                condition,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            scan_block(
                tc,
                hir,
                *then_block,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            scan_block(
                tc,
                hir,
                *else_block,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
        }
        HirExprKind::Match { value, arms } => {
            scan_expr(
                tc,
                hir,
                *value,
                param_syms,
                allow_local_mutation,
                scan,
                sym_is_inherently_impure,
            );
            for arm in hir.pool.match_arms_list(*arms) {
                if let Some(g) = arm.guard {
                    scan_expr(
                        tc,
                        hir,
                        g,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    );
                }
                match arm.body {
                    HirMatchArmBody::Expr(e) => scan_expr(
                        tc,
                        hir,
                        e,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    ),
                    HirMatchArmBody::Block(b) => scan_block(
                        tc,
                        hir,
                        b,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    ),
                }
            }
        }
        HirExprKind::StringInterp { parts } => {
            for part in parts {
                if let HirStringPart::Expr(e) = part {
                    scan_expr(
                        tc,
                        hir,
                        *e,
                        param_syms,
                        allow_local_mutation,
                        scan,
                        sym_is_inherently_impure,
                    );
                }
            }
        }
        _ => {}
    }
}
