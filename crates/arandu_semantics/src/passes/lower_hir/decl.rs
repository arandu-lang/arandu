use crate::TypeCheckResult;
use crate::diagnostics::Diagnostic;
use crate::hir::{
    HirConst, HirContractClause, HirDecl, HirEnum, HirEnumVariant, HirExtern, HirFunc,
    HirFuncSignature, HirInterface, HirParam, HirStruct, HirStructField, HirTypeAlias,
    HirTypeRange, ReceiverKind,
};
use crate::passes::lowering::require_def_symbol;
use crate::passes::type_checker::types::ArType;
use arandu_middle::types::{TypeId, TypeInterner};
use arandu_parser::ast_pool::AstPool;
use arandu_parser::{FuncName, TopLevelDecl};

fn error_ty() -> TypeId {
    TypeInterner::preinterned_error_id()
}

pub(super) fn lower_contract_clauses(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    clauses: &[arandu_parser::ContractClause],
) -> Result<Vec<HirContractClause>, Diagnostic> {
    let mut lowered = Vec::with_capacity(clauses.len());
    for clause in clauses {
        let prev = hir_pool.active_contract_kind;
        hir_pool.active_contract_kind = Some(clause.kind);
        let expr_res = super::expr::lower_expr(type_check, pool, hir_pool, clause.expr);
        hir_pool.active_contract_kind = prev;
        let expr = expr_res?;
        let result_symbol = (clause.kind == arandu_base::lang::ContractKind::Ensures)
            .then(|| {
                type_check
                    .resolved
                    .definitions
                    .get(&arandu_middle::NodeKey::from(clause.span))
                    .copied()
            })
            .flatten();
        lowered.push(HirContractClause {
            kind: clause.kind,
            expr,
            result_symbol,
            span: clause.span,
        });
    }
    Ok(lowered)
}

pub(crate) fn lower_decl(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    decl: &TopLevelDecl,
) -> Result<Option<HirDecl>, Diagnostic> {
    lower_decl_with_body(type_check, pool, hir_pool, decl, true)
}

pub(crate) fn lower_declaration(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    decl: &TopLevelDecl,
) -> Result<Option<HirDecl>, Diagnostic> {
    lower_decl_with_body(type_check, pool, hir_pool, decl, false)
}

