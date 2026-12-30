mod flow;
mod return_;
mod set;
mod var;

use arandu_parser::Stmt;
use arandu_parser::ast_pool::AstPool;

use super::super::TypeChecker;
use super::block::check_void_block;

pub(in crate::type_checker) use flow::extract_condition_facts;
use flow::{
    check_defer_stmt, check_for_stmt, check_free_stmt, check_if_stmt, check_loop_control_stmt,
    check_while_stmt,
};
use return_::check_return_stmt;
use set::check_set_stmt;
use var::check_var_decl_stmt;

/// Roteador principal de checagem de tipo de instruções.
#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(checker, pool, stmt))]
pub fn check_stmt(checker: &mut TypeChecker<'_>, pool: &AstPool, stmt: &Stmt) {
    match stmt {
        Stmt::VarDecl {
            span: _,
            is_ghost,
            bindings,
            value,
        } => {
            if *is_ghost {
                let prev = checker.in_ghost_context;
                checker.in_ghost_context = true;
                check_var_decl_stmt(checker, bindings, *value);
                checker.in_ghost_context = prev;
                for b in bindings {
                    if let Some(&sym) = checker
                        .resolved
                        .definitions
                        .get(&crate::NodeKey::from(b.span))
                    {
                        checker.type_info.ghost_symbols.insert(sym);
                    }
                }
            } else {
                check_var_decl_stmt(checker, bindings, *value);
            }
        }
        Stmt::Set {
            span: _,
            places,
            op,
            value,
        } => {
            check_set_stmt(checker, places, op.clone(), *value);
        }
        Stmt::Return { span, values } => {
            check_return_stmt(checker, *span, values);
        }
        Stmt::Expr { expr, .. } => {
            if matches!(
                pool.expr(*expr),
                arandu_parser::ast_pool::ExprKind::If { .. }
                    | arandu_parser::ast_pool::ExprKind::Match { .. }
            ) {
                let void_id = checker.intern(crate::type_checker::types::ArType::Void);
                super::super::synth::synth_expr_expected(checker, *expr, Some(void_id));
            } else {
                let ty_id = super::super::synth::synth_expr(checker, *expr);
                let ty = checker.resolve(ty_id);
                if checker.result_ok_err(&ty).is_some() {
                    checker.diagnostics.push(crate::Diagnostic::warning(
                        crate::DiagCode::W006UnhandledResult,
                        "Result value must be handled with `?` or `value, err = f()`",
                        pool.expr_span(*expr),
                    ));
                }
            }
        }
        Stmt::If {
            span,
            is_comptime,
            condition,
            then_block,
            else_block,
        } => {
            if *is_comptime {
                if let Some(&selected) = checker.resolved.comptime_branches.get(&(*span).into()) {
                    if selected {
                        check_void_block(checker, pool, then_block);
                    } else if let Some(block) = else_block {
                        check_void_block(checker, pool, block);
                    }
                }
            } else {
                check_if_stmt(checker, pool, condition, then_block, else_block.as_ref());
            }
        }
        Stmt::While {
            span: _,
            label,
            condition,
            contracts,
            body,
        } => {
            check_while_stmt(checker, pool, condition, contracts, body, label.clone());
        }
        Stmt::For {
            span,
            label,
            is_comptime,
            clause,
            contracts,
            body,
        } => {
            if *is_comptime
                && !checker
                    .resolved
                    .comptime_loops
                    .contains_key(&(*span).into())
            {
                return;
            }
            if checker
                .resolved
                .deferred_loop_bodies
                .contains(&(*span).into())
            {
                let empty = arandu_parser::Block {
                    span: body.span,
                    statements: arandu_parser::ast_pool::IndexRange::empty(),
                };
                check_for_stmt(checker, pool, clause, contracts, &empty, label.clone());
            } else {
                check_for_stmt(checker, pool, clause, contracts, body, label.clone());
            }
        }
        Stmt::Match { span: _, expr } => {
            let void_id = checker.intern(crate::type_checker::types::ArType::Void);
            super::super::synth::synth_expr_expected(checker, *expr, Some(void_id));
        }
        Stmt::Free { span, expr } => {
            check_free_stmt(checker, *span, *expr);
        }
        Stmt::Defer { span: _, body } | Stmt::ErrDefer { span: _, body } => {
            check_defer_stmt(checker, pool, body);
        }
        Stmt::Break { span, .. } | Stmt::Continue { span, .. } => {
            check_loop_control_stmt(checker, stmt, *span);
        }
        Stmt::Unsafe { span: _, block } => {
            checker.ctx.enter_unsafe();
            check_void_block(checker, pool, block);
            checker.ctx.exit_unsafe();
        }
        Stmt::Ghost { span: _, block } => {
            let prev = checker.in_ghost_context;
            checker.in_ghost_context = true;
            check_void_block(checker, pool, block);
            checker.in_ghost_context = prev;
        }
        Stmt::Error(_) => {}
    }
}
