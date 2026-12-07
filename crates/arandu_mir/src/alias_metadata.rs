//! Produces backend-agnostic [`ProgramAliasMetadata`] from `FuncBorrowFacts` (`F2.2`),
//! `PlaceAliasAnalysis` (`OPT.3`), and `MemoryEffects` (`OPT.3`).

use std::collections::BTreeMap;

use arandu_middle::alias_metadata::{
    AliasScopeId, ExclusiveBorrowWindow, FuncAliasMetadata, FuncMemoryAttrs, ProgramAliasMetadata,
};

use crate::alias_analysis::{AliasResult, PlaceAliasAnalysis};
use crate::amir::{
    AmirFunc, AmirOperand, AmirPlace, AmirProgram, AmirProjection, AmirRvalue, AmirStmt,
    AmirTerminator, InstrId, LocalId, TempId,
};
use crate::borrow_facts::{LoanKind, analyze_borrow_facts_with_types};
use crate::layout::{StructLayoutProvider, instantiated_field_type};
use crate::memory_effects::stmt_memory_effects;
use crate::types::{ArType, Primitive, TypeId, TypeInterner};
use crate::{SymbolId, SymbolTable};

/// Computes deterministic alias scopes and memory attributes for every function in `program`.
#[must_use]
pub fn compute_program_alias_metadata(
    program: &AmirProgram,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> ProgramAliasMetadata {
    compute_program_alias_metadata_with_types(program, symbols, interner, None)
}

/// Computes deterministic alias scopes and memory attributes for every function in `program`,
/// using `types` (when provided) to inspect struct field immutability for `ref T` parameters
/// and inline fixed `[N]T` array projections, propagating proven summaries bottom-up across SCCs.
#[must_use]
pub fn compute_program_alias_metadata_with_types(
    program: &AmirProgram,
    symbols: &SymbolTable,
    interner: &TypeInterner,
    types: Option<&dyn StructLayoutProvider>,
) -> ProgramAliasMetadata {
    use std::collections::BTreeSet;

    let mut funcs_by_sym: BTreeMap<SymbolId, &AmirFunc> = BTreeMap::new();
    for func in &program.funcs {
        funcs_by_sym.insert(func.symbol, func);
    }

    // Build deterministic internal call graph (`caller -> callees`).
    let mut edges: BTreeMap<SymbolId, Vec<SymbolId>> = BTreeMap::new();
    let mut rev_edges: BTreeMap<SymbolId, Vec<SymbolId>> = BTreeMap::new();
    for (&sym, func) in &funcs_by_sym {
        let mut callees = BTreeSet::new();
        for block in &func.blocks {
            for stmt in func.block_stmts(block.id) {
                if let AmirStmt::Call {
                    callee: AmirOperand::FunctionRef(callee_sym),
                    ..
                } = stmt
                    && funcs_by_sym.contains_key(callee_sym)
                {
                    callees.insert(*callee_sym);
                }
            }
        }
        let callee_vec: Vec<SymbolId> = callees.into_iter().collect();
        for &c in &callee_vec {
            rev_edges.entry(c).or_default().push(sym);
        }
        edges.insert(sym, callee_vec);
    }

    // Deterministic Kosaraju SCCs (iterative DFS, O(V + E)) -> reverse yields callee-first order.
    let mut visited = BTreeSet::new();
    let mut postorder = Vec::with_capacity(funcs_by_sym.len());
    for &start in funcs_by_sym.keys() {
        if visited.contains(&start) {
            continue;
        }
        let mut stack: Vec<(SymbolId, usize)> = vec![(start, 0)];
        visited.insert(start);
        while let Some((node, idx)) = stack.last_mut() {
            let nbrs = edges.get(node).map_or(&[][..], Vec::as_slice);
            if *idx < nbrs.len() {
                let next = nbrs[*idx];
                *idx += 1;
                if visited.insert(next) {
                    stack.push((next, 0));
                }
            } else {
                postorder.push(*node);
                stack.pop();
            }
        }
    }

    let mut assigned = BTreeSet::new();
    let mut sccs_top_down: Vec<Vec<SymbolId>> = Vec::new();
    for &start in postorder.iter().rev() {
        if !assigned.insert(start) {
            continue;
        }
        let mut component = Vec::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            component.push(node);
            if let Some(nbrs) = rev_edges.get(&node) {
                for &next in nbrs {
                    if assigned.insert(next) {
                        stack.push(next);
                    }
                }
            }
        }
        component.sort();
        sccs_top_down.push(component);
    }

    // Process SCCs bottom-up (callees before callers); functions in cycles stay conservative
    // because intra-SCC peers are not in `known_attrs` yet.
    let mut known_attrs: BTreeMap<SymbolId, FuncMemoryAttrs> = BTreeMap::new();
    let mut funcs = BTreeMap::new();
    for component in sccs_top_down.into_iter().rev() {
        let mut scc_results = Vec::with_capacity(component.len());
        for sym in component {
            let func = funcs_by_sym[&sym];
            let meta = compute_func_alias_metadata(func, symbols, interner, types, &known_attrs);
            scc_results.push((sym, meta));
        }
        for (sym, meta) in scc_results {
            known_attrs.insert(sym, meta.memory_attrs.clone());
            funcs.insert(sym, meta);
        }
    }

    ProgramAliasMetadata { funcs }
}

fn operand_mentions_holder(
    op: &AmirOperand,
    holder_temps: &crate::BitSet<crate::amir::TempId>,
) -> bool {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => holder_temps.contains(*t),
        _ => false,
    }
}

fn place_is_deref_of_holder(
    place: &AmirPlace,
    holder_locals: &crate::BitSet<crate::amir::LocalId>,
) -> bool {
    place.projections.first() == Some(&AmirProjection::Deref) && holder_locals.contains(place.local)
}

fn type_is_deeply_immutable_for_ref(
    ty: TypeId,
    interner: &TypeInterner,
    types: Option<&dyn StructLayoutProvider>,
    depth: usize,
) -> bool {
    if depth > 16 {
        return false;
    }
    let resolved = interner.resolve(ty);
    match resolved {
        ArType::Void => true,
        ArType::Primitive(p) => !matches!(p, Primitive::Any),
        ArType::Vector(_) => true,
        ArType::Array(_, elem)
        | ArType::Slice(elem)
        | ArType::Option(elem)
        | ArType::Poll(elem)
        | ArType::Ref(elem) => type_is_deeply_immutable_for_ref(elem, interner, types, depth + 1),
        ArType::Result(ok, err) => {
            type_is_deeply_immutable_for_ref(ok, interner, types, depth + 1)
                && type_is_deeply_immutable_for_ref(err, interner, types, depth + 1)
        }
        ArType::Tuple(args) => interner
            .type_args(args)
            .iter()
            .copied()
            .all(|elem| type_is_deeply_immutable_for_ref(elem, interner, types, depth + 1)),
        ArType::Named(sym, _) => {
            let Some(provider) = types else {
                return false;
            };
            if provider.is_union(sym) {
                return false;
            }
            let Some(fields) = provider.get_struct_fields_for_type(&resolved, interner) else {
                return false;
            };
            !fields.fields.is_empty()
                && fields.fields.iter().all(|f| {
                    let f_ty =
                        instantiated_field_type(&resolved, f.name.as_str(), interner, provider)
                            .unwrap_or(f.ty);
                    type_is_deeply_immutable_for_ref(f_ty, interner, Some(provider), depth + 1)
                })
        }
        _ => false,
    }
}

fn operand_temp(op: &AmirOperand) -> Option<TempId> {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => Some(*t),
        _ => None,
    }
}

