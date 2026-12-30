pub(crate) fn ownership_to_receiver_kind(o: Ownership) -> ReceiverKind {
    match o {
        Ownership::Own => ReceiverKind::Own,
        Ownership::Mut => ReceiverKind::Mut,
        Ownership::Shared => ReceiverKind::Shared,
    }
}

use crate::TypeCheckResult;
use crate::diagnostics::Diagnostic;
use crate::hir::{
    HirBindingItem, HirBlock, HirBlockId, HirCondition, HirForBinding, HirForClause, HirSimpleStmt,
    HirStmt, HirStmtId, HirStmtKind, ReceiverKind,
};
use crate::passes::lowering::require_def_symbol;
use crate::passes::type_checker::types::ArType;
use arandu_lexer::Span;
use arandu_parser::ast_pool::{AstPool, ExprKind, StmtId};
use arandu_parser::{Block, Condition, DeferBody, ForClause, Ownership, SimpleStmt, Stmt};

pub(crate) fn lower_block_raw(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    block: &Block,
) -> Result<HirBlock, Diagnostic> {
    let mut statements = Vec::new();
    for &s in pool.stmt_list(block.statements) {
        statements.push(lower_stmt(type_check, pool, hir_pool, s)?);
    }
    let statements_range = hir_pool.alloc_stmt_list(&statements);
    Ok(HirBlock {
        statements: statements_range,
        span: block.span,
    })
}

pub(crate) fn lower_block(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    block: &Block,
) -> Result<HirBlockId, Diagnostic> {
    let hir = lower_block_raw(type_check, pool, hir_pool, block)?;
    Ok(hir_pool.alloc_block(hir))
}

fn stmt_span(pool: &AstPool, stmt: StmtId) -> Span {
    match pool.stmt(stmt) {
        Stmt::VarDecl { span, .. }
        | Stmt::Set { span, .. }
        | Stmt::Return { span, .. }
        | Stmt::Break { span, .. }
        | Stmt::Continue { span, .. }
        | Stmt::Free { span, .. }
        | Stmt::Expr { span, .. }
        | Stmt::If { span, .. }
        | Stmt::For { span, .. }
        | Stmt::While { span, .. }
        | Stmt::Match { span, .. }
        | Stmt::Defer { span, .. }
        | Stmt::ErrDefer { span, .. }
        | Stmt::Unsafe { span, .. }
        | Stmt::Ghost { span, .. }
        | Stmt::Error(span) => *span,
    }
}

