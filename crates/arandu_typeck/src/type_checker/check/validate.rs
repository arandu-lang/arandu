use arandu_parser::ast_pool::{AstPool, ExprId, ExprKind, TypeExprId};
use arandu_parser::{
    Block, CatchHandler, Condition, DeferBody, ForClause, LambdaBody, MatchArmBody, Program,
    ResultType, SimpleStmt, Stmt, TopLevelDecl, TypeExpr,
};

use super::super::TypeChecker;
use super::super::types::ArType;
use arandu_lexer::Span;

const ANY_ERROR_MESSAGE: &str =
    "any is only allowed in variadic parameters, extern declarations, and compiler builtins";

pub(crate) fn contains_any(pool: &AstPool, ty: TypeExprId) -> Option<Span> {
    match pool.type_expr(ty) {
        TypeExpr::Const { .. } | TypeExpr::ConstExpression { .. } | TypeExpr::Never { .. } => None,
        TypeExpr::Primitive { span, name } => {
            if name == "any" {
                Some(*span)
            } else {
                None
            }
        }
        TypeExpr::Named { args, .. } => {
            for arg in pool.type_expr_list(*args) {
                if let Some(span) = contains_any(pool, *arg) {
                    return Some(span);
                }
            }
            None
        }
        TypeExpr::Nullable { inner, .. }
        | TypeExpr::Pointer { inner, .. }
        | TypeExpr::Ref { inner, .. }
        | TypeExpr::RefMut { inner, .. }
        | TypeExpr::Slice { inner, .. }
        | TypeExpr::MutSlice { inner, .. }
        | TypeExpr::Array { elem: inner, .. }
        | TypeExpr::Group { inner, .. }
        | TypeExpr::OwnFunc { func: inner, .. } => contains_any(pool, *inner),
        TypeExpr::Tuple { items, .. } => pool
            .type_expr_list(*items)
            .iter()
            .find_map(|item| contains_any(pool, *item)),
        TypeExpr::Func { params, result, .. } => {
            for param in pool.type_expr_list(*params) {
                if let Some(span) = contains_any(pool, *param) {
                    return Some(span);
                }
            }
            if let Some(res) = result {
                match res {
                    ResultType::Single { ty: res_ty, .. } => {
                        if let Some(span) = contains_any(pool, *res_ty) {
                            return Some(span);
                        }
                    }
                    ResultType::Multi { types, .. } => {
                        for res_ty in pool.type_expr_list(*types) {
                            if let Some(span) = contains_any(pool, *res_ty) {
                                return Some(span);
                            }
                        }
                    }
                }
            }
            None
        }
    }
}

#[cold]
#[inline(never)]
fn report_any_error(checker: &mut TypeChecker<'_>, span: Span) {
    checker.diagnostics.push(crate::Diagnostic::error(
        crate::DiagCode::T014InvalidVariadicType,
        ANY_ERROR_MESSAGE,
        span,
    ));
}

fn validate_type_no_any(checker: &mut TypeChecker<'_>, ty: TypeExprId) {
    validate_const_arguments(checker, ty);
    if let Some(span) = contains_any(checker.pool, ty) {
        report_any_error(checker, span);
    }
}

fn report_unstaged_argument(checker: &mut TypeChecker<'_>, span: Span) {
    if !checker
        .resolved
        .comptime_arguments
        .contains_key(&span.into())
        && !checker
            .diagnostics
            .iter()
            .any(|d| d.span == span && d.code == crate::DiagCode::T042UnsupportedComptime)
    {
        checker.diagnostics.push(
            crate::Diagnostic::error(
                crate::DiagCode::T042UnsupportedComptime,
                "this computed generic argument has not been evaluated in its staging context",
                span,
            )
            .with_primary_label("this argument has not been staged"),
        );
    }
}

pub(crate) fn validate_const_arguments(checker: &mut TypeChecker<'_>, ty: TypeExprId) {
    match checker.pool.type_expr(ty) {
        TypeExpr::ConstExpression { span, .. } => report_unstaged_argument(checker, *span),
        TypeExpr::Const { .. } | TypeExpr::Primitive { .. } | TypeExpr::Never { .. } => {}
        TypeExpr::Named { args, .. } => {
            for &arg in checker.pool.type_expr_list(*args) {
                validate_const_arguments(checker, arg);
            }
        }
        TypeExpr::Nullable { inner, .. }
        | TypeExpr::Pointer { inner, .. }
        | TypeExpr::Ref { inner, .. }
        | TypeExpr::RefMut { inner, .. }
        | TypeExpr::Slice { inner, .. }
        | TypeExpr::MutSlice { inner, .. }
        | TypeExpr::Group { inner, .. }
        | TypeExpr::OwnFunc { func: inner, .. } => validate_const_arguments(checker, *inner),
        TypeExpr::Array {
            size_expression,
            elem,
            ..
        } => {
            if let Some(expression) = size_expression {
                validate_const_arguments(checker, *expression);
            }
            validate_const_arguments(checker, *elem);
        }
        TypeExpr::Tuple { items, .. } => {
            for &item in checker.pool.type_expr_list(*items) {
                validate_const_arguments(checker, item);
            }
        }
        TypeExpr::Func { params, result, .. } => {
            for &param in checker.pool.type_expr_list(*params) {
                validate_const_arguments(checker, param);
            }
            match result {
                Some(ResultType::Single { ty, .. }) => validate_const_arguments(checker, *ty),
                Some(ResultType::Multi { types, .. }) => {
                    for &ty in checker.pool.type_expr_list(*types) {
                        validate_const_arguments(checker, ty);
                    }
                }
                None => {}
            }
        }
    }
}

pub(crate) fn validate_const_result(checker: &mut TypeChecker<'_>, result: &ResultType) {
    match result {
        ResultType::Single { ty, .. } => validate_const_arguments(checker, *ty),
        ResultType::Multi { types, .. } => {
            for &ty in checker.pool.type_expr_list(*types) {
                validate_const_arguments(checker, ty);
            }
        }
    }
}

fn validate_result_type_no_any(checker: &mut TypeChecker<'_>, result: &ResultType) {
    match result {
        ResultType::Single { ty, .. } => validate_type_no_any(checker, *ty),
        ResultType::Multi { types, .. } => {
            for ty in checker.pool.type_expr_list(*types) {
                validate_type_no_any(checker, *ty);
            }
        }
    }
}

