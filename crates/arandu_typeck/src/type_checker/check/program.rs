use arandu_parser::{Program, TopLevelDecl};

use super::super::TypeChecker;
use super::super::types::collect_interfaces_and_constraints;
use super::collect::{collect_derive_methods, collect_signature_types, collect_type_shapes};
use super::func::check_func_body;
use super::prelude::register_prelude;
use super::validate::validate_top_level_any;

#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(checker, program))]
pub fn check_signatures(checker: &mut TypeChecker<'_>, program: &Program) {
    register_prelude(checker, program);
    collect_type_shapes(checker, program);
    // T2.1: register `generic_defaults` / constraints before func signature types
    // so `func new<T>(): Vec<T>` expands to `Vec<T, GlobalAllocator>` at collect time.
    collect_interfaces_and_constraints(checker, program);
    collect_signature_types(checker, program);
    collect_derive_methods(checker, program);

    duplicate_module_member_info(checker, program);
    super::validate::validate_type_constraints_in_program(checker, program);
}

#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(checker, program))]
pub fn check_bodies(checker: &mut TypeChecker<'_>, program: &Program) {
    for decl_id in &program.decls {
        let decl = checker.pool.decl(*decl_id);
        validate_top_level_any(checker, decl);

        match decl {
            TopLevelDecl::Func(func_decl) => {
                check_func_body(checker, func_decl);
            }
            TopLevelDecl::Const(const_decl) => {
                super::program_items::check_const_value(checker, const_decl);
            }
            TopLevelDecl::Extern(extern_decl) => {
                super::program_items::validate_extern_abi(checker, extern_decl);
            }
            TopLevelDecl::Interface(iface_decl) => {
                for member in &iface_decl.members {
                    if member.contracts.is_empty() {
                        continue;
                    }
                    let sig_scope = member
                        .params
                        .first()
                        .and_then(|p| {
                            checker
                                .resolved
                                .definitions
                                .get(&crate::NodeKey::from(p.span))
                        })
                        .map_or_else(
                            || checker.symbols.global_scope(),
                            |sym| checker.symbols.get(*sym).scope,
                        );
                    for param in &member.params {
                        let param_ty = checker.lower_type_expr(param.ty, sig_scope);
                        let param_ty_id = checker.intern(param_ty);
                        if let Some(&sym) = checker
                            .resolved
                            .definitions
                            .get(&crate::NodeKey::from(param.span))
                        {
                            checker.ctx.bind(sym, param_ty_id);
                        }
                    }
                    let ret_ty = member
                        .result
                        .as_ref()
                        .map_or(crate::type_checker::types::ArType::Void, |r| {
                            checker.lower_result_type(r, sig_scope)
                        });
                    let ret_id = checker.intern(ret_ty);
                    super::func::check_func_contracts(checker, &member.contracts, ret_id);
                }
            }
            _ => {}
        }
    }
}

fn duplicate_module_member_info(checker: &mut TypeChecker<'_>, program: &Program) {
    let Some(module) = &program.module else {
        return;
    };
    let module_name = module.path.join(".");

    for decl_id in &program.decls {
        let decl = checker.pool.decl(*decl_id);
        let (name, span) = match decl {
            TopLevelDecl::Struct(d) => (&d.name, d.span),
            TopLevelDecl::Enum(d) => (&d.name, d.span),
            TopLevelDecl::TypeAlias(d) => (&d.name, d.span),
            TopLevelDecl::Func(d) => match &d.name {
                arandu_parser::FuncName::Free { name, span } => (name, *span),
                _ => continue,
            },
            TopLevelDecl::Extern(d) => {
                for member in &d.members {
                    let name = &member.name;
                    let span = member.span;
                    let name_key = crate::NodeKey::from(span);
                    if let Some(&free_id) = checker.resolved.definitions.get(&name_key)
                        && let Some(member_id) =
                            checker.symbols.lookup_module_member(&module_name, name)
                        && free_id != member_id
                    {
                        if let Some(ty_id) = checker.decl_type_id(free_id) {
                            checker.record_decl_type(member_id, ty_id);
                        }
                        if let Some(params) =
                            checker.type_info.generic_params.get(&free_id).cloned()
                        {
                            checker.type_info.generic_params.insert(member_id, params);
                        }
                    }
                }
                continue;
            }
            _ => continue,
        };

        let name_key = crate::NodeKey::from(span);
        if let Some(&free_id) = checker.resolved.definitions.get(&name_key)
            && let Some(member_id) = checker.symbols.lookup_module_member(&module_name, name)
            && free_id != member_id
        {
            if let Some(ty_id) = checker.decl_type_id(free_id) {
                checker.record_decl_type(member_id, ty_id);
            }
            if let Some(params) = checker.type_info.generic_params.get(&free_id).cloned() {
                checker.type_info.generic_params.insert(member_id, params);
            }
            if let Some(fields) = checker.type_info.struct_fields.get(&free_id).cloned() {
                checker.type_info.struct_fields.insert(member_id, fields);
            }
            let defaults_for_free: Vec<_> = checker
                .type_info
                .struct_field_defaults
                .iter()
                .filter(|((sym, _), _)| *sym == free_id)
                .map(|((_, fname), &expr_id)| (fname.clone(), expr_id))
                .collect();
            for (fname, expr_id) in defaults_for_free {
                checker
                    .type_info
                    .struct_field_defaults
                    .insert((member_id, fname), expr_id);
            }
            let param_defaults_for_free: Vec<_> = checker
                .type_info
                .func_param_defaults
                .iter()
                .filter(|((sym, _), _)| *sym == free_id)
                .map(|((_, idx), pd)| (*idx, pd.clone()))
                .collect();
            for (idx, pd) in param_defaults_for_free {
                checker
                    .type_info
                    .func_param_defaults
                    .insert((member_id, idx), pd);
            }
        }
    }
}
