//! Split nonescaping Copy aggregate locals into independent scalar places.
//! Projections, mutation and joins retain ordinary Store/Load semantics. No
//! byte offsets or host layout assumptions enter the transform.
use crate::amir::{
    AmirFunc, AmirLocal, AmirOperand, AmirPlace, AmirProjection, AmirRvalue, AmirStmt,
    AmirStmtTable, LocalId, TempId,
};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};
use crate::{SymbolTable, layout::DenseRange};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
struct Literal {
    names: Vec<smol_str::SmolStr>,
    values: Vec<AmirOperand>,
}
struct Plan {
    names: Vec<smol_str::SmolStr>,
    types: Vec<Option<TypeId>>,
    slots: Vec<Option<LocalId>>,
}

fn scalar(ty: TypeId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(ty),
        ArType::Primitive(Primitive::Bool | Primitive::Char) | ArType::Vector(_)
    ) || matches!(interner.resolve(ty), ArType::Primitive(primitive) if primitive.is_numeric())
}
fn index(place: &AmirPlace, names: &[smol_str::SmolStr], symbols: &SymbolTable) -> Option<usize> {
    match place.projections.as_slice() {
        [AmirProjection::TupleField(index)] if *index < names.len() => Some(*index),
        [AmirProjection::Field(symbol)] => {
            let name = &symbols.try_get(*symbol)?.name;
            names.iter().position(|field| field == name)
        }
        _ => None,
    }
}

