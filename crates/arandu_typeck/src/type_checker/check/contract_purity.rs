//! AST/typeck-level contract purity checking (RFC 0044, `V006`).
//!
//! Runs directly during type checking so impure contracts are rejected even
//! under `--contracts=ignore` / `--release`, in `arandu check`, and in the LSP.
//! Complemented by AMIR-level `arandu_mir::contract_purity` checks on lowered
//! contract slices and `@Spec` functions.

use arandu_middle::{DiagCode, Diagnostic, EffectFlags, Span, SymbolId, SymbolKind};
use arandu_parser::ast_pool::{ExprId, ExprKind};
use arandu_parser::{Block, CatchHandler, Condition, DeferBody, MatchArmBody, Stmt, StringPart};
use rustc_hash::FxHashSet;

use super::super::TypeChecker;
use super::super::types::ArType;

struct PurityCtx {
    emitted: FxHashSet<(u32, u32, &'static str)>,
    allow_local_mutation: bool,
}

impl PurityCtx {
    fn new(allow_local_mutation: bool) -> Self {
        Self {
            emitted: FxHashSet::default(),
            allow_local_mutation,
        }
    }

    fn emit(
        &mut self,
        checker: &mut TypeChecker<'_>,
        span: Span,
        detail: &'static str,
        hint: &str,
    ) {
        let key = (span.start, span.end, detail);
        if !self.emitted.insert(key) {
            return;
        }
        checker.diagnostics.push(
            Diagnostic::error(DiagCode::V006ImpureContractExpression, detail, span)
                .with_primary_label("disallowed operation inside contract expression")
                .with_hint(hint),
        );
    }
}

/// Checks a contract expression (`requires`, `ensures`, `invariant`, `decreases`)
/// for purity violations, emitting `V006ImpureContractExpression`.
pub(super) fn check_contract_expr_purity(checker: &mut TypeChecker<'_>, expr_id: ExprId) {
    let mut ctx = PurityCtx::new(false);
    check_expr(checker, &mut ctx, expr_id);
}

/// Checks the body of a `@Spec` function for purity violations, emitting
/// `V006ImpureContractExpression`.
pub(super) fn check_spec_block_purity(checker: &mut TypeChecker<'_>, block: &Block) {
    let mut ctx = PurityCtx::new(true);
    check_block(checker, &mut ctx, block);
}

fn callee_purity_error(
    checker: &TypeChecker<'_>,
    sym_id: SymbolId,
) -> Option<(&'static str, &'static str)> {
    let sym = checker.symbols.try_get(sym_id)?;
    if matches!(
        sym.kind,
        SymbolKind::ExternFunc | SymbolKind::NamespaceMember
    ) {
        return Some((
            "contract expression calls a foreign or impure function",
            "call only pure, compiler-verified functions inside contracts",
        ));
    }
    if let Some(&eff) = checker.type_info.function_effects.get(&sym_id)
        && (eff.0 & EffectFlags::SIDE_EFFECTS_MASK) != 0
    {
        return Some((
            "contract expression calls a function with side effects",
            "call only pure, side-effect-free functions inside contracts",
        ));
    }
    if let Some(ty_id) = checker.type_info.decl_types.get(&sym_id)
        && let ArType::Func(params_id, _) = checker.type_info.type_interner.resolve(*ty_id)
    {
        let params = checker.type_info.type_interner.type_args(params_id);
        for &p_id in params.iter() {
            if matches!(
                checker.type_info.type_interner.resolve(p_id),
                ArType::RefMut(_) | ArType::MutSlice(_) | ArType::Ptr(_)
            ) {
                return Some((
                    "contract expression calls a function taking a mutable reference or raw pointer",
                    "call only read-only pure functions inside contracts",
                ));
            }
        }
    }
    None
}

fn resolved_expr_symbol(checker: &TypeChecker<'_>, expr_id: ExprId) -> Option<SymbolId> {
    if let Some(Some(sym)) = checker.resolved.expr_symbols.get(expr_id.as_usize()) {
        return Some(*sym);
    }
    let span = checker.pool.expr_span(expr_id);
    if let Some(&sym) = checker.resolved.value_refs.get(&crate::NodeKey::from(span)) {
        return Some(sym);
    }
    // For method calls (`base.method`), `value_ref` is recorded at the field name span.
    if let ExprKind::Field { base, .. } | ExprKind::SafeField { base, .. } =
        checker.pool.expr(expr_id)
    {
        let base_end = checker.pool.expr_span(*base).end;
        if let Some((&_k, &sym)) = checker
            .resolved
            .value_refs
            .iter()
            .find(|(k, _)| k.start >= base_end && k.end == span.end)
        {
            return Some(sym);
        }
    }
    None
}

fn check_condition(checker: &mut TypeChecker<'_>, ctx: &mut PurityCtx, cond: &Condition) {
    match cond {
        Condition::Expr { expr, .. } | Condition::Is { expr, .. } => {
            check_expr(checker, ctx, *expr);
        }
        Condition::And { conditions, .. } => {
            for c in conditions.iter() {
                check_condition(checker, ctx, c);
            }
        }
    }
}

fn check_block(checker: &mut TypeChecker<'_>, ctx: &mut PurityCtx, block: &Block) {
    let stmt_ids = checker.pool.stmt_list(block.statements).to_vec();
    for sid in stmt_ids {
        let stmt = checker.pool.stmt(sid).clone();
        check_stmt(checker, ctx, &stmt);
    }
}

fn check_stmt(checker: &mut TypeChecker<'_>, ctx: &mut PurityCtx, stmt: &Stmt) {
    match stmt {
        Stmt::VarDecl { value, .. } => check_expr(checker, ctx, *value),
        Stmt::Set {
            span,
            places,
            value,
            ..
        } => {
            if ctx.allow_local_mutation && all_places_are_local_non_deref(checker, places) {
                check_expr(checker, ctx, *value);
            } else {
                ctx.emit(
                    checker,
                    *span,
                    "contract expression must not mutate state",
                    "compute contract values with pure expressions instead of assignments",
                );
            }
        }
        Stmt::Return { values, .. } => {
            for &v in values {
                check_expr(checker, ctx, v);
            }
        }
        Stmt::Free { span, .. } => {
            ctx.emit(
                checker,
                *span,
                "contract expression must not free heap memory",
                "avoid heap allocation and deallocation inside contract expressions",
            );
        }
        Stmt::Expr { expr, .. } | Stmt::Match { expr, .. } => {
            check_expr(checker, ctx, *expr);
        }
        Stmt::If {
            condition,
            then_block,
            else_block,
            ..
        } => {
            check_condition(checker, ctx, condition);
            check_block(checker, ctx, then_block);
            if let Some(eb) = else_block {
                check_block(checker, ctx, eb);
            }
        }
        Stmt::For {
            clause,
            contracts,
            body,
            ..
        } => {
            match clause {
                arandu_parser::ForClause::In { iterable, .. } => {
                    check_expr(checker, ctx, *iterable);
                }
                arandu_parser::ForClause::CStyle {
                    init,
                    condition,
                    step,
                    ..
                } => {
                    if let Some(arandu_parser::SimpleStmt::VarDecl { value, .. }) = init {
                        check_expr(checker, ctx, *value);
                    } else if let Some(arandu_parser::SimpleStmt::Expr { expr, .. }) = init {
                        check_expr(checker, ctx, *expr);
                    } else if let Some(arandu_parser::SimpleStmt::Set { span, .. }) = init {
                        ctx.emit(
                            checker,
                            *span,
                            "contract expression must not mutate state",
                            "compute contract values with pure expressions instead of assignments",
                        );
                    }
                    if let Some(c) = condition {
                        check_expr(checker, ctx, *c);
                    }
                    if let Some(arandu_parser::SimpleStmt::Set {
                        span,
                        places,
                        value,
                        ..
                    }) = step
                    {
                        if ctx.allow_local_mutation
                            && all_places_are_local_non_deref(checker, places)
                        {
                            check_expr(checker, ctx, *value);
                        } else {
                            ctx.emit(
                                checker,
                                *span,
                                "contract expression must not mutate state",
                                "compute contract values with pure expressions instead of assignments",
                            );
                        }
                    }
                }
            }
            for clause in contracts {
                check_expr(checker, ctx, clause.expr);
            }
            check_block(checker, ctx, body);
        }
        Stmt::While {
            condition,
            contracts,
            body,
            ..
        } => {
            check_condition(checker, ctx, condition);
            for clause in contracts {
                check_expr(checker, ctx, clause.expr);
            }
            check_block(checker, ctx, body);
        }
        Stmt::Defer { body, .. } | Stmt::ErrDefer { body, .. } => match body {
            DeferBody::Expr { expr, .. } => check_expr(checker, ctx, *expr),
            DeferBody::Block { block, .. } => check_block(checker, ctx, block),
        },
        Stmt::Unsafe { span, .. } => {
            ctx.emit(
                checker,
                *span,
                "contract expression must not contain `unsafe` blocks",
                "keep contract expressions within safe, pure operations",
            );
        }
        Stmt::Ghost { block, .. } => {
            check_block(checker, ctx, block);
        }
        Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::Error(_) => {}
    }
}

fn all_places_are_local_non_deref(
    checker: &TypeChecker<'_>,
    places: &[arandu_parser::Place],
) -> bool {
    places.iter().all(|place| {
        let has_deref = place
            .suffixes
            .iter()
            .any(|s| matches!(s, arandu_parser::PlaceSuffix::Deref { .. }));
        if has_deref {
            return false;
        }
        let Some(&sym_id) = checker
            .resolved
            .value_refs
            .get(&crate::NodeKey::from(place.span))
        else {
            return false;
        };
        let Some(sym) = checker.symbols.try_get(sym_id) else {
            return false;
        };
        sym.kind == SymbolKind::Local
    })
}

fn check_expr(checker: &mut TypeChecker<'_>, ctx: &mut PurityCtx, expr_id: ExprId) {
    let span = checker.pool.expr_span(expr_id);
    let kind = checker.pool.expr(expr_id).clone();
    match kind {
        ExprKind::Alloc { .. } => {
            ctx.emit(
                checker,
                span,
                "contract expression must not allocate heap memory",
                "avoid heap allocation and deallocation inside contract expressions",
            );
        }
        ExprKind::AsyncBlock { .. } => {
            ctx.emit(
                checker,
                span,
                "contract expression must not await or suspend",
                "contract expressions must evaluate synchronously without awaiting or suspending",
            );
        }
        ExprKind::UnsafeBlock { .. } => {
            ctx.emit(
                checker,
                span,
                "contract expression must not contain `unsafe` blocks",
                "keep contract expressions within safe, pure operations",
            );
        }
        ExprKind::Unary { op, expr } => {
            if matches!(op, arandu_parser::UnaryOp::Await) {
                ctx.emit(
                    checker,
                    span,
                    "contract expression must not await or suspend",
                    "contract expressions must evaluate synchronously without awaiting or suspending",
                );
            } else if matches!(op, arandu_parser::UnaryOp::RefMut) {
                ctx.emit(
                    checker,
                    span,
                    "contract expression must not take a mutable reference",
                    "read parameters without mutating them or taking `mut ref`",
                );
            } else {
                check_expr(checker, ctx, expr);
            }
        }
        ExprKind::Path { .. } | ExprKind::TypePath { .. } => {
            if let Some(sym_id) = resolved_expr_symbol(checker, expr_id)
                && let Some(sym) = checker.symbols.try_get(sym_id)
                && sym.kind == SymbolKind::StaticMut
            {
                ctx.emit(
                    checker,
                    span,
                    "contract expression must not access mutable global state",
                    "avoid reading or writing mutable global state in contracts",
                );
            }
        }
        ExprKind::Call { callee, args } => {
            let arg_ids = checker.pool.expr_list(args).to_vec();
            let callee_sym = resolved_expr_symbol(checker, callee);
            let mut flagged_callee = false;
            if let Some(sym_id) = callee_sym
                && let Some((detail, hint)) = callee_purity_error(checker, sym_id)
            {
                ctx.emit(checker, span, detail, hint);
                flagged_callee = true;
            }
            if !flagged_callee {
                check_expr(checker, ctx, callee);
            }
            for arg in arg_ids {
                check_expr(checker, ctx, arg);
            }
        }
        ExprKind::Generic { callee, .. } => {
            check_expr(checker, ctx, callee);
        }
        ExprKind::Field { base, .. } | ExprKind::SafeField { base, .. } => {
            check_expr(checker, ctx, base);
        }
        ExprKind::Index { base, index } | ExprKind::SafeIndex { base, index } => {
            check_expr(checker, ctx, base);
            check_expr(checker, ctx, index);
        }
        ExprKind::Try { expr }
        | ExprKind::Group { expr }
        | ExprKind::Cast { expr, .. }
        | ExprKind::ArrayRepeat { value: expr, .. } => {
            check_expr(checker, ctx, expr);
        }
        ExprKind::Binary { left, right, .. } | ExprKind::NullCoalesce { left, right } => {
            check_expr(checker, ctx, left);
            check_expr(checker, ctx, right);
        }
        ExprKind::VariantSugar { args, .. } => {
            let ids = checker.pool.expr_list(args).to_vec();
            for id in ids {
                check_expr(checker, ctx, id);
            }
        }
        ExprKind::Tuple { items } | ExprKind::Array { items } => {
            let ids = checker.pool.expr_list(items).to_vec();
            for id in ids {
                check_expr(checker, ctx, id);
            }
        }
        ExprKind::StructLiteral { fields, .. } => {
            let values: Vec<_> = checker
                .pool
                .field_init_list(fields)
                .iter()
                .map(|&fid| checker.pool.field_init(fid).value)
                .collect();
            for val in values {
                check_expr(checker, ctx, val);
            }
        }
        ExprKind::If {
            condition,
            then_block,
            else_block,
        } => {
            check_condition(checker, ctx, &condition);
            let tb = checker.pool.block(then_block).clone();
            let eb = checker.pool.block(else_block).clone();
            check_block(checker, ctx, &tb);
            check_block(checker, ctx, &eb);
        }
        ExprKind::Match { value, arms } => {
            check_expr(checker, ctx, value);
            let arm_ids: Vec<_> = checker
                .pool
                .match_arm_list(arms)
                .iter()
                .map(|&aid| {
                    let a = checker.pool.match_arm(aid);
                    (a.guard, a.body.clone())
                })
                .collect();
            for (guard, body) in arm_ids {
                if let Some(g) = guard {
                    check_expr(checker, ctx, g);
                }
                match body {
                    MatchArmBody::Expr { expr, .. } => check_expr(checker, ctx, expr),
                    MatchArmBody::Block { block, .. } => check_block(checker, ctx, &block),
                }
            }
        }
        ExprKind::Catch { expr, handler } => {
            check_expr(checker, ctx, expr);
            let h = checker.pool.catch_handler(handler).clone();
            match h {
                CatchHandler::Expr { expr: e, .. } => check_expr(checker, ctx, e),
                CatchHandler::Block { block, .. } => check_block(checker, ctx, &block),
            }
        }
        ExprKind::InterpolatedString { parts } => {
            let exprs: Vec<_> = checker
                .pool
                .string_part_list(parts)
                .iter()
                .filter_map(|&pid| match checker.pool.string_part(pid) {
                    StringPart::Expr { expr, .. } => Some(*expr),
                    StringPart::Text { .. } => None,
                })
                .collect();
            for e in exprs {
                check_expr(checker, ctx, e);
            }
        }
        ExprKind::Lambda { body, .. } => match body {
            arandu_parser::LambdaBody::Expr { expr, .. } => check_expr(checker, ctx, expr),
            arandu_parser::LambdaBody::Block { block, .. } => check_block(checker, ctx, &block),
        },
        ExprKind::Comptime { body } => match body {
            arandu_parser::ast_pool::ComptimeBody::Expression(e) => check_expr(checker, ctx, e),
            arandu_parser::ast_pool::ComptimeBody::Block(b) => {
                let block = checker.pool.block(b).clone();
                check_block(checker, ctx, &block);
            }
        },
        ExprKind::Layout { .. }
        | ExprKind::Int { .. }
        | ExprKind::Float { .. }
        | ExprKind::Bool { .. }
        | ExprKind::Char { .. }
        | ExprKind::Byte { .. }
        | ExprKind::ByteString { .. }
        | ExprKind::CString { .. }
        | ExprKind::Nil
        | ExprKind::Error => {}
    }
}