fn lower_decl_with_body(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    hir_pool: &mut crate::hir::HirPool,
    decl: &TopLevelDecl,
    include_body: bool,
) -> Result<Option<HirDecl>, Diagnostic> {
    match decl {
        TopLevelDecl::Const(d) => {
            let symbol = require_def_symbol(&type_check.resolved, d.span)?;
            let ty = type_check
                .type_info
                .decl_type_id(symbol)
                .unwrap_or_else(error_ty);
            let value_vid = super::expr::lower_expr(type_check, pool, hir_pool, d.value)?;
            Ok(Some(HirDecl::Const(HirConst {
                symbol,
                ty,
                value: value_vid,
                span: d.span,
            })))
        }
        TopLevelDecl::TypeAlias(d) => {
            let symbol = require_def_symbol(&type_check.resolved, d.span)?;
            let target = type_check
                .type_info
                .decl_type_id(symbol)
                .unwrap_or_else(error_ty);
            let range = if include_body {
                if let Some(r) = &d.range {
                    let low = super::expr::lower_expr(type_check, pool, hir_pool, r.low)?;
                    let high = super::expr::lower_expr(type_check, pool, hir_pool, r.high)?;
                    Some(HirTypeRange {
                        low,
                        high,
                        inclusive: r.inclusive,
                        span: r.span,
                    })
                } else {
                    None
                }
            } else {
                None
            };
            Ok(Some(HirDecl::TypeAlias(HirTypeAlias {
                symbol,
                target,
                range,
                span: d.span,
            })))
        }
        TopLevelDecl::Func(d) => {
            let name_span = match &d.name {
                arandu_parser::FuncName::Free { span, .. } => *span,
                arandu_parser::FuncName::Method { span, .. } => *span,
            };
            let symbol = require_def_symbol(&type_check.resolved, name_span)?;
            let decl_ty_id = type_check
                .type_info
                .decl_type_id(symbol)
                .unwrap_or_else(error_ty);
            let (formal_types, return_type) =
                match type_check.type_info.type_interner.resolve(decl_ty_id) {
                    ArType::Func(formals, ret) => {
                        (type_check.type_info.type_interner.type_args(formals), ret)
                    }
                    _ => (Vec::new(), decl_ty_id),
                };
            let mut params = Vec::new();
            for (index, p) in d.params.iter().enumerate() {
                let p_symbol = require_def_symbol(&type_check.resolved, p.span)?;
                let p_ty = type_check
                    .type_info
                    .decl_type_id(p_symbol)
                    // A declaration-only checker has no body-local parameter
                    // entries. The function signature is the canonical source
                    // of its formal types and borrow modes in that context.
                    .or_else(|| formal_types.get(index).copied())
                    .unwrap_or_else(error_ty);
                params.push(HirParam {
                    symbol: p_symbol,
                    ty: p_ty,
                    span: p.span,
                    is_receiver: p.is_receiver,
                    receiver_kind: receiver_kind(type_check, p.is_receiver, p.ownership, p_ty),
                });
            }
            let params = hir_pool.alloc_param_list(&params);
            let annotation_target = if matches!(d.name, FuncName::Method { .. }) {
                crate::attributes::AnnotationTarget::Method
            } else {
                crate::attributes::AnnotationTarget::Function
            };
            let annotations =
                crate::attributes::validate_attributes(&d.attrs, annotation_target, pool);
            let no_fallback = annotations.contains(crate::attributes::AnnotationId::NoFallback);
            let is_spec = annotations.contains(crate::attributes::AnnotationId::Spec);
            if annotations.contains(crate::attributes::AnnotationId::Destructor) {
                let valid_shape = matches!(d.name, FuncName::Method { .. })
                    && d.params.len() == 1
                    && d.params[0].is_receiver
                    && hir_pool.params_list(params)[0].receiver_kind == Some(ReceiverKind::Own)
                    && matches!(
                        type_check.type_info.type_interner.resolve(return_type),
                        ArType::Void
                    )
                    && !d.is_async;
                if !valid_shape {
                    return Err(Diagnostic::error(
                        crate::DiagCode::T035InvalidDestructor,
                        "@Destructor requires a synchronous consuming method `func Type.name(self: own Type): void` with no additional parameters",
                        d.span,
                    ));
                }
                let receiver_ty = d.params.first().and_then(|_| {
                    match type_check.type_info.type_interner.resolve(decl_ty_id) {
                        ArType::Func(params, _) => type_check
                            .type_info
                            .type_interner
                            .type_args(params)
                            .first()
                            .copied(),
                        _ => None,
                    }
                });
                let Some(receiver_ty) = receiver_ty else {
                    return Err(Diagnostic::error(
                        crate::DiagCode::T035InvalidDestructor,
                        "@Destructor receiver must be a nominal struct or enum type",
                        d.params[0].span,
                    ));
                };
                let Some(receiver_symbol) =
                    (match type_check.type_info.type_interner.resolve(receiver_ty) {
                        ArType::Named(symbol, _) => Some(symbol),
                        _ => None,
                    })
                else {
                    return Err(Diagnostic::error(
                        crate::DiagCode::T035InvalidDestructor,
                        "@Destructor receiver must be a nominal struct or enum type",
                        d.params[0].span,
                    ));
                };
                if let Some(previous) = type_check
                    .type_info
                    .destructors
                    .get(&receiver_symbol)
                    .copied()
                    && previous != symbol
                {
                    return Err(Diagnostic::error(
                        crate::DiagCode::T035InvalidDestructor,
                        "a type may declare only one @Destructor method",
                        d.span,
                    ));
                }
                type_check
                    .type_info_mut()
                    .destructors
                    .insert(receiver_symbol, symbol);
                if !type_check.type_info.generic_params.contains_key(&symbol) {
                    type_check
                        .type_info_mut()
                        .destructor_instances
                        .insert(receiver_ty, symbol);
                }
            }
            if annotations.contains(crate::attributes::AnnotationId::Export) {
                lower_export(type_check, pool, d, symbol, &formal_types, return_type)?;
            }
            if annotations.contains(crate::attributes::AnnotationId::Cold) {
                type_check.symbols_mut().cold_functions.insert(symbol);
            }
            if annotations.contains(crate::attributes::AnnotationId::TargetFeature)
                && let Some(features) = type_check
                    .type_info
                    .target_feature_functions
                    .get(&symbol)
                    .cloned()
            {
                type_check
                    .symbols_mut()
                    .target_feature_functions
                    .insert(symbol, features);
            }
            let contracts = if include_body {
                lower_contract_clauses(type_check, pool, hir_pool, &d.contracts)?
            } else {
                Vec::new()
            };
            Ok(Some(HirDecl::Func(HirFunc {
                symbol,
                params,
                return_type,
                body: if include_body {
                    Some(super::stmt::lower_block(
                        type_check, pool, hir_pool, &d.body,
                    )?)
                } else {
                    None
                },
                contracts,
                span: d.span,
                is_async: d.is_async,
                no_fallback,
                is_spec,
            })))
        }
        TopLevelDecl::Struct(d) => {
            let symbol = require_def_symbol(&type_check.resolved, d.span)?;
            let mut fields = Vec::new();
            if let Some(struct_fields_map) = type_check.type_info.struct_fields.get(&symbol) {
                for f in &d.fields {
                    let field_symbol = require_def_symbol(&type_check.resolved, f.span)?;
                    let field_ty = struct_fields_map
                        .get(f.name.as_str())
                        .map(|f| f.ty)
                        .unwrap_or_else(error_ty);
                    fields.push(HirStructField {
                        symbol: field_symbol,
                        ty: field_ty,
                        span: f.span,
                    });
                }
            }
            let fields = hir_pool.alloc_struct_field_list(&fields);
            Ok(Some(HirDecl::Struct(HirStruct {
                symbol,
                fields,
                span: d.span,
            })))
        }
        TopLevelDecl::Enum(d) => {
            let symbol = require_def_symbol(&type_check.resolved, d.span)?;
            let mut variants = Vec::new();
            for v in &d.variants {
                let v_symbol = require_def_symbol(&type_check.resolved, v.span)?;
                let payload =
                    type_check
                        .type_info
                        .enum_variants
                        .get(&v_symbol)
                        .and_then(|(_, shape)| match shape {
                            crate::passes::type_checker::EnumPayloadShape::Unit => None,
                            crate::passes::type_checker::EnumPayloadShape::Tuple(tids) => {
                                if tids.is_empty() {
                                    None
                                } else if tids.len() == 1 {
                                    Some(tids[0])
                                } else {
                                    let interner = &type_check.type_info.type_interner;
                                    Some(interner.intern(ArType::tuple(tids, interner)))
                                }
                            }
                        });
                variants.push(HirEnumVariant {
                    symbol: v_symbol,
                    payload,
                    span: v.span,
                });
            }
            let variants = hir_pool.alloc_enum_variant_list(&variants);
            Ok(Some(HirDecl::Enum(HirEnum {
                symbol,
                variants,
                span: d.span,
            })))
        }
        TopLevelDecl::Interface(d) => {
            let symbol = require_def_symbol(&type_check.resolved, d.span)?;
            Ok(Some(HirDecl::Interface(HirInterface {
                symbol,
                span: d.span,
            })))
        }
        TopLevelDecl::Extern(d) => {
            let mut members = Vec::new();
            for m in &d.members {
                let symbol = require_def_symbol(&type_check.resolved, m.span)?;
                let m_ty_id = type_check
                    .type_info
                    .decl_type_id(symbol)
                    .unwrap_or_else(error_ty);
                let return_type = match type_check.type_info.type_interner.resolve(m_ty_id) {
                    ArType::Func(_, ret) => ret,
                    _ => m_ty_id,
                };
                let mut params = Vec::new();
                for p in &m.params {
                    let p_symbol = require_def_symbol(&type_check.resolved, p.span)?;
                    let p_ty = type_check
                        .type_info
                        .decl_type_id(p_symbol)
                        .unwrap_or_else(error_ty);
                    params.push(HirParam {
                        symbol: p_symbol,
                        ty: p_ty,
                        span: p.span,
                        is_receiver: p.is_receiver,
                        receiver_kind: receiver_kind(type_check, p.is_receiver, p.ownership, p_ty),
                    });
                }
                let abi = arandu_parser::AbiKind::from_abi_str(&d.abi);
                if abi == arandu_parser::AbiKind::C {
                    // Extern parameters carry no binding type of their own;
                    // the declaration's function type is the contract.
                    let formals = match type_check.type_info.type_interner.resolve(m_ty_id) {
                        ArType::Func(formals, _) => {
                            type_check.type_info.type_interner.type_args(formals)
                        }
                        _ => Vec::new(),
                    };
                    validate_c_import(type_check, m, &formals, return_type)?;
                }
                let params = hir_pool.alloc_param_list(&params);
                members.push(HirFuncSignature {
                    symbol,
                    params,
                    return_type,
                    contracts: Vec::new(),
                    span: m.span,
                });
            }
            let members = hir_pool.alloc_func_signature_list(&members);
            Ok(Some(HirDecl::Extern(HirExtern {
                abi: arandu_parser::AbiKind::from_abi_str(&d.abi),
                members,
                span: d.span,
            })))
        }
        TopLevelDecl::Submodule(_) | TopLevelDecl::Error(_) => Ok(None),
    }
}

