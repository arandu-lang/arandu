use arandu_parser::Stmt;
use arandu_parser::ast_pool::AstPool;

use super::super::super::TypeChecker;
use super::super::super::constraints::ConstraintOrigin;
use super::super::super::types::{ArType, Primitive};
use super::super::block::check_void_block;
use super::super::condition::check_condition;

pub(super) fn check_if_stmt(
    checker: &mut TypeChecker<'_>,
    pool: &AstPool,
    condition: &arandu_parser::Condition,
    then_block: &arandu_parser::Block,
    else_block: Option<&arandu_parser::Block>,
) {
    check_condition(checker, condition);
    check_void_block(checker, pool, then_block);
    if let Some(eb) = else_block {
        check_void_block(checker, pool, eb);
    }
}

pub(super) fn check_while_stmt(
    checker: &mut TypeChecker<'_>,
    pool: &AstPool,
    condition: &arandu_parser::Condition,
    body: &arandu_parser::Block,
    label: Option<smol_str::SmolStr>,
) {
    check_condition(checker, condition);
    checker.ctx.enter_loop_with_label(label);
    check_void_block(checker, pool, body);
    checker.ctx.exit_loop();
}

pub(super) fn check_for_stmt(
    checker: &mut TypeChecker<'_>,
    pool: &AstPool,
    clause: &arandu_parser::ForClause,
    body: &arandu_parser::Block,
    label: Option<smol_str::SmolStr>,
) {
    match clause {
        arandu_parser::ForClause::In {
            span: _,
            bindings,
            iterable,
        } => {
            let iterable_ty_id = super::super::super::synth::synth_expr(checker, *iterable);
            let iterable_ty = checker.resolve(iterable_ty_id);
            let range = crate::type_checker::synth::expr_range::range_parts(checker, &iterable_ty);
            let peeled_iterable = match &iterable_ty {
                ArType::Ref(inner) | ArType::RefMut(inner) => checker.resolve(*inner),
                _ => iterable_ty.clone(),
            };
            let is_container = range.is_none();
            let raw_elem_ty = match &peeled_iterable {
                _ if range.is_some() => checker.resolve(range.map_or(iterable_ty_id, |r| r.0)),
                ArType::Array(_, inner)
                | ArType::ConstArray(_, inner)
                | ArType::Slice(inner)
                | ArType::MutSlice(inner)
                | ArType::Range(inner) => checker.type_info.type_interner.resolve(*inner),
                ArType::Named(sym, args) if checker.symbols.builtins.vec == Some(*sym) => checker
                    .type_info
                    .type_interner
                    .type_args(*args)
                    .first()
                    .map(|id| checker.resolve(*id))
                    .unwrap_or(ArType::Error),
                ArType::Error => ArType::Error,
                _ => {
                    checker.diagnostics.push(crate::Diagnostic::error(
                        crate::DiagCode::T005OperatorNotApplicable,
                        format!(
                            "expected array, slice, Vec, or range, found '{}'",
                            iterable_ty.display(&checker.symbols, &checker.type_info.type_interner)
                        ),
                        checker.pool.expr_span(*iterable),
                    ));
                    ArType::Error
                }
            };
            let raw_elem_ty_id = checker.intern(raw_elem_ty);
            // Non-Copy elements in a container cannot be moved out on each iteration
            // without double-freeing the container; borrow each element as `ref T`.
            let elem_ty_id = if is_container
                && !checker.resolve(raw_elem_ty_id).is_error()
                && !checker.type_info.is_copy(raw_elem_ty_id)
            {
                checker.intern(ArType::Ref(raw_elem_ty_id))
            } else {
                raw_elem_ty_id
            };
            // `for x in xs` binds each element; `for i, x in xs` also binds
            // its position, a `usize` counted from zero (Go's `range`).
            if let Some(extra) = bindings.get(2) {
                checker.diagnostics.push(
                    crate::Diagnostic::error(
                        crate::DiagCode::T012WrongArgCount,
                        format!(
                            "a `for` loop binds an element, or a position and an element; found {} names",
                            bindings.len()
                        ),
                        extra.span,
                    )
                    .with_hint("write `for x in xs` or `for i, x in xs`"),
                );
            }
            let position_ty_id = checker.intern(ArType::Primitive(Primitive::USize));
            let types: &[arandu_middle::types::type_interner::TypeId] = if bindings.len() >= 2 {
                &[position_ty_id, elem_ty_id]
            } else {
                &[elem_ty_id]
            };
            let error_id = checker.intern(ArType::Error);
            for (index, binding) in bindings.iter().enumerate() {
                let binding_key = crate::NodeKey::from(binding.span);
                if let Some(symbol_id) = checker.resolved.definitions.get(&binding_key).copied() {
                    let ty = types.get(index).copied().unwrap_or(error_id);
                    checker.ctx.bind(symbol_id, ty);
                    checker.record_decl_type(symbol_id, ty);
                }
            }
        }
        arandu_parser::ForClause::CStyle {
            init,
            condition,
            step,
            ..
        } => {
            if let Some(init_stmt) = init {
                check_simple_stmt(checker, pool, init_stmt);
            }
            if let Some(cond_expr) = condition {
                let cond_ty_id = super::super::super::synth::synth_expr(checker, *cond_expr);
                let cond_ty = checker.resolve(cond_ty_id);
                if !cond_ty.is_error()
                    && !super::super::super::types::unify(
                        &cond_ty,
                        &ArType::Primitive(Primitive::Bool),
                        &checker.type_info.type_interner,
                    )
                {
                    checker.add_constraint(
                        ArType::Primitive(Primitive::Bool),
                        cond_ty,
                        ConstraintOrigin::Condition {
                            span: checker.pool.expr_span(*cond_expr),
                        },
                    );
                }
            }
            if let Some(step_stmt) = step {
                check_simple_stmt(checker, pool, step_stmt);
            }
        }
    }
    checker.ctx.enter_loop_with_label(label);
    check_void_block(checker, pool, body);
    checker.ctx.exit_loop();
}