fn lower_stmt_raw(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    stmt: StmtId,
) -> Result<HirStmt, Diagnostic> {
    let stmt_ref = pool.stmt(stmt);
    let kind = match stmt_ref {
        Stmt::VarDecl {
            is_ghost,
            bindings,
            value,
            ..
        } => {
            let value_ty_id = type_check.type_info.expr_type_id(*value);
            let error_id = arandu_middle::types::TypeInterner::preinterned_error_id();
            let mut hir_bindings = Vec::new();
            for (i, b) in bindings.iter().enumerate() {
                let symbol = require_def_symbol(&type_check.resolved, b.span)?;
                let ty = type_check
                    .type_info
                    .decl_type_id(symbol)
                    .or_else(|| {
                        value_ty_id.and_then(|vid| {
                            match type_check.type_info.type_interner.resolve(vid) {
                                ArType::Tuple(elems) => type_check
                                    .type_info
                                    .type_interner
                                    .type_args(elems)
                                    .get(i)
                                    .copied(),
                                _ if bindings.len() == 1 => Some(vid),
                                _ => None,
                            }
                        })
                    })
                    .unwrap_or(error_id);
                hir_bindings.push(HirBindingItem {
                    symbol,
                    ty,
                    span: b.span,
                });
            }
            let value_vid = super::expr::lower_expr(type_check, pool, hir_pool, *value)?;
            let bindings_range = hir_pool.alloc_binding_list(&hir_bindings);
            HirStmtKind::VarDecl {
                bindings: bindings_range,
                value: value_vid,
                is_ghost: *is_ghost,
            }
        }
        Stmt::Set {
            places, op, value, ..
        } => {
            let hir_places: Result<Vec<_>, Diagnostic> = places
                .iter()
                .map(|p| super::place::lower_place(type_check, pool, hir_pool, p))
                .collect();
            let mut hir_places = hir_places?;
            let mut value_vid = super::expr::lower_expr(type_check, pool, hir_pool, *value)?;
            let mut set_op = super::ops::lower_set_op(op.clone());
            // `s += t` on a `String` appends in place: `s.pushStr(t)`.
            if set_op == arandu_middle::ops::SetOp::AddAssign
                && let [place] = hir_places.as_slice()
                && super::expr::text::is_string(type_check, place.ty)
                && let Some(target) = super::expr::text::place_expr(type_check, hir_pool, place)
            {
                let span = place.span;
                let call =
                    super::expr::text::push_str(type_check, hir_pool, target, value_vid, span)
                        .ok_or_else(|| {
                            Diagnostic::ice(
                                crate::DiagCode::ICEL001,
                                "`String.pushStr` is missing",
                                span,
                            )
                        })?;
                return Ok(HirStmt {
                    kind: HirStmtKind::Expr(call),
                    span: stmt_span(pool, stmt),
                });
            }
            // `s += t` on a `str` binding is `s = "${s}${t}"`, as `s = s + t`.
            if set_op == arandu_middle::ops::SetOp::AddAssign
                && let [place] = hir_places.as_slice()
                && place.suffixes.is_empty()
                && matches!(
                    type_check.type_info.type_interner.resolve(place.ty),
                    crate::types::ArType::Primitive(crate::types::Primitive::Str)
                )
            {
                let current = hir_pool.alloc_expr(crate::hir::HirExpr {
                    kind: crate::hir::HirExprKind::Path {
                        symbol: place.root_symbol,
                    },
                    ty: place.ty,
                    span: place.span,
                });
                let added = match &hir_pool.expr(value_vid).kind {
                    crate::hir::HirExprKind::Str(text) => {
                        crate::hir::HirStringPart::Text(text.clone())
                    }
                    _ => crate::hir::HirStringPart::Expr(value_vid),
                };
                value_vid = hir_pool.alloc_expr(crate::hir::HirExpr {
                    kind: crate::hir::HirExprKind::StringInterp {
                        parts: vec![crate::hir::HirStringPart::Expr(current), added],
                    },
                    ty: place.ty,
                    span: place.span,
                });
                set_op = arandu_middle::ops::SetOp::Assign;
            }
            if hir_places.len() == 1 && has_trait_index_suffix(type_check, &hir_places[0]) {
                let place = hir_places.swap_remove(0);
                return Ok(HirStmt {
                    kind: desugar_trait_index_set(
                        type_check,
                        hir_pool,
                        place,
                        set_op,
                        value_vid,
                        stmt_span(pool, stmt),
                    )?,
                    span: stmt_span(pool, stmt),
                });
            }
            let places_range = hir_pool.alloc_place_list(&hir_places);
            HirStmtKind::Set {
                places: places_range,
                op: set_op,
                value: value_vid,
            }
        }
        Stmt::Return { values, .. } => {
            let hir_values: Result<Vec<_>, Diagnostic> = values
                .iter()
                .map(|v| super::expr::lower_expr(type_check, pool, hir_pool, *v))
                .collect();
            let values_range = hir_pool.alloc_expr_list(&hir_values?);
            HirStmtKind::Return {
                values: values_range,
            }
        }
        Stmt::Break { label, .. } => HirStmtKind::Break {
            label: label.clone(),
        },
        Stmt::Continue { label, .. } => HirStmtKind::Continue {
            label: label.clone(),
        },
        Stmt::Free { expr, .. } => {
            let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
            HirStmtKind::Free(eid)
        }
        Stmt::Expr { expr, .. } => {
            if let ExprKind::Call { callee, args, .. } = pool.expr(*expr) {
                let callee_id = *callee;
                if let Some(callee_sym) = type_check.resolved.expr_symbol(callee_id)
                    && type_check.symbols.is_free_func(callee_sym)
                    && let Some(&arg) = pool.expr_list(*args).first()
                {
                    let eid = super::expr::lower_expr(type_check, pool, hir_pool, arg)?;
                    HirStmtKind::Free(eid)
                } else {
                    let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
                    HirStmtKind::Expr(eid)
                }
            } else {
                let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
                HirStmtKind::Expr(eid)
            }
        }
        Stmt::If {
            span,
            is_comptime: true,
            then_block,
            else_block,
            ..
        } => {
            let selected = type_check
                .resolved
                .comptime_branches
                .get(&(*span).into())
                .copied()
                .ok_or_else(|| {
                    Diagnostic::ice(
                        crate::DiagCode::ICET001,
                        "static branch has no staged decision",
                        *span,
                    )
                })?;
            let block = if selected {
                Some(then_block)
            } else {
                else_block.as_ref()
            };
            let block = match block {
                Some(block) => lower_block(type_check, pool, hir_pool, block)?,
                None => hir_pool.alloc_block(HirBlock {
                    span: *span,
                    statements: crate::hir::IndexRange::empty(),
                }),
            };
            HirStmtKind::Scope(block)
        }
        Stmt::If {
            condition,
            then_block,
            else_block,
            ..
        } => HirStmtKind::If {
            condition: lower_condition(type_check, pool, hir_pool, condition)?,
            then_block: super::stmt::lower_block(type_check, pool, hir_pool, then_block)?,
            else_block: else_block
                .as_ref()
                .map(|b| super::stmt::lower_block(type_check, pool, hir_pool, b))
                .transpose()?,
        },
        Stmt::For {
            span,
            label,
            is_comptime,
            clause,
            contracts,
            body,
        } => {
            let contracts = if *is_comptime {
                Vec::new()
            } else {
                super::decl::lower_contract_clauses(type_check, pool, hir_pool, contracts)?
            };
            HirStmtKind::For {
                label: label.clone(),
                comptime_bodies: None,
                comptime_bounds: if *is_comptime {
                    Some(
                        *type_check
                            .resolved
                            .comptime_loops
                            .get(&(*span).into())
                            .ok_or_else(|| {
                                Diagnostic::error(
                                    arandu_middle::DiagCode::T042UnsupportedComptime,
                                    "static loop domain was not evaluated",
                                    *span,
                                )
                            })?,
                    )
                } else {
                    None
                },
                clause: lower_for_clause(type_check, pool, hir_pool, clause)?,
                contracts,
                body: if type_check
                    .resolved
                    .deferred_loop_bodies
                    .contains(&(*span).into())
                {
                    hir_pool.alloc_block(HirBlock {
                        span: body.span,
                        statements: crate::hir::IndexRange::empty(),
                    })
                } else {
                    super::stmt::lower_block(type_check, pool, hir_pool, body)?
                },
            }
        }
        Stmt::While {
            label,
            condition,
            contracts,
            body,
            ..
        } => HirStmtKind::While {
            label: label.clone(),
            condition: lower_condition(type_check, pool, hir_pool, condition)?,
            contracts: super::decl::lower_contract_clauses(type_check, pool, hir_pool, contracts)?,
            body: super::stmt::lower_block(type_check, pool, hir_pool, body)?,
        },
        Stmt::Match { expr, .. } => {
            let expr_id = *expr;
            match pool.expr(expr_id) {
                ExprKind::Match { value, arms } => {
                    let arm_ids = pool.match_arm_list(*arms);
                    let vid = super::expr::lower_expr(type_check, pool, hir_pool, *value)?;
                    let arms_range =
                        super::pattern::lower_match_arms(type_check, pool, hir_pool, arm_ids)?;
                    HirStmtKind::Match {
                        value: vid,
                        arms: arms_range,
                    }
                }
                _ => {
                    let eid = super::expr::lower_expr(type_check, pool, hir_pool, expr_id)?;
                    HirStmtKind::Expr(eid)
                }
            }
        }
        Stmt::Defer { body, .. } => {
            let block = match body {
                DeferBody::Expr { span, expr } => {
                    let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
                    let stmt_id = hir_pool.alloc_stmt(HirStmt {
                        kind: HirStmtKind::Expr(eid),
                        span: *span,
                    });
                    let statements_range = hir_pool.alloc_stmt_list(&[stmt_id]);
                    hir_pool.alloc_block(HirBlock {
                        statements: statements_range,
                        span: *span,
                    })
                }
                DeferBody::Block { block, .. } => {
                    super::stmt::lower_block(type_check, pool, hir_pool, block)?
                }
            };
            HirStmtKind::Defer(block)
        }
        Stmt::ErrDefer { body, .. } => {
            let block = match body {
                DeferBody::Expr { span, expr } => {
                    let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
                    let stmt_id = hir_pool.alloc_stmt(HirStmt {
                        kind: HirStmtKind::Expr(eid),
                        span: *span,
                    });
                    let statements_range = hir_pool.alloc_stmt_list(&[stmt_id]);
                    hir_pool.alloc_block(HirBlock {
                        statements: statements_range,
                        span: *span,
                    })
                }
                DeferBody::Block { block, .. } => {
                    super::stmt::lower_block(type_check, pool, hir_pool, block)?
                }
            };
            HirStmtKind::ErrDefer(block)
        }
        Stmt::Unsafe { block, .. } => {
            HirStmtKind::Unsafe(super::stmt::lower_block(type_check, pool, hir_pool, block)?)
        }
        Stmt::Ghost { block, .. } => {
            HirStmtKind::Ghost(super::stmt::lower_block(type_check, pool, hir_pool, block)?)
        }
        Stmt::Error(_) => HirStmtKind::Error,
    };
    Ok(HirStmt {
        kind,
        span: stmt_span(pool, stmt),
    })
}