fn ref_param_never_escapes(func: &AmirFunc, param: TempId) -> bool {
    use std::collections::BTreeSet;

    if param == TempId::from_usize(0) {
        return false;
    }

    let mut tracked_temps = BTreeSet::new();
    tracked_temps.insert(param);
    let mut tracked_locals: BTreeSet<LocalId> = BTreeSet::new();

    let max_iters = func.stmts.payloads.len().saturating_add(2);
    for _ in 0..max_iters {
        let prev_temps = tracked_temps.len();
        let prev_locals = tracked_locals.len();

        for stmt in func.stmts.payloads.iter() {
            match stmt {
                AmirStmt::Store { lhs, rhs } => {
                    let rhs_is_tracked =
                        operand_temp(rhs).is_some_and(|t| tracked_temps.contains(&t));
                    if lhs.projections.is_empty() {
                        if rhs_is_tracked {
                            if lhs.local == LocalId::from_usize(0) {
                                return false;
                            }
                            tracked_locals.insert(lhs.local);
                        } else if tracked_locals.contains(&lhs.local) {
                            return false;
                        }
                    } else if rhs_is_tracked || tracked_locals.contains(&lhs.local) {
                        return false;
                    }
                }
                AmirStmt::Assign { lhs, rhs } => match rhs {
                    AmirRvalue::Use(op)
                        if operand_temp(op).is_some_and(|t| tracked_temps.contains(&t)) =>
                    {
                        if *lhs == TempId::from_usize(0) {
                            return false;
                        }
                        tracked_temps.insert(*lhs);
                    }
                    AmirRvalue::Load(place) if tracked_locals.contains(&place.local) => {
                        if place.projections.is_empty() {
                            if *lhs == TempId::from_usize(0) {
                                return false;
                            }
                            tracked_temps.insert(*lhs);
                        } else if place.projections.first() != Some(&AmirProjection::Deref) {
                            return false;
                        }
                    }
                    AmirRvalue::Borrow(place) if tracked_locals.contains(&place.local) => {
                        if place.projections.first() != Some(&AmirProjection::Deref)
                            || *lhs == TempId::from_usize(0)
                        {
                            return false;
                        }
                        tracked_temps.insert(*lhs);
                    }
                    AmirRvalue::Unary {
                        op: crate::ops::UnaryOp::Deref,
                        operand: base,
                    }
                    | AmirRvalue::Discriminant { value: base }
                    | AmirRvalue::EnumPayload { value: base, .. }
                    | AmirRvalue::FieldAccess { base, .. }
                    | AmirRvalue::Len(base)
                        if operand_temp(base).is_some_and(|t| tracked_temps.contains(&t)) => {}
                    AmirRvalue::IndexAccess { base, index, .. }
                        if operand_temp(base).is_some_and(|t| tracked_temps.contains(&t))
                            && operand_temp(index).is_none_or(|t| !tracked_temps.contains(&t)) => {}
                    _ => {
                        let mut escapes = false;
                        crate::amir::visit::for_each_stmt_operand(stmt, |op| {
                            if operand_temp(op).is_some_and(|t| tracked_temps.contains(&t)) {
                                escapes = true;
                            }
                        });
                        crate::amir::visit::for_each_rvalue_place(rhs, |place| {
                            if tracked_locals.contains(&place.local) {
                                escapes = true;
                            }
                        });
                        if escapes {
                            return false;
                        }
                    }
                },
                AmirStmt::Destroy(place) => {
                    if tracked_locals.contains(&place.local) && !place.projections.is_empty() {
                        return false;
                    }
                }
                _ => {
                    let mut escapes = false;
                    crate::amir::visit::for_each_stmt_operand(stmt, |op| {
                        if operand_temp(op).is_some_and(|t| tracked_temps.contains(&t)) {
                            escapes = true;
                        }
                    });
                    if escapes {
                        return false;
                    }
                }
            }
        }

        if tracked_temps.len() == prev_temps && tracked_locals.len() == prev_locals {
            break;
        }
    }

    for block in &func.blocks {
        let mut escapes = false;
        crate::amir::visit::for_each_terminator_operand(&block.terminator, |op| {
            if operand_temp(op).is_some_and(|t| tracked_temps.contains(&t)) {
                escapes = true;
            }
        });
        if escapes {
            return false;
        }
    }

    true
}

fn step_projection_type(
    ty: Option<TypeId>,
    proj: &AmirProjection,
    interner: &TypeInterner,
    symbols: &SymbolTable,
    types: Option<&dyn StructLayoutProvider>,
) -> Option<Option<TypeId>> {
    match proj {
        AmirProjection::Deref => None,
        AmirProjection::Index { .. } | AmirProjection::IndexConstant(_) => {
            let cur = ty?;
            match interner.resolve(cur) {
                ArType::Array(_, elem) | ArType::ConstArray(_, elem) => Some(Some(elem)),
                _ => None,
            }
        }
        AmirProjection::Field(field_sym) => {
            let next = ty.and_then(|cur| {
                let provider = types?;
                let field_name = symbols.try_get(*field_sym)?.name.as_str();
                instantiated_field_type(&interner.resolve(cur), field_name, interner, provider)
            });
            Some(next)
        }
        AmirProjection::TupleField(idx) => {
            let next = ty.and_then(|cur| match interner.resolve(cur) {
                ArType::Tuple(args) => interner.type_args(args).get(*idx).copied(),
                _ => None,
            });
            Some(next)
        }
        AmirProjection::Variant(_) | AmirProjection::Payload { .. } => Some(None),
    }
}

fn place_is_pure_stack_slot(
    place: &AmirPlace,
    func: &AmirFunc,
    interner: &TypeInterner,
    symbols: &SymbolTable,
    types: Option<&dyn StructLayoutProvider>,
    aa: &PlaceAliasAnalysis,
) -> bool {
    let Some(local_meta) = func.locals.get(place.local.as_usize()) else {
        return false;
    };
    if aa.is_address_taken(place.local) {
        return false;
    }
    let mut cur_ty = Some(local_meta.ty);
    for proj in &place.projections {
        let Some(next) = step_projection_type(cur_ty, proj, interner, symbols, types) else {
            return false;
        };
        cur_ty = next;
    }
    true
}

fn operand_is_pointer_like(op: &AmirOperand, func: &AmirFunc, interner: &TypeInterner) -> bool {
    let ty = match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => func.temps.get(t.as_usize()).map(|m| m.ty),
        AmirOperand::Constant(
            crate::amir::AmirConstant::Pool(_) | crate::amir::AmirConstant::Bool(_),
        ) => return false,
        AmirOperand::Constant(crate::amir::AmirConstant::Nil)
        | AmirOperand::FunctionRef(_)
        | AmirOperand::GlobalRef(_) => return true,
    };
    let Some(ty) = ty else {
        return true;
    };
    matches!(
        interner.resolve(ty),
        ArType::Ref(_)
            | ArType::RefMut(_)
            | ArType::Ptr(_)
            | ArType::Slice(_)
            | ArType::MutSlice(_)
    )
}

