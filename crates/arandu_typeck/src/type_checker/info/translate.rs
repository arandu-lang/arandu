use smallvec::SmallVec;
use std::sync::Arc;

use super::super::types::{ArType, TypeId, TypeInterner};
use arandu_middle::hir::IndexRange;
use arandu_middle::layout::{StructFieldInfo, StructFields};

/// Re-intern `id` from `source` into `dest`, memoizing translated `TypeId`s in `cache`.
///
/// Sizing `cache` to `source.len()` avoids re-walking shared compound types
/// across HIR pool linking and [`super::TypeInfo::merge_from_with_cache`] without hashing.
pub fn reintern_type_cached(
    dest: &mut TypeInterner,
    source: &TypeInterner,
    id: TypeId,
    cache: &mut [Option<TypeId>],
) -> TypeId {
    let idx = id.as_usize();
    if let Some(Some(mapped)) = cache.get(idx).copied() {
        return mapped;
    }
    let ty = source.resolve(id);
    let translated = translate_type_cached(&ty, source, dest, cache);
    let mapped = dest.intern(translated);
    if let Some(slot) = cache.get_mut(idx) {
        *slot = Some(mapped);
    }
    mapped
}

/// Copy synthesized capture symbols and their field layouts into `dest`.
///
/// Generic instances such as `std.thread.spawn` live in another file. Their
/// monomorphization needs the capture struct, `run`, and the field types, and
/// must not merge the caller's expression-type vector.
pub fn import_closures(
    dest: &mut super::super::TypeCheckResult,
    src: &super::super::TypeCheckResult,
) {
    if src.type_info.closures.is_empty() && src.type_info.closure_temporaries.is_empty() {
        return;
    }
    let mut cache = vec![None; src.type_info.type_interner.len()];
    let syms = dest.symbols_mut();
    for symbol in src.symbols.iter() {
        if symbol.id.is_synthetic() {
            syms.ensure_visible(symbol.clone());
        }
    }
    for ((parent, member), method) in src.symbols.associated_members.iter() {
        if parent.is_synthetic() || method.is_synthetic() {
            syms.associated_members_mut()
                .insert((*parent, member.clone()), *method);
        }
    }
    for (symbol, name) in &src.symbols.host_function_names {
        if symbol.is_synthetic() {
            syms.host_function_names.insert(*symbol, name.clone());
        }
    }
    let declarations = src
        .type_info
        .decl_types
        .iter()
        .filter(|(symbol, _)| symbol.is_synthetic())
        .map(|(symbol, ty)| (*symbol, *ty))
        .collect::<Vec<_>>();
    let dest_ti = dest.type_info_mut();
    for (symbol, ty) in declarations {
        let translated = reintern_type_cached(
            &mut dest_ti.type_interner,
            &src.type_info.type_interner,
            ty,
            &mut cache,
        );
        dest_ti.record_decl_type(symbol, translated);
    }
    // The recipes let a unit declare the synthesized functions it calls.
    dest_ti.merge_closures(&src.type_info, &|symbol| symbol, &mut cache);
    for (span, temporary) in &src.type_info.closure_temporaries {
        let ty = reintern_type_cached(
            &mut dest_ti.type_interner,
            &src.type_info.type_interner,
            temporary.ty,
            &mut cache,
        );
        dest_ti.closure_temporaries.insert(
            *span,
            super::ClosureTemporary {
                local: temporary.local,
                ty,
            },
        );
    }
    // A closure over a value of generic type is generic over its item's
    // parameters; instances built elsewhere substitute them by these lists.
    let generics = src
        .type_info
        .generic_params
        .iter()
        .filter(|(symbol, _)| symbol.is_synthetic())
        .map(|(symbol, params)| (*symbol, params.clone()))
        .collect::<Vec<_>>();
    for (symbol, params) in generics {
        dest_ti.generic_params.entry(symbol).or_insert(params);
    }
    let owners = src
        .type_info
        .struct_fields
        .keys()
        .copied()
        .filter(|symbol| symbol.is_synthetic())
        .collect::<Vec<_>>();
    for owner in owners {
        if dest_ti.struct_fields.contains_key(&owner) {
            continue;
        }
        let Some(fields) = src.type_info.struct_fields.get(&owner) else {
            continue;
        };
        let translated = StructFields::from_entries(fields.iter().map(|field| StructFieldInfo {
            name: field.name.clone(),
            symbol: field.symbol,
            index: field.index,
            ty: reintern_type_cached(
                &mut dest_ti.type_interner,
                &src.type_info.type_interner,
                field.ty,
                &mut cache,
            ),
        }));
        dest_ti.struct_fields.insert(owner, Arc::new(translated));
    }
}