pub(crate) fn lower_stmt(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    stmt: StmtId,
) -> Result<HirStmtId, Diagnostic> {
    // A loop over a range value that is not a plain name reads it twice, so
    // it is bound to a local in a scope around the loop.
    if let Stmt::For {
        span,
        clause: ForClause::In { iterable, .. },
        ..
    } = pool.stmt(stmt)
        && super::expr::range::needs_local(type_check, pool, *iterable)
    {
        let (span, iterable) = (*span, *iterable);
        let value_span = pool.expr_span(iterable);
        let value = super::expr::lower_expr(type_check, pool, hir_pool, iterable)?;
        let ty = hir_pool.expr(value).ty;
        let local = super::expr::temporary::synthetic_local(type_check, value_span, "range");
        let bindings = hir_pool.alloc_binding_list(&[HirBindingItem {
            symbol: local,
            ty,
            span: value_span,
        }]);
        let bind = hir_pool.alloc_stmt(HirStmt {
            kind: HirStmtKind::VarDecl {
                bindings,
                value,
                is_ghost: false,
            },
            span: value_span,
        });
        hir_pool.hoisted_values.insert(value_span, (local, ty));
        let looped = lower_stmt_raw(type_check, pool, hir_pool, stmt);
        hir_pool.hoisted_values.remove(&value_span);
        let looped = hir_pool.alloc_stmt(looped?);
        let statements = hir_pool.alloc_stmt_list(&[bind, looped]);
        let block = hir_pool.alloc_block(HirBlock { statements, span });
        return Ok(hir_pool.alloc_stmt(HirStmt {
            kind: HirStmtKind::Scope(block),
            span,
        }));
    }
    let hir = lower_stmt_raw(type_check, pool, hir_pool, stmt)?;
    Ok(hir_pool.alloc_stmt(hir))
}

