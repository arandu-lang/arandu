use arandu_parser::{FuncDecl, Ownership};

use super::super::TypeChecker;
use super::super::constraints::ConstraintOrigin;
use super::super::types::ArType;
use super::collect::apply_receiver_ownership;

fn func_name_key(decl: &FuncDecl) -> crate::NodeKey {
    let name_span = match &decl.name {
        arandu_parser::FuncName::Free { span, .. } => *span,
        arandu_parser::FuncName::Method { span, .. } => *span,
    };
    crate::NodeKey::from(name_span)
}

fn validate_method_receiver(checker: &mut TypeChecker<'_>, decl: &FuncDecl) {
    let arandu_parser::FuncName::Method { receiver, .. } = &decl.name else {
        return;
    };
    // `Type.name` is the namespace representation for both instance methods
    // and associated functions. Only a member that explicitly declares
    // `self` participates in receiver validation; members without `self` are
    // associated functions such as `Point.new(...)`.
    if !decl.params.first().is_some_and(|param| param.is_receiver) {
        return;
    }
    let mut recv_ty =
        checker.lower_named_type(receiver.span, receiver, &[], checker.symbols.global_scope());
    // Only generic *structs* parameterize `self` (e.g. List<T>.push). Method type
    // params (e.g. Holder.map<U>) must NOT become struct type arguments.
    if let ArType::Named(struct_id, ref args) = recv_ty
        && args.is_empty()
        && let Some(struct_params) = checker.type_info.generic_params.get(&struct_id).cloned()
        && !struct_params.is_empty()
    {
        let mut new_args = Vec::new();
        for &param_sym in struct_params.iter() {
            let arg_ty =
                if checker.symbols.get(param_sym).kind == arandu_middle::SymbolKind::ConstParam {
                    ArType::ConstParam(param_sym)
                } else {
                    ArType::named(param_sym, &[], &checker.type_info.type_interner)
                };
            new_args.push(checker.intern(arg_ty));
        }
        recv_ty = ArType::named(struct_id, &new_args, &checker.type_info.type_interner);
    }
    let first = &decl.params[0];
    let mut self_ty = checker.lower_type_expr(first.ty, checker.symbols.global_scope());
    // Canonical receiver syntax carries ownership in the type (`self: ref T`
    // or `self: mut ref T`). Legacy prefix ownership is applied later. Compare
    // the associated nominal type against the unwrapped receiver here.
    self_ty = match self_ty {
        ArType::Ref(inner) | ArType::RefMut(inner) => checker.resolve(inner),
        other => other,
    };
    // The core algebraic types have intrinsic ArType variants even when their
    // stdlib methods are declared in a module as `Option<T>` / `Result<T, E>`.
    // The method owner (`Option.isSome`) lowers as a nominal, uninstantiated
    // name, while the receiver type lowers to ArType::Option<T>. Once the
    // owner symbol has been validated against the receiver kind, compare the
    // intrinsic receiver with itself instead of reporting a false mismatch.
    if let ArType::Named(owner, _) = recv_ty {
        let intrinsic_receiver = match &self_ty {
            ArType::Option(_) if checker.symbols.is_option_type(owner) => Some(self_ty.clone()),
            ArType::Result(_, _) if checker.symbols.is_result_type(owner) => Some(self_ty.clone()),
            ArType::Poll(_) if checker.symbols.is_poll_type(owner) => Some(self_ty.clone()),
            ArType::Coroutine(_) if checker.symbols.is_coroutine_type(owner) => {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::Str)
                if checker.symbols.builtins.str_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::Char)
                if checker.symbols.builtins.char_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::Int)
                if checker.symbols.builtins.int_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::U32)
                if checker.symbols.builtins.u32_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::U64)
                if checker.symbols.builtins.u64_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::I32)
                if checker.symbols.builtins.i32_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::I64)
                if checker.symbols.builtins.i64_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::Float)
                if checker.symbols.builtins.float_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::F32)
                if checker.symbols.builtins.f32_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Primitive(arandu_middle::types::Primitive::F64)
                if checker.symbols.builtins.f64_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Slice(_) | ArType::MutSlice(_)
                if checker.symbols.builtins.slice_type == Some(owner) =>
            {
                Some(self_ty.clone())
            }
            ArType::Ptr(_) if checker.symbols.builtins.ptr_type == Some(owner) => {
                Some(self_ty.clone())
            }
            _ => None,
        };
        if let Some(intrinsic_receiver) = intrinsic_receiver {
            recv_ty = intrinsic_receiver;
        }
    }
    if let ArType::Named(struct_id, ref args) = self_ty
        && args.is_empty()
        && let Some(struct_params) = checker.type_info.generic_params.get(&struct_id).cloned()
        && !struct_params.is_empty()
    {
        let mut new_args = Vec::new();
        for &param_sym in struct_params.iter() {
            let arg_ty =
                if checker.symbols.get(param_sym).kind == arandu_middle::SymbolKind::ConstParam {
                    ArType::ConstParam(param_sym)
                } else {
                    ArType::named(param_sym, &[], &checker.type_info.type_interner)
                };
            new_args.push(checker.intern(arg_ty));
        }
        self_ty = ArType::named(struct_id, &new_args, &checker.type_info.type_interner);
    }
    if let (ArType::Named(owner, recv_args), ArType::Named(self_owner, self_args)) =
        (&recv_ty, &self_ty)
        && owner == self_owner
        && recv_args.len == self_args.len
    {
        recv_ty = self_ty.clone();
    }
    if !super::super::types::unify(&recv_ty, &self_ty, &checker.type_info.type_interner) {
        // `lhs_span` points at the declared `self: T` type and `rhs_span` at
        // the receiver name in `Type.method`, so `self_ty` is the declared
        // (expected) type and `recv_ty` the found one. Passing them the other
        // way round rendered a misleading T002 (labels swapped vs types).
        checker.add_constraint(
            self_ty,
            recv_ty,
            ConstraintOrigin::Assignment {
                lhs_span: first.span,
                rhs_span: receiver.span,
            },
        );
    }
}