fn validate_expr(checker: &mut TypeChecker<'_>, expr: ExprId) {
    // Expressions nest as deeply as a program writes them.
    arandu_base::ensure_sufficient_stack(|| validate_expr_here(checker, expr));
}

fn validate_expr_here(checker: &mut TypeChecker<'_>, expr: ExprId) {
    match checker.pool.expr(expr) {
        ExprKind::Layout { ty: Some(ty), .. } => validate_type_no_any(checker, *ty),
        ExprKind::Layout { ty: None, .. } => {}
        ExprKind::Generic { callee, args } => {
            validate_expr(checker, *callee);
            let arg_ids = checker.pool.type_expr_list(*args).to_vec();
            for arg_id in arg_ids {
                validate_type_no_any(checker, arg_id);
            }
        }
        ExprKind::Field { base, .. }
        | ExprKind::SafeField { base, .. }
        | ExprKind::Alloc { expr: base, .. }
        | ExprKind::Try { expr: base, .. }
        | ExprKind::Group { expr: base, .. }
        | ExprKind::Unary { expr: base, .. } => {
            validate_expr(checker, *base);
        }
        ExprKind::Cast { expr: base, ty, .. } => {
            validate_expr(checker, *base);
            validate_type_no_any(checker, *ty);
        }
        ExprKind::Index { base, index, .. }
        | ExprKind::SafeIndex { base, index, .. }
        | ExprKind::NullCoalesce {
            left: base,
            right: index,
            ..
        }
        | ExprKind::Binary {
            left: base,
            right: index,
            ..
        } => {
            validate_expr(checker, *base);
            validate_expr(checker, *index);
        }
        ExprKind::Call { callee, args, .. } => {
            validate_expr(checker, *callee);
            let arg_ids = checker.pool.expr_list(*args).to_vec();
            for arg_id in arg_ids {
                validate_expr(checker, arg_id);
            }
        }
        ExprKind::StructLiteral { ty, fields, .. } => {
            validate_type_no_any(checker, *ty);
            let field_ids = checker.pool.field_init_list(*fields).to_vec();
            for field_id in field_ids {
                validate_expr(checker, checker.pool.field_init(field_id).value);
            }
        }
        ExprKind::Array { items, .. } | ExprKind::Tuple { items } => {
            let item_ids = checker.pool.expr_list(*items).to_vec();
            for item_id in item_ids {
                validate_expr(checker, item_id);
            }
        }
        ExprKind::ArrayRepeat { value, count } => {
            validate_const_arguments(checker, *count);
            validate_expr(checker, *value);
        }
        ExprKind::Lambda { params, body, .. } => {
            let param_ids = checker.pool.lambda_param_list(*params).to_vec();
            for param_id in param_ids {
                let param = checker.pool.lambda_param(param_id);
                if let Some(ty) = &param.ty {
                    validate_type_no_any(checker, *ty);
                }
            }
            match body {
                LambdaBody::Expr {
                    expr: inner_expr, ..
                } => validate_expr(checker, *inner_expr),
                LambdaBody::Block { block, .. } => validate_block(checker, checker.pool, block),
            }
        }
        ExprKind::AsyncBlock { block, .. } | ExprKind::UnsafeBlock { block, .. } => {
            validate_block(checker, checker.pool, checker.pool.block(*block));
        }
        ExprKind::Comptime { body } => match body {
            arandu_parser::ast_pool::ComptimeBody::Expression(expr) => {
                validate_expr(checker, *expr)
            }
            arandu_parser::ast_pool::ComptimeBody::Block(block) => {
                validate_block(checker, checker.pool, checker.pool.block(*block))
            }
        },
        ExprKind::If {
            condition,
            then_block,
            else_block,
            ..
        } => {
            validate_condition(checker, condition);
            validate_block(checker, checker.pool, checker.pool.block(*then_block));
            validate_block(checker, checker.pool, checker.pool.block(*else_block));
        }
        ExprKind::Match { value, arms, .. } => {
            validate_expr(checker, *value);
            let arm_ids = checker.pool.match_arm_list(*arms).to_vec();
            for arm_id in arm_ids {
                let arm = checker.pool.match_arm(arm_id);
                if let Some(guard) = &arm.guard {
                    validate_expr(checker, *guard);
                }
                match &arm.body {
                    MatchArmBody::Expr {
                        expr: inner_expr, ..
                    } => validate_expr(checker, *inner_expr),
                    MatchArmBody::Block { block, .. } => {
                        validate_block(checker, checker.pool, block)
                    }
                }
            }
        }
        ExprKind::Catch {
            expr: base,
            handler,
            ..
        } => {
            validate_expr(checker, *base);
            match checker.pool.catch_handler(*handler) {
                CatchHandler::Expr {
                    expr: inner_expr, ..
                } => validate_expr(checker, *inner_expr),
                CatchHandler::Block { block, .. } => validate_block(checker, checker.pool, block),
            }
        }
        ExprKind::InterpolatedString { parts, .. } => {
            let part_ids = checker.pool.string_part_list(*parts).to_vec();
            for part_id in part_ids {
                if let arandu_parser::StringPart::Expr {
                    expr: inner_expr, ..
                } = checker.pool.string_part(part_id)
                {
                    validate_expr(checker, *inner_expr);
                }
            }
        }
        _ => {}
    }
}

fn validate_condition(checker: &mut TypeChecker<'_>, cond: &Condition) {
    match cond {
        Condition::Expr { expr, .. } => validate_expr(checker, *expr),
        Condition::Is { expr, .. } => validate_expr(checker, *expr),
        Condition::And { conditions, .. } => {
            for condition in conditions {
                validate_condition(checker, condition);
            }
        }
    }
}

fn validate_simple_stmt(checker: &mut TypeChecker<'_>, stmt: &SimpleStmt) {
    match stmt {
        SimpleStmt::VarDecl {
            bindings, value, ..
        } => {
            for binding in bindings {
                if let Some(ty) = &binding.ty {
                    validate_type_no_any(checker, *ty);
                }
            }
            validate_expr(checker, *value);
        }
        SimpleStmt::Set { value, .. } => {
            validate_expr(checker, *value);
        }
        SimpleStmt::Expr { expr, .. } => {
            validate_expr(checker, *expr);
        }
    }
}