pub(crate) fn lower_condition(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    cond: &Condition,
) -> Result<HirCondition, Diagnostic> {
    match cond {
        Condition::Expr { expr, .. } => {
            let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
            Ok(HirCondition::Expr(eid))
        }
        Condition::Is { expr, pattern, .. } => {
            let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
            let pat_id = super::pattern::lower_pattern_to_id(type_check, pool, hir_pool, *pattern)?;
            Ok(HirCondition::Is {
                expr: eid,
                pattern: pat_id,
            })
        }
        Condition::And { conditions, .. } => {
            let mut lowered = Vec::with_capacity(conditions.len());
            for condition in conditions {
                lowered.push(lower_condition(type_check, pool, hir_pool, condition)?);
            }
            Ok(HirCondition::And(lowered.into_boxed_slice()))
        }
    }
}

pub(crate) fn lower_for_clause(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    clause: &ForClause,
) -> Result<HirForClause, Diagnostic> {
    match clause {
        ForClause::In {
            span,
            bindings,
            iterable,
        } => {
            let mut hir_bindings = Vec::new();
            let error_id = arandu_middle::types::TypeInterner::preinterned_error_id();
            for b in bindings {
                let symbol = require_def_symbol(&type_check.resolved, b.span)?;
                let ty = type_check
                    .type_info
                    .decl_type_id(symbol)
                    .unwrap_or(error_id);
                hir_bindings.push(HirForBinding {
                    symbol,
                    ty,
                    span: b.span,
                });
            }
            let bindings_range = hir_pool.alloc_for_binding_list(&hir_bindings);
            let eid = match super::expr::range::bounds(type_check, pool, hir_pool, *iterable)? {
                Some(bounds) => bounds,
                None => super::expr::lower_expr(type_check, pool, hir_pool, *iterable)?,
            };
            Ok(HirForClause::In {
                span: *span,
                bindings: bindings_range,
                iterable: eid,
            })
        }
        ForClause::CStyle {
            span,
            init,
            condition,
            step,
        } => {
            let init = init
                .as_ref()
                .map(|s| lower_simple_stmt(type_check, pool, hir_pool, s))
                .transpose()?;
            let condition = condition
                .as_ref()
                .map(|e| super::expr::lower_expr(type_check, pool, hir_pool, *e))
                .transpose()?;
            let step = step
                .as_ref()
                .map(|s| lower_simple_stmt(type_check, pool, hir_pool, s))
                .transpose()?;
            Ok(HirForClause::CStyle {
                span: *span,
                init,
                condition,
                step,
            })
        }
    }
}