pub(super) fn func_type_scope(checker: &TypeChecker<'_>, decl: &FuncDecl) -> crate::ScopeId {
    if let Some(param) = decl.params.first() {
        let param_key = crate::NodeKey::from(param.span);
        if let Some(symbol_id) = checker.resolved.definitions.get(&param_key) {
            return checker.symbols.get(*symbol_id).scope;
        }
    }
    let func_key = func_name_key(decl);
    if let Some(symbol_id) = checker.resolved.definitions.get(&func_key) {
        return checker.symbols.get(*symbol_id).scope;
    }
    checker.symbols.global_scope()
}

#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(checker, decl))]
pub fn check_func_body(checker: &mut TypeChecker<'_>, decl: &FuncDecl) {
    let reported = checker.diagnostics.len();
    check_func_body_inner(checker, decl);
    super::lint_levels::apply(checker, &decl.attrs, reported);
}

pub(super) fn check_func_contracts(
    checker: &mut TypeChecker<'_>,
    contracts: &[arandu_parser::ContractClause],
    ret_id: arandu_middle::types::type_interner::TypeId,
) {
    if contracts.is_empty() {
        return;
    }
    let bool_ty = ArType::Primitive(arandu_middle::types::Primitive::Bool);
    let bool_id = checker.intern(bool_ty.clone());
    let prev = checker.active_contract_kind;
    let prev_ghost = checker.in_ghost_context;
    checker.in_ghost_context = true;
    for clause in contracts {
        checker.active_contract_kind = Some(clause.kind);
        if clause.kind == arandu_parser::ContractKind::Ensures
            && let Some(&result_sym) = checker
                .resolved
                .definitions
                .get(&crate::NodeKey::from(clause.span))
        {
            checker.ctx.bind(result_sym, ret_id);
        }
        let expr_ty_id =
            super::super::synth::synth_expr_expected(checker, clause.expr, Some(bool_id));
        let expr_ty = checker.resolve(expr_ty_id);
        if !expr_ty.is_error()
            && !super::super::types::unify(&expr_ty, &bool_ty, &checker.type_info.type_interner)
        {
            checker.add_constraint(
                bool_ty.clone(),
                expr_ty,
                ConstraintOrigin::Condition {
                    span: checker.pool.expr_span(clause.expr),
                },
            );
        }
        super::contract_purity::check_contract_expr_purity(checker, clause.expr);
    }
    checker.in_ghost_context = prev_ghost;
    checker.active_contract_kind = prev;
}