fn receiver_kind(
    type_check: &TypeCheckResult,
    is_receiver: bool,
    ownership: Option<arandu_parser::Ownership>,
    ty: arandu_middle::types::TypeId,
) -> Option<ReceiverKind> {
    if !is_receiver {
        return None;
    }
    ownership
        .map(super::stmt::ownership_to_receiver_kind)
        .or_else(|| {
            Some(match type_check.type_info.type_interner.resolve(ty) {
                ArType::Ref(_) => ReceiverKind::Shared,
                ArType::RefMut(_) => ReceiverKind::Mut,
                _ => ReceiverKind::Own,
            })
        })
}

/// Validates that an `extern "C"` declaration only names types with a C
/// spelling: the same classifier as `@Export`, so a value is never passed to
/// C in a layout the foreign side cannot read.
fn validate_c_import(
    type_check: &TypeCheckResult,
    member: &arandu_parser::FuncSignature,
    formal_types: &[TypeId],
    return_type: TypeId,
) -> Result<(), Diagnostic> {
    let interner = &type_check.type_info.type_interner;
    let provider = type_check.type_info.as_ref();
    let target = &type_check.type_info.target_identity;
    // Structs by value follow the target's aggregate rule; an unconfigured
    // target (unit tests) defers that check to the backend, like `@Export`.
    let classifies_aggregates = target.arch.is_empty()
        || arandu_middle::layout::ExportAbi::for_target(&target.arch, &target.os, &target.triple)
            .is_some();
    let check = |ty: TypeId, position, what: String, span| {
        let resolved = interner.resolve(ty);
        match arandu_middle::layout::ffi_type_of(&resolved, interner, provider, position, 0) {
            Ok(arandu_middle::layout::FfiType::Struct(_)) if !classifies_aggregates => {
                Err(Diagnostic::error(
                    crate::DiagCode::T049InvalidFfiExport,
                    format!(
                        "cannot pass {what} to C: structs by value are not classified for target '{}'; pass a pointer",
                        target.triple
                    ),
                    span,
                ))
            }
            Ok(_) => Ok(()),
            Err(reason) => Err(Diagnostic::error(
                crate::DiagCode::T049InvalidFfiExport,
                format!("cannot pass {what} to C: {reason}"),
                span,
            )),
        }
    };
    for (index, ty) in formal_types.iter().enumerate() {
        let param = member.params.get(index);
        // C varargs promote each argument at the call; the declaration only
        // marks where they start. A `void` parameter is erased from the C
        // declaration and from every call.
        if param.is_some_and(|param| param.is_variadic)
            || matches!(interner.resolve(*ty), ArType::Void)
        {
            continue;
        }
        let span = param.map_or(member.span, |param| param.span);
        check(
            *ty,
            arandu_middle::layout::FfiPosition::Parameter,
            format!("parameter {}", index + 1),
            span,
        )?;
    }
    check(
        return_type,
        arandu_middle::layout::FfiPosition::Return,
        "the return value".to_owned(),
        member.span,
    )
}

