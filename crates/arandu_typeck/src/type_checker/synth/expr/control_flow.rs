use arandu_lexer::Span;
use arandu_parser::ast_pool::{ExprId, ExprKind};

use super::synth_expr;
use crate::type_checker::TypeChecker;
use crate::type_checker::constraints::ConstraintOrigin;
use crate::type_checker::synth::check_pattern;
use crate::type_checker::types::{self, ArType, Primitive};

#[allow(dead_code)]
#[cold]
#[inline(never)]
pub(super) fn report_unsupported(
    checker: &mut TypeChecker<'_>,
    span: Span,
    feature: &str,
    roadmap: &str,
) {
    checker.diagnostics.push(
        crate::Diagnostic::error(
            crate::DiagCode::U001FeatureNotSupported,
            format!("{feature} is not supported yet ({roadmap})"),
            span,
        )
        .with_hint("see docs/arandu-compiler-roadmap-v0.1.md for the planned milestone"),
    );
}

use arandu_middle::types::type_interner::TypeId;

#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(checker, _expr))]
pub(super) fn synth_control_flow_expr(
    checker: &mut TypeChecker<'_>,
    _expr: ExprId,
    kind: &ExprKind,
    span: Span,
    expected: Option<TypeId>,
) -> Option<TypeId> {
    match kind {
        ExprKind::Lambda { .. } => {
            // A callback argument was already typed (or rejected) against its bound.
            if let Some(recipe) = checker.type_info.closure_at(span) {
                if let Some(code) = &recipe.owning {
                    return Some(code.closure_ty);
                }
                if recipe.is_function() {
                    return checker.type_info.expr_type_id(_expr);
                }
                let struct_symbol = recipe.struct_symbol;
                return checker.decl_type_id(struct_symbol);
            }
            if let Some(checked) = checker.type_info.expr_type_id(_expr)
                && checker.resolve(checked).is_error()
            {
                return Some(checked);
            }
            if let Some(expected) = expected
                && matches!(checker.resolve(expected), ArType::Func(..))
            {
                return Some(super::call::check_lambda_value(checker, _expr, expected));
            }
            if let Some(expected) = expected
                && let Some(signature) = super::call::owning_closure_signature(checker, expected)
            {
                return Some(super::call::check_lambda_owning(
                    checker, _expr, expected, signature,
                ));
            }
            if expected.is_none()
                && let Some(ty) = super::call::check_lambda_inferred(checker, _expr)
            {
                return Some(ty);
            }
            checker.diagnostics.push(
                crate::Diagnostic::error(
                    crate::DiagCode::T001CannotInferType,
                    "cannot infer the type of this closure",
                    span,
                )
                .with_primary_label("a parameter has no type and nothing here expects one")
                .with_hint(
                    "annotate the parameters, as in `(x: int) => x * 2`, or pass the closure where a function type is expected",
                ),
            );
            Some(checker.intern(ArType::Error))
        }
        ExprKind::Alloc { expr: inner_expr } => {
            checker.current_observed_effects = checker
                .current_observed_effects
                .union(arandu_middle::EffectFlags::HEAP);
            if !checker.ctx.is_in_unsafe() {
                checker.diagnostics.push(
                    crate::Diagnostic::error(
                        crate::DiagCode::O012AllocRequiresUnsafe,
                        "`alloc` requires an `unsafe` block",
                        span,
                    )
                    .with_label(
                        span,
                        "`alloc` is unsafe and must be inside an `unsafe` block",
                    ),
                );
            }
            let inner_id = *inner_expr;
            let inner_ty_id = synth_expr(checker, inner_id);
            Some(checker.intern(ArType::Ptr(inner_ty_id)))
        }
        ExprKind::AsyncBlock { block } => {
            let block_id = *block;
            let expected_inner = expected.and_then(|exp| match checker.resolve(exp) {
                ArType::Coroutine(inner) => Some(inner),
                _ => None,
            });
            let block_ty = crate::type_checker::check::check_block_tail(
                checker,
                checker.pool,
                checker.pool.block(block_id),
                expected_inner,
            );
            let inner_id = checker.intern(block_ty);
            Some(checker.intern(ArType::Coroutine(inner_id)))
        }
        ExprKind::UnsafeBlock { block } => {
            checker.ctx.enter_unsafe();
            let block_id = *block;
            let is_void_context =
                expected.is_some_and(|exp| matches!(checker.resolve(exp), ArType::Void));
            let block_ty = crate::type_checker::check::check_block_tail(
                checker,
                checker.pool,
                checker.pool.block(block_id),
                if is_void_context { expected } else { None },
            );
            checker.ctx.exit_unsafe();
            Some(checker.intern(if is_void_context {
                ArType::Void
            } else {
                block_ty
            }))
        }
        ExprKind::If {
            condition,
            then_block,
            else_block,
        } => {
            let cond = condition.clone();
            let then_id = *then_block;
            let else_id = *else_block;
            let is_void_context =
                expected.is_some_and(|exp| matches!(checker.resolve(exp), ArType::Void));
            let branch_expected = if is_void_context { expected } else { None };
            crate::type_checker::check::check_condition(checker, &cond);
            let saved = checker.active_flow_facts.len();
            checker
                .active_flow_facts
                .extend(crate::type_checker::check::extract_condition_facts(
                    checker.pool,
                    &cond,
                    false,
                ));
            let then_ty = crate::type_checker::check::check_block_tail(
                checker,
                checker.pool,
                checker.pool.block(then_id),
                branch_expected,
            );
            checker.active_flow_facts.truncate(saved);
            checker
                .active_flow_facts
                .extend(crate::type_checker::check::extract_condition_facts(
                    checker.pool,
                    &cond,
                    true,
                ));
            let else_ty = crate::type_checker::check::check_block_tail(
                checker,
                checker.pool,
                checker.pool.block(else_id),
                branch_expected,
            );
            checker.active_flow_facts.truncate(saved);
            if is_void_context {
                return Some(checker.intern(ArType::Void));
            }
            let then_diverges = crate::type_checker::check::block_diverges(
                checker.pool,
                checker.pool.block(then_id),
            ) || matches!(then_ty, ArType::Never);
            let else_diverges = crate::type_checker::check::block_diverges(
                checker.pool,
                checker.pool.block(else_id),
            ) || matches!(else_ty, ArType::Never);
            if then_diverges && else_diverges {
                return Some(checker.intern(ArType::Never));
            }
            if then_diverges && !else_diverges {
                return Some(checker.intern(else_ty));
            }
            if else_diverges && !then_diverges {
                return Some(checker.intern(then_ty));
            }
            if !types::unify(&then_ty, &else_ty, &checker.type_info.type_interner) {
                checker.add_constraint(
                    then_ty.clone(),
                    else_ty,
                    ConstraintOrigin::IfBranches {
                        then_span: checker.pool.block(then_id).span,
                        else_span: checker.pool.block(else_id).span,
                    },
                );
            }
            Some(checker.intern(then_ty))
        }
        ExprKind::Match { value, arms } => {
            let value_id = *value;
            let arms_range = *arms;
            let value_ty_id = synth_expr(checker, value_id);
            let arm_ids = checker.pool.match_arm_list(arms_range).to_vec();

            let resolved_arms: Vec<arandu_parser::MatchArm> = arm_ids
                .iter()
                .map(|id| checker.pool.match_arm(*id).clone())
                .collect();
            crate::type_checker::synth::match_exhaust::check_match_exhaustiveness(
                checker,
                value_ty_id,
                &resolved_arms,
                span,
            );

            let is_void_context =
                expected.is_some_and(|exp| matches!(checker.resolve(exp), ArType::Void));
            let mut first_non_diverging: Option<(crate::type_checker::types::TypeId, Span)> = None;

            for (i, arm_id) in arm_ids.iter().copied().enumerate() {
                let arm = checker.pool.match_arm(arm_id);
                // Bind pattern names first so guards can reference them.
                check_pattern(checker, arm.pattern, value_ty_id);

                // Root cause fix (RC-GUARD): guards were never type-checked,
                // so HIR lower left them as `ArType::Error`.
                if let Some(guard_expr) = arm.guard {
                    let guard_ty_id = synth_expr(checker, guard_expr);
                    let guard_ty = checker.resolve(guard_ty_id);
                    let bool_ty = ArType::Primitive(Primitive::Bool);
                    if !guard_ty.is_error()
                        && !types::unify(&guard_ty, &bool_ty, &checker.type_info.type_interner)
                    {
                        let interner = &checker.type_info.type_interner;
                        checker.diagnostics.push(
                            crate::Diagnostic::error(
                                crate::DiagCode::T009ConditionNotBool,
                                format!(
                                    "match guard must be `bool`, found `{}`",
                                    guard_ty.display(&checker.symbols, interner)
                                ),
                                checker.pool.expr_span(guard_expr),
                            )
                            .with_label(
                                checker.pool.expr_span(guard_expr),
                                format!(
                                    "this has type `{}`",
                                    guard_ty.display(&checker.symbols, interner)
                                ),
                            ),
                        );
                    }
                }

                let arm_diverges_syntactically = match &arm.body {
                    arandu_parser::MatchArmBody::Expr {
                        expr: inner_expr, ..
                    } => crate::type_checker::check::expr_diverges(checker.pool, *inner_expr),
                    arandu_parser::MatchArmBody::Block { block, .. } => {
                        crate::type_checker::check::block_diverges(checker.pool, block)
                    }
                };
                let arm_expected = match &arm.body {
                    arandu_parser::MatchArmBody::Expr {
                        expr: inner_expr, ..
                    } if is_void_context
                        && !matches!(
                            checker.pool.expr(*inner_expr),
                            ExprKind::If { .. }
                                | ExprKind::Match { .. }
                                | ExprKind::UnsafeBlock { .. }
                        ) =>
                    {
                        None
                    }
                    _ => expected,
                };
                let arm_ty_id = match &arm.body {
                    arandu_parser::MatchArmBody::Expr {
                        expr: inner_expr, ..
                    } => super::super::synth_expr_expected(checker, *inner_expr, arm_expected),
                    arandu_parser::MatchArmBody::Block { block, .. } => {
                        let block_ty = crate::type_checker::check::check_block_tail(
                            checker,
                            checker.pool,
                            block,
                            if is_void_context { expected } else { None },
                        );
                        checker.intern(block_ty)
                    }
                };

                let arm_diverges = arm_diverges_syntactically
                    || matches!(checker.resolve(arm_ty_id), ArType::Never);
                if is_void_context || arm_diverges {
                    continue;
                }
                match first_non_diverging {
                    None => {
                        first_non_diverging = Some((arm_ty_id, arm.span));
                    }
                    Some((expected_arm_ty_id, first_arm_span))
                        if !checker.unify_ids(expected_arm_ty_id, arm_ty_id) =>
                    {
                        let expected_arm_ty = checker.resolve(expected_arm_ty_id);
                        let arm_ty = checker.resolve(arm_ty_id);
                        checker.add_constraint(
                            expected_arm_ty,
                            arm_ty,
                            ConstraintOrigin::MatchArms {
                                first_span: first_arm_span,
                                mismatch_span: arm.span,
                                arm_index: i,
                            },
                        );
                    }
                    Some(_) => {}
                }
            }
            if is_void_context {
                Some(checker.intern(ArType::Void))
            } else if let Some((ty_id, _)) = first_non_diverging {
                Some(ty_id)
            } else if !arm_ids.is_empty() {
                Some(checker.intern(ArType::Never))
            } else {
                Some(expected.unwrap_or_else(|| checker.intern(ArType::Void)))
            }
        }
        _ => None,
    }
}
