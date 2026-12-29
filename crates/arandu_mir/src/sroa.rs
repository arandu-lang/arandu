//! Scalar Replacement of Aggregates (SROA) for AMIR.
//!
//! - **Phase A (cross-block dominated SSA forwarding):** propagates scalar
//!   operands from single-def `Copy` `StructLiteral`/`Tuple`/`Array`/
//!   `EnumConstruct` temporaries into dominated `FieldAccess`, constant
//!   `IndexAccess`, `Discriminant`, and `EnumPayload` reads. Because SSA `Copy`
//!   temps are immutable, intervening calls/stores/destroys do not invalidate
//!   Phase A forwarding.
//! - **Phase B (intra-block non-escaping local field forwarding):** tracks
//!   per-field values stored into non-address-taken, non-destroyed locals via
//!   single projections (`Field`, `TupleField`, `IndexConstant`) and forwards
//!   them into matching `Load` reads within the same basic block.
//!
//! Typed local scalarization is handled separately by `scalarize_locals`.

use crate::SymbolId;
use crate::alias_analysis::PlaceAliasAnalysis;
use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirProjection, AmirRvalue, AmirStmt, BlockId, Dominators,
    InstrId, LocalId, TempId,
};
use crate::literal_pool::{AmirLiteralPool, parse_int_literal};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Clone)]
enum AggDef {
    StructOrTuple(Vec<AmirOperand>),
    Array(Vec<AmirOperand>),
    Enum {
        tag: usize,
        payload: Option<AmirOperand>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FieldKey {
    FieldSym(SymbolId),
    TupleIdx(usize),
    ConstIdx(usize),
}

fn single_field_key(projections: &[AmirProjection]) -> Option<FieldKey> {
    match projections {
        [AmirProjection::Field(sym)] => Some(FieldKey::FieldSym(*sym)),
        [AmirProjection::TupleField(idx)] => Some(FieldKey::TupleIdx(*idx)),
        [AmirProjection::IndexConstant(idx)] => Some(FieldKey::ConstIdx(*idx)),
        _ => None,
    }
}

/// Applies intra-block SROA to `func` without external analysis context.
///
/// Returns `true` if any aggregate projection was resolved to a scalar operand.
#[cfg(test)]
pub fn sroa(func: &mut AmirFunc) -> bool {
    sroa_with_context(func, None, None, None, None)
}

/// Applies cross-block dominated SSA forwarding and intra-block non-escaping
/// local field forwarding to `func`.
pub(crate) fn sroa_with_context(
    func: &mut AmirFunc,
    doms: Option<&Dominators>,
    alias: Option<&PlaceAliasAnalysis>,
    mut pool: Option<&mut AmirLiteralPool>,
    interner: Option<&TypeInterner>,
) -> bool {
    let n_blocks = func.blocks.len();
    if n_blocks == 0 || func.stmts.is_empty() {
        return false;
    }

    let n_temps = func.temps.len();
    let mut definitions = vec![0usize; n_temps];
    let mut is_block_param = vec![false; n_temps];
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
            is_block_param[param.id.as_usize()] = true;
        }
        for stmt in func.block_stmts(block.id) {
            if let AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } = stmt {
                definitions[lhs.as_usize()] += 1;
            }
        }
    }

    // Track single-def Copy same-type alias chains (`t = Use(Copy/Move(u))`).
    let mut use_source: Vec<Option<TempId>> = vec![None; n_temps];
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

    // Phase A: collect immutable single-def Copy aggregate definitions.
    let mut agg_defs: FxHashMap<TempId, (BlockId, AggDef)> = FxHashMap::default();
    for bi in 0..n_blocks {
        let bid = BlockId::from_usize(bi);
        for stmt in func.block_stmts(bid) {
            let AmirStmt::Assign { lhs, rhs } = stmt else {
                continue;
            };
            if *lhs == TempId(0)
                || definitions[lhs.as_usize()] != 1
                || !func.temps[lhs.as_usize()].is_copy
            {
                continue;
            }
            match rhs {
                AmirRvalue::StructLiteral { fields, .. } => {
                    let ops: Vec<AmirOperand> = fields.iter().map(|(_, op)| *op).collect();
                    agg_defs.insert(*lhs, (bid, AggDef::StructOrTuple(ops)));
                }
                AmirRvalue::Tuple { items } => {
                    agg_defs.insert(*lhs, (bid, AggDef::StructOrTuple(items.clone())));
                }
                AmirRvalue::Array { items } => {
                    agg_defs.insert(*lhs, (bid, AggDef::Array(items.clone())));
                }
                AmirRvalue::EnumConstruct {
                    variant_tag,
                    payload,
                } => {
                    agg_defs.insert(
                        *lhs,
                        (
                            bid,
                            AggDef::Enum {
                                tag: *variant_tag,
                                payload: *payload,
                            },
                        ),
                    );
                }
                _ => {}
            }
        }
    }

    let mut rewrites: Vec<(InstrId, AmirStmt)> = Vec::new();
    let dominates = |def_bb: BlockId, use_bb: BlockId| -> bool {
        match doms {
            Some(d) => d.dominates(def_bb, use_bb),
            None => def_bb == use_bb,
        }
    };

    // Precompute locals that are safe for Phase B (never address-taken, never destroyed).
    let mut destroyed_locals: FxHashSet<LocalId> = FxHashSet::default();
    if alias.is_some() {
        for stmt in func.stmts.payloads.iter() {
            if let AmirStmt::Destroy(place) = stmt {
                destroyed_locals.insert(place.local);
            }
        }
    }

    let mut local_fields: FxHashMap<LocalId, FxHashMap<FieldKey, AmirOperand>> =
        FxHashMap::default();

    for bi in 0..n_blocks {
        local_fields.clear();
        let use_bb = BlockId::from_usize(bi);
        let stmt_ids: Vec<InstrId> = func.block_stmt_ids(use_bb).collect();
        for stmt_id in stmt_ids {
            match func.stmt(stmt_id) {
                AmirStmt::Store { lhs, rhs } => {
                    if let Some(aa) = alias {
                        let local = lhs.local;
                        if lhs.projections.is_empty() {
                            local_fields.remove(&local);
                            if !aa.is_address_taken(local)
                                && !destroyed_locals.contains(&local)
                                && let AmirOperand::Copy(t) | AmirOperand::Move(t) = rhs
                            {
                                let base = resolve_alias(*t);
                                if let Some((def_bb, agg)) = agg_defs.get(&base)
                                    && dominates(*def_bb, use_bb)
                                {
                                    let entry = local_fields.entry(local).or_default();
                                    match agg {
                                        AggDef::StructOrTuple(items) => {
                                            for (idx, op) in items.iter().enumerate() {
                                                if stable_operand(op, &definitions, func) {
                                                    entry.insert(FieldKey::TupleIdx(idx), *op);
                                                }
                                            }
                                        }
                                        AggDef::Array(items) => {
                                            for (idx, op) in items.iter().enumerate() {
                                                if stable_operand(op, &definitions, func) {
                                                    entry.insert(FieldKey::ConstIdx(idx), *op);
                                                }
                                            }
                                        }
                                        AggDef::Enum { .. } => {}
                                    }
                                }
                            }
                        } else if !aa.is_address_taken(local) && !destroyed_locals.contains(&local)
                        {
                            if let Some(key) = single_field_key(&lhs.projections) {
                                let entry = local_fields.entry(local).or_default();
                                if stable_operand(rhs, &definitions, func) {
                                    entry.insert(key, *rhs);
                                } else {
                                    entry.remove(&key);
                                }
                            } else {
                                local_fields.remove(&local);
                            }
                        }
                    }
                }
                AmirStmt::Destroy(place) => {
                    local_fields.remove(&place.local);
                }
                AmirStmt::StorageDead(local) => {
                    local_fields.remove(local);
                }
                AmirStmt::Assign { lhs, rhs } => {
                    let lhs_meta = &func.temps[lhs.as_usize()];
                    if !lhs_meta.is_copy {
                        continue;
                    }
                    let lhs_ty = lhs_meta.ty;
                    match rhs {
                        AmirRvalue::FieldAccess {
                            base: AmirOperand::Copy(t) | AmirOperand::Move(t),
                            field,
                        } => {
                            let base_temp = resolve_alias(*t);
                            if let Some((def_bb, AggDef::StructOrTuple(ops))) =
                                agg_defs.get(&base_temp)
                                && dominates(*def_bb, use_bb)
                                && let Some(op) = ops.get(*field)
                                && stable_operand(op, &definitions, func)
                                && operand_matches_type(op, lhs_ty, func, interner)
                            {
                                rewrites.push((
                                    stmt_id,
                                    AmirStmt::Assign {
                                        lhs: *lhs,
                                        rhs: AmirRvalue::Use(*op),
                                    },
                                ));
                            }
                        }
                        AmirRvalue::IndexAccess {
                            base,
                            index: AmirOperand::Constant(AmirConstant::Pool(lit_id)),
                            ..
                        } => {
                            if let Some(pool_ref) = pool.as_deref()
                                && let AmirOperand::Copy(t) | AmirOperand::Move(t) = base
                                && let crate::literal_pool::AmirLiteralEntry::Int(text) =
                                    pool_ref.get(*lit_id)
                                && let Some(idx_val) = parse_int_literal(text)
                                && let Ok(idx) = usize::try_from(idx_val)
                            {
                                let base_temp = resolve_alias(*t);
                                if let Some((def_bb, AggDef::Array(items))) =
                                    agg_defs.get(&base_temp)
                                    && dominates(*def_bb, use_bb)
                                    && let Some(op) = items.get(idx)
                                    && stable_operand(op, &definitions, func)
                                    && operand_matches_type(op, lhs_ty, func, interner)
                                {
                                    rewrites.push((
                                        stmt_id,
                                        AmirStmt::Assign {
                                            lhs: *lhs,
                                            rhs: AmirRvalue::Use(*op),
                                        },
                                    ));
                                }
                            }
                        }
                        AmirRvalue::Discriminant { value } => {
                            if let (Some(pool_mut), Some(interner_ref)) =
                                (pool.as_deref_mut(), interner)
                                && let ArType::Primitive(p) = interner_ref.resolve(lhs_ty)
                                && p.is_integer()
                                && let AmirOperand::Copy(t) | AmirOperand::Move(t) = value
                            {
                                let base_temp = resolve_alias(*t);
                                if let Some((def_bb, AggDef::Enum { tag, .. })) =
                                    agg_defs.get(&base_temp)
                                    && dominates(*def_bb, use_bb)
                                {
                                    let lit = pool_mut.intern_int(tag.to_string());
                                    rewrites.push((
                                        stmt_id,
                                        AmirStmt::Assign {
                                            lhs: *lhs,
                                            rhs: AmirRvalue::Use(AmirOperand::Constant(
                                                AmirConstant::Pool(lit),
                                            )),
                                        },
                                    ));
                                }
                            }
                        }
                        AmirRvalue::EnumPayload {
                            value: AmirOperand::Copy(t) | AmirOperand::Move(t),
                            index: 0,
                            ..
                        } => {
                            let base_temp = resolve_alias(*t);
                            if let Some((
                                def_bb,
                                AggDef::Enum {
                                    payload: Some(op), ..
                                },
                            )) = agg_defs.get(&base_temp)
                                && dominates(*def_bb, use_bb)
                                && stable_operand(op, &definitions, func)
                                && operand_matches_type(op, lhs_ty, func, interner)
                            {
                                rewrites.push((
                                    stmt_id,
                                    AmirStmt::Assign {
                                        lhs: *lhs,
                                        rhs: AmirRvalue::Use(*op),
                                    },
                                ));
                            }
                        }
                        AmirRvalue::Load(place) => {
                            if alias.is_some()
                                && let Some(key) = single_field_key(&place.projections)
                                && let Some(fields) = local_fields.get(&place.local)
                                && let Some(op) = fields.get(&key)
                                && stable_operand(op, &definitions, func)
                                && operand_matches_type(op, lhs_ty, func, interner)
                            {
                                rewrites.push((
                                    stmt_id,
                                    AmirStmt::Assign {
                                        lhs: *lhs,
                                        rhs: AmirRvalue::Use(*op),
                                    },
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    if !rewrites.is_empty() {
        for (stmt_id, new_stmt) in rewrites {
            if let Some(target) = func.stmts.get_mut(stmt_id) {
                *target = new_stmt;
            }
        }
        true
    } else {
        false
    }
}

fn stable_operand(operand: &AmirOperand, definitions: &[usize], func: &AmirFunc) -> bool {
    match operand {
        AmirOperand::Copy(temp) => {
            definitions[temp.as_usize()] <= 1 && func.temps[temp.as_usize()].is_copy
        }
        AmirOperand::Constant(_) | AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => true,
        AmirOperand::Move(_) => false,
    }
}

fn operand_matches_type(
    operand: &AmirOperand,
    lhs_ty: TypeId,
    func: &AmirFunc,
    interner: Option<&TypeInterner>,
) -> bool {
    match operand {
        AmirOperand::Copy(temp) | AmirOperand::Move(temp) => {
            func.temps[temp.as_usize()].ty == lhs_ty
        }
        AmirOperand::Constant(AmirConstant::Bool(_)) => match interner {
            Some(i) => matches!(i.resolve(lhs_ty), ArType::Primitive(Primitive::Bool)),
            None => true,
        },
        AmirOperand::Constant(AmirConstant::Nil) => match interner {
            Some(i) => matches!(i.resolve(lhs_ty), ArType::Ptr(_) | ArType::Option(_)),
            None => true,
        },
        AmirOperand::Constant(AmirConstant::Pool(_)) => {
            // Constants from literal pools are only safely forwarded when we
            // don't risk changing numeric/aggregate representation; allow when
            // interner is absent (legacy intra-block) or lhs is a scalar primitive.
            match interner {
                Some(i) => matches!(i.resolve(lhs_ty), ArType::Primitive(_)),
                None => true,
            }
        }
        AmirOperand::FunctionRef(_) | AmirOperand::GlobalRef(_) => match interner {
            Some(i) => matches!(i.resolve(lhs_ty), ArType::Func(_, _) | ArType::Ptr(_)),
            None => true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amir::{
        AmirBasicBlock, AmirLocal, AmirPlace, AmirStmtTable, AmirTemp, AmirTerminator,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use smallvec::smallvec;

    fn mk_temp(id: usize, ty: TypeId, is_copy: bool) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    fn mk_local(id: usize, ty: TypeId) -> AmirLocal {
        AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: true,
            symbol: Some(SymbolId::new(0, 10 + id as u32)),
            span: crate::Span::new(0, 0, 0),
            use_span: None,
        }
    }

    fn push_block(
        stmts: &mut AmirStmtTable,
        id: usize,
        items: Vec<AmirStmt>,
        terminator: AmirTerminator,
    ) -> AmirBasicBlock {
        let mut range = DenseRange::empty();
        for item in items {
            let sid = stmts.push(item);
            crate::amir::program::extend_block_range(&mut range, sid);
        }
        AmirBasicBlock {
            id: BlockId::from_usize(id),
            params: DenseRange::empty(),
            statements: range,
            terminator,
        }
    }

    #[test]
    fn cross_block_forwards_tuple_array_and_enum_across_call() {
        let interner = TypeInterner::new();
        let mut pool = AmirLiteralPool::default();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let pair_ty = interner.intern(ArType::tuple(&[i32_ty, i32_ty], &interner));
        let arr_ty = interner.intern(ArType::Array(2, i32_ty));
        let enum_ty = interner.intern(ArType::Option(i32_ty));
        let idx1 = pool.intern_int("1");

        let mut stmts = AmirStmtTable::new();
        let b0 = push_block(
            &mut stmts,
            0,
            vec![
                AmirStmt::Assign {
                    lhs: TempId(2),
                    rhs: AmirRvalue::Tuple {
                        items: vec![AmirOperand::Copy(TempId(1)), AmirOperand::Copy(TempId(1))],
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId(3),
                    rhs: AmirRvalue::Array {
                        items: vec![AmirOperand::Copy(TempId(1)), AmirOperand::Copy(TempId(1))],
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId(4),
                    rhs: AmirRvalue::EnumConstruct {
                        variant_tag: 1,
                        payload: Some(AmirOperand::Copy(TempId(1))),
                    },
                },
                AmirStmt::Call {
                    lhs: None,
                    callee: AmirOperand::FunctionRef(SymbolId::new(0, 50)),
                    args: smallvec![],
                    return_borrow: None,
                },
            ],
            AmirTerminator::Goto {
                target: BlockId(1),
                args: vec![],
            },
        );
        let b1 = push_block(
            &mut stmts,
            1,
            vec![
                AmirStmt::Assign {
                    lhs: TempId(5),
                    rhs: AmirRvalue::FieldAccess {
                        base: AmirOperand::Copy(TempId(2)),
                        field: 1,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId(6),
                    rhs: AmirRvalue::IndexAccess {
                        base: AmirOperand::Copy(TempId(3)),
                        index: AmirOperand::Constant(AmirConstant::Pool(idx1)),
                        in_bounds: true,
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId(7),
                    rhs: AmirRvalue::Discriminant {
                        value: AmirOperand::Copy(TempId(4)),
                    },
                },
                AmirStmt::Assign {
                    lhs: TempId(8),
                    rhs: AmirRvalue::EnumPayload {
                        value: AmirOperand::Copy(TempId(4)),
                        variant: SymbolId::new(0, 100),
                        variant_tag: 1,
                        field_ty: i32_ty,
                        tuple_ty: None,
                        index: 0,
                    },
                },
            ],
            AmirTerminator::Return,
        );
        let blocks = vec![b0, b1];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: i32_ty,
            receiver: None,
            params: vec![TempId(1)],
            locals: vec![],
            temps: vec![
                mk_temp(0, i32_ty, true),
                mk_temp(1, i32_ty, true),
                mk_temp(2, pair_ty, true),
                mk_temp(3, arr_ty, true),
                mk_temp(4, enum_ty, true),
                mk_temp(5, i32_ty, true),
                mk_temp(6, i32_ty, true),
                mk_temp(7, i32_ty, true),
                mk_temp(8, i32_ty, true),
            ],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        };
        let doms = Dominators::new(&func);
        assert!(sroa_with_context(
            &mut func,
            Some(&doms),
            None,
            Some(&mut pool),
            Some(&interner),
        ));
        let b1_stmts: Vec<_> = func.block_stmts(BlockId(1)).collect();
        assert!(matches!(
            b1_stmts[0],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(TempId(1))),
                ..
            }
        ));
        assert!(matches!(
            b1_stmts[1],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(TempId(1))),
                ..
            }
        ));
        assert!(matches!(
            b1_stmts[2],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Pool(_))),
                ..
            }
        ));
        assert!(matches!(
            b1_stmts[3],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(TempId(1))),
                ..
            }
        ));
    }

    #[test]
    fn forwards_nonescaping_local_field_store_to_load_and_rejects_unsafe_cases() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let f64_ty = interner.intern(ArType::Primitive(Primitive::F64));
        let pair_ty = interner.intern(ArType::tuple(&[i32_ty, i32_ty], &interner));

        let mut stmts = AmirStmtTable::new();
        let b0 = push_block(
            &mut stmts,
            0,
            vec![
                // Safe non-escaping local 0 field store -> load
                AmirStmt::Store {
                    lhs: AmirPlace {
                        local: LocalId(0),
                        projections: smallvec![AmirProjection::TupleField(0)],
                    },
                    rhs: AmirOperand::Copy(TempId(1)),
                },
                AmirStmt::Assign {
                    lhs: TempId(2),
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: LocalId(0),
                        projections: smallvec![AmirProjection::TupleField(0)],
                    }),
                },
                // Cross-type load from same field must NOT forward i32 into f64!
                AmirStmt::Assign {
                    lhs: TempId(3),
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: LocalId(0),
                        projections: smallvec![AmirProjection::TupleField(0)],
                    }),
                },
                // Address-taken local 1 must NOT forward
                AmirStmt::Assign {
                    lhs: TempId(4),
                    rhs: AmirRvalue::BorrowMut(AmirPlace {
                        local: LocalId(1),
                        projections: smallvec![],
                    }),
                },
                AmirStmt::Store {
                    lhs: AmirPlace {
                        local: LocalId(1),
                        projections: smallvec![AmirProjection::TupleField(0)],
                    },
                    rhs: AmirOperand::Copy(TempId(1)),
                },
                AmirStmt::Assign {
                    lhs: TempId(5),
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: LocalId(1),
                        projections: smallvec![AmirProjection::TupleField(0)],
                    }),
                },
                // Non-Copy local load (TempId(6)) must NOT forward
                AmirStmt::Assign {
                    lhs: TempId(6),
                    rhs: AmirRvalue::Load(AmirPlace {
                        local: LocalId(0),
                        projections: smallvec![AmirProjection::TupleField(0)],
                    }),
                },
            ],
            AmirTerminator::Return,
        );
        let blocks = vec![b0];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 2),
            return_type: i32_ty,
            receiver: None,
            params: vec![TempId(1)],
            locals: vec![mk_local(0, pair_ty), mk_local(1, pair_ty)],
            temps: vec![
                mk_temp(0, i32_ty, true),
                mk_temp(1, i32_ty, true),
                mk_temp(2, i32_ty, true),
                mk_temp(3, f64_ty, true),
                mk_temp(4, interner.intern(ArType::RefMut(pair_ty)), true),
                mk_temp(5, i32_ty, true),
                mk_temp(6, i32_ty, false),
            ],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        };
        let doms = Dominators::new(&func);
        let aa = PlaceAliasAnalysis::analyze_with_types(&func, &interner);
        assert!(sroa_with_context(
            &mut func,
            Some(&doms),
            Some(&aa),
            None,
            Some(&interner),
        ));
        let stmts_out: Vec<_> = func.block_stmts(BlockId(0)).collect();
        assert!(matches!(
            stmts_out[1],
            AmirStmt::Assign {
                rhs: AmirRvalue::Use(AmirOperand::Copy(TempId(1))),
                ..
            }
        ));
        assert!(matches!(
            stmts_out[2],
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(_),
                ..
            }
        ));
        assert!(matches!(
            stmts_out[5],
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(_),
                ..
            }
        ));
        assert!(matches!(
            stmts_out[6],
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(_),
                ..
            }
        ));
    }
}