/// Applies `@Export` to a free function: validates that the signature crosses
/// the C ABI without an implicit transformation, then records the flat symbol
/// name used by every native backend.
fn lower_export(
    type_check: &mut TypeCheckResult,
    pool: &AstPool,
    declaration: &arandu_parser::FuncDecl,
    symbol: arandu_middle::SymbolId,
    formal_types: &[TypeId],
    return_type: TypeId,
) -> Result<(), Diagnostic> {
    // A method has no C ABI by itself, but `@Destructor` is the one method
    // whose entire purpose is releasing a resource: exporting it as
    // `void name(T *self)` is exactly the ownership contract C needs. Any
    // other method would need a receiver convention nobody wrote down.
    let is_destructor = type_check
        .type_info
        .destructors
        .values()
        .any(|destructor| *destructor == symbol);
    if matches!(declaration.name, FuncName::Method { .. }) && !is_destructor {
        return Err(Diagnostic::error(
            crate::DiagCode::T049InvalidFfiExport,
            "@Export is only valid on free functions and `@Destructor` methods; other methods have no C receiver convention",
            declaration.span,
        ));
    }
    if declaration.is_async {
        return Err(Diagnostic::error(
            crate::DiagCode::T049InvalidFfiExport,
            "@Export cannot be applied to an async function; the C ABI has no suspension point",
            declaration.span,
        ));
    }
    if type_check.type_info.generic_params.contains_key(&symbol) {
        return Err(Diagnostic::error(
            crate::DiagCode::T049InvalidFfiExport,
            "@Export requires a monomorphic function; add a concrete wrapper instead of exporting a generic",
            declaration.span,
        ));
    }

    let interner = &type_check.type_info.type_interner;
    let mut has_aggregate = false;
    let mut resolved_params = Vec::with_capacity(formal_types.len());
    for ty in formal_types {
        let resolved = interner.resolve(*ty);
        has_aggregate |= arandu_middle::layout::is_export_aggregate(&resolved);
        resolved_params.push(resolved);
    }
    let resolved_return = interner.resolve(return_type);
    // `Result<T, E>` leaves the boundary as a C status code plus an out
    // parameter (`E f(..., T *out)`), so it is neither a value return nor an
    // aggregate. The AMIR pass performs the rewrite; here we only validate
    // that the status and payload can cross the boundary.
    let status_return = match &resolved_return {
        arandu_middle::types::ArType::Result(ok, err) => Some((*ok, *err)),
        _ => None,
    };
    has_aggregate |= arandu_middle::layout::is_export_aggregate(&resolved_return);
    if has_aggregate {
        let target = &type_check.type_info.target_identity;
        // An empty identity means the driver did not configure a target (unit
        // tests and the pure semantic API). The backend enforces the same rule
        // with the real triple before emitting.
        if !target.arch.is_empty()
            && arandu_middle::layout::ExportAbi::for_target(
                &target.arch,
                &target.os,
                &target.triple,
            )
            .is_none()
        {
            return Err(Diagnostic::error(
                crate::DiagCode::T049InvalidFfiExport,
                format!(
                    "aggregates by value are not classified for target '{}'; pass scalars or pointers",
                    if target.triple.is_empty() {
                        &target.arch
                    } else {
                        &target.triple
                    }
                ),
                declaration.span,
            ));
        }
    }
    for (index, ty) in resolved_params.into_iter().enumerate() {
        let position = if index == 0 && is_destructor {
            arandu_middle::layout::FfiPosition::OwnedReceiver
        } else {
            arandu_middle::layout::FfiPosition::Parameter
        };
        if let Err(reason) = arandu_middle::layout::ffi_type_of(
            &ty,
            interner,
            type_check.type_info.as_ref(),
            position,
            0,
        ) {
            let span = declaration
                .params
                .get(index)
                .map_or(declaration.span, |param| param.span);
            return Err(Diagnostic::error(
                crate::DiagCode::T049InvalidFfiExport,
                format!("cannot export parameter {}: {reason}", index + 1),
                span,
            ));
        }
    }
    if let Some((ok, status)) = status_return {
        if let Some(reason) = c_status_type_error(interner, status) {
            return Err(Diagnostic::error(
                crate::DiagCode::T049InvalidFfiExport,
                format!("cannot export `Result` status: {reason}"),
                declaration.span,
            ));
        }
        if !matches!(interner.resolve(ok), arandu_middle::types::ArType::Void)
            && let Err(reason) = arandu_middle::layout::ffi_type_of(
                &interner.resolve(ok),
                interner,
                type_check.type_info.as_ref(),
                arandu_middle::layout::FfiPosition::Return,
                0,
            )
        {
            return Err(Diagnostic::error(
                crate::DiagCode::T049InvalidFfiExport,
                format!("cannot export `Result` success value: {reason}"),
                declaration.span,
            ));
        }
    } else if let Err(reason) = arandu_middle::layout::ffi_type_of(
        &resolved_return,
        interner,
        type_check.type_info.as_ref(),
        arandu_middle::layout::FfiPosition::Return,
        0,
    ) {
        return Err(Diagnostic::error(
            crate::DiagCode::T049InvalidFfiExport,
            format!("cannot export return type: {reason}"),
            declaration.span,
        ));
    }

    let export_name = declaration
        .attrs
        .iter()
        .filter_map(|attr| {
            crate::attributes::annotation_spec(&attr.name)
                .filter(|spec| spec.id == crate::attributes::AnnotationId::Export)
                .map(|_| attr)
        })
        .find_map(|attr| crate::attributes::attribute_string_arg(attr, pool))
        .unwrap_or_else(|| type_check.symbols.get(symbol).name.to_string());

    if let Some(reason) = reserved_export_name(&export_name) {
        return Err(Diagnostic::error(
            crate::DiagCode::T049InvalidFfiExport,
            format!(
                "exported symbol '{export_name}' {reason}; choose another name with `@Export(\"...\")`"
            ),
            declaration.span,
        ));
    }
    if type_check
        .symbols
        .host_function_names
        .iter()
        .any(|(other, name)| *other != symbol && name == export_name.as_str())
    {
        return Err(Diagnostic::error(
            crate::DiagCode::T049InvalidFfiExport,
            format!("exported symbol '{export_name}' collides with another host symbol"),
            declaration.span,
        ));
    }

    let symbols = type_check.symbols_mut();
    symbols
        .host_function_names
        .insert(symbol, crate::SmolStr::new(export_name));
    symbols.exported_functions.insert(symbol);
    Ok(())
}