fn check_func_body_inner(checker: &mut TypeChecker<'_>, decl: &FuncDecl) {
    let old_owner = checker.current_owner_type;
    checker.current_owner_type = match &decl.name {
        arandu_parser::FuncName::Method { receiver, .. } => {
            match checker.lower_named_type(
                receiver.span,
                receiver,
                &[],
                checker.symbols.global_scope(),
            ) {
                ArType::Named(symbol, _) => Some(symbol),
                _ => None,
            }
        }
        arandu_parser::FuncName::Free { .. } => None,
    };
    if matches!(decl.name, arandu_parser::FuncName::Method { .. }) {
        validate_method_receiver(checker, decl);
    }

    let type_scope = func_type_scope(checker, decl);
    checker.type_scope_id = Some(type_scope);

    let (ret_ty, return_decl_span) = if let Some(result) = &decl.result {
        (
            checker.lower_result_type(result, type_scope),
            super::super::types::result_type_decl_span(result),
        )
    } else {
        (ArType::Void, decl.span)
    };

    let func_key = func_name_key(decl);
    let func_symbol = checker.resolved.definitions.get(&func_key).copied();
    let old_closure_owner = checker.closure_owner.take();
    checker.closure_owner = func_symbol.map(|symbol| {
        let name = checker
            .symbols
            .host_func_name(checker.symbols.get(symbol))
            .chars()
            .fold(String::new(), |mut escaped, c| {
                match c {
                    '_' => escaped.push_str("__"),
                    c if c.is_ascii_alphanumeric() => escaped.push(c),
                    c => {
                        use std::fmt::Write as _;
                        let _ = write!(escaped, "_{:x}_", u32::from(c));
                    }
                }
                escaped
            });
        super::super::ClosureOwner {
            name: name.into(),
            start: decl.span.start,
            generics: checker
                .type_info
                .generic_params
                .get(&symbol)
                .map(|params| params.as_ref().clone())
                .unwrap_or_default(),
        }
    });
    let declared_params = func_symbol
        .and_then(|symbol| checker.decl_type(symbol))
        .and_then(|declared| match declared {
            ArType::Func(params, _) => Some(checker.type_info.type_interner.type_args(params)),
            _ => None,
        })
        .unwrap_or_default();
    for (index, param) in decl.params.iter().enumerate() {
        if let Some(&callback) = declared_params.get(index)
            && let ArType::RefMut(implicit) = checker.resolve(callback)
            && let ArType::Named(implicit, _) = checker.resolve(implicit)
            && checker.type_info.callback_bounds.contains_key(&implicit)
        {
            let param_key = crate::NodeKey::from(param.span);
            if let Some(&symbol_id) = checker.resolved.definitions.get(&param_key) {
                checker.ctx.bind(symbol_id, callback);
                checker.record_decl_type(symbol_id, callback);
            }
            continue;
        }
        let mut param_ty = checker.lower_type_expr(param.ty, type_scope);

        // `self: ref Pair` names the generic struct bare, like `self: Pair`.
        let receiver_borrow = match param_ty {
            ArType::Ref(inner) if param.is_receiver => {
                param_ty = checker.resolve(inner);
                Some(Ownership::Shared)
            }
            ArType::RefMut(inner) if param.is_receiver => {
                param_ty = checker.resolve(inner);
                Some(Ownership::Mut)
            }
            _ => None,
        };
        if param.is_receiver
            && let ArType::Named(struct_id, ref args) = param_ty
            && args.is_empty()
            && let Some(struct_params) = checker.type_info.generic_params.get(&struct_id).cloned()
            && !struct_params.is_empty()
        {
            let mut new_args = Vec::new();
            for &param_sym in struct_params.iter() {
                let arg_ty = if checker.symbols.get(param_sym).kind
                    == arandu_middle::SymbolKind::ConstParam
                {
                    ArType::ConstParam(param_sym)
                } else {
                    ArType::named(param_sym, &[], &checker.type_info.type_interner)
                };
                new_args.push(checker.intern(arg_ty));
            }
            param_ty = ArType::named(struct_id, &new_args, &checker.type_info.type_interner);
        }

        let mut param_ty_id = checker.intern(param_ty);
        // `shared`/`mut` formals (receivers and free-function params) bind as
        // `&T` / `&mut T` so body field access and call-site auto-ref match.
        param_ty_id =
            apply_receiver_ownership(checker, param_ty_id, receiver_borrow.or(param.ownership));
        let param_key = crate::NodeKey::from(param.span);
        if let Some(&symbol_id) = checker.resolved.definitions.get(&param_key) {
            checker.ctx.bind(symbol_id, param_ty_id);
            checker.record_decl_type(symbol_id, param_ty_id);
        }
        if let Some(def_expr) = param.default {
            checker.text_view_sites.insert(def_expr);
            let def_ty_id =
                super::super::synth::synth_expr_expected(checker, def_expr, Some(param_ty_id));
            super::super::synth::check_call_arg(
                checker,
                def_expr,
                param_ty_id,
                def_ty_id,
                param.span,
                param.span,
                checker.pool.expr_span(def_expr),
                index,
            );
        }
    }

    let ret_id = checker.intern(ret_ty);
    check_func_contracts(checker, &decl.contracts, ret_id);
    checker.ctx.push_return(ret_id, return_decl_span);
    let old_effects = checker.current_observed_effects;
    let old_declared_effects = checker.current_declared_effects;
    let old_effect_sites = std::mem::take(&mut checker.current_effect_sites);
    let old_pending_results = std::mem::take(&mut checker.pending_result_bindings);
    let old_consumed_results = std::mem::take(&mut checker.consumed_result_bindings);
    checker.current_observed_effects = arandu_middle::EffectFlags::NONE;
    checker.current_declared_effects =
        func_symbol.and_then(|symbol| checker.type_info.function_effects.get(&symbol).copied());

    let is_spec = func_symbol.is_some_and(|sym| checker.type_info.spec_functions.contains(&sym));
    let old_ghost = checker.in_ghost_context;
    if is_spec {
        checker.in_ghost_context = true;
    }

    // SYN.1: last expression in the function body is an implicit return.
    super::block::check_block_tail(checker, checker.pool, &decl.body, Some(ret_id));
    if is_spec {
        super::contract_purity::check_spec_block_purity(checker, &decl.body);
    }
    checker.in_ghost_context = old_ghost;
    let pending_results =
        std::mem::replace(&mut checker.pending_result_bindings, old_pending_results);
    let consumed_results =
        std::mem::replace(&mut checker.consumed_result_bindings, old_consumed_results);
    for (sym, span) in pending_results {
        if !consumed_results.contains(&sym) {
            checker.diagnostics.push(crate::Diagnostic::warning(
                crate::DiagCode::W006UnhandledResult,
                "Result value must be handled with `?` or `value, err = f()`",
                span,
            ));
        }
    }
    checker.ctx.pop_return();
    checker.type_scope_id = None;
    checker.finalize_literal_vars();

    if let Some(symbol_id) = func_symbol {
        let declared = checker.type_info.function_effects.get(&symbol_id).copied();
        if let Some(declared_flags) = declared {
            let name_span = match &decl.name {
                arandu_parser::FuncName::Free { span, .. }
                | arandu_parser::FuncName::Method { span, .. } => *span,
            };
            let missing = checker
                .current_observed_effects
                .difference(declared_flags)
                .difference(arandu_middle::EffectFlags::MUTATES_ARG);
            if !missing.is_empty() {
                let names = missing.to_names().join(", ");
                let offending_site = checker
                    .current_effect_sites
                    .iter()
                    .find(|(eff, _)| {
                        !eff.difference(declared_flags)
                            .difference(arandu_middle::EffectFlags::MUTATES_ARG)
                            .is_empty()
                    })
                    .copied();
                let (primary_span, diag) = if let Some((site_eff, site_span)) = offending_site {
                    let site_missing = site_eff
                        .difference(declared_flags)
                        .difference(arandu_middle::EffectFlags::MUTATES_ARG)
                        .to_names()
                        .join(", ");
                    (
                        site_span,
                        arandu_middle::Diagnostic::error(
                            arandu_middle::DiagCode::T039UnsatisfiedEffect,
                            format!("function performs undeclared effect '{names}'"),
                            site_span,
                        )
                        .with_label(site_span, format!("requires '{site_missing}'"))
                        .with_label(
                            name_span,
                            format!("declared effects do not permit '{names}'"),
                        ),
                    )
                } else {
                    (
                        name_span,
                        arandu_middle::Diagnostic::error(
                            arandu_middle::DiagCode::T039UnsatisfiedEffect,
                            format!("function performs undeclared effect '{names}'"),
                            name_span,
                        )
                        .with_label(
                            name_span,
                            format!("declared effects do not permit '{names}'"),
                        ),
                    )
                };
                let _ = primary_span;
                checker.diagnostics.push(diag.with_hint(format!(
                    "declare '@Effects({})' or eliminate operations causing '{names}'",
                    checker.current_observed_effects.to_names().join(", ")
                )));
            }
            if checker
                .current_observed_effects
                .contains(arandu_middle::EffectFlags::MUTATES_ARG)
                && !declared_flags.contains(arandu_middle::EffectFlags::MUTATES_ARG)
            {
                let site_span = checker
                    .current_effect_sites
                    .iter()
                    .find(|(eff, _)| eff.contains(arandu_middle::EffectFlags::MUTATES_ARG))
                    .map(|(_, span)| *span)
                    .unwrap_or(name_span);
                for (constraint, conflict) in declared_flags
                    .union(arandu_middle::EffectFlags::MUTATES_ARG)
                    .contradictions()
                    .into_iter()
                    .filter(|(_, conflict)| *conflict == "MutatesArg")
                {
                    checker.diagnostics.push(
                        arandu_middle::Diagnostic::error(
                            arandu_middle::DiagCode::T039UnsatisfiedEffect,
                            format!(
                                "declared '@Effects({constraint})' contradicts observed effect '{conflict}'"
                            ),
                            site_span,
                        )
                        .with_label(site_span, "mutates through parameter or static mut")
                        .with_label(
                            name_span,
                            format!("declared '@Effects({constraint})' forbids '{conflict}'"),
                        )
                        .with_hint(format!(
                            "remove '{constraint}' from '@Effects(...)' or avoid mutating through parameters/static mut"
                        )),
                    );
                }
            }
            for (constraint, conflict) in declared_flags.contradictions() {
                checker.diagnostics.push(
                    arandu_middle::Diagnostic::error(
                        arandu_middle::DiagCode::T039UnsatisfiedEffect,
                        format!(
                            "declared '@Effects({constraint})' contradicts effect '{conflict}'"
                        ),
                        name_span,
                    )
                    .with_label(
                        name_span,
                        format!("contradictory effect flags '{constraint}' and '{conflict}'"),
                    )
                    .with_hint(format!(
                        "remove '{constraint}' or '{conflict}' from '@Effects(...)'"
                    )),
                );
            }
        }
        let total = declared
            .unwrap_or(arandu_middle::EffectFlags::NONE)
            .union(checker.current_observed_effects);
        checker.type_info.function_effects.insert(symbol_id, total);
    }
    checker.current_observed_effects = old_effects.union(checker.current_observed_effects);
    checker.current_declared_effects = old_declared_effects;
    checker.current_effect_sites = old_effect_sites;
    checker.current_owner_type = old_owner;
    checker.closure_owner = old_closure_owner;
}