/// Returns `true` when every memory access in `func` targets either a local
/// stack slot (never dereferencing a loaded/indirect pointer) or a single-level
/// `Deref` of a `Ref`/`RefMut` parameter (including inline `[N]T` struct fields),
/// plus calls to already-proven `read_none` or `arg_mem_read_write` callees with
/// safe direct/stack pointer arguments.
fn function_touches_only_arg_and_stack_memory(
    func: &AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
    types: Option<&dyn StructLayoutProvider>,
    aa: &PlaceAliasAnalysis,
    known_attrs: &BTreeMap<SymbolId, FuncMemoryAttrs>,
) -> bool {
    let mut temp_defs = vec![0u32; func.temps.len()];
    let mut arg_ref_temps = vec![false; func.temps.len()];
    let mut use_sources: Vec<Option<TempId>> = vec![None; func.temps.len()];
    let mut borrow_sources: Vec<Option<AmirPlace>> = vec![None; func.temps.len()];
    let mut load_sources: Vec<Option<LocalId>> = vec![None; func.temps.len()];
    let mut local_direct_stores = vec![0u32; func.locals.len()];
    let mut local_init_temp: Vec<Option<TempId>> = vec![None; func.locals.len()];

    for &p in func
        .params
        .iter()
        .chain(func.receiver.iter().map(|r| &r.temp))
    {
        if let Some(meta) = func.temps.get(p.as_usize())
            && matches!(
                interner.resolve(meta.ty),
                ArType::Ref(_) | ArType::RefMut(_)
            )
        {
            arg_ref_temps[p.as_usize()] = true;
            temp_defs[p.as_usize()] = 1;
        }
    }

    for block in &func.blocks {
        if matches!(
            block.terminator,
            AmirTerminator::Suspend { .. } | AmirTerminator::Trap(_)
        ) {
            return false;
        }
        let mut has_global_ref = false;
        crate::amir::visit::for_each_terminator_operand(&block.terminator, |op| {
            if matches!(op, AmirOperand::GlobalRef(_)) {
                has_global_ref = true;
            }
        });
        if has_global_ref {
            return false;
        }
        for param in func.block_params(block.params) {
            if let Some(slot) = temp_defs.get_mut(param.id.as_usize()) {
                *slot += 1;
            }
        }
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Assign { lhs, rhs } => {
                    if let Some(slot) = temp_defs.get_mut(lhs.as_usize()) {
                        *slot += 1;
                    }
                    match rhs {
                        AmirRvalue::Use(AmirOperand::Copy(src) | AmirOperand::Move(src)) => {
                            if let Some(slot) = use_sources.get_mut(lhs.as_usize()) {
                                *slot = Some(*src);
                            }
                        }
                        AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place) => {
                            if let Some(slot) = borrow_sources.get_mut(lhs.as_usize()) {
                                *slot = Some(place.clone());
                            }
                        }
                        AmirRvalue::Load(place) if place.projections.is_empty() => {
                            if let Some(slot) = load_sources.get_mut(lhs.as_usize()) {
                                *slot = Some(place.local);
                            }
                        }
                        _ => {}
                    }
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => {
                    if let Some(slot) = temp_defs.get_mut(lhs.as_usize()) {
                        *slot += 1;
                    }
                }
                AmirStmt::Store { lhs, rhs } => {
                    if let Some(slot) = local_direct_stores.get_mut(lhs.local.as_usize())
                        && lhs.projections.is_empty()
                    {
                        *slot += 1;
                        if let AmirOperand::Copy(src) | AmirOperand::Move(src) = rhs {
                            local_init_temp[lhs.local.as_usize()] = Some(*src);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Propagate single-def `Use` copies from direct Ref/RefMut parameters.
    loop {
        let mut changed = false;
        for (idx, src_opt) in use_sources.iter().enumerate() {
            if !arg_ref_temps[idx]
                && temp_defs[idx] == 1
                && let Some(src) = src_opt
                && *arg_ref_temps.get(src.as_usize()).unwrap_or(&false)
            {
                arg_ref_temps[idx] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut arg_ref_locals = vec![false; func.locals.len()];
    for (li, &stores) in local_direct_stores.iter().enumerate() {
        if stores == 1
            && !aa.is_address_taken(LocalId::from_usize(li))
            && matches!(
                interner.resolve(func.locals[li].ty),
                ArType::Ref(_) | ArType::RefMut(_)
            )
            && local_init_temp[li]
                .is_some_and(|t| *arg_ref_temps.get(t.as_usize()).unwrap_or(&false))
        {
            arg_ref_locals[li] = true;
        }
    }

    let place_is_arg_or_stack = |place: &AmirPlace| -> bool {
        let Some(local_meta) = func.locals.get(place.local.as_usize()) else {
            return false;
        };
        let deref_count = place
            .projections
            .iter()
            .filter(|p| matches!(p, AmirProjection::Deref))
            .count();
        match deref_count {
            0 => {
                let mut cur_ty = Some(local_meta.ty);
                for proj in &place.projections {
                    let Some(next) = step_projection_type(cur_ty, proj, interner, symbols, types)
                    else {
                        return false;
                    };
                    cur_ty = next;
                }
                true
            }
            1 => {
                if place.projections.first() != Some(&AmirProjection::Deref)
                    || !*arg_ref_locals.get(place.local.as_usize()).unwrap_or(&false)
                {
                    return false;
                }
                let mut cur_ty = match interner.resolve(local_meta.ty) {
                    ArType::Ref(inner) | ArType::RefMut(inner) => Some(inner),
                    _ => return false,
                };
                for proj in &place.projections[1..] {
                    let Some(next) = step_projection_type(cur_ty, proj, interner, symbols, types)
                    else {
                        return false;
                    };
                    cur_ty = next;
                }
                true
            }
            _ => false,
        }
    };

    // Track temps whose pointer value is directly derived from `Ref`/`RefMut` args or stack slots.
    let mut safe_ptr_temps = arg_ref_temps.clone();
    loop {
        let mut changed = false;
        for idx in 0..func.temps.len() {
            if safe_ptr_temps[idx] || temp_defs[idx] != 1 {
                continue;
            }
            let safe = use_sources[idx]
                .is_some_and(|src| *safe_ptr_temps.get(src.as_usize()).unwrap_or(&false))
                || borrow_sources[idx]
                    .as_ref()
                    .is_some_and(&place_is_arg_or_stack)
                || load_sources[idx]
                    .is_some_and(|li| *arg_ref_locals.get(li.as_usize()).unwrap_or(&false));
            if safe {
                safe_ptr_temps[idx] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            let mut has_global = false;
            crate::amir::visit::for_each_stmt_operand(stmt, |op| {
                if matches!(op, AmirOperand::GlobalRef(_)) {
                    has_global = true;
                }
            });
            if has_global {
                return false;
            }

            if let AmirStmt::Call {
                callee: AmirOperand::FunctionRef(callee_sym),
                args,
                ..
            } = stmt
            {
                let Some(callee_attrs) = known_attrs.get(callee_sym) else {
                    return false;
                };
                if callee_attrs.read_none {
                    continue;
                }
                if callee_attrs.arg_mem_read_write {
                    let all_args_safe = args.iter().all(|arg| {
                        if !operand_is_pointer_like(arg, func, interner) {
                            return true;
                        }
                        match arg {
                            AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                                *safe_ptr_temps.get(t.as_usize()).unwrap_or(&false)
                            }
                            _ => false,
                        }
                    });
                    if all_args_safe {
                        continue;
                    }
                }
                return false;
            }

            let eff = stmt_memory_effects(stmt, Some(symbols));
            if eff.may_trap
                || eff.may_diverge
                || eff.allocates
                || eff.frees
                || eff.touches_gen_arena
            {
                return false;
            }
            match stmt {
                AmirStmt::Nop | AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) => {}
                AmirStmt::Store { lhs, .. } => {
                    if !place_is_arg_or_stack(lhs) {
                        return false;
                    }
                }
                AmirStmt::Assign { rhs, .. } => match rhs {
                    AmirRvalue::Use(_)
                    | AmirRvalue::Binary { .. }
                    | AmirRvalue::Select { .. }
                    | AmirRvalue::VectorOp { .. }
                    | AmirRvalue::VectorSelect { .. }
                    | AmirRvalue::VectorCompare { .. }
                    | AmirRvalue::VectorSplat { .. }
                    | AmirRvalue::VectorShuffle { .. }
                    | AmirRvalue::VectorExtractLane { .. }
                    | AmirRvalue::VectorInsertLane { .. }
                    | AmirRvalue::VectorBitmask { .. }
                    | AmirRvalue::FieldAccess { .. }
                    | AmirRvalue::StructLiteral { .. }
                    | AmirRvalue::Array { .. }
                    | AmirRvalue::Tuple { .. }
                    | AmirRvalue::Discriminant { .. }
                    | AmirRvalue::EnumPayload { .. }
                    | AmirRvalue::EnumConstruct { .. }
                    | AmirRvalue::Len(_)
                    | AmirRvalue::SliceData(_)
                    | AmirRvalue::SliceView { .. }
                    | AmirRvalue::SliceSubslice { .. }
                    | AmirRvalue::StrBytes { .. }
                    | AmirRvalue::StrSubslice { .. } => {}
                    AmirRvalue::Unary { op, .. } => {
                        if matches!(op, crate::ops::UnaryOp::Deref) {
                            return false;
                        }
                    }
                    AmirRvalue::Load(place) => {
                        if !place_is_arg_or_stack(place) {
                            return false;
                        }
                    }
                    AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place) => {
                        if !place_is_arg_or_stack(place) {
                            return false;
                        }
                    }
                    _ => return false,
                },
                AmirStmt::Call { .. }
                | AmirStmt::Destroy(_)
                | AmirStmt::Free(_)
                | AmirStmt::ArenaRewind(_) => return false,
            }
        }
    }
    true
}

fn compute_func_alias_metadata(
    func: &AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
    types: Option<&dyn StructLayoutProvider>,
    known_attrs: &BTreeMap<SymbolId, FuncMemoryAttrs>,
) -> FuncAliasMetadata {
    let aa = PlaceAliasAnalysis::analyze_with_types(func, interner);
    let facts = analyze_borrow_facts_with_types(func, interner);

    // --- 1. Whole-function memory attributes & noalias/readonly params ------
    let exported = symbols.is_exported(func.symbol);
    let mut no_alias_params = Vec::new();
    let mut read_only_params = Vec::new();
    if !exported {
        for &p in &func.params {
            if let Some(meta) = func.temps.get(p.as_usize()) {
                match interner.resolve(meta.ty) {
                    ArType::RefMut(_) => no_alias_params.push(p),
                    ArType::Ref(inner)
                        if type_is_deeply_immutable_for_ref(inner, interner, types, 0)
                            && ref_param_never_escapes(func, p) =>
                    {
                        read_only_params.push(p);
                    }
                    _ => {}
                }
            }
        }
    }

    let mut has_trap_or_suspend = false;
    let mut has_write_or_effect = false;
    let mut writes_caller_memory = false;
    let mut has_memory_read = false;

    for block in &func.blocks {
        if matches!(
            block.terminator,
            AmirTerminator::Suspend { .. } | AmirTerminator::Trap(_)
        ) {
            has_trap_or_suspend = true;
            if matches!(block.terminator, AmirTerminator::Suspend { .. }) {
                writes_caller_memory = true;
            }
            break;
        }
        for stmt in func.block_stmts(block.id) {
            match stmt {
                AmirStmt::Store { lhs, .. } => {
                    if !place_is_pure_stack_slot(lhs, func, interner, symbols, types, &aa) {
                        has_write_or_effect = true;
                        if lhs.projections.contains(&AmirProjection::Deref) {
                            writes_caller_memory = true;
                        }
                    }
                }
                AmirStmt::Destroy(_) | AmirStmt::Free(_) | AmirStmt::ArenaRewind(_) => {
                    has_write_or_effect = true;
                    writes_caller_memory = true;
                }
                AmirStmt::Assign { rhs, .. } => {
                    let eff = stmt_memory_effects(stmt, Some(symbols));
                    if eff.may_trap || eff.may_diverge || eff.allocates || eff.frees {
                        has_write_or_effect = true;
                    }
                    match rhs {
                        AmirRvalue::Load(place) => {
                            if !place_is_pure_stack_slot(place, func, interner, symbols, types, &aa)
                            {
                                has_memory_read = true;
                            }
                        }
                        AmirRvalue::StaticAddr(_)
                        | AmirRvalue::GenGet { .. }
                        | AmirRvalue::GenRemove { .. } => {
                            has_memory_read = true;
                            if matches!(rhs, AmirRvalue::GenRemove { .. }) {
                                has_write_or_effect = true;
                                writes_caller_memory = true;
                            }
                        }
                        AmirRvalue::GenInsert { .. }
                        | AmirRvalue::GenSet { .. }
                        | AmirRvalue::GenUpsert { .. } => {
                            has_write_or_effect = true;
                            writes_caller_memory = true;
                        }
                        AmirRvalue::ArenaAlloc { .. } | AmirRvalue::Alloc(_) => {
                            has_write_or_effect = true;
                        }
                        _ => {
                            if eff.global.reads() {
                                has_memory_read = true;
                            }
                            if eff.global.writes() {
                                has_write_or_effect = true;
                            }
                        }
                    }
                }
                AmirStmt::Call {
                    callee: AmirOperand::FunctionRef(callee_sym),
                    ..
                } if known_attrs.contains_key(callee_sym) => {
                    let callee_attrs = &known_attrs[callee_sym];
                    if callee_attrs.read_none {
                        // Zero observable memory effects.
                    } else if callee_attrs.read_only {
                        has_memory_read = true;
                    } else if callee_attrs.arg_mem_read_write {
                        has_memory_read = true;
                        has_write_or_effect = true;
                        writes_caller_memory = true;
                    } else {
                        has_write_or_effect = true;
                        writes_caller_memory = true;
                        has_memory_read = true;
                    }
                }
                AmirStmt::Call { .. } => {
                    let eff = stmt_memory_effects(stmt, Some(symbols));
                    if eff.may_trap
                        || eff.may_diverge
                        || eff.allocates
                        || eff.frees
                        || eff.global.writes()
                    {
                        has_write_or_effect = true;
                    }
                    if eff.global.writes() {
                        writes_caller_memory = true;
                    }
                    has_memory_read = true;
                }
                AmirStmt::Nop | AmirStmt::StorageLive(_) | AmirStmt::StorageDead(_) => {}
            }
        }
    }

    let pure_mem = !has_trap_or_suspend && !has_write_or_effect;
    let read_none = pure_mem && !has_memory_read;
    let read_only = pure_mem && has_memory_read;
    let arg_mem_read_write = !has_trap_or_suspend
        && !read_none
        && !read_only
        && writes_caller_memory
        && function_touches_only_arg_and_stack_memory(
            func,
            symbols,
            interner,
            types,
            &aa,
            known_attrs,
        );
    if !writes_caller_memory {
        for &p in &read_only_params {
            if !no_alias_params.contains(&p) {
                no_alias_params.push(p);
            }
        }
    }
    let memory_attrs = FuncMemoryAttrs {
        read_none,
        read_only,
        arg_mem_read_write,
        no_alias_params,
        read_only_params,
    };

    // --- 2. Exclusive borrow windows (`!alias.scope` / `!noalias`) ---------
    let mut windows = Vec::new();
    let mut stmt_alias_scopes: BTreeMap<InstrId, Vec<AliasScopeId>> = BTreeMap::new();
    let mut stmt_noalias_scopes: BTreeMap<InstrId, Vec<AliasScopeId>> = BTreeMap::new();
    let mut next_scope_id = 0u32;

    for block in &func.blocks {
        let sids: Vec<InstrId> = func.block_stmt_ids(block.id).collect();
        for (pos, &sid) in sids.iter().enumerate() {
            let AmirStmt::Assign {
                lhs: ref_temp,
                rhs: AmirRvalue::BorrowMut(borrow_place),
            } = func.stmt(sid)
            else {
                continue;
            };
            if !borrow_place.projections.is_empty()
                || func.locals.get(borrow_place.local.as_usize()).is_none()
            {
                continue;
            }
            let Some(loan) = facts.loans.iter().find(|l| {
                l.kind == LoanKind::Exclusive
                    && l.origin_block == block.id
                    && l.place_local == borrow_place.local
                    && l.holder_temps.contains(*ref_temp)
            }) else {
                continue;
            };

            // Determine intra-block window end: stop at global clobbers or after last use.
            let mut last_holder_pos = pos;
            for (look_pos, &look_sid) in sids.iter().enumerate().skip(pos + 1) {
                let look_stmt = func.stmt(look_sid);
                let mut touches_holder = false;
                crate::amir::visit::for_each_stmt_operand(look_stmt, |op| {
                    if operand_mentions_holder(op, &loan.holder_temps) {
                        touches_holder = true;
                    }
                });
                match look_stmt {
                    AmirStmt::Assign {
                        rhs: AmirRvalue::Load(p),
                        ..
                    }
                    | AmirStmt::Store { lhs: p, .. }
                        if place_is_deref_of_holder(p, &loan.holder_locals)
                            || p.local == borrow_place.local =>
                    {
                        touches_holder = true;
                    }
                    _ => {}
                }
                if touches_holder {
                    last_holder_pos = look_pos;
                }
                let eff = stmt_memory_effects(look_stmt, Some(symbols));
                let ends_window = match look_stmt {
                    AmirStmt::Call { .. } => eff.global.writes(),
                    AmirStmt::Free(_) | AmirStmt::ArenaRewind(_) => true,
                    AmirStmt::Destroy(p) if p.local == borrow_place.local => true,
                    _ => false,
                };
                if ends_window {
                    break;
                }
            }

            if last_holder_pos <= pos {
                continue;
            }

            let scope_id = AliasScopeId(next_scope_id);
            next_scope_id += 1;
            windows.push(ExclusiveBorrowWindow {
                scope_id,
                decl_block: block.id,
                decl_stmt: sid,
                owner_local: borrow_place.local,
                ref_temp: *ref_temp,
            });

            for &acc_sid in &sids[pos + 1..=last_holder_pos] {
                let acc_place = match func.stmt(acc_sid) {
                    AmirStmt::Assign {
                        rhs: AmirRvalue::Load(p),
                        ..
                    }
                    | AmirStmt::Store { lhs: p, .. } => p,
                    _ => continue,
                };
                if place_is_deref_of_holder(acc_place, &loan.holder_locals)
                    || aa.alias_places(acc_place, borrow_place) == AliasResult::MustAlias
                {
                    stmt_alias_scopes.entry(acc_sid).or_default().push(scope_id);
                } else if aa.alias_places(acc_place, borrow_place) == AliasResult::NoAlias {
                    stmt_noalias_scopes
                        .entry(acc_sid)
                        .or_default()
                        .push(scope_id);
                }
            }
        }
    }

    for list in stmt_alias_scopes.values_mut() {
        list.sort();
        list.dedup();
    }
    for list in stmt_noalias_scopes.values_mut() {
        list.sort();
        list.dedup();
    }

    FuncAliasMetadata {
        memory_attrs,
        windows,
        stmt_alias_scopes,
        stmt_noalias_scopes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirLocal, AmirPlace, AmirProjection, AmirStmtTable,
        AmirTemp, AmirTerminator, BlockId, LocalId, TempId,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::ops::BinaryOp;
    use crate::types::Primitive;
    use crate::{Span, SymbolKind};
    use smallvec::smallvec;

    #[test]
    fn computes_readnone_noalias_param_and_borrow_window_scopes() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let ref_mut_int = interner.intern(ArType::RefMut(int_ty));
        let span = Span::new(0, 0, 0);

        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let pure_sym = symbols
            .define(root, "pure_add", SymbolKind::Func, span)
            .unwrap();
        let win_sym = symbols
            .define(root, "borrow_win", SymbolKind::Func, span)
            .unwrap();

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mk_l = |id, ty| AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: false,
            symbol: None,
            span,
            use_span: None,
        };

        // Function 1: pure_add(a: int, b: int) -> a + b
        let mut st1 = AmirStmtTable::new();
        let mut r1 = DenseRange::empty();
        let s_add = st1.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: AmirOperand::Copy(TempId::from_usize(2)),
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s_add);
        let b1 = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r1,
            terminator: AmirTerminator::Return,
        }];
        let pure_fn = AmirFunc {
            symbol: pure_sym,
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1), TempId::from_usize(2)],
            locals: Vec::new(),
            temps: vec![mk_t(0, int_ty), mk_t(1, int_ty), mk_t(2, int_ty)],
            blocks: b1.clone(),
            block_params: Vec::new(),
            stmts: st1,
            cfg: compute_cfg_edges(&b1),
        };

        // Function 2: borrow_win(p: mut ref int) -> exclusive borrow of local 0 + disjoint read of local 1
        let mut st2 = AmirStmtTable::new();
        let mut r2 = DenseRange::empty();
        let l0 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };
        let l1 = AmirPlace {
            local: LocalId::from_usize(1),
            projections: smallvec![],
        };
        let r_ref_deref = AmirPlace {
            local: LocalId::from_usize(2),
            projections: smallvec![AmirProjection::Deref],
        };
        let s_bmut = st2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::BorrowMut(l0.clone()),
        });
        let s_store_ref = st2.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(2),
                projections: smallvec![],
            },
            rhs: AmirOperand::Copy(TempId::from_usize(2)),
        });
        let s_ld_l1 = st2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Load(l1),
        });
        let s_st_ref = st2.push(AmirStmt::Store {
            lhs: r_ref_deref,
            rhs: AmirOperand::Copy(TempId::from_usize(3)),
        });
        let s_ret = st2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Load(l0),
        });
        for s in [s_bmut, s_store_ref, s_ld_l1, s_st_ref, s_ret] {
            crate::amir::program::extend_block_range(&mut r2, s);
        }
        let b2 = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r2,
            terminator: AmirTerminator::Return,
        }];
        let win_fn = AmirFunc {
            symbol: win_sym,
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![mk_l(0, int_ty), mk_l(1, int_ty), mk_l(2, ref_mut_int)],
            temps: vec![
                mk_t(0, int_ty),
                mk_t(1, ref_mut_int),
                mk_t(2, ref_mut_int),
                mk_t(3, int_ty),
            ],
            blocks: b2.clone(),
            block_params: Vec::new(),
            stmts: st2,
            cfg: compute_cfg_edges(&b2),
        };

        let _unused = AmirConstant::Bool(true);
        let prog = AmirProgram {
            funcs: vec![pure_fn, win_fn],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };

        let meta = compute_program_alias_metadata(&prog, &symbols, &interner);
        let pure_meta = meta.for_func(pure_sym).unwrap();
        assert!(pure_meta.memory_attrs.read_none);
        assert!(!pure_meta.memory_attrs.read_only);
        assert!(pure_meta.memory_attrs.no_alias_params.is_empty());

        let win_meta = meta.for_func(win_sym).unwrap();
        assert_eq!(
            win_meta.memory_attrs.no_alias_params,
            vec![TempId::from_usize(1)]
        );
        assert_eq!(win_meta.windows.len(), 1);
        assert_eq!(win_meta.windows[0].decl_stmt, s_bmut);
        assert_eq!(
            win_meta.stmt_noalias_scopes[&s_ld_l1],
            vec![AliasScopeId(0)]
        );
        assert_eq!(win_meta.stmt_alias_scopes[&s_st_ref], vec![AliasScopeId(0)]);
        assert_eq!(win_meta.stmt_alias_scopes[&s_ret], vec![AliasScopeId(0)]);
    }

    #[test]
    fn readonly_params_for_immutable_ref_and_excludes_named_or_escaping() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let ref_int = interner.intern(ArType::Ref(int_ty));
        let span = Span::new(0, 0, 0);

        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let safe_sym = symbols
            .define(root, "read_ref_int", SymbolKind::Func, span)
            .unwrap();
        let named_sym = symbols
            .define(root, "MyLock", SymbolKind::Struct, span)
            .unwrap();
        let named_ref_sym = symbols
            .define(root, "read_ref_named", SymbolKind::Func, span)
            .unwrap();
        let esc_sym = symbols
            .define(root, "cast_ref_int", SymbolKind::Func, span)
            .unwrap();

        let named_ty = interner.intern(ArType::Named(named_sym, crate::hir::IndexRange::empty()));
        let ref_named = interner.intern(ArType::Ref(named_ty));

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mk_l = |id, ty| AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: true,
            symbol: None,
            span,
            use_span: None,
        };

        // 1. read_ref_int(p: ref int) -> *p
        let mut st_safe = AmirStmtTable::new();
        let mut r_safe = DenseRange::empty();
        let s1 = st_safe.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(1),
                projections: smallvec![],
            },
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let s2 = st_safe.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(1),
                projections: smallvec![AmirProjection::Deref],
            }),
        });
        for s in [s1, s2] {
            crate::amir::program::extend_block_range(&mut r_safe, s);
        }
        let b_safe = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r_safe,
            terminator: AmirTerminator::Return,
        }];
        let fn_safe = AmirFunc {
            symbol: safe_sym,
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![mk_l(0, int_ty), mk_l(1, ref_int)],
            temps: vec![mk_t(0, int_ty), mk_t(1, ref_int)],
            blocks: b_safe.clone(),
            block_params: Vec::new(),
            stmts: st_safe,
            cfg: compute_cfg_edges(&b_safe),
        };

        // 2. read_ref_named(p: ref MyLock) -> *p (opaque Named excluded!)
        let b_named = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let fn_named = AmirFunc {
            symbol: named_ref_sym,
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![],
            temps: vec![mk_t(0, int_ty), mk_t(1, ref_named)],
            blocks: b_named.clone(),
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg: compute_cfg_edges(&b_named),
        };

        // 3. call_ref_int(p: ref int) -> escapes via Call
        let mut st_esc = AmirStmtTable::new();
        let mut r_esc = DenseRange::empty();
        let se = st_esc.push(AmirStmt::Call {
            lhs: None,
            callee: AmirOperand::FunctionRef(esc_sym),
            args: smallvec![AmirOperand::Copy(TempId::from_usize(1))],
            return_borrow: None,
        });
        crate::amir::program::extend_block_range(&mut r_esc, se);
        let b_esc = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r_esc,
            terminator: AmirTerminator::Return,
        }];
        let fn_esc = AmirFunc {
            symbol: esc_sym,
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: vec![],
            temps: vec![mk_t(0, int_ty), mk_t(1, ref_int)],
            blocks: b_esc.clone(),
            block_params: Vec::new(),
            stmts: st_esc,
            cfg: compute_cfg_edges(&b_esc),
        };

        let prog = AmirProgram {
            funcs: vec![fn_safe, fn_named, fn_esc],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };

        let meta = compute_program_alias_metadata(&prog, &symbols, &interner);
        let safe_meta = meta.for_func(safe_sym).unwrap();
        assert_eq!(
            safe_meta.memory_attrs.read_only_params,
            vec![TempId::from_usize(1)]
        );
        assert_eq!(
            safe_meta.memory_attrs.no_alias_params,
            vec![TempId::from_usize(1)]
        );
        assert!(
            meta.for_func(named_ref_sym)
                .unwrap()
                .memory_attrs
                .read_only_params
                .is_empty()
        );
        assert!(
            meta.for_func(esc_sym)
                .unwrap()
                .memory_attrs
                .read_only_params
                .is_empty()
        );
    }

    #[test]
    fn readonly_params_for_deeply_immutable_struct_and_excludes_ptr_struct() {
        use crate::SymbolId;
        use crate::layout::{EnumPayloadShape, StructFieldInfo, StructFields};

        struct MapProvider {
            fields: std::collections::HashMap<SymbolId, StructFields>,
        }
        impl StructLayoutProvider for MapProvider {
            fn get_struct_fields(&self, sym: SymbolId) -> Option<&StructFields> {
                self.fields.get(&sym)
            }
            fn get_generic_params(&self, _: SymbolId) -> Option<&[SymbolId]> {
                None
            }
            fn get_enum_variants(&self, _: SymbolId) -> Option<Vec<EnumPayloadShape>> {
                None
            }
        }

        let interner = TypeInterner::new();
        let f64_ty = interner.intern(ArType::Primitive(Primitive::F64));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let ptr_u8_ty = interner.intern(ArType::Ptr(u8_ty));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let span = Span::new(0, 0, 0);

        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let point_sym = symbols
            .define(root, "Point", SymbolKind::Struct, span)
            .unwrap();
        let vec_sym = symbols
            .define(root, "VecLike", SymbolKind::Struct, span)
            .unwrap();
        let read_point_sym = symbols
            .define(root, "read_point", SymbolKind::Func, span)
            .unwrap();
        let read_vec_sym = symbols
            .define(root, "read_vec", SymbolKind::Func, span)
            .unwrap();

        let point_ty = interner.intern(ArType::Named(point_sym, crate::hir::IndexRange::empty()));
        let ref_point = interner.intern(ArType::Ref(point_ty));
        let vec_ty = interner.intern(ArType::Named(vec_sym, crate::hir::IndexRange::empty()));
        let ref_vec = interner.intern(ArType::Ref(vec_ty));

        let mut fields = std::collections::HashMap::new();
        fields.insert(
            point_sym,
            StructFields::from_entries([
                StructFieldInfo {
                    name: "x".into(),
                    symbol: None,
                    ty: f64_ty,
                    index: 0,
                },
                StructFieldInfo {
                    name: "y".into(),
                    symbol: None,
                    ty: f64_ty,
                    index: 1,
                },
            ]),
        );
        fields.insert(
            vec_sym,
            StructFields::from_entries([
                StructFieldInfo {
                    name: "data".into(),
                    symbol: None,
                    ty: ptr_u8_ty,
                    index: 0,
                },
                StructFieldInfo {
                    name: "len".into(),
                    symbol: None,
                    ty: usize_ty,
                    index: 1,
                },
            ]),
        );
        let provider = MapProvider { fields };

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let empty_bb = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let fn_point = AmirFunc {
            symbol: read_point_sym,
            return_type: f64_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: Vec::new(),
            temps: vec![mk_t(0, f64_ty), mk_t(1, ref_point)],
            blocks: empty_bb.clone(),
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg: compute_cfg_edges(&empty_bb),
        };
        let fn_vec = AmirFunc {
            symbol: read_vec_sym,
            return_type: usize_ty,
            receiver: None,
            params: vec![TempId::from_usize(1)],
            locals: Vec::new(),
            temps: vec![mk_t(0, usize_ty), mk_t(1, ref_vec)],
            blocks: empty_bb.clone(),
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg: compute_cfg_edges(&empty_bb),
        };
        let prog = AmirProgram {
            funcs: vec![fn_point, fn_vec],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };

        let meta =
            compute_program_alias_metadata_with_types(&prog, &symbols, &interner, Some(&provider));
        assert_eq!(
            meta.for_func(read_point_sym)
                .unwrap()
                .memory_attrs
                .read_only_params,
            vec![TempId::from_usize(1)]
        );
        assert!(
            meta.for_func(read_vec_sym)
                .unwrap()
                .memory_attrs
                .read_only_params
                .is_empty()
        );
    }

    #[test]
    fn arg_mem_read_write_accepts_direct_refmut_store_and_rejects_indirect_ptr_or_call() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let ptr_u8_ty = interner.intern(ArType::Ptr(u8_ty));
        let span = Span::new(0, 0, 0);

        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let mut_point_fn = symbols
            .define(root, "bump_point", SymbolKind::Func, span)
            .unwrap();
        let mut_vec_fn = symbols
            .define(root, "write_vec_buf", SymbolKind::Func, span)
            .unwrap();
        let call_fn = symbols
            .define(root, "calls_other", SymbolKind::Func, span)
            .unwrap();
        let extern_opaque_fn = symbols
            .define(root, "ext_opaque", SymbolKind::ExternFunc, span)
            .unwrap();
        let extern_call_fn = symbols
            .define(root, "calls_extern", SymbolKind::Func, span)
            .unwrap();
        let point_sym = symbols
            .define(root, "Point", SymbolKind::Struct, span)
            .unwrap();
        let vec_sym = symbols
            .define(root, "VecLike", SymbolKind::Struct, span)
            .unwrap();
        let x_sym = symbols.define(root, "x", SymbolKind::Field, span).unwrap();
        let data_sym = symbols
            .define(root, "data", SymbolKind::Field, span)
            .unwrap();

        let point_ty = interner.intern(ArType::Named(point_sym, crate::hir::IndexRange::empty()));
        let ref_mut_point = interner.intern(ArType::RefMut(point_ty));
        let vec_ty = interner.intern(ArType::Named(vec_sym, crate::hir::IndexRange::empty()));
        let ref_mut_vec = interner.intern(ArType::RefMut(vec_ty));

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mk_l = |id, ty| AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: false,
            symbol: None,
            span,
            use_span: None,
        };

        // 1. Direct `(*p).x = v`: MUST set `arg_mem_read_write = true`.
        let mut s1 = AmirStmtTable::new();
        let mut r1 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r1,
            s1.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r1,
            s1.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::smallvec![
                        AmirProjection::Deref,
                        AmirProjection::Field(x_sym),
                    ],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            }),
        );
        let b1 = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r1,
            terminator: AmirTerminator::Return,
        }];
        let fn_direct = AmirFunc {
            symbol: mut_point_fn,
            return_type: interner.intern(ArType::Void),
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![mk_l(0, ref_mut_point)],
            temps: vec![mk_t(0, ref_mut_point), mk_t(1, int_ty)],
            cfg: compute_cfg_edges(&b1),
            blocks: b1,
            block_params: Vec::new(),
            stmts: s1,
        };

        // 2. Indirect pointer deref (`tmp = (*v).data; l1 = tmp; *l1 = 1`): MUST be `false`.
        let mut s2 = AmirStmtTable::new();
        let mut r2 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r2,
            s2.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r2,
            s2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(2),
                rhs: AmirRvalue::Load(AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::smallvec![
                        AmirProjection::Deref,
                        AmirProjection::Field(data_sym),
                    ],
                }),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r2,
            s2.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(1),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(2)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r2,
            s2.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(1),
                    projections: smallvec::smallvec![AmirProjection::Deref],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            }),
        );
        let b2 = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r2,
            terminator: AmirTerminator::Return,
        }];
        let fn_indirect = AmirFunc {
            symbol: mut_vec_fn,
            return_type: interner.intern(ArType::Void),
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![mk_l(0, ref_mut_vec), mk_l(1, ptr_u8_ty)],
            temps: vec![mk_t(0, ref_mut_vec), mk_t(1, u8_ty), mk_t(2, ptr_u8_ty)],
            cfg: compute_cfg_edges(&b2),
            blocks: b2,
            block_params: Vec::new(),
            stmts: s2,
        };

        // 3. Internal call to `arg_mem_read_write` callee (`bump_point`): propagates `true`.
        let mut s3 = AmirStmtTable::new();
        let mut r3 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r3,
            s3.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r3,
            s3.push(AmirStmt::Call {
                lhs: None,
                callee: AmirOperand::FunctionRef(mut_point_fn),
                args: smallvec::smallvec![
                    AmirOperand::Copy(TempId::from_usize(0)),
                    AmirOperand::Copy(TempId::from_usize(1)),
                ],
                return_borrow: None,
            }),
        );
        let b3 = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r3,
            terminator: AmirTerminator::Return,
        }];
        let fn_call = AmirFunc {
            symbol: call_fn,
            return_type: interner.intern(ArType::Void),
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![mk_l(0, ref_mut_point)],
            temps: vec![mk_t(0, ref_mut_point), mk_t(1, int_ty)],
            cfg: compute_cfg_edges(&b3),
            blocks: b3,
            block_params: Vec::new(),
            stmts: s3,
        };

        // 4. Opaque extern call (`ext_opaque`): MUST remain `false`.
        let mut s4 = AmirStmtTable::new();
        let mut r4 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r4,
            s4.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r4,
            s4.push(AmirStmt::Call {
                lhs: None,
                callee: AmirOperand::FunctionRef(extern_opaque_fn),
                args: smallvec::smallvec![AmirOperand::Copy(TempId::from_usize(0))],
                return_borrow: None,
            }),
        );
        let b4 = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r4,
            terminator: AmirTerminator::Return,
        }];
        let fn_extern = AmirFunc {
            symbol: extern_call_fn,
            return_type: interner.intern(ArType::Void),
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![mk_l(0, ref_mut_point)],
            temps: vec![mk_t(0, ref_mut_point), mk_t(1, int_ty)],
            cfg: compute_cfg_edges(&b4),
            blocks: b4,
            block_params: Vec::new(),
            stmts: s4,
        };

        let prog = AmirProgram {
            funcs: vec![fn_direct, fn_indirect, fn_call, fn_extern],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        let meta = compute_program_alias_metadata(&prog, &symbols, &interner);
        assert!(
            meta.for_func(mut_point_fn)
                .unwrap()
                .memory_attrs
                .arg_mem_read_write
        );
        assert!(
            !meta
                .for_func(mut_vec_fn)
                .unwrap()
                .memory_attrs
                .arg_mem_read_write
        );
        assert!(
            meta.for_func(call_fn)
                .unwrap()
                .memory_attrs
                .arg_mem_read_write
        );
        assert!(
            !meta
                .for_func(extern_call_fn)
                .unwrap()
                .memory_attrs
                .arg_mem_read_write
        );
    }

    #[test]
    fn stack_local_store_load_read_none_and_exported_inline_array_arg_mem() {
        use crate::SymbolId;
        use crate::layout::{EnumPayloadShape, StructFieldInfo, StructFields};

        struct MapProvider {
            fields: std::collections::HashMap<SymbolId, StructFields>,
        }
        impl StructLayoutProvider for MapProvider {
            fn get_struct_fields(&self, sym: SymbolId) -> Option<&StructFields> {
                self.fields.get(&sym)
            }
            fn get_generic_params(&self, _: SymbolId) -> Option<&[SymbolId]> {
                None
            }
            fn get_enum_variants(&self, _: SymbolId) -> Option<Vec<EnumPayloadShape>> {
                None
            }
        }

        let interner = TypeInterner::new();
        let u32_ty = interner.intern(ArType::Primitive(Primitive::U32));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let arr_ty = interner.intern(ArType::Array(4, u32_ty));
        let span = Span::new(0, 0, 0);

        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let pure_fn = symbols
            .define(root, "stack_arith", SymbolKind::Func, span)
            .unwrap();
        let exp_fn = symbols
            .define(root, "c_abi_touch_arr", SymbolKind::Func, span)
            .unwrap();
        symbols.exported_functions.insert(exp_fn);
        let state_sym = symbols
            .define(root, "State", SymbolKind::Struct, span)
            .unwrap();
        let order_sym = symbols
            .define(root, "order", SymbolKind::Field, span)
            .unwrap();

        let state_ty = interner.intern(ArType::Named(state_sym, crate::hir::IndexRange::empty()));
        let ref_mut_state = interner.intern(ArType::RefMut(state_ty));

        let mut fields = std::collections::HashMap::new();
        fields.insert(
            state_sym,
            StructFields::from_entries([StructFieldInfo {
                name: "order".into(),
                symbol: Some(order_sym),
                ty: arr_ty,
                index: 0,
            }]),
        );
        let provider = MapProvider { fields };

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mk_l = |id, ty| AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: false,
            symbol: None,
            span,
            use_span: None,
        };

        // 1. Pure stack-local store + load -> read_none == true.
        let mut s_pure = AmirStmtTable::new();
        let mut r_pure = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_pure,
            s_pure.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r_pure,
            s_pure.push(AmirStmt::Assign {
                lhs: TempId::from_usize(1),
                rhs: AmirRvalue::Load(AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                }),
            }),
        );
        let b_pure = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r_pure,
            terminator: AmirTerminator::Return,
        }];
        let fn_pure = AmirFunc {
            symbol: pure_fn,
            return_type: u32_ty,
            receiver: None,
            params: vec![TempId::from_usize(0)],
            locals: vec![mk_l(0, u32_ty)],
            temps: vec![mk_t(0, u32_ty), mk_t(1, u32_ty)],
            cfg: compute_cfg_edges(&b_pure),
            blocks: b_pure,
            block_params: Vec::new(),
            stmts: s_pure,
        };

        // 2. `@Export` function writing `(*st).order[idx] = val` -> arg_mem_read_write == true,
        //    while `no_alias_params` / `read_only_params` remain empty for ABI safety.
        let mut s_exp = AmirStmtTable::new();
        let mut r_exp = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_exp,
            s_exp.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r_exp,
            s_exp.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::smallvec![
                        AmirProjection::Deref,
                        AmirProjection::Field(order_sym),
                        AmirProjection::IndexConstant(1),
                    ],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            }),
        );
        let b_exp = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r_exp,
            terminator: AmirTerminator::Return,
        }];
        let fn_exp = AmirFunc {
            symbol: exp_fn,
            return_type: interner.intern(ArType::Void),
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![mk_l(0, ref_mut_state)],
            temps: vec![mk_t(0, ref_mut_state), mk_t(1, u32_ty), mk_t(2, usize_ty)],
            cfg: compute_cfg_edges(&b_exp),
            blocks: b_exp,
            block_params: Vec::new(),
            stmts: s_exp,
        };

        let prog = AmirProgram {
            funcs: vec![fn_pure, fn_exp],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        let meta =
            compute_program_alias_metadata_with_types(&prog, &symbols, &interner, Some(&provider));
        assert!(meta.for_func(pure_fn).unwrap().memory_attrs.read_none);
        let exp_attrs = &meta.for_func(exp_fn).unwrap().memory_attrs;
        assert!(exp_attrs.arg_mem_read_write);
        assert!(exp_attrs.no_alias_params.is_empty());
        assert!(exp_attrs.read_only_params.is_empty());
    }

    #[test]
    fn scc_bottom_up_propagation_handles_chains_cycles_and_indirect_ptrs() {
        let interner = TypeInterner::new();
        let u32_ty = interner.intern(ArType::Primitive(Primitive::U32));
        let ptr_u32_ty = interner.intern(ArType::Ptr(u32_ty));
        let span = Span::new(0, 0, 0);

        let mut symbols = SymbolTable::new(0);
        let root = symbols.global_scope();
        let leaf_fn = symbols
            .define(root, "leaf", SymbolKind::Func, span)
            .unwrap();
        let mid_fn = symbols.define(root, "mid", SymbolKind::Func, span).unwrap();
        let top_fn = symbols.define(root, "top", SymbolKind::Func, span).unwrap();
        let rec_fn = symbols
            .define(root, "rec_loop", SymbolKind::Func, span)
            .unwrap();
        let writer_fn = symbols
            .define(root, "writer", SymbolKind::Func, span)
            .unwrap();
        let bad_caller_fn = symbols
            .define(root, "bad_caller", SymbolKind::Func, span)
            .unwrap();
        let box_sym = symbols
            .define(root, "Box", SymbolKind::Struct, span)
            .unwrap();
        let x_sym = symbols.define(root, "x", SymbolKind::Field, span).unwrap();
        let p_sym = symbols.define(root, "p", SymbolKind::Field, span).unwrap();

        let box_ty = interner.intern(ArType::Named(box_sym, crate::hir::IndexRange::empty()));
        let ref_mut_box = interner.intern(ArType::RefMut(box_ty));
        let ref_mut_u32 = interner.intern(ArType::RefMut(u32_ty));

        let mk_t = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span,
        };
        let mk_l = |id, ty| AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: false,
            symbol: None,
            span,
            use_span: None,
        };

        let make_single = |sym, params, locals, temps, ret_ty, stmts, r| AmirFunc {
            symbol: sym,
            return_type: ret_ty,
            receiver: None,
            params,
            locals,
            temps,
            cfg: compute_cfg_edges(&[AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r,
                terminator: AmirTerminator::Return,
            }]),
            blocks: vec![AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r,
                terminator: AmirTerminator::Return,
            }],
            block_params: Vec::new(),
            stmts,
        };

        // 2-hop pure chain: top -> mid -> leaf (leaf does stack store/load).
        let mut s_leaf = AmirStmtTable::new();
        let mut r_leaf = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_leaf,
            s_leaf.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        let f_leaf = make_single(
            leaf_fn,
            vec![TempId::from_usize(0)],
            vec![mk_l(0, u32_ty)],
            vec![mk_t(0, u32_ty)],
            u32_ty,
            s_leaf,
            r_leaf,
        );

        let mut s_mid = AmirStmtTable::new();
        let mut r_mid = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_mid,
            s_mid.push(AmirStmt::Call {
                lhs: Some(TempId::from_usize(1)),
                callee: AmirOperand::FunctionRef(leaf_fn),
                args: smallvec::smallvec![AmirOperand::Copy(TempId::from_usize(0))],
                return_borrow: None,
            }),
        );
        let f_mid = make_single(
            mid_fn,
            vec![TempId::from_usize(0)],
            vec![],
            vec![mk_t(0, u32_ty), mk_t(1, u32_ty)],
            u32_ty,
            s_mid,
            r_mid,
        );

        let mut s_top = AmirStmtTable::new();
        let mut r_top = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_top,
            s_top.push(AmirStmt::Call {
                lhs: Some(TempId::from_usize(1)),
                callee: AmirOperand::FunctionRef(mid_fn),
                args: smallvec::smallvec![AmirOperand::Copy(TempId::from_usize(0))],
                return_borrow: None,
            }),
        );
        let f_top = make_single(
            top_fn,
            vec![TempId::from_usize(0)],
            vec![],
            vec![mk_t(0, u32_ty), mk_t(1, u32_ty)],
            u32_ty,
            s_top,
            r_top,
        );

        // Self-recursive function: MUST stay conservative (`read_none == false`).
        let mut s_rec = AmirStmtTable::new();
        let mut r_rec = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_rec,
            s_rec.push(AmirStmt::Call {
                lhs: Some(TempId::from_usize(1)),
                callee: AmirOperand::FunctionRef(rec_fn),
                args: smallvec::smallvec![AmirOperand::Copy(TempId::from_usize(0))],
                return_borrow: None,
            }),
        );
        let f_rec = make_single(
            rec_fn,
            vec![TempId::from_usize(0)],
            vec![],
            vec![mk_t(0, u32_ty), mk_t(1, u32_ty)],
            u32_ty,
            s_rec,
            r_rec,
        );

        // Writer (`arg_mem_read_write = true`) + bad_caller passing indirect ptr loaded from `(*b).p`.
        let mut s_w = AmirStmtTable::new();
        let mut r_w = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_w,
            s_w.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r_w,
            s_w.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::smallvec![AmirProjection::Deref],
                },
                rhs: AmirOperand::Copy(TempId::from_usize(1)),
            }),
        );
        let f_writer = make_single(
            writer_fn,
            vec![TempId::from_usize(0), TempId::from_usize(1)],
            vec![mk_l(0, ref_mut_u32)],
            vec![mk_t(0, ref_mut_u32), mk_t(1, u32_ty)],
            interner.intern(ArType::Void),
            s_w,
            r_w,
        );

        let mut s_bad = AmirStmtTable::new();
        let mut r_bad = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r_bad,
            s_bad.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r_bad,
            s_bad.push(AmirStmt::Assign {
                lhs: TempId::from_usize(2),
                rhs: AmirRvalue::Load(AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::smallvec![
                        AmirProjection::Deref,
                        AmirProjection::Field(p_sym),
                    ],
                }),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r_bad,
            s_bad.push(AmirStmt::Call {
                lhs: None,
                callee: AmirOperand::FunctionRef(writer_fn),
                args: smallvec::smallvec![
                    AmirOperand::Copy(TempId::from_usize(2)),
                    AmirOperand::Copy(TempId::from_usize(1)),
                ],
                return_borrow: None,
            }),
        );
        let _ = x_sym;
        let f_bad = make_single(
            bad_caller_fn,
            vec![TempId::from_usize(0), TempId::from_usize(1)],
            vec![mk_l(0, ref_mut_box)],
            vec![mk_t(0, ref_mut_box), mk_t(1, u32_ty), mk_t(2, ptr_u32_ty)],
            interner.intern(ArType::Void),
            s_bad,
            r_bad,
        );

        // Intentionally supply functions in reverse order (`top`, `mid`, `leaf`) so SCC sort is exercised.
        let prog = AmirProgram {
            funcs: vec![f_top, f_mid, f_leaf, f_rec, f_bad, f_writer],
            literal_pool: Default::default(),
            extern_funcs: Default::default(),
            debug_bindings: Vec::new(),
            debug_blocks: Vec::new(),
            statics: Vec::new(),
        };
        let meta = compute_program_alias_metadata(&prog, &symbols, &interner);
        assert!(meta.for_func(leaf_fn).unwrap().memory_attrs.read_none);
        assert!(meta.for_func(mid_fn).unwrap().memory_attrs.read_none);
        assert!(meta.for_func(top_fn).unwrap().memory_attrs.read_none);
        assert!(!meta.for_func(rec_fn).unwrap().memory_attrs.read_none);
        assert!(
            meta.for_func(writer_fn)
                .unwrap()
                .memory_attrs
                .arg_mem_read_write
        );
        assert!(
            !meta
                .for_func(bad_caller_fn)
                .unwrap()
                .memory_attrs
                .arg_mem_read_write
        );
    }
}
