//! Flow-derived, hash-stable borrow interfaces for function returns.
//!
//! The solver is an abstract interpretation over the existing AMIR/OSSA.  It
//! does not decide whether a loan is live (that remains `borrow_facts`); it
//! projects the same provenance relation onto a function boundary so callers
//! can continue that analysis without inspecting the callee body.

use std::collections::{BTreeMap, BTreeSet};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::amir::{
    AmirFunc, AmirOperand, AmirPlace, AmirProgram, AmirProjection, AmirRvalue, AmirStmt,
    AmirTerminator, TempId,
};
use crate::types::{
    ArType, BorrowPath, BorrowPathSegment, BorrowSource, ReturnBorrowDependency,
    ReturnBorrowSummary,
};
use arandu_middle::type_context::AmirTypeContext;

type Origins = BTreeMap<BorrowPath, BTreeSet<BorrowSource>>;

/// Sentinel `parameter_index` representing a local variable whose storage
/// locus (`\lambda_store`) is promoted to `TaskArena` under Dual-Locus
/// semantics (RFC 0043). This allows the return-interface solver to recognize
/// that an aggregate return path is backed by valid arena storage (so it is
/// not rejected as an unproven stack borrow), while filtering it out of the
/// caller-visible formal parameter dependencies.
const DUAL_LOCUS_LOCAL_SOURCE: u32 = u32::MAX;

/// Sentinel `parameter_index` for storage that lives as long as the program:
/// a `static` or a `const` kept in static storage. A borrow of it is valid
/// for any caller, like Rust's `'static`, and is no caller dependency.
const STATIC_SOURCE: u32 = u32::MAX - 1;

/// A borrow-bearing result path for which no formal origin was demonstrated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprovenBorrowReturn {
    pub function: crate::SymbolId,
    pub result_path: BorrowPath,
}

/// Complete deterministic result of the interprocedural solver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BorrowInterfaceSolution {
    pub summaries: FxHashMap<crate::SymbolId, ReturnBorrowSummary>,
    pub unproven: Vec<UnprovenBorrowReturn>,
}

/// Derive return dependencies for every lowered function and annotate calls.
///
/// The least fixpoint starts with only external/signature-only contracts. A
/// recursive component therefore gains a dependency only when a real path in
/// the component introduces it. The finite domain is bounded by formal
/// parameters and structural borrow paths, so convergence is deterministic.
#[must_use]
pub fn solve_borrow_interfaces(
    program: &mut AmirProgram,
    type_info: &dyn AmirTypeContext,
) -> BorrowInterfaceSolution {
    solve_borrow_interfaces_with_layout(
        program,
        type_info,
        arandu_middle::layout::DataLayout::ptr_width(8),
    )
}