pub(crate) fn lower_simple_stmt(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    stmt: &SimpleStmt,
) -> Result<HirSimpleStmt, Diagnostic> {
    match stmt {
        SimpleStmt::VarDecl {
            bindings, value, ..
        } => {
            let mut hir_bindings = Vec::new();
            let error_id = arandu_middle::types::TypeInterner::preinterned_error_id();
            for b in bindings {
                let symbol = require_def_symbol(&type_check.resolved, b.span)?;
                let ty = type_check
                    .type_info
                    .decl_type_id(symbol)
                    .unwrap_or(error_id);
                hir_bindings.push(HirBindingItem {
                    symbol,
                    ty,
                    span: b.span,
                });
            }
            let bindings_range = hir_pool.alloc_binding_list(&hir_bindings);
            let vid = super::expr::lower_expr(type_check, pool, hir_pool, *value)?;
            Ok(HirSimpleStmt::VarDecl {
                bindings: bindings_range,
                value: vid,
            })
        }
        SimpleStmt::Set {
            places, op, value, ..
        } => {
            let hir_places: Result<Vec<_>, Diagnostic> = places
                .iter()
                .map(|p| super::place::lower_place(type_check, pool, hir_pool, p))
                .collect();
            let vid = super::expr::lower_expr(type_check, pool, hir_pool, *value)?;
            let places_range = hir_pool.alloc_place_list(&hir_places?);
            Ok(HirSimpleStmt::Set {
                places: places_range,
                op: super::ops::lower_set_op(op.clone()),
                value: vid,
            })
        }
        SimpleStmt::Expr { expr, .. } => {
            let eid = super::expr::lower_expr(type_check, pool, hir_pool, *expr)?;
            Ok(HirSimpleStmt::Expr(eid))
        }
    }
}

fn find_first_trait_index_suffix(
    type_check: &mut TypeCheckResult,
    place: &crate::hir::HirPlace,
) -> Option<(usize, arandu_middle::types::TypeId)> {
    use crate::hir::HirPlaceSuffix;
    let error_id = arandu_middle::types::TypeInterner::preinterned_error_id();
    let mut cur_ty = type_check
        .type_info
        .decl_type_id(place.root_symbol)
        .unwrap_or(error_id);
    for (idx, suffix) in place.suffixes.iter().enumerate() {
        if matches!(suffix, HirPlaceSuffix::Index { .. })
            && super::expr::access::resolve_trait_index_sig(type_check, cur_ty, true).is_some()
        {
            return Some((idx, cur_ty));
        }
        cur_ty = match suffix {
            HirPlaceSuffix::Field { ty, .. }
            | HirPlaceSuffix::Index { ty, .. }
            | HirPlaceSuffix::Deref { ty, .. } => *ty,
        };
    }
    None
}

fn has_trait_index_suffix(type_check: &mut TypeCheckResult, place: &crate::hir::HirPlace) -> bool {
    find_first_trait_index_suffix(type_check, place).is_some()
}

fn build_place_prefix_expr(
    hir_pool: &mut crate::hir::HirPool,
    root_symbol: crate::SymbolId,
    root_ty: arandu_middle::types::TypeId,
    suffixes: &[crate::hir::HirPlaceSuffix],
    root_span: Span,
) -> crate::hir::HirExprId {
    use crate::hir::{HirExpr, HirExprKind, HirPlaceSuffix};
    let mut expr = hir_pool.alloc_expr(HirExpr {
        kind: HirExprKind::Path {
            symbol: root_symbol,
        },
        ty: root_ty,
        span: root_span,
    });
    for suffix in suffixes {
        expr = match suffix {
            HirPlaceSuffix::Field { span, name, ty, .. } => hir_pool.alloc_expr(HirExpr {
                kind: HirExprKind::Field {
                    base: expr,
                    field: name.clone(),
                },
                ty: *ty,
                span: *span,
            }),
            HirPlaceSuffix::Deref { span, ty } => hir_pool.alloc_expr(HirExpr {
                kind: HirExprKind::Unary {
                    op: arandu_middle::ops::UnaryOp::Deref,
                    expr,
                },
                ty: *ty,
                span: *span,
            }),
            HirPlaceSuffix::Index {
                span,
                expr: idx_expr,
                ty,
            } => hir_pool.alloc_expr(HirExpr {
                kind: HirExprKind::Index {
                    base: expr,
                    index: *idx_expr,
                },
                ty: *ty,
                span: *span,
            }),
        };
    }
    expr
}