pub(crate) fn scalarize(
    func: &mut AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> bool {
    let mut definitions = vec![0usize; func.temps.len()];
    for &param in func
        .params
        .iter()
        .chain(func.receiver.iter().map(|r| &r.temp))
    {
        definitions[param.as_usize()] += 1;
    }
    for block in &func.blocks {
        for param in func.block_params(block.params) {
            definitions[param.id.as_usize()] += 1;
        }
    }
    for stmt in func.stmts.payloads.iter() {
        if let AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } = stmt {
            definitions[lhs.as_usize()] += 1;
        }
    }
    let mut literals = FxHashMap::<TempId, Literal>::default();
    for stmt in func.stmts.payloads.iter() {
        if let AmirStmt::Assign { lhs, rhs } = stmt {
            if definitions[lhs.as_usize()] != 1 || !func.temps[lhs.as_usize()].is_copy {
                continue;
            }
            let literal = match rhs {
                AmirRvalue::StructLiteral { fields, .. } => Literal {
                    names: fields.iter().map(|(name, _)| name.clone()).collect(),
                    values: fields.iter().map(|(_, operand)| *operand).collect(),
                },
                AmirRvalue::Tuple { items } => Literal {
                    names: (0..items.len())
                        .map(|index| index.to_string().into())
                        .collect(),
                    values: items.clone(),
                },
                _ => continue,
            };
            if literal.values.iter().all(|operand| match operand {
                AmirOperand::Copy(temp) | AmirOperand::Move(temp) => {
                    definitions[temp.as_usize()] <= 1
                        && func.temps[temp.as_usize()].is_copy
                        && scalar(func.temps[temp.as_usize()].ty, interner)
                }
                AmirOperand::Constant(_) => true,
                _ => false,
            }) {
                literals.insert(*lhs, literal);
            }
        }
    }

    // Track single-def Copy aliases (`t = Use(Copy/Move(u))`) so post-inlining
    // moves like `_29 = move _8; s6 = move _29` trace back to `_8 = Load(s0)`
    // or literal constructors.
    let mut use_source: Vec<Option<TempId>> = vec![None; func.temps.len()];
    let mut is_block_param = vec![false; func.temps.len()];
    for bp in &func.block_params {
        is_block_param[bp.id.as_usize()] = true;
    }
    for stmt in func.stmts.payloads.iter() {
        if let AmirStmt::Assign {
            lhs,
            rhs: AmirRvalue::Use(AmirOperand::Copy(src) | AmirOperand::Move(src)),
        } = stmt
            && *lhs != TempId(0)
            && definitions[lhs.as_usize()] == 1
            && func.temps[lhs.as_usize()].is_copy
            && func.temps[src.as_usize()].ty == func.temps[lhs.as_usize()].ty
            && !is_block_param[lhs.as_usize()]
        {
            use_source[lhs.as_usize()] = Some(*src);
        }
    }
    let resolve_alias = |mut temp: TempId| -> TempId {
        for _ in 0..use_source.len() {
            if let Some(next) = use_source.get(temp.as_usize()).copied().flatten() {
                temp = next;
            } else {
                break;
            }
        }
        temp
    };

    let snapshots: FxHashMap<_, _> = func
        .stmts
        .payloads
        .iter()
        .filter_map(|stmt| match stmt {
            AmirStmt::Assign {
                lhs,
                rhs: AmirRvalue::Load(place),
            } if *lhs != TempId(0)
                && place.projections.is_empty()
                && definitions[lhs.as_usize()] == 1
                && func.temps[lhs.as_usize()].is_copy =>
            {
                Some((*lhs, place.local))
            }
            _ => None,
        })
        .collect();

    let mut plans = BTreeMap::<usize, Plan>::new();
    let mut rejected = vec![false; func.locals.len()];
    let mut copy_edges: Vec<(usize, usize)> = Vec::new();
    for param in &func.block_params {
        rejected[param.local.as_usize()] = true;
    }
    for stmt in func.stmts.payloads.iter() {
        if let AmirStmt::Store { lhs, rhs } = stmt
            && lhs.projections.is_empty()
        {
            let resolved_temp = match rhs {
                AmirOperand::Copy(temp) | AmirOperand::Move(temp) => Some(resolve_alias(*temp)),
                _ => None,
            };
            if let Some(root) = resolved_temp
                && let Some(literal) = literals.get(&root)
            {
                if let Some(previous) = plans.get(&lhs.local.as_usize())
                    && previous.names != literal.names
                {
                    rejected[lhs.local.as_usize()] = true;
                }
                plans.entry(lhs.local.as_usize()).or_insert_with(|| Plan {
                    names: literal.names.clone(),
                    types: vec![None; literal.names.len()],
                    slots: vec![None; literal.names.len()],
                });
            } else if let Some(root) = resolved_temp
                && let Some(&src_local) = snapshots.get(&root)
                && src_local != lhs.local
            {
                copy_edges.push((src_local.as_usize(), lhs.local.as_usize()));
            } else {
                rejected[lhs.local.as_usize()] = true;
            }
        }
    }

    // Propagate plans and rejections across local-to-local Copy edges to fixpoint.
    let mut edge_changed = true;
    while edge_changed {
        edge_changed = false;
        for &(src, dst) in &copy_edges {
            if rejected[src] && !rejected[dst] {
                rejected[dst] = true;
                edge_changed = true;
            }
            if rejected[dst] && !rejected[src] {
                rejected[src] = true;
                edge_changed = true;
            }
            if let Some(src_names) = plans.get(&src).map(|p| p.names.clone()) {
                if let Some(dst_plan) = plans.get(&dst) {
                    if dst_plan.names != src_names {
                        rejected[src] = true;
                        rejected[dst] = true;
                    }
                } else if !rejected[src] && !rejected[dst] {
                    plans.insert(
                        dst,
                        Plan {
                            names: src_names,
                            types: vec![None; plans[&src].names.len()],
                            slots: vec![None; plans[&src].names.len()],
                        },
                    );
                    edge_changed = true;
                }
            }
        }
    }

    let mut required_fields: FxHashMap<TempId, BTreeSet<usize>> = FxHashMap::default();
    let mut snapshot_copies: FxHashMap<TempId, usize> = FxHashMap::default();
    let mut skipped_aliases: BTreeSet<TempId> = BTreeSet::default();
    for stmt in func.stmts.payloads.iter() {
        // Record aliases that point to a snapshot so we only keep them skipped if
        // every use of the alias is absorbed by FieldAccess or a scalarized Store.
        crate::amir::visit::for_each_stmt_operand(stmt, |operand| {
            let (AmirOperand::Copy(temp) | AmirOperand::Move(temp)) = operand else {
                return;
            };
            let root = resolve_alias(*temp);
            let Some(&local) = snapshots.get(&root) else {
                return;
            };
            let used_as_alias = *temp != root;
            if let AmirStmt::Assign { lhs, .. } = stmt
                && use_source[lhs.as_usize()].is_some()
                && resolve_alias(*lhs) == root
            {
                if used_as_alias {
                    skipped_aliases.insert(*temp);
                }
                return;
            }
            if let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::FieldAccess {
                        base: AmirOperand::Copy(base) | AmirOperand::Move(base),
                        field,
                    },
            } = stmt
                && base == temp
                && scalar(func.temps[lhs.as_usize()].ty, interner)
                && let Some(plan) = plans.get_mut(&local.as_usize())
                && *field < plan.types.len()
            {
                let ty = func.temps[lhs.as_usize()].ty;
                if plan.types[*field].is_some_and(|previous| previous != ty) {
                    rejected[local.as_usize()] = true;
                }
                plan.types[*field] = Some(ty);
                required_fields.entry(root).or_default().insert(*field);
                if used_as_alias {
                    skipped_aliases.insert(*temp);
                }
            } else if let AmirStmt::Store { lhs, rhs } = stmt
                && lhs.projections.is_empty()
                && matches!(rhs, AmirOperand::Copy(r) | AmirOperand::Move(r) if r == temp)
                && plans.contains_key(&lhs.local.as_usize())
                && plans.contains_key(&local.as_usize())
                && lhs.local != local
            {
                snapshot_copies.insert(root, local.as_usize());
                if used_as_alias {
                    skipped_aliases.insert(*temp);
                }
            } else {
                rejected[local.as_usize()] = true;
            }
        });
        match stmt {
            AmirStmt::Assign {
                lhs,
                rhs: AmirRvalue::Load(place),
            } => {
                if let Some(plan) = plans.get_mut(&place.local.as_usize()) {
                    if place.projections.is_empty() && snapshots.contains_key(lhs) {
                        // Each scalar field will be captured at this load,
                        // preserving Copy snapshots across later mutations.
                    } else if let Some(field) = index(place, &plan.names, symbols)
                        && scalar(func.temps[lhs.as_usize()].ty, interner)
                    {
                        let ty = func.temps[lhs.as_usize()].ty;
                        if plan.types[field].is_some_and(|previous| previous != ty) {
                            rejected[place.local.as_usize()] = true;
                        }
                        plan.types[field] = Some(ty);
                    } else {
                        rejected[place.local.as_usize()] = true;
                    }
                }
            }
            AmirStmt::Store { lhs, rhs } if !lhs.projections.is_empty() => {
                if let Some(plan) = plans.get(&lhs.local.as_usize())
                    && (index(lhs, &plan.names, symbols).is_none()
                        || !match rhs {
                            AmirOperand::Constant(_) => true,
                            AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                                func.temps[t.as_usize()].is_copy
                                    && scalar(func.temps[t.as_usize()].ty, interner)
                            }
                            _ => false,
                        })
                {
                    rejected[lhs.local.as_usize()] = true;
                }
            }
            AmirStmt::Assign { rhs, .. } => {
                crate::amir::visit::for_each_rvalue_place(rhs, |place| {
                    rejected[place.local.as_usize()] = true;
                });
                if let AmirRvalue::RelativeBorrow { local, .. } = rhs {
                    rejected[local.as_usize()] = true;
                }
            }
            AmirStmt::Destroy(place) => rejected[place.local.as_usize()] = true,
            _ => {}
        }
    }
    for block in &func.blocks {
        crate::amir::visit::for_each_terminator_operand(&block.terminator, |operand| {
            if let AmirOperand::Copy(temp) | AmirOperand::Move(temp) = operand {
                let root = resolve_alias(*temp);
                if let Some(local) = snapshots.get(&root) {
                    rejected[local.as_usize()] = true;
                }
            }
        });
    }

    // Re-propagate rejections and field types across Copy edges so copied fields get
    // matching scalar slots in both source and destination locals.
    let mut prop = true;
    while prop {
        prop = false;
        for &(src, dst) in &copy_edges {
            if rejected[src] && !rejected[dst] {
                rejected[dst] = true;
                prop = true;
            }
            if rejected[dst] && !rejected[src] {
                rejected[src] = true;
                prop = true;
            }
            if rejected[src] || rejected[dst] {
                continue;
            }
            let Some(src_types) = plans.get(&src).map(|p| p.types.clone()) else {
                continue;
            };
            let Some(dst_types) = plans.get(&dst).map(|p| p.types.clone()) else {
                continue;
            };
            for field in 0..src_types.len().min(dst_types.len()) {
                match (src_types[field], dst_types[field]) {
                    (Some(a), Some(b)) if a != b => {
                        rejected[src] = true;
                        rejected[dst] = true;
                        prop = true;
                    }
                    (None, Some(ty)) => {
                        if let Some(p) = plans.get_mut(&src) {
                            p.types[field] = Some(ty);
                            prop = true;
                        }
                    }
                    (Some(ty), None) => {
                        if let Some(p) = plans.get_mut(&dst) {
                            p.types[field] = Some(ty);
                            prop = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for (&root, &src_local) in &snapshot_copies {
        if let Some(plan) = plans.get(&src_local) {
            let entry = required_fields.entry(root).or_default();
            for (field, ty) in plan.types.iter().enumerate() {
                if ty.is_some() {
                    entry.insert(field);
                }
            }
        }
    }

    plans.retain(|local, plan| !rejected[*local] && plan.types.iter().any(Option::is_some));
    skipped_aliases.retain(|alias| {
        let root = resolve_alias(*alias);
        snapshots
            .get(&root)
            .is_some_and(|local| plans.contains_key(&local.as_usize()))
    });
    if plans.is_empty() {
        return false;
    }
    for (&local, plan) in &mut plans {
        for (field, ty) in plan.types.iter().enumerate() {
            if let Some(ty) = ty {
                let mut scalar_local: AmirLocal = func.locals[local].clone();
                scalar_local.id = LocalId::from_usize(func.locals.len());
                scalar_local.ty = *ty;
                // The rewrite below reads and writes these slots with real
                // Store/Load places that no later pass prunes, so they are
                // memory-backed (backends allocate a stack home for them).
                scalar_local.is_memory = true;
                scalar_local.symbol = None;
                plan.slots[field] = Some(scalar_local.id);
                func.locals.push(scalar_local);
            }
        }
    }
    let mut captured = FxHashMap::default();
    let mut snapshot_order: Vec<_> = snapshots.iter().collect();
    snapshot_order.sort_unstable_by_key(|(temp, _)| **temp);
    for (&temp, &local) in snapshot_order {
        if let Some(plan) = plans.get(&local.as_usize()) {
            let mut values = BTreeMap::new();
            for &field in required_fields.get(&temp).into_iter().flatten() {
                if let Some(ty) = plan.types[field] {
                    let mut scalar_temp = func.temps[temp.as_usize()].clone();
                    scalar_temp.id = TempId::from_usize(func.temps.len());
                    scalar_temp.ty = ty;
                    scalar_temp.is_nullable = false;
                    values.insert(field, scalar_temp.id);
                    func.temps.push(scalar_temp);
                }
            }
            captured.insert(temp, values);
        }
    }
    let mut table = AmirStmtTable::new();
    for block in &mut func.blocks {
        let start = table.len();
        for id in block.statements.iter_ids::<crate::amir::InstrId>() {
            let stmt = &func.stmts.payloads[id];
            match stmt {
                AmirStmt::Assign { lhs, .. } if skipped_aliases.contains(lhs) => {}
                AmirStmt::Store { lhs, rhs } if plans.contains_key(&lhs.local.as_usize()) => {
                    let plan = &plans[&lhs.local.as_usize()];
                    if lhs.projections.is_empty() {
                        if let AmirOperand::Copy(temp) | AmirOperand::Move(temp) = rhs {
                            let root = resolve_alias(*temp);
                            if let Some(literal) = literals.get(&root) {
                                for (field, slot) in plan.slots.iter().enumerate() {
                                    if let Some(local) = slot {
                                        table.push(AmirStmt::Store {
                                            lhs: AmirPlace {
                                                local: *local,
                                                projections: smallvec::SmallVec::new(),
                                            },
                                            rhs: literal.values[field],
                                        });
                                    }
                                }
                            } else if let Some(src_fields) = captured.get(&root) {
                                for (field, slot) in plan.slots.iter().enumerate() {
                                    if let Some(local) = slot
                                        && let Some(&src_temp) = src_fields.get(&field)
                                    {
                                        table.push(AmirStmt::Store {
                                            lhs: AmirPlace {
                                                local: *local,
                                                projections: smallvec::SmallVec::new(),
                                            },
                                            rhs: AmirOperand::Copy(src_temp),
                                        });
                                    }
                                }
                            }
                        }
                    } else if let Some(field) = index(lhs, &plan.names, symbols)
                        && let Some(local) = plan.slots[field]
                    {
                        table.push(AmirStmt::Store {
                            lhs: AmirPlace {
                                local,
                                projections: smallvec::SmallVec::new(),
                            },
                            rhs: *rhs,
                        });
                    }
                }
                AmirStmt::Assign {
                    lhs,
                    rhs: AmirRvalue::Load(place),
                } if plans.contains_key(&place.local.as_usize()) => {
                    let plan = &plans[&place.local.as_usize()];
                    if let Some(values) = captured.get(lhs) {
                        for (&field, value) in values {
                            if let Some(local) = plan.slots[field] {
                                table.push(AmirStmt::Assign {
                                    lhs: *value,
                                    rhs: AmirRvalue::Load(AmirPlace {
                                        local,
                                        projections: smallvec::SmallVec::new(),
                                    }),
                                });
                            }
                        }
                    } else if let Some(field) = index(place, &plan.names, symbols)
                        && let Some(local) = plan.slots[field]
                    {
                        table.push(AmirStmt::Assign {
                            lhs: *lhs,
                            rhs: AmirRvalue::Load(AmirPlace {
                                local,
                                projections: smallvec::SmallVec::new(),
                            }),
                        });
                    }
                }
                AmirStmt::Assign {
                    lhs,
                    rhs:
                        AmirRvalue::FieldAccess {
                            base: AmirOperand::Copy(base) | AmirOperand::Move(base),
                            field,
                        },
                } if captured.contains_key(&resolve_alias(*base)) => {
                    let root = resolve_alias(*base);
                    if let Some(temp) = captured[&root].get(field) {
                        table.push(AmirStmt::Assign {
                            lhs: *lhs,
                            rhs: AmirRvalue::Use(AmirOperand::Copy(*temp)),
                        });
                    }
                }
                AmirStmt::StorageLive(local) | AmirStmt::StorageDead(local)
                    if plans.contains_key(&local.as_usize()) => {}
                _ => {
                    table.push(stmt.clone());
                }
            }
        }
        block.statements = DenseRange::new(start, table.len() - start);
    }
    func.stmts = table;
    true
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::amir::{AmirBasicBlock, AmirConstant, AmirTemp, AmirTerminator, BlockId};
    use crate::literal_pool::AmirLiteralPool;
    use crate::{Span, SymbolKind};

    #[test]
    fn scalarizes_local_to_local_move_alias_chain() {
        let interner = TypeInterner::new();
        let f64_ty = interner.intern(ArType::Primitive(Primitive::Float));
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let vec3_ty = interner.intern(ArType::Tuple(
            interner.push_type_args(&[f64_ty, f64_ty, f64_ty]),
        ));
        let span = Span::new(0, 0, 0);
        let mut symbols = SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(scope, "probe", SymbolKind::Func, span)
            .expect("define probe");
        let mut pool = AmirLiteralPool::default();

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // s0 = Tuple(1.0, 2.0, 3.0) via _1
        let c1 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("1.0")));
        let c2 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("2.0")));
        let c3 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("3.0")));
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Tuple {
                items: vec![c1, c2, c3],
            },
        });
        let s1 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(1),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        // _2 = Load(s1); _3 = Move(_2); s2 = Move(_3)
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(1),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Use(AmirOperand::Move(TempId::from_usize(2))),
        });
        let s4 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(2),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Move(TempId::from_usize(3)),
        });
        // _4 = Load(s2); _5 = FieldAccess(Move(_4), 0)
        let s5 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(2),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let s6 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::FieldAccess {
                base: AmirOperand::Move(TempId::from_usize(4)),
                field: 0,
            },
        });
        let s7 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Pool(
                pool.intern_int("0"),
            ))),
        });
        for st in [s0, s1, s2, s3, s4, s5, s6, s7] {
            crate::amir::program::extend_block_range(&mut r0, st);
        }

        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r0,
            terminator: AmirTerminator::Return,
        }];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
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
        let mut func = AmirFunc {
            symbol: sym,
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: vec![mk_l(0, int_ty), mk_l(1, vec3_ty), mk_l(2, vec3_ty)],
            temps: vec![
                mk_t(0, int_ty),
                mk_t(1, vec3_ty),
                mk_t(2, vec3_ty),
                mk_t(3, vec3_ty),
                mk_t(4, vec3_ty),
                mk_t(5, f64_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        assert!(scalarize(&mut func, &symbols, &interner));
        let issues = crate::amir_validate::validate_amir_func(&func, &symbols, &interner);
        assert!(issues.is_empty(), "{issues:?}");
        // Verify local 1 and local 2 copy chain turned into scalar field loads/stores (no Tuple literal left).
        assert!(!func.stmts.payloads.iter().any(|st| matches!(
            st,
            AmirStmt::Store { lhs, .. } if lhs.local == LocalId::from_usize(2)
        )));
    }

    #[test]
    fn preserves_move_alias_def_when_other_local_is_scalarized_and_alias_owner_is_rejected() {
        let interner = TypeInterner::new();
        let f64_ty = interner.intern(ArType::Primitive(Primitive::Float));
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let vec3_ty = interner.intern(ArType::Tuple(
            interner.push_type_args(&[f64_ty, f64_ty, f64_ty]),
        ));
        let span = Span::new(0, 0, 0);
        let mut symbols = SymbolTable::new(0);
        let scope = symbols.global_scope();
        let sym = symbols
            .define(scope, "probe_rejected_alias", SymbolKind::Func, span)
            .expect("define probe");
        let sink_sym = symbols
            .define(scope, "sink", SymbolKind::Func, span)
            .expect("define sink");
        let mut pool = AmirLiteralPool::default();

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let c1 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("1.0")));
        let c2 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("2.0")));
        let c3 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_float("3.0")));

        // Local 1 is scalarized (Tuple literal + FieldAccess).
        let a0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Tuple {
                items: vec![c1, c2, c3],
            },
        });
        let a1 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(1),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let a2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(1),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let a3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::FieldAccess {
                base: AmirOperand::Move(TempId::from_usize(2)),
                field: 0,
            },
        });

        // Local 2 is copied into local 3 via a move-alias (_4 -> _5 -> store s3),
        // and local 2 is ALSO passed to a call via _6 so local 2 & 3 get rejected.
        let b0 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(2),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(1)),
        });
        let b1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(2),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let b2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Use(AmirOperand::Move(TempId::from_usize(4))),
        });
        let b3 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(3),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Move(TempId::from_usize(5)),
        });
        let b4 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(6),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(2),
                projections: smallvec::SmallVec::new(),
            }),
        });
        let b5 = stmts.push(AmirStmt::Call {
            lhs: None,
            callee: AmirOperand::FunctionRef(sink_sym),
            args: smallvec::smallvec![AmirOperand::Move(TempId::from_usize(6))],
            return_borrow: None,
        });
        let ret = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(0),
            rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Pool(
                pool.intern_int("0"),
            ))),
        });

        for st in [a0, a1, a2, a3, b0, b1, b2, b3, b4, b5, ret] {
            crate::amir::program::extend_block_range(&mut r0, st);
        }

        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            params: DenseRange::empty(),
            statements: r0,
            terminator: AmirTerminator::Return,
        }];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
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
        let mut func = AmirFunc {
            symbol: sym,
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: vec![
                mk_l(0, int_ty),
                mk_l(1, vec3_ty),
                mk_l(2, vec3_ty),
                mk_l(3, vec3_ty),
            ],
            temps: vec![
                mk_t(0, int_ty),
                mk_t(1, vec3_ty),
                mk_t(2, vec3_ty),
                mk_t(3, f64_ty),
                mk_t(4, vec3_ty),
                mk_t(5, vec3_ty),
                mk_t(6, vec3_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        assert!(scalarize(&mut func, &symbols, &interner));
        assert!(func.stmts.payloads.iter().any(|st| matches!(
            st,
            AmirStmt::Assign { lhs, .. } if *lhs == TempId::from_usize(5)
        )));
        assert!(crate::verify::verify_ssa(&func).is_ok());
    }
}