/// Keywords of C23 and C++23. The generated header is valid C and is wrapped
/// in `extern "C"` for C++, so a prototype named after either breaks a
/// consumer at its first `#include`.
const C_FAMILY_KEYWORDS: &[&str] = &[
    "alignas",
    "alignof",
    "and",
    "and_eq",
    "asm",
    "auto",
    "bitand",
    "bitor",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "char16_t",
    "char32_t",
    "char8_t",
    "class",
    "co_await",
    "co_return",
    "co_yield",
    "compl",
    "concept",
    "const",
    "const_cast",
    "consteval",
    "constexpr",
    "constinit",
    "continue",
    "decltype",
    "default",
    "delete",
    "do",
    "double",
    "dynamic_cast",
    "else",
    "enum",
    "explicit",
    "export",
    "extern",
    "false",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "mutable",
    "namespace",
    "new",
    "noexcept",
    "not",
    "not_eq",
    "nullptr",
    "operator",
    "or",
    "or_eq",
    "private",
    "protected",
    "public",
    "register",
    "reinterpret_cast",
    "requires",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "static_assert",
    "static_cast",
    "struct",
    "switch",
    "template",
    "this",
    "thread_local",
    "throw",
    "true",
    "try",
    "typedef",
    "typeid",
    "typename",
    "typeof",
    "typeof_unqual",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "wchar_t",
    "while",
    "xor",
    "xor_eq",
];

