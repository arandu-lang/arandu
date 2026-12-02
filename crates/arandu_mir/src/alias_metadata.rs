//! Produces backend-agnostic [`ProgramAliasMetadata`] from `FuncBorrowFacts` (`F2.2`),
//! `PlaceAliasAnalysis` (`OPT.3`), and `MemoryEffects` (`OPT.3`).

use std::collections::BTreeMap;

use arandu_middle::alias_metadata::{
    AliasScopeId, ExclusiveBorrowWindow, FuncAliasMetadata, FuncMemoryAttrs, ProgramAliasMetadata,
};

use crate::SymbolTable;
use crate::alias_analysis::{AliasResult, PlaceAliasAnalysis};
use crate::amir::{
    AmirFunc, AmirOperand, AmirPlace, AmirProgram, AmirProjection, AmirRvalue, AmirStmt,
    AmirTerminator, InstrId,
};
use crate::borrow_facts::{LoanKind, analyze_borrow_facts_with_types};
use crate::memory_effects::stmt_memory_effects;
use crate::types::{ArType, TypeInterner};

/// Computes deterministic alias scopes and memory attributes for every function in `program`.
#[must_use]
pub fn compute_program_alias_metadata(
    program: &AmirProgram,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> ProgramAliasMetadata {
    let mut funcs = BTreeMap::new();
    for func in &program.funcs {
        funcs.insert(
            func.symbol,
            compute_func_alias_metadata(func, symbols, interner),
        );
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

fn compute_func_alias_metadata(
    func: &AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> FuncAliasMetadata {
    let aa = PlaceAliasAnalysis::analyze_with_types(func, interner);
    let facts = analyze_borrow_facts_with_types(func, interner);

    // --- 1. Whole-function memory attributes & noalias params ---------------
    let exported = symbols.is_exported(func.symbol);
    let mut no_alias_params = Vec::new();
    if !exported {
        for &p in &func.params {
            if let Some(meta) = func.temps.get(p.as_usize())
                && matches!(interner.resolve(meta.ty), ArType::RefMut(_))
            {
                no_alias_params.push(p);
            }
        }
    }

    let mut has_trap_or_suspend = false;
    let mut has_write_or_effect = false;
    let mut has_memory_read = false;

    for block in &func.blocks {
        if matches!(
            block.terminator,
            AmirTerminator::Suspend { .. } | AmirTerminator::Trap(_)
        ) {
            has_trap_or_suspend = true;
            break;
        }
        for stmt in func.block_stmts(block.id) {
            let eff = stmt_memory_effects(stmt, Some(symbols));
            if eff.may_trap || eff.may_diverge || eff.allocates || eff.frees || eff.global.writes()
            {
                has_write_or_effect = true;
            }
            if eff.global.reads() {
                has_memory_read = true;
            }
            match stmt {
                AmirStmt::Store { .. } | AmirStmt::Destroy(_) => {
                    has_write_or_effect = true;
                }
                AmirStmt::Assign { rhs, .. } => match rhs {
                    AmirRvalue::Load(_)
                    | AmirRvalue::StaticAddr(_)
                    | AmirRvalue::GenGet { .. }
                    | AmirRvalue::GenRemove { .. } => {
                        has_memory_read = true;
                    }
                    AmirRvalue::GenInsert { .. }
                    | AmirRvalue::GenSet { .. }
                    | AmirRvalue::GenUpsert { .. }
                    | AmirRvalue::ArenaAlloc { .. }
                    | AmirRvalue::Alloc(_) => {
                        has_write_or_effect = true;
                    }
                    _ => {}
                },
                AmirStmt::Call { .. } => {
                    if eff.global.writes() || eff.may_trap || eff.may_diverge {
                        has_write_or_effect = true;
                    }
                    has_memory_read = true;
                }
                _ => {}
            }
        }
    }

    let pure_mem = !has_trap_or_suspend && !has_write_or_effect;
    let memory_attrs = FuncMemoryAttrs {
        read_none: pure_mem && !has_memory_read,
        read_only: pure_mem && has_memory_read,
        no_alias_params,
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
}