fn validate_block(checker: &mut TypeChecker<'_>, pool: &AstPool, block: &Block) {
    for &stmt in pool.stmt_list(block.statements) {
        let stmt = pool.stmt(stmt);
        match stmt {
            Stmt::VarDecl {
                bindings, value, ..
            } => {
                for binding in bindings {
                    if let Some(ty) = &binding.ty {
                        validate_type_no_any(checker, *ty);
                    }
                }
                validate_expr(checker, *value);
            }
            Stmt::Set { value, .. } => {
                validate_expr(checker, *value);
            }
            Stmt::Return { values, .. } => {
                for val in values {
                    validate_expr(checker, *val);
                }
            }
            Stmt::Free { expr, .. } => {
                validate_expr(checker, *expr);
            }
            Stmt::Expr { expr, .. } => {
                validate_expr(checker, *expr);
            }
            Stmt::If {
                span,
                is_comptime,
                condition,
                then_block,
                else_block,
                ..
            } => {
                if *is_comptime {
                    if let Some(&selected) = checker.resolved.comptime_branches.get(&(*span).into())
                    {
                        if selected {
                            validate_block(checker, pool, then_block);
                        } else if let Some(block) = else_block {
                            validate_block(checker, pool, block);
                        }
                    }
                    continue;
                }
                validate_condition(checker, condition);
                validate_block(checker, pool, then_block);
                if let Some(block) = else_block {
                    validate_block(checker, pool, block);
                }
            }
            Stmt::For {
                span,
                clause,
                contracts,
                body,
                ..
            } => {
                match clause {
                    ForClause::In { iterable, .. } => {
                        validate_expr(checker, *iterable);
                    }
                    ForClause::CStyle {
                        init,
                        condition,
                        step,
                        ..
                    } => {
                        if let Some(init_stmt) = init {
                            validate_simple_stmt(checker, init_stmt);
                        }
                        if let Some(cond_expr) = condition {
                            validate_expr(checker, *cond_expr);
                        }
                        if let Some(step_stmt) = step {
                            validate_simple_stmt(checker, step_stmt);
                        }
                    }
                }
                for contract in contracts {
                    validate_expr(checker, contract.expr);
                }
                if !checker
                    .resolved
                    .deferred_loop_bodies
                    .contains(&(*span).into())
                {
                    validate_block(checker, pool, body);
                }
            }
            Stmt::While {
                condition,
                contracts,
                body,
                ..
            } => {
                validate_condition(checker, condition);
                for contract in contracts {
                    validate_expr(checker, contract.expr);
                }
                validate_block(checker, pool, body);
            }
            Stmt::Match { expr, .. } => {
                validate_expr(checker, *expr);
            }
            Stmt::Defer { body, .. } | Stmt::ErrDefer { body, .. } => match body {
                DeferBody::Expr { expr, .. } => validate_expr(checker, *expr),
                DeferBody::Block { block, .. } => validate_block(checker, pool, block),
            },
            Stmt::Unsafe { block, .. } | Stmt::Ghost { block, .. } => {
                validate_block(checker, pool, block);
            }
            _ => {}
        }
    }
}