#[must_use]
pub fn solve_borrow_interfaces_with_layout(
    program: &mut AmirProgram,
    type_info: &dyn AmirTypeContext,
    data_layout: arandu_middle::layout::DataLayout,
) -> BorrowInterfaceSolution {
    let local_symbols = program
        .funcs
        .iter()
        .map(|function| function.symbol)
        .collect::<FxHashSet<_>>();
    let mut summaries = type_info
        .return_borrow_summaries()
        .iter()
        .filter(|(symbol, _)| !local_symbols.contains(symbol))
        .map(|(symbol, summary)| (*symbol, summary.clone()))
        .collect::<FxHashMap<_, _>>();

    let mut order = (0..program.funcs.len()).collect::<Vec<_>>();
    order.sort_by_key(|&index| {
        let symbol = program.funcs[index].symbol;
        (symbol.file_id, symbol.local_id.0)
    });

    // Each successful iteration adds at least one element from the finite
    // (function × result path × formal source) domain.
    let source_bound = program
        .funcs
        .iter()
        .map(|function| function.params.len().max(1))
        .sum::<usize>()
        .saturating_mul(arandu_middle::types::MAX_BORROW_PATHS)
        .max(1);
    for _ in 0..=source_bound {
        let mut changed = false;
        for &index in &order {
            let function = &program.funcs[index];
            let summary =
                infer_function_interface_with_layout(function, type_info, &summaries, data_layout)
                    .0;
            let old = summaries.get(&function.symbol);
            if old != Some(&summary) {
                summaries.insert(function.symbol, summary);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut unproven = Vec::new();
    for &index in &order {
        let function = &program.funcs[index];
        let (summary, missing) =
            infer_function_interface_with_layout(function, type_info, &summaries, data_layout);
        summaries.insert(function.symbol, summary);
        unproven.extend(missing.into_iter().map(|result_path| UnprovenBorrowReturn {
            function: function.symbol,
            result_path,
        }));
    }
    unproven.sort_by(|left, right| {
        (
            left.function.file_id,
            left.function.local_id.0,
            &left.result_path,
        )
            .cmp(&(
                right.function.file_id,
                right.function.local_id.0,
                &right.result_path,
            ))
    });
    unproven.dedup();

    for function in &mut program.funcs {
        apply_call_interfaces(function, &summaries);
    }

    summaries.retain(|_, summary| !summary.dependencies.is_empty());
    BorrowInterfaceSolution {
        summaries,
        unproven,
    }
}

/// One transfer in the canonical interprocedural solver. The caller owns
/// convergence; this function reads only this body and the supplied contracts.
pub fn infer_function_interface(
    function: &AmirFunc,
    type_info: &dyn AmirTypeContext,
    summaries: &FxHashMap<crate::SymbolId, ReturnBorrowSummary>,
) -> (ReturnBorrowSummary, Vec<BorrowPath>) {
    infer_function_interface_with_layout(
        function,
        type_info,
        summaries,
        arandu_middle::layout::DataLayout::ptr_width(8),
    )
}

fn infer_function_interface_with_layout(
    function: &AmirFunc,
    type_info: &dyn AmirTypeContext,
    summaries: &FxHashMap<crate::SymbolId, ReturnBorrowSummary>,
    data_layout: arandu_middle::layout::DataLayout,
) -> (ReturnBorrowSummary, Vec<BorrowPath>) {
    let expected = match type_info.may_borrow_paths(function.return_type) {
        Ok(expected) => expected,
        Err(_) => return (ReturnBorrowSummary::default(), vec![BorrowPath::root()]),
    };
    if expected.is_empty() {
        return (ReturnBorrowSummary::default(), Vec::new());
    }

    let mut temps = vec![Origins::new(); function.temps.len()];
    let mut locals = vec![Origins::new(); function.locals.len()];
    for (parameter_index, &temp) in function.params.iter().enumerate() {
        let Ok(parameter_index) = u32::try_from(parameter_index) else {
            continue;
        };
        let Some(parameter) = function.temps.get(temp.as_usize()) else {
            continue;
        };
        let Ok(paths) = type_info.may_borrow_paths(parameter.ty) else {
            continue;
        };
        for (path, _, _) in paths {
            temps[temp.as_usize()]
                .entry(path.clone())
                .or_default()
                .insert(BorrowSource {
                    parameter_index,
                    parameter_path: path.clone(),
                });
            if let Some(local_origins) = locals.get_mut(parameter_index as usize) {
                local_origins
                    .entry(path.clone())
                    .or_default()
                    .insert(BorrowSource {
                        parameter_index,
                        parameter_path: path,
                    });
            }
        }
    }

    let bound = function
        .temps
        .len()
        .saturating_add(function.locals.len())
        .saturating_mul(arandu_middle::types::MAX_BORROW_PATHS)
        .max(1);
    for _ in 0..=bound {
        let mut changed = false;
        for block in &function.blocks {
            for statement in function.block_stmts(block.id) {
                transfer_statement(
                    function,
                    statement,
                    type_info,
                    data_layout,
                    summaries,
                    &mut temps,
                    &mut locals,
                    &mut changed,
                );
            }
            transfer_terminator(function, &block.terminator, &mut temps, &mut changed);
        }
        if !changed {
            break;
        }
    }

    let returned = temps.first().cloned().unwrap_or_default();
    let mut summary = ReturnBorrowSummary::default();
    let mut missing = Vec::new();
    for (result_path, kind, required) in expected {
        let Some(raw_sources) = returned.get(&result_path).filter(|s| !s.is_empty()) else {
            if required {
                missing.push(result_path);
            }
            continue;
        };
        let sources = raw_sources
            .iter()
            .filter(|source| {
                source.parameter_index != DUAL_LOCUS_LOCAL_SOURCE
                    && source.parameter_index != STATIC_SOURCE
            })
            .cloned()
            .collect::<Vec<_>>();
        if !sources.is_empty() {
            summary.dependencies.push(ReturnBorrowDependency {
                result_path,
                sources,
                kind,
            });
        }
    }
    summary.canonicalize();
    (summary, missing)
}

/// Attach converged contracts without reading any callee body.
pub fn apply_call_interfaces(
    function: &mut AmirFunc,
    summaries: &FxHashMap<crate::SymbolId, ReturnBorrowSummary>,
) {
    let ids = function.stmts.iter_ids().collect::<Vec<_>>();
    for id in ids {
        if let Some(AmirStmt::Call {
            callee: AmirOperand::FunctionRef(symbol),
            return_borrow,
            ..
        }) = function.stmts.get_mut(id)
        {
            *return_borrow = summaries
                .get(symbol)
                .filter(|summary| !summary.dependencies.is_empty())
                .cloned();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn transfer_statement(
    function: &AmirFunc,
    statement: &AmirStmt,
    type_info: &dyn AmirTypeContext,
    data_layout: arandu_middle::layout::DataLayout,
    summaries: &FxHashMap<crate::SymbolId, ReturnBorrowSummary>,
    temps: &mut [Origins],
    locals: &mut [Origins],
    changed: &mut bool,
) {
    match statement {
        AmirStmt::Assign { lhs, rhs } => {
            let mut produced = match rhs {
                AmirRvalue::Use(operand) => operand_origins(*operand, temps),
                AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place) => {
                    borrowed_place_origins(function, place, type_info, data_layout, locals)
                }
                AmirRvalue::RelativeBorrow { local, .. } => {
                    locals.get(local.as_usize()).cloned().unwrap_or_default()
                }
                AmirRvalue::StaticAddr(_) => static_origins(function, *lhs, type_info),
                AmirRvalue::Load(place) if place.projections.is_empty() => locals
                    .get(place.local.as_usize())
                    .cloned()
                    .unwrap_or_default(),
                AmirRvalue::Load(place) => {
                    borrowed_place_origins(function, place, type_info, data_layout, locals)
                }
                AmirRvalue::Tuple { items } => {
                    aggregate_origins(items, temps, BorrowPathSegment::Tuple)
                }
                AmirRvalue::Array { items } => {
                    let mut output = Origins::new();
                    for operand in items {
                        prefix_origins(
                            &mut output,
                            &operand_origins(*operand, temps),
                            BorrowPathSegment::ArrayElement,
                        );
                    }
                    output
                }
                AmirRvalue::StructLiteral { fields, .. } => {
                    let mut output = Origins::new();
                    for (name, operand) in fields {
                        prefix_origins(
                            &mut output,
                            &operand_origins(*operand, temps),
                            BorrowPathSegment::Field(name.clone()),
                        );
                    }
                    output
                }
                AmirRvalue::EnumConstruct {
                    variant_tag,
                    payload: Some(payload),
                } => {
                    let segment = function
                        .temps
                        .get(lhs.as_usize())
                        .map(|temp| type_info.type_interner().resolve(temp.ty))
                        .and_then(|ty| match ty {
                            ArType::Option(_) if *variant_tag == 1 => {
                                Some(BorrowPathSegment::OptionSome)
                            }
                            ArType::Result(_, _) if *variant_tag == 0 => {
                                Some(BorrowPathSegment::ResultOk)
                            }
                            ArType::Result(_, _) if *variant_tag == 1 => {
                                Some(BorrowPathSegment::ResultErr)
                            }
                            _ => u32::try_from(*variant_tag)
                                .ok()
                                .map(BorrowPathSegment::Variant),
                        });
                    let mut output = Origins::new();
                    if let Some(segment) = segment {
                        prefix_origins(&mut output, &operand_origins(*payload, temps), segment);
                    }
                    output
                }
                AmirRvalue::FieldAccess { base, field } => {
                    let name = operand_temp(*base)
                        .and_then(|temp| function.temps.get(temp.as_usize()))
                        .and_then(|temp| field_name(type_info, temp.ty, *field));
                    name.map_or_else(Origins::new, |name| {
                        strip_prefix(
                            &operand_origins(*base, temps),
                            &BorrowPathSegment::Field(name),
                        )
                    })
                }
                AmirRvalue::EnumPayload {
                    value,
                    variant,
                    index,
                    ..
                } => {
                    let tag = type_info.enum_variant_tag(*variant).unwrap_or(0);
                    let base_ty = operand_temp(*value)
                        .and_then(|temp| function.temps.get(temp.as_usize()))
                        .map(|temp| type_info.type_interner().resolve(temp.ty));
                    let first = match base_ty {
                        Some(ArType::Option(_)) => BorrowPathSegment::OptionSome,
                        Some(ArType::Result(_, _)) if tag == 0 => BorrowPathSegment::ResultOk,
                        Some(ArType::Result(_, _)) => BorrowPathSegment::ResultErr,
                        _ => BorrowPathSegment::Variant(u32::try_from(tag).unwrap_or(u32::MAX)),
                    };
                    let origins = strip_prefix(&operand_origins(*value, temps), &first);
                    if matches!(base_ty, Some(ArType::Option(_) | ArType::Result(_, _))) {
                        origins
                    } else {
                        strip_prefix(
                            &origins,
                            &BorrowPathSegment::Payload(u32::try_from(*index).unwrap_or(u32::MAX)),
                        )
                    }
                }
                AmirRvalue::SliceView { owner, .. } | AmirRvalue::StrView { owner } => {
                    operand_origins(*owner, temps)
                }
                AmirRvalue::SliceSubslice { slice, .. } | AmirRvalue::SliceData(slice) => {
                    operand_origins(*slice, temps)
                }
                AmirRvalue::StrBytes { source } | AmirRvalue::StrSubslice { source, .. } => {
                    operand_origins(*source, temps)
                }
                AmirRvalue::Unary {
                    op: arandu_middle::ops::UnaryOp::Deref,
                    operand,
                } => operand_origins(*operand, temps),
                _ => Origins::new(),
            };
            if let Some(target) = temps.get_mut(lhs.as_usize()) {
                *changed |= merge_origins(target, &mut produced);
            }
        }
        AmirStmt::Store { lhs, rhs } if lhs.projections.is_empty() => {
            let mut source = operand_origins(*rhs, temps);
            if let Some(target) = locals.get_mut(lhs.local.as_usize()) {
                *changed |= merge_origins(target, &mut source);
            }
        }
        AmirStmt::Call {
            lhs: Some(lhs),
            callee: AmirOperand::FunctionRef(symbol),
            args,
            ..
        } => {
            let Some(summary) = summaries.get(symbol) else {
                return;
            };
            let mut output = Origins::new();
            for dependency in &summary.dependencies {
                for source in &dependency.sources {
                    let Ok(index) = usize::try_from(source.parameter_index) else {
                        continue;
                    };
                    let Some(argument) = args.get(index) else {
                        continue;
                    };
                    let argument_origins = operand_origins(*argument, temps);
                    let inherited = argument_origins
                        .get(&source.parameter_path)
                        .cloned()
                        .unwrap_or_default();
                    output
                        .entry(dependency.result_path.clone())
                        .or_default()
                        .extend(inherited);
                }
            }
            if let Some(target) = temps.get_mut(lhs.as_usize()) {
                *changed |= merge_origins(target, &mut output);
            }
        }
        _ => {}
    }
}

fn transfer_terminator(
    function: &AmirFunc,
    terminator: &AmirTerminator,
    temps: &mut [Origins],
    changed: &mut bool,
) {
    let mut transfer = |target: crate::amir::BlockId, args: &[AmirOperand]| {
        let Some(block) = function.blocks.get(target.as_usize()) else {
            return;
        };
        let block_params = function.block_params(block.params);
        for (parameter, argument) in block_params.iter().zip(args) {
            let mut source = operand_origins(*argument, temps);
            if let Some(target) = temps.get_mut(parameter.id.as_usize()) {
                *changed |= merge_origins(target, &mut source);
            }
        }
    };
    match terminator {
        AmirTerminator::Goto { target, args } => transfer(*target, args),
        AmirTerminator::Suspend { resume, args, .. } => transfer(*resume, args),
        AmirTerminator::Branch {
            if_true,
            true_args,
            if_false,
            false_args,
            ..
        } => {
            transfer(*if_true, true_args);
            transfer(*if_false, false_args);
        }
        AmirTerminator::SwitchInt {
            targets, otherwise, ..
        } => {
            for (_, target, args) in targets {
                transfer(*target, args);
            }
            transfer(otherwise.0, &otherwise.1);
        }
        AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
    }
}

fn operand_temp(operand: AmirOperand) -> Option<TempId> {
    match operand {
        AmirOperand::Copy(temp) | AmirOperand::Move(temp) => Some(temp),
        _ => None,
    }
}

fn operand_origins(operand: AmirOperand, temps: &[Origins]) -> Origins {
    operand_temp(operand)
        .and_then(|temp| temps.get(temp.as_usize()))
        .cloned()
        .unwrap_or_default()
}

fn aggregate_origins(
    operands: &[AmirOperand],
    temps: &[Origins],
    segment: impl Fn(u32) -> BorrowPathSegment,
) -> Origins {
    let mut output = Origins::new();
    for (index, operand) in operands.iter().enumerate() {
        let Ok(index) = u32::try_from(index) else {
            break;
        };
        prefix_origins(
            &mut output,
            &operand_origins(*operand, temps),
            segment(index),
        );
    }
    output
}

fn prefix_origins(output: &mut Origins, input: &Origins, segment: BorrowPathSegment) {
    for (path, origins) in input {
        let mut prefixed = smallvec::SmallVec::with_capacity(path.0.len() + 1);
        prefixed.push(segment.clone());
        prefixed.extend(path.0.iter().cloned());
        output
            .entry(BorrowPath(prefixed))
            .or_default()
            .extend(origins.iter().cloned());
    }
}

fn strip_prefix(input: &Origins, segment: &BorrowPathSegment) -> Origins {
    let mut output = Origins::new();
    for (path, origins) in input {
        if path.0.first() == Some(segment) {
            output
                .entry(BorrowPath(path.0[1..].into()))
                .or_default()
                .extend(origins.iter().cloned());
        } else if path.0.is_empty() {
            output
                .entry(BorrowPath::root())
                .or_default()
                .extend(origins.iter().cloned());
        }
    }
    output
}

fn merge_origins(target: &mut Origins, source: &mut Origins) -> bool {
    let mut changed = false;
    for (path, origins) in source.iter() {
        let target_origins = target.entry(path.clone()).or_default();
        let old_len = target_origins.len();
        target_origins.extend(origins.iter().cloned());
        changed |= target_origins.len() != old_len;
    }
    changed
}

/// Project a formal borrow origin to the exact place borrowed by an AMIR
/// `Borrow`/`BorrowMut`. Without stripping these structural projections,
/// returning `ref option_payload` could not be related to the caller's
/// `ref Option<T>` input (and nested borrowed payloads were misclassified as
/// ownerless).
/// Every borrow path of the storage a static address points at comes from
/// the program's static storage.
fn static_origins(
    function: &AmirFunc,
    address: arandu_middle::amir::TempId,
    type_info: &dyn AmirTypeContext,
) -> Origins {
    let Some(temp) = function.temps.get(address.as_usize()) else {
        return Origins::new();
    };
    let ArType::Ptr(pointee) = type_info.resolve_type_id(temp.ty) else {
        return Origins::new();
    };
    let Ok(paths) = type_info.may_borrow_paths(pointee) else {
        return Origins::new();
    };
    paths
        .into_iter()
        .map(|(path, _, _)| {
            let source = BorrowSource {
                parameter_index: STATIC_SOURCE,
                parameter_path: path.clone(),
            };
            (path, BTreeSet::from([source]))
        })
        .collect()
}

fn borrowed_place_origins(
    function: &AmirFunc,
    place: &AmirPlace,
    type_info: &dyn AmirTypeContext,
    data_layout: arandu_middle::layout::DataLayout,
    locals: &[Origins],
) -> Origins {
    let mut origins = locals
        .get(place.local.as_usize())
        .cloned()
        .unwrap_or_default();
    let Some(local) = function.locals.get(place.local.as_usize()) else {
        return Origins::new();
    };
    let mut current_ty = type_info.resolve_type_id(local.ty);
    for projection in &place.projections {
        let segment = match projection {
            AmirProjection::Deref => None,
            AmirProjection::Field(symbol) => {
                let resolved =
                    type_info.resolve_type_id(type_info.type_interner().intern(current_ty.clone()));
                let field = match resolved {
                    ArType::Named(owner, _) => {
                        type_info.get_struct_fields(owner).and_then(|fields| {
                            fields
                                .fields
                                .iter()
                                .find(|field| field.symbol == Some(*symbol))
                        })
                    }
                    _ => None,
                };
                if let Some(field) = field {
                    current_ty = type_info.resolve_type_id(field.ty);
                    Some(BorrowPathSegment::Field(field.name.clone()))
                } else {
                    None
                }
            }
            AmirProjection::Variant(tag) => match current_ty {
                ArType::Ref(inner) | ArType::RefMut(inner) | ArType::Ptr(inner) => {
                    current_ty = type_info.resolve_type_id(inner);
                    match current_ty {
                        ArType::Option(_) if *tag == 1 => Some(BorrowPathSegment::OptionSome),
                        ArType::Result(_, _) if *tag == 0 => Some(BorrowPathSegment::ResultOk),
                        ArType::Result(_, _) => Some(BorrowPathSegment::ResultErr),
                        ArType::Poll(_) if *tag == 0 => Some(BorrowPathSegment::PollReady),
                        ArType::Named(_, _) => {
                            u32::try_from(*tag).ok().map(BorrowPathSegment::Variant)
                        }
                        _ => None,
                    }
                }
                ArType::Option(_) if *tag == 1 => Some(BorrowPathSegment::OptionSome),
                ArType::Result(_, _) if *tag == 0 => Some(BorrowPathSegment::ResultOk),
                ArType::Result(_, _) => Some(BorrowPathSegment::ResultErr),
                ArType::Poll(_) if *tag == 0 => Some(BorrowPathSegment::PollReady),
                ArType::Named(_, _) => u32::try_from(*tag).ok().map(BorrowPathSegment::Variant),
                _ => None,
            },
            AmirProjection::Payload {
                index, field_ty, ..
            } => {
                let builtin_enum = matches!(
                    current_ty,
                    ArType::Option(_) | ArType::Result(_, _) | ArType::Poll(_)
                );
                current_ty = type_info.resolve_type_id(*field_ty);
                if builtin_enum {
                    None
                } else {
                    u32::try_from(*index).ok().map(BorrowPathSegment::Payload)
                }
            }
            AmirProjection::TupleField(index) => {
                let segment = u32::try_from(*index).ok().map(BorrowPathSegment::Tuple);
                if let ArType::Tuple(tuple) = current_ty {
                    current_ty = type_info
                        .type_interner()
                        .type_args(tuple)
                        .get(*index)
                        .copied()
                        .map(|ty| type_info.resolve_type_id(ty))
                        .unwrap_or(ArType::Error);
                }
                segment
            }
            AmirProjection::Index { .. } | AmirProjection::IndexConstant(_) => {
                let inner = match current_ty {
                    ArType::Array(_, inner)
                    | ArType::ConstArray(_, inner)
                    | ArType::Slice(inner)
                    | ArType::MutSlice(inner) => Some(inner),
                    _ => None,
                };
                if let Some(inner) = inner {
                    current_ty = type_info.resolve_type_id(inner);
                }
                Some(BorrowPathSegment::ArrayElement)
            }
        };
        if let Some(segment) = segment {
            origins = strip_prefix(&origins, &segment);
        }
    }
    if origins.is_empty()
        && crate::dual_locus::return_is_dual_locus_carrier(
            function,
            type_info.type_interner(),
            Some(type_info),
        )
        && crate::dual_locus::is_dual_locus_promotable(
            function,
            place.local,
            type_info.type_interner(),
            Some(type_info),
            data_layout,
        )
    {
        origins
            .entry(BorrowPath::root())
            .or_default()
            .insert(BorrowSource {
                parameter_index: DUAL_LOCUS_LOCAL_SOURCE,
                parameter_path: BorrowPath::root(),
            });
    }
    origins
}

fn field_name(
    type_info: &dyn AmirTypeContext,
    type_id: crate::types::TypeId,
    index: usize,
) -> Option<smol_str::SmolStr> {
    let mut resolved = type_info.type_interner().resolve(type_id);
    while let ArType::Ref(inner) | ArType::RefMut(inner) = resolved {
        resolved = type_info.type_interner().resolve(inner);
    }
    let ArType::Named(symbol, _) = resolved else {
        return None;
    };
    type_info
        .get_struct_fields(symbol)?
        .iter()
        .find(|f| f.index == index)
        .map(|f| f.name.clone())
}