/// Why a flat symbol cannot be published, or `None` when it can.
///
/// `ar_` is the compiler runtime namespace (`ar_rt_*`, `ar_str_concat`,
/// synthesized `ar_thread_capture_*`): exporting into it would interpose on,
/// or collide with, the host runtime at link time. `main` belongs to the
/// program entry, and `__x`/`_X` are reserved to the C implementation.
fn reserved_export_name(name: &str) -> Option<&'static str> {
    let mut chars = name.chars();
    let reserved_by_c = name.starts_with("__")
        || (chars.next() == Some('_') && chars.next().is_some_and(|ch| ch.is_ascii_uppercase()));
    if C_FAMILY_KEYWORDS.contains(&name) {
        Some("is a C or C++ keyword")
    } else if reserved_by_c {
        Some("is reserved to the C implementation (`__` or `_` + uppercase prefix)")
    } else if name.starts_with("ar_") {
        Some("uses the `ar_` prefix reserved for the Arandu runtime")
    } else if name == "main" {
        Some("is the program entry point")
    } else {
        None
    }
}

/// A C status code must have the same width on every target the object can be
/// linked for, so target-dependent integer types are refused.
fn c_status_type_error(interner: &TypeInterner, ty: TypeId) -> Option<String> {
    use crate::passes::type_checker::types::Primitive;
    match interner.resolve(ty) {
        ArType::Primitive(
            Primitive::I8
            | Primitive::I16
            | Primitive::I32
            | Primitive::I64
            | Primitive::U8
            | Primitive::U16
            | Primitive::U32
            | Primitive::U64,
        ) => None,
        ArType::Primitive(
            Primitive::Int | Primitive::Uint | Primitive::ISize | Primitive::USize,
        ) => Some(
            "the error type needs a fixed width; use `i32`/`u32` instead of \
                 `int`/`uint`/`isize`/`usize`"
                .to_owned(),
        ),
        _ => Some("the error type must be a fixed-width integer such as `u32`".to_owned()),
    }
}