fn desugar_trait_index_set(
    type_check: &mut TypeCheckResult,
    hir_pool: &mut crate::hir::HirPool,
    place: crate::hir::HirPlace,
    set_op: arandu_middle::ops::SetOp,
    value: crate::hir::HirExprId,
    stmt_span: Span,
) -> Result<HirStmtKind, Diagnostic> {
    use crate::hir::{HirPlace, HirPlaceSuffix};
    let Some((k, base_ty)) = find_first_trait_index_suffix(type_check, &place) else {
        let places_range = hir_pool.alloc_place_list(&[place]);
        return Ok(HirStmtKind::Set {
            places: places_range,
            op: set_op,
            value,
        });
    };
    let HirPlaceSuffix::Index {
        span: idx_span,
        expr: idx_eid,
        ..
    } = place.suffixes[k]
    else {
        unreachable!();
    };
    let (fn_ty, ret_ref_ty, out_ty) = super::expr::access::resolve_trait_index_sig(
        type_check, base_ty, true,
    )
    .ok_or_else(|| {
        Diagnostic::ice(
            crate::DiagCode::ICEL001,
            "missing trait indexMut signature during assignment lowering",
            idx_span,
        )
    })?;
    let error_id = arandu_middle::types::TypeInterner::preinterned_error_id();
    let root_ty = type_check
        .type_info
        .decl_type_id(place.root_symbol)
        .unwrap_or(error_id);
    let prefix_suffixes = &place.suffixes[..k];
    let base_callee = build_place_prefix_expr(
        hir_pool,
        place.root_symbol,
        root_ty,
        prefix_suffixes,
        place.span,
    );
    let base_arg = build_place_prefix_expr(
        hir_pool,
        place.root_symbol,
        root_ty,
        prefix_suffixes,
        place.span,
    );
    let call_expr = super::expr::access::make_trait_index_call_from_hir(
        hir_pool,
        super::expr::access::TraitIndexCallArgs {
            base_for_callee: base_callee,
            base_for_arg: base_arg,
            index_hir: idx_eid,
            fn_ty,
            ret_ref_ty,
            mutable: true,
            span: idx_span,
        },
    );
    let call_id = hir_pool.alloc_expr(call_expr);
    let temp_sym = super::expr::temporary::synthetic_local(type_check, idx_span, "idx_mut");
    type_check
        .type_info_mut()
        .decl_types
        .insert(temp_sym, ret_ref_ty);
    let bindings = hir_pool.alloc_binding_list(&[HirBindingItem {
        symbol: temp_sym,
        ty: ret_ref_ty,
        span: idx_span,
    }]);
    let var_decl_stmt = hir_pool.alloc_stmt(HirStmt {
        kind: HirStmtKind::VarDecl {
            bindings,
            value: call_id,
            is_ghost: false,
        },
        span: idx_span,
    });
    let mut new_suffixes = Vec::with_capacity(place.suffixes.len() - k);
    new_suffixes.push(HirPlaceSuffix::Deref {
        span: idx_span,
        ty: out_ty,
    });
    new_suffixes.extend(place.suffixes[k + 1..].iter().cloned());
    let remaining_place = HirPlace {
        root_symbol: temp_sym,
        suffixes: new_suffixes.into(),
        ty: place.ty,
        span: place.span,
    };
    let tail_kind = desugar_trait_index_set(
        type_check,
        hir_pool,
        remaining_place,
        set_op,
        value,
        stmt_span,
    )?;
    let tail_stmt = hir_pool.alloc_stmt(HirStmt {
        kind: tail_kind,
        span: stmt_span,
    });
    let stmts = hir_pool.alloc_stmt_list(&[var_decl_stmt, tail_stmt]);
    let block = hir_pool.alloc_block(HirBlock {
        statements: stmts,
        span: stmt_span,
    });
    Ok(HirStmtKind::Scope(block))
}