fn translate_type_args_cached(
    range: IndexRange,
    from: &TypeInterner,
    to: &mut TypeInterner,
    cache: &mut [Option<TypeId>],
) -> SmallVec<[TypeId; 8]> {
    if range.is_empty() {
        return SmallVec::new();
    }
    let old_args: SmallVec<[TypeId; 8]> = from.with_type_args(range, SmallVec::from_slice);
    let mut new_args = SmallVec::with_capacity(old_args.len());
    for arg_id in old_args {
        new_args.push(reintern_type_cached(to, from, arg_id, cache));
    }
    new_args
}

pub fn translate_type(ty: &ArType, from: &TypeInterner, to: &mut TypeInterner) -> ArType {
    translate_type_cached(ty, from, to, &mut [])
}

fn translate_type_cached(
    ty: &ArType,
    from: &TypeInterner,
    to: &mut TypeInterner,
    cache: &mut [Option<TypeId>],
) -> ArType {
    match ty {
        ArType::Primitive(p) => ArType::Primitive(*p),
        ArType::Named(id, args) => {
            if args.is_empty() {
                ArType::Named(*id, IndexRange::empty())
            } else {
                let new_args = translate_type_args_cached(*args, from, to, cache);
                ArType::named(*id, &new_args, to)
            }
        }
        ArType::Func(params, ret) => {
            let new_params = translate_type_args_cached(*params, from, to, cache);
            let new_ret = reintern_type_cached(to, from, *ret, cache);
            ArType::func(&new_params, new_ret, to)
        }
        ArType::Slice(inner) => ArType::Slice(reintern_type_cached(to, from, *inner, cache)),
        ArType::MutSlice(inner) => ArType::MutSlice(reintern_type_cached(to, from, *inner, cache)),
        ArType::Array(n, inner) => ArType::Array(*n, reintern_type_cached(to, from, *inner, cache)),
        ArType::ConstArray(param, inner) => {
            ArType::ConstArray(*param, reintern_type_cached(to, from, *inner, cache))
        }
        ArType::Const(value) => ArType::Const(*value),
        ArType::FrozenConst(value) => ArType::FrozenConst(Arc::clone(value)),
        ArType::ConstParam(param) => ArType::ConstParam(*param),
        ArType::Ptr(inner) => ArType::Ptr(reintern_type_cached(to, from, *inner, cache)),
        ArType::Ref(inner) => ArType::Ref(reintern_type_cached(to, from, *inner, cache)),
        ArType::RefMut(inner) => ArType::RefMut(reintern_type_cached(to, from, *inner, cache)),
        ArType::GenRef => ArType::GenRef,
        ArType::Tuple(items) => {
            if items.is_empty() {
                ArType::Tuple(IndexRange::empty())
            } else {
                let new_items = translate_type_args_cached(*items, from, to, cache);
                ArType::tuple(&new_items, to)
            }
        }
        ArType::Result(ok, err) => {
            let new_ok = reintern_type_cached(to, from, *ok, cache);
            let new_err = reintern_type_cached(to, from, *err, cache);
            ArType::Result(new_ok, new_err)
        }
        ArType::Option(inner) => ArType::Option(reintern_type_cached(to, from, *inner, cache)),
        ArType::Coroutine(inner) => {
            ArType::Coroutine(reintern_type_cached(to, from, *inner, cache))
        }
        ArType::Poll(inner) => ArType::Poll(reintern_type_cached(to, from, *inner, cache)),
        ArType::Range(inner) => ArType::Range(reintern_type_cached(to, from, *inner, cache)),
        ArType::Err => ArType::Err,
        ArType::Void => ArType::Void,
        ArType::Never => ArType::Never,
        // A variable is local to one interner's body check; one crossing to
        // another interner was never resolved and stays poison.
        ArType::Error | ArType::Infer(_) => ArType::Error,
        ArType::IntLiteral => ArType::IntLiteral,
        ArType::Vector(vector) => ArType::Vector(*vector),
        ArType::FloatLiteral => ArType::FloatLiteral,
    }
}