pub(crate) fn validate_top_level_any(checker: &mut TypeChecker<'_>, decl: &TopLevelDecl) {
    match decl {
        TopLevelDecl::Struct(struct_decl) => {
            for field in &struct_decl.fields {
                validate_type_no_any(checker, field.ty);
            }
        }
        TopLevelDecl::Enum(enum_decl) => {
            for variant in &enum_decl.variants {
                if let Some(payload) = &variant.payload {
                    match payload {
                        arandu_parser::EnumPayload::Tuple { types, .. } => {
                            for ty in checker.pool.type_expr_list(*types) {
                                validate_type_no_any(checker, *ty);
                            }
                        }
                        arandu_parser::EnumPayload::Struct { fields, .. } => {
                            for field in fields {
                                validate_type_no_any(checker, field.ty);
                            }
                        }
                    }
                }
            }
        }
        TopLevelDecl::TypeAlias(alias_decl) => {
            validate_type_no_any(checker, alias_decl.ty);
            if let Some(range) = &alias_decl.range {
                validate_expr(checker, range.low);
                validate_expr(checker, range.high);
            }
        }
        TopLevelDecl::Func(func_decl) => {
            for param in &func_decl.params {
                if !param.is_variadic {
                    validate_type_no_any(checker, param.ty);
                }
            }
            if let Some(result) = &func_decl.result {
                validate_result_type_no_any(checker, result);
            }
            for contract in &func_decl.contracts {
                validate_expr(checker, contract.expr);
            }
            validate_block(checker, checker.pool, &func_decl.body);
        }
        TopLevelDecl::Extern(extern_decl) => {
            for member in &extern_decl.members {
                for contract in &member.contracts {
                    validate_expr(checker, contract.expr);
                }
            }
        }
        TopLevelDecl::Interface(iface_decl) => {
            for member in &iface_decl.members {
                for contract in &member.contracts {
                    validate_expr(checker, contract.expr);
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn validate_type_constraints_in_program(
    checker: &mut TypeChecker<'_>,
    program: &Program,
) {
    program.for_each_decl_recursive(|_decl_id, decl| {
        validate_decl_type_constraints(checker, decl);
    });
    validate_const_cycles(checker, program);
}

fn validate_const_cycles(checker: &mut TypeChecker<'_>, program: &Program) {
    use std::collections::{BTreeMap, BTreeSet};

    let mut consts: Vec<(crate::SymbolId, Span, ExprId)> = Vec::new();
    program.for_each_decl_recursive(|_decl_id, decl| {
        if let TopLevelDecl::Const(d) = decl
            && !d.is_static_mut
            && let Some(&sym) = checker
                .resolved
                .definitions
                .get(&crate::NodeKey::from(d.span))
        {
            consts.push((sym, d.span, d.value));
        }
    });
    if consts.is_empty() {
        return;
    }
    consts.sort_by_key(|(sym, span, _)| (span.start, span.end, sym.file_id, sym.local_id.0));

    let const_map: BTreeMap<crate::SymbolId, Span> =
        consts.iter().map(|&(sym, span, _)| (sym, span)).collect();
    let mut deps: BTreeMap<crate::SymbolId, Vec<(crate::SymbolId, Span)>> = BTreeMap::new();
    for &(sym, _span, value_expr) in &consts {
        let mut refs: Vec<(crate::SymbolId, Span)> = Vec::new();
        collect_expr_const_refs(
            checker.pool,
            &checker.resolved,
            value_expr,
            &const_map,
            &mut refs,
        );
        refs.sort_by_key(|(s, sp)| (sp.start, sp.end, s.file_id, s.local_id.0));
        refs.dedup_by_key(|(s, _)| *s);
        deps.insert(sym, refs);
    }

    struct CycleState<'a> {
        visiting: Vec<(crate::SymbolId, Span)>,
        visited: BTreeSet<crate::SymbolId>,
        reported: BTreeSet<crate::SymbolId>,
        diagnostics: &'a mut Vec<crate::Diagnostic>,
    }

    fn dfs(
        sym: crate::SymbolId,
        decl_span: Span,
        const_map: &BTreeMap<crate::SymbolId, Span>,
        deps: &BTreeMap<crate::SymbolId, Vec<(crate::SymbolId, Span)>>,
        state: &mut CycleState<'_>,
    ) {
        if state.visited.contains(&sym) {
            return;
        }
        state.visiting.push((sym, decl_span));
        if let Some(edges) = deps.get(&sym) {
            for &(target, ref_span) in edges {
                if let Some(pos) = state.visiting.iter().position(|(s, _)| *s == target) {
                    if state.reported.insert(sym) {
                        let mut diag = crate::Diagnostic::error(
                            crate::DiagCode::T044ComptimeEvaluationFailed,
                            "cyclic compile-time declaration dependency",
                            ref_span,
                        )
                        .with_primary_label("this declaration is already in the dependency path");
                        for &(_cyc_sym, cyc_span) in &state.visiting[pos..] {
                            diag = diag
                                .with_label(cyc_span, "required by this compile-time declaration");
                        }
                        state.diagnostics.push(diag);
                    }
                } else if let Some(&target_span) = const_map.get(&target) {
                    dfs(target, target_span, const_map, deps, state);
                }
            }
        }
        state.visiting.pop();
        state.visited.insert(sym);
    }

    let mut state = CycleState {
        visiting: Vec::new(),
        visited: BTreeSet::new(),
        reported: BTreeSet::new(),
        diagnostics: &mut checker.diagnostics,
    };

    for &(sym, span, _) in &consts {
        if !state.visited.contains(&sym) {
            dfs(sym, span, &const_map, &deps, &mut state);
        }
    }
}

pub(crate) fn visit_expr_tree(
    pool: &AstPool,
    expr_id: ExprId,
    on_expr: &mut impl FnMut(ExprId, &ExprKind),
) {
    let kind = pool.expr(expr_id);
    on_expr(expr_id, kind);
    match kind {
        ExprKind::Layout { .. }
        | ExprKind::Path { .. }
        | ExprKind::TypePath { .. }
        | ExprKind::Error
        | ExprKind::Int { .. }
        | ExprKind::Float { .. }
        | ExprKind::Bool { .. }
        | ExprKind::Char { .. }
        | ExprKind::Byte { .. }
        | ExprKind::ByteString { .. }
        | ExprKind::CString { .. }
        | ExprKind::Nil => {}
        ExprKind::VariantSugar { args, .. } => {
            for &arg in pool.expr_list(*args) {
                visit_expr_tree(pool, arg, on_expr);
            }
        }
        ExprKind::Generic { callee, .. } => {
            visit_expr_tree(pool, *callee, on_expr);
        }
        ExprKind::Field { base, .. }
        | ExprKind::SafeField { base, .. }
        | ExprKind::Try { expr: base }
        | ExprKind::Alloc { expr: base }
        | ExprKind::Cast { expr: base, .. }
        | ExprKind::Group { expr: base }
        | ExprKind::Unary { expr: base, .. }
        | ExprKind::ArrayRepeat { value: base, .. } => {
            visit_expr_tree(pool, *base, on_expr);
        }
        ExprKind::Index { base, index }
        | ExprKind::SafeIndex { base, index }
        | ExprKind::Binary {
            left: base,
            right: index,
            ..
        }
        | ExprKind::NullCoalesce {
            left: base,
            right: index,
        } => {
            visit_expr_tree(pool, *base, on_expr);
            visit_expr_tree(pool, *index, on_expr);
        }
        ExprKind::Call { callee, args } => {
            visit_expr_tree(pool, *callee, on_expr);
            for &arg in pool.expr_list(*args) {
                visit_expr_tree(pool, arg, on_expr);
            }
        }
        ExprKind::StructLiteral { fields, .. } => {
            for &fid in pool.field_init_list(*fields) {
                visit_expr_tree(pool, pool.field_init(fid).value, on_expr);
            }
        }
        ExprKind::Tuple { items } | ExprKind::Array { items } => {
            for &item in pool.expr_list(*items) {
                visit_expr_tree(pool, item, on_expr);
            }
        }
        ExprKind::Lambda { body, .. } => match body {
            LambdaBody::Expr { expr, .. } => visit_expr_tree(pool, *expr, on_expr),
            LambdaBody::Block { block, .. } => visit_block_exprs(pool, block, on_expr),
        },
        ExprKind::AsyncBlock { block } | ExprKind::UnsafeBlock { block } => {
            visit_block_exprs(pool, pool.block(*block), on_expr);
        }
        ExprKind::Comptime { body } => match body {
            arandu_parser::ast_pool::ComptimeBody::Expression(expr) => {
                visit_expr_tree(pool, *expr, on_expr);
            }
            arandu_parser::ast_pool::ComptimeBody::Block(block) => {
                visit_block_exprs(pool, pool.block(*block), on_expr);
            }
        },
        ExprKind::If {
            condition,
            then_block,
            else_block,
        } => {
            visit_condition_exprs(pool, condition, on_expr);
            visit_block_exprs(pool, pool.block(*then_block), on_expr);
            visit_block_exprs(pool, pool.block(*else_block), on_expr);
        }
        ExprKind::Match { value, arms } => {
            visit_expr_tree(pool, *value, on_expr);
            for &arm_id in pool.match_arm_list(*arms) {
                let arm = pool.match_arm(arm_id);
                if let Some(guard) = arm.guard {
                    visit_expr_tree(pool, guard, on_expr);
                }
                match &arm.body {
                    MatchArmBody::Expr { expr, .. } => visit_expr_tree(pool, *expr, on_expr),
                    MatchArmBody::Block { block, .. } => visit_block_exprs(pool, block, on_expr),
                }
            }
        }
        ExprKind::Catch { expr, handler } => {
            visit_expr_tree(pool, *expr, on_expr);
            match pool.catch_handler(*handler) {
                CatchHandler::Expr { expr, .. } => visit_expr_tree(pool, *expr, on_expr),
                CatchHandler::Block { block, .. } => visit_block_exprs(pool, block, on_expr),
            }
        }
        ExprKind::InterpolatedString { parts } => {
            for &part_id in pool.string_part_list(*parts) {
                if let arandu_parser::StringPart::Expr { expr, .. } = pool.string_part(part_id) {
                    visit_expr_tree(pool, *expr, on_expr);
                }
            }
        }
    }
}

fn visit_condition_exprs(
    pool: &AstPool,
    cond: &Condition,
    on_expr: &mut impl FnMut(ExprId, &ExprKind),
) {
    match cond {
        Condition::Expr { expr, .. } | Condition::Is { expr, .. } => {
            visit_expr_tree(pool, *expr, on_expr);
        }
        Condition::And { conditions, .. } => {
            for c in conditions {
                visit_condition_exprs(pool, c, on_expr);
            }
        }
    }
}

fn visit_simple_stmt_exprs(
    pool: &AstPool,
    stmt: &SimpleStmt,
    on_expr: &mut impl FnMut(ExprId, &ExprKind),
) {
    match stmt {
        SimpleStmt::VarDecl { value, .. } => visit_expr_tree(pool, *value, on_expr),
        SimpleStmt::Set { places, value, .. } => {
            for place in places {
                for suffix in &place.suffixes {
                    if let arandu_parser::PlaceSuffix::Index { expr, .. } = suffix {
                        visit_expr_tree(pool, *expr, on_expr);
                    }
                }
            }
            visit_expr_tree(pool, *value, on_expr);
        }
        SimpleStmt::Expr { expr, .. } => visit_expr_tree(pool, *expr, on_expr),
    }
}

fn visit_block_exprs(pool: &AstPool, block: &Block, on_expr: &mut impl FnMut(ExprId, &ExprKind)) {
    for &stmt_id in pool.stmt_list(block.statements) {
        match pool.stmt(stmt_id) {
            Stmt::VarDecl { value, .. } => visit_expr_tree(pool, *value, on_expr),
            Stmt::Set { places, value, .. } => {
                for place in places {
                    for suffix in &place.suffixes {
                        if let arandu_parser::PlaceSuffix::Index { expr, .. } = suffix {
                            visit_expr_tree(pool, *expr, on_expr);
                        }
                    }
                }
                visit_expr_tree(pool, *value, on_expr);
            }
            Stmt::Return { values, .. } => {
                for &v in values {
                    visit_expr_tree(pool, v, on_expr);
                }
            }
            Stmt::Free { expr, .. } | Stmt::Expr { expr, .. } | Stmt::Match { expr, .. } => {
                visit_expr_tree(pool, *expr, on_expr);
            }
            Stmt::If {
                condition,
                then_block,
                else_block,
                ..
            } => {
                visit_condition_exprs(pool, condition, on_expr);
                visit_block_exprs(pool, then_block, on_expr);
                if let Some(b) = else_block {
                    visit_block_exprs(pool, b, on_expr);
                }
            }
            Stmt::For { clause, body, .. } => {
                match clause {
                    ForClause::In { iterable, .. } => visit_expr_tree(pool, *iterable, on_expr),
                    ForClause::CStyle {
                        init,
                        condition,
                        step,
                        ..
                    } => {
                        if let Some(s) = init {
                            visit_simple_stmt_exprs(pool, s, on_expr);
                        }
                        if let Some(e) = condition {
                            visit_expr_tree(pool, *e, on_expr);
                        }
                        if let Some(s) = step {
                            visit_simple_stmt_exprs(pool, s, on_expr);
                        }
                    }
                }
                visit_block_exprs(pool, body, on_expr);
            }
            Stmt::While {
                condition, body, ..
            } => {
                visit_condition_exprs(pool, condition, on_expr);
                visit_block_exprs(pool, body, on_expr);
            }
            Stmt::Defer { body, .. } | Stmt::ErrDefer { body, .. } => match body {
                DeferBody::Expr { expr, .. } => visit_expr_tree(pool, *expr, on_expr),
                DeferBody::Block { block, .. } => visit_block_exprs(pool, block, on_expr),
            },
            Stmt::Unsafe { block, .. } | Stmt::Ghost { block, .. } => {
                visit_block_exprs(pool, block, on_expr)
            }
            Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::Error(_) => {}
        }
    }
}

fn collect_expr_const_refs(
    pool: &AstPool,
    resolved: &crate::type_checker::ResolvedNames,
    expr_id: ExprId,
    const_map: &std::collections::BTreeMap<crate::SymbolId, Span>,
    out: &mut Vec<(crate::SymbolId, Span)>,
) {
    visit_expr_tree(pool, expr_id, &mut |eid, kind| {
        if matches!(kind, ExprKind::Path { .. } | ExprKind::TypePath { .. }) {
            let span = pool.expr_span(eid);
            let sym = resolved
                .expr_symbol(eid)
                .or_else(|| resolved.value_refs.get(&span.into()).copied());
            if let Some(sym) = sym
                && const_map.contains_key(&sym)
            {
                out.push((sym, span));
            }
        }
    });
}

fn validate_decl_type_constraints(checker: &mut TypeChecker<'_>, decl: &TopLevelDecl) {
    let global = checker.symbols.global_scope();
    match decl {
        TopLevelDecl::Struct(d) => {
            let struct_key = crate::NodeKey::from(d.span);
            if let Some(struct_id) = checker.resolved.definitions.get(&struct_key).copied() {
                let mut visited = rustc_hash::FxHashSet::default();
                let mut has_infinite_cycle = false;
                if let Some(fields) = checker.type_info.struct_fields.get(&struct_id).cloned() {
                    for f in fields.iter() {
                        let field_ty = checker.resolve(f.ty);
                        if type_contains_named_without_indirection(
                            &field_ty,
                            struct_id,
                            &checker.type_info.type_interner,
                            &checker.type_info,
                            &mut visited,
                        ) {
                            has_infinite_cycle = true;
                            break;
                        }
                    }
                }
                if has_infinite_cycle {
                    checker.diagnostics.push(crate::Diagnostic::error(
                        crate::DiagCode::T029RecursiveStructInfiniteSize,
                        format!(
                            "struct '{}' has recursive/infinite size without indirection",
                            d.name
                        ),
                        d.span,
                    ));
                }
                if checker.type_info.struct_unions.contains(&struct_id)
                    && let Some(fields) = checker.type_info.struct_fields.get(&struct_id).cloned()
                {
                    for f in fields.iter() {
                        let mut union_visited = rustc_hash::FxHashSet::default();
                        if let Some(reason) = union_field_rejection_reason(
                            f.ty,
                            &checker.type_info,
                            &checker.symbols,
                            &mut union_visited,
                        ) {
                            let field_span = d
                                .fields
                                .iter()
                                .find(|sf| sf.name == f.name.as_str())
                                .map_or(d.span, |sf| sf.span);
                            checker.diagnostics.push(
                                crate::Diagnostic::error(
                                    crate::DiagCode::T103InvalidUnionField,
                                    format!(
                                        "invalid union field '{}' in union '{}': {reason}",
                                        f.name, d.name
                                    ),
                                    field_span,
                                )
                                .with_primary_label(reason)
                                .with_hint(
                                    "use an `enum` for types requiring drop, `@NoCopy`, or exclusive borrows, or store a `Copy`/POD type or raw pointer instead",
                                ),
                            );
                        }
                    }
                }
            }
            for field in &d.fields {
                validate_type_expr_constraints(checker, field.ty, global);
            }
        }
        TopLevelDecl::Enum(d) => {
            let enum_key = crate::NodeKey::from(d.span);
            if let Some(enum_id) = checker.resolved.definitions.get(&enum_key).copied() {
                let mut visited = rustc_hash::FxHashSet::default();
                let mut has_infinite_cycle = false;
                for variant in &d.variants {
                    let var_key = crate::NodeKey::from(variant.span);
                    let Some(var_id) = checker.resolved.definitions.get(&var_key).copied() else {
                        continue;
                    };
                    let payload_tids = match checker.type_info.enum_variants.get(&var_id) {
                        Some((_, crate::type_checker::EnumPayloadShape::Tuple(tids))) => {
                            tids.clone()
                        }
                        _ => Vec::new(),
                    };
                    for tid in payload_tids {
                        let payload_ty = checker.resolve(tid);
                        if type_contains_named_without_indirection(
                            &payload_ty,
                            enum_id,
                            &checker.type_info.type_interner,
                            &checker.type_info,
                            &mut visited,
                        ) {
                            has_infinite_cycle = true;
                            break;
                        }
                    }
                    if has_infinite_cycle {
                        break;
                    }
                }
                if has_infinite_cycle {
                    checker.diagnostics.push(crate::Diagnostic::error(
                        crate::DiagCode::T029RecursiveStructInfiniteSize,
                        format!(
                            "enum '{}' has recursive/infinite size without indirection",
                            d.name
                        ),
                        d.span,
                    ));
                }
            }
            for variant in &d.variants {
                if let Some(payload) = &variant.payload {
                    match payload {
                        arandu_parser::EnumPayload::Tuple { types, .. } => {
                            for &ty in checker.pool.type_expr_list(*types) {
                                validate_type_expr_constraints(checker, ty, global);
                            }
                        }
                        arandu_parser::EnumPayload::Struct { fields, .. } => {
                            for field in fields {
                                validate_type_expr_constraints(checker, field.ty, global);
                            }
                        }
                    }
                }
            }
        }
        TopLevelDecl::TypeAlias(d) => {
            validate_type_expr_constraints(checker, d.ty, global);
            if let Some(range) = &d.range {
                let alias_key = crate::NodeKey::from(d.span);
                let alias_ty_id = checker
                    .resolved
                    .definitions
                    .get(&alias_key)
                    .copied()
                    .and_then(|sym| checker.decl_type_id(sym));
                if let Some(alias_ty_id) = alias_ty_id {
                    let alias_ty = checker.resolve(alias_ty_id);
                    let is_int = matches!(
                        alias_ty,
                        ArType::Primitive(p) if p.is_integer()
                    ) || matches!(alias_ty, ArType::Error);
                    if !is_int {
                        checker.diagnostics.push(crate::Diagnostic::error(
                            crate::DiagCode::T002IncompatibleAssignment,
                            format!(
                                "range constraint `in lo..hi` requires an integer base type, found '{}'",
                                alias_ty.display(&checker.symbols, &checker.type_info.type_interner)
                            ),
                            range.span,
                        ));
                    } else {
                        for bound in [range.low, range.high] {
                            let bound_ty_id = super::super::synth::synth_expr_expected(
                                checker,
                                bound,
                                Some(alias_ty_id),
                            );
                            let bound_ty = checker.resolve(bound_ty_id);
                            if !bound_ty.is_error()
                                && !super::super::types::unify(
                                    &bound_ty,
                                    &alias_ty,
                                    &checker.type_info.type_interner,
                                )
                            {
                                checker.add_constraint(
                                    alias_ty.clone(),
                                    bound_ty,
                                    crate::type_checker::constraints::ConstraintOrigin::Assignment {
                                        lhs_span: d.span,
                                        rhs_span: checker.pool.expr_span(bound),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
        TopLevelDecl::Func(d) => {
            for param in &d.params {
                validate_type_expr_constraints(checker, param.ty, global);
            }
            if let Some(result) = &d.result {
                match result {
                    ResultType::Single { ty, .. } => {
                        validate_type_expr_constraints(checker, *ty, global);
                    }
                    ResultType::Multi { types, .. } => {
                        for &ty in checker.pool.type_expr_list(*types) {
                            validate_type_expr_constraints(checker, ty, global);
                        }
                    }
                }
            }
        }
        TopLevelDecl::Extern(d) => {
            for member in &d.members {
                for param in &member.params {
                    validate_type_expr_constraints(checker, param.ty, global);
                }
                if let Some(result) = &member.result {
                    match result {
                        ResultType::Single { ty, .. } => {
                            validate_type_expr_constraints(checker, *ty, global);
                        }
                        ResultType::Multi { types, .. } => {
                            for &ty in checker.pool.type_expr_list(*types) {
                                validate_type_expr_constraints(checker, ty, global);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn validate_type_expr_constraints(
    checker: &mut TypeChecker<'_>,
    type_expr_id: TypeExprId,
    scope: crate::ScopeId,
) {
    let expr = checker.pool.type_expr(type_expr_id);
    match expr {
        TypeExpr::Named { args, span, .. } => {
            // First, validate recursively for the arguments:
            for &arg in checker.pool.type_expr_list(*args) {
                validate_type_expr_constraints(checker, arg, scope);
            }
            // Now, lower this specific named type:
            let ty = checker.lower_type_expr(type_expr_id, scope);
            if let ArType::Named(struct_or_enum_id, arg_ids) = ty
                && let Some(params) = checker
                    .type_info
                    .generic_params
                    .get(&struct_or_enum_id)
                    .cloned()
            {
                let interner = &checker.type_info.type_interner;
                let arg_tys: Vec<ArType> = interner
                    .type_args(arg_ids)
                    .iter()
                    .map(|&id| checker.resolve(id))
                    .collect();
                crate::type_checker::types::interfaces::check_instantiation_constraints(
                    checker, &params, &arg_tys, *span,
                );
            }
        }
        TypeExpr::Const { .. } | TypeExpr::Primitive { .. } | TypeExpr::Never { .. } => {}
        TypeExpr::ConstExpression { span, .. } => report_unstaged_argument(checker, *span),
        TypeExpr::Nullable { inner, .. }
        | TypeExpr::Pointer { inner, .. }
        | TypeExpr::Ref { inner, .. }
        | TypeExpr::RefMut { inner, .. }
        | TypeExpr::Slice { inner, .. }
        | TypeExpr::MutSlice { inner, .. }
        | TypeExpr::Array { elem: inner, .. }
        | TypeExpr::Group { inner, .. } => {
            validate_type_expr_constraints(checker, *inner, scope);
        }
        TypeExpr::OwnFunc {
            span,
            func,
            bounds,
            once,
        } => {
            validate_type_expr_constraints(checker, *func, scope);
            validate_owning_closure_type(checker, *span, *bounds, *once, scope);
        }
        TypeExpr::Tuple { items, .. } => {
            for &item in checker.pool.type_expr_list(*items) {
                validate_type_expr_constraints(checker, item, scope);
            }
        }
        TypeExpr::Func { params, result, .. } => {
            for &param in checker.pool.type_expr_list(*params) {
                validate_type_expr_constraints(checker, param, scope);
            }
            if let Some(res) = result {
                match res {
                    ResultType::Single { ty, .. } => {
                        validate_type_expr_constraints(checker, *ty, scope);
                    }
                    ResultType::Multi { types, .. } => {
                        for &ty in checker.pool.type_expr_list(*types) {
                            validate_type_expr_constraints(checker, ty, scope);
                        }
                    }
                }
            }
        }
    }
}

fn type_contains_named_without_indirection(
    ty: &ArType,
    target_id: crate::SymbolId,
    interner: &crate::type_checker::types::TypeInterner,
    provider: &dyn arandu_middle::layout::StructLayoutProvider,
    visited: &mut rustc_hash::FxHashSet<crate::SymbolId>,
) -> bool {
    match ty {
        ArType::Named(id, _) => {
            if *id == target_id {
                return true;
            }
            if visited.insert(*id) {
                if let Some(fields) = provider.get_struct_fields_for_type(ty, interner) {
                    for f in fields.iter() {
                        let field_ty = interner.resolve(f.ty);
                        if type_contains_named_without_indirection(
                            &field_ty, target_id, interner, provider, visited,
                        ) {
                            return true;
                        }
                    }
                } else if let Some(variants) = provider.get_enum_variants_for_type(ty, interner) {
                    for variant in variants {
                        if let Some(payload_tid) = variant.payload_ty {
                            let payload_ty = interner.resolve(payload_tid);
                            if type_contains_named_without_indirection(
                                &payload_ty,
                                target_id,
                                interner,
                                provider,
                                visited,
                            ) {
                                return true;
                            }
                        }
                    }
                }
                visited.remove(id);
            }
            false
        }
        ArType::Tuple(tys) => {
            for &tid in interner.type_args(*tys).iter() {
                let inner = interner.resolve(tid);
                if type_contains_named_without_indirection(
                    &inner, target_id, interner, provider, visited,
                ) {
                    return true;
                }
            }
            false
        }
        ArType::Array(_, inner) | ArType::ConstArray(_, inner) => {
            let inner_ty = interner.resolve(*inner);
            type_contains_named_without_indirection(
                &inner_ty, target_id, interner, provider, visited,
            )
        }
        ArType::Result(ok, err) => {
            let ok_ty = interner.resolve(*ok);
            let err_ty = interner.resolve(*err);
            type_contains_named_without_indirection(&ok_ty, target_id, interner, provider, visited)
                || type_contains_named_without_indirection(
                    &err_ty, target_id, interner, provider, visited,
                )
        }
        ArType::Option(inner) | ArType::Poll(inner) => {
            let inner_ty = interner.resolve(*inner);
            type_contains_named_without_indirection(
                &inner_ty, target_id, interner, provider, visited,
            )
        }
        ArType::Range(inner) => {
            let inner_ty = interner.resolve(*inner);
            type_contains_named_without_indirection(
                &inner_ty, target_id, interner, provider, visited,
            )
        }
        _ => false,
    }
}

/// Explains why `own (A) -> R [+ Bounds]` could not be lowered: a bound other
/// than `Send` (including `Sync`), duplicate `Send`, or missing `std.alloc.closure`.
fn validate_owning_closure_type(
    checker: &mut TypeChecker<'_>,
    span: Span,
    bounds: arandu_parser::IndexRange,
    once: bool,
    scope: crate::ScopeId,
) {
    use arandu_middle::symbol_table::LangItem;
    let ctx = crate::type_checker::types::LowerCtx {
        pool: checker.pool,
        symbols: &checker.symbols,
        scope,
        resolved: &checker.resolved,
    };
    let mut send = false;
    let bound_list = checker.pool.type_expr_list(bounds).to_vec();
    for bound in bound_list {
        let bound_span = checker.pool.type_expr_span(bound);
        if crate::type_checker::types::lower::owning_closure_bound_is_send(bound, &ctx) {
            if send {
                checker.diagnostics.push(
                    crate::Diagnostic::error(
                        crate::DiagCode::T011GenericConstraintNotSatisfied,
                        "duplicate `Send` bound on owning closure type",
                        bound_span,
                    )
                    .with_primary_label("duplicate `Send` bound")
                    .with_hint("write `own (A) -> R + Send` at most once"),
                );
                return;
            }
            send = true;
        } else if crate::type_checker::types::lower::owning_closure_bound_is_sync(bound, &ctx) {
            checker.diagnostics.push(
                crate::Diagnostic::error(
                    crate::DiagCode::T011GenericConstraintNotSatisfied,
                    "owning closure types require exclusive access on call and cannot satisfy `Sync`; use `+ Send`",
                    bound_span,
                )
                .with_primary_label("owning closures cannot be `Sync`")
                .with_hint("drop `+ Sync` or pass by `own` / `+ Send`"),
            );
            return;
        } else {
            checker.diagnostics.push(
                crate::Diagnostic::error(
                    crate::DiagCode::T011GenericConstraintNotSatisfied,
                    "an owning closure type accepts only the `Send` capability bound",
                    bound_span,
                )
                .with_primary_label("unsupported closure bound")
                .with_hint("write `own (A) -> R + Send`, or drop the bound"),
            );
            return;
        }
    }
    let item =
        LangItem::for_owning_closure(arandu_middle::symbol_table::OwningClosureKind { send, once });
    if checker.symbols.lang_item_symbol(item).is_none() {
        checker.diagnostics.push(
            crate::Diagnostic::error(
                crate::DiagCode::M001UnresolvedImport,
                "owning closures need the standard library module `std.alloc.closure`",
                span,
            )
            .with_primary_label("this type is defined by `std.alloc.closure`")
            .with_hint("make the standard library available to the compiler"),
        );
    }
}

fn union_field_rejection_reason(
    ty_id: arandu_middle::types::TypeId,
    type_info: &crate::type_checker::TypeInfo,
    symbols: &arandu_middle::SymbolTable,
    visited: &mut rustc_hash::FxHashSet<arandu_middle::types::TypeId>,
) -> Option<&'static str> {
    if !visited.insert(ty_id) {
        return None;
    }
    let interner = &type_info.type_interner;
    match interner.resolve(ty_id) {
        ArType::Primitive(_)
        | ArType::Vector(_)
        | ArType::Ptr(_)
        | ArType::Func(_, _)
        | ArType::Ref(_)
        | ArType::Slice(_)
        | ArType::GenRef
        | ArType::Void
        | ArType::Never
        | ArType::Const(_)
        | ArType::FrozenConst(_)
        | ArType::ConstParam(_)
        | ArType::IntLiteral
        | ArType::FloatLiteral
        | ArType::Err
        | ArType::Infer(_)
        | ArType::Error => None,
        ArType::RefMut(_) => {
            Some("contains a mutable reference (`mut ref T`), which cannot share union storage")
        }
        ArType::MutSlice(_) => {
            Some("contains a mutable slice (`mut []T`), which cannot share union storage")
        }
        ArType::Coroutine(_) => {
            Some("contains a coroutine state machine, which owns live resources")
        }
        ArType::Option(inner) => {
            if matches!(interner.resolve(inner), ArType::Ptr(_)) {
                None
            } else {
                union_field_rejection_reason(inner, type_info, symbols, visited)
            }
        }
        ArType::Result(ok, err) => union_field_rejection_reason(ok, type_info, symbols, visited)
            .or_else(|| union_field_rejection_reason(err, type_info, symbols, visited)),
        ArType::Poll(inner)
        | ArType::Range(inner)
        | ArType::Array(_, inner)
        | ArType::ConstArray(_, inner) => {
            union_field_rejection_reason(inner, type_info, symbols, visited)
        }
        ArType::Tuple(items) => {
            let items = interner.type_args(items).to_vec();
            items
                .into_iter()
                .find_map(|item| union_field_rejection_reason(item, type_info, symbols, visited))
        }
        ArType::Named(sym, args) => {
            if symbols
                .try_get(sym)
                .is_some_and(|s| s.kind == arandu_middle::SymbolKind::TypeParam)
            {
                return if symbols.trusted_stdlib {
                    None
                } else {
                    Some(
                        "uses an unconstrained generic type parameter; only `Copy`/POD types are allowed in unions",
                    )
                };
            }
            if type_info.destructors.contains_key(&sym) {
                return Some("field type has a `@Destructor`");
            }
            if type_info.non_copy_types.contains(&sym) {
                return Some("field type is marked `@NoCopy`");
            }
            if type_info.interior_mutable_types.contains(&sym) {
                return Some("field type has interior mutability");
            }
            let args = interner.type_args(args).to_vec();
            let params = type_info
                .generic_params
                .get(&sym)
                .map_or(&[][..], |p| p.as_slice());
            let substitution = if params.len() == args.len() && !params.is_empty() {
                Some(arandu_middle::types::build_subst_ids(
                    params, &args, interner,
                ))
            } else {
                None
            };
            if let Some(fields) = type_info.struct_fields.get(&sym) {
                for field in fields.iter() {
                    let field_ty = if let Some(ref subst) = substitution {
                        arandu_middle::types::substitute_type_id(field.ty, subst, interner)
                    } else {
                        field.ty
                    };
                    if let Some(reason) =
                        union_field_rejection_reason(field_ty, type_info, symbols, visited)
                    {
                        return Some(reason);
                    }
                }
                return None;
            }
            let mut variants: Vec<_> = type_info
                .enum_variants
                .iter()
                .filter(|(_, (owner, _))| *owner == sym)
                .map(|(variant, _)| *variant)
                .collect();
            variants.sort_by_key(|variant| {
                (
                    type_info.enum_variant_tags.get(variant).copied(),
                    variant.file_id,
                    variant.local_id.0,
                )
            });
            for variant in variants {
                if let Some(crate::type_checker::EnumPayloadShape::Tuple(payload_tids)) =
                    type_info.variant_payload_for(variant, &args)
                {
                    for payload_ty in payload_tids {
                        if let Some(reason) =
                            union_field_rejection_reason(*payload_ty, type_info, symbols, visited)
                        {
                            return Some(reason);
                        }
                    }
                }
            }
            None
        }
    }
}