fn check_simple_stmt(
    checker: &mut TypeChecker<'_>,
    pool: &AstPool,
    stmt: &arandu_parser::SimpleStmt,
) {
    match stmt {
        arandu_parser::SimpleStmt::VarDecl {
            span,
            bindings,
            value,
        } => {
            super::check_stmt(
                checker,
                pool,
                &Stmt::VarDecl {
                    span: *span,
                    bindings: bindings.clone(),
                    value: *value,
                },
            );
        }
        arandu_parser::SimpleStmt::Set {
            span,
            places,
            op,
            value,
        } => {
            super::check_stmt(
                checker,
                pool,
                &Stmt::Set {
                    span: *span,
                    places: places.clone(),
                    op: op.clone(),
                    value: *value,
                },
            );
        }
        arandu_parser::SimpleStmt::Expr { expr, span: _ } => {
            super::super::super::synth::synth_expr(checker, *expr);
        }
    }
}

pub(super) fn check_free_stmt(
    checker: &mut TypeChecker<'_>,
    span: arandu_base::Span,
    expr: arandu_parser::ast_pool::ExprId,
) {
    checker.current_observed_effects = checker
        .current_observed_effects
        .union(arandu_middle::EffectFlags::HEAP);
    if !checker.ctx.is_in_unsafe() {
        checker.diagnostics.push(
            crate::Diagnostic::error(
                crate::DiagCode::O014FreeRequiresUnsafe,
                "`free` requires an `unsafe` block",
                span,
            )
            .with_label(
                span,
                "`free` is unsafe and must be inside an `unsafe` block",
            ),
        );
    }
    let ty_id = super::super::super::synth::synth_expr(checker, expr);
    let ty = checker.resolve(ty_id);
    if !ty.is_error() && !matches!(ty, ArType::Ptr(_)) {
        let interner = &checker.type_info.type_interner;
        checker.diagnostics.push(
            crate::Diagnostic::error(
                crate::DiagCode::O011FreeRequiresPtr,
                format!(
                    "`free` requires a pointer type (`ptr[T]`), found '{}'",
                    ty.display(&checker.symbols, interner)
                ),
                span,
            )
            .with_label(
                checker.pool.expr_span(expr),
                format!(
                    "expression has type '{}'",
                    ty.display(&checker.symbols, interner)
                ),
            ),
        );
    }
}

pub(super) fn check_defer_stmt(
    checker: &mut TypeChecker<'_>,
    pool: &AstPool,
    body: &arandu_parser::DeferBody,
) {
    match body {
        arandu_parser::DeferBody::Block { block, .. } => {
            check_void_block(checker, pool, block);
        }
        arandu_parser::DeferBody::Expr { expr, .. } => {
            super::super::super::synth::synth_expr(checker, *expr);
        }
    }
}

pub(super) fn check_loop_control_stmt(
    checker: &mut TypeChecker<'_>,
    stmt: &Stmt,
    span: arandu_base::Span,
) {
    if !checker.ctx.is_in_loop() {
        let msg = match stmt {
            Stmt::Break { .. } => "`break` is only allowed inside a loop",
            Stmt::Continue { .. } => "`continue` is only allowed inside a loop",
            // Defensive invariant: only Break/Continue reach this path. A new
            // loop-control statement added upstream must surface as a reportable
            // ICE instead of panicking the compiler out of the host process.
            _ => {
                checker.diagnostics.push(crate::Diagnostic::ice(
                    crate::DiagCode::ICET001,
                    "loop-control checker reached an unexpected statement kind",
                    span,
                ));
                return;
            }
        };
        checker.diagnostics.push(crate::Diagnostic::error(
            crate::DiagCode::N011BreakContinueOutsideLoop,
            msg,
            span,
        ));
        return;
    }

    let target_label = match stmt {
        Stmt::Break { label, .. } | Stmt::Continue { label, .. } => label.as_deref(),
        _ => None,
    };
    if let Some(lbl) = target_label
        && !checker.ctx.has_loop_label(lbl)
    {
        checker.diagnostics.push(crate::Diagnostic::error(
            crate::DiagCode::N011BreakContinueOutsideLoop,
            format!("use of undeclared label '{lbl}'"),
            span,
        ));
    }
}
