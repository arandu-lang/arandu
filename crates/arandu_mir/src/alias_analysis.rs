//! Provenance-aware `PlaceAliasAnalysis` over AMIR (`OPT.3`).
//!
//! Computes `NoAlias` / `MustAlias` / `MayAlias` for [`AmirPlace`] pairs without
//! unsoundly assuming distinct base locals are disjoint after a `Deref`.

use crate::SymbolId;
use crate::amir::{
    AmirFunc, AmirOperand, AmirPlace, AmirProjection, AmirRvalue, AmirStmt, AmirTerminator,
    InstrId, LocalId, TempId, for_each_rvalue_place,
};
use crate::types::{ArType, TypeInterner};

/// Underlying memory object root inferred for a pointer/reference SSA value or local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProvenanceRoot {
    /// Address originates from `&local` / `&mut local` or `RelativeBorrow(local)`.
    Local(LocalId),
    /// Address passed in via a function parameter slot `local`.
    Param(LocalId),
    /// Address of a static global symbol (`StaticAddr` / `GlobalRef`).
    Static(SymbolId),
    /// Fresh allocation created by `Alloc` / `ArenaAlloc` at `InstrId`.
    HeapAlloc(InstrId),
    /// Unknown or merged from multiple incompatible roots.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProvLattice {
    Unset,
    Root(ProvenanceRoot),
    Overdefined,
}

impl ProvLattice {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unset, x) | (x, Self::Unset) => x,
            (Self::Overdefined, _) | (_, Self::Overdefined) => Self::Overdefined,
            (Self::Root(a), Self::Root(b)) if a == b => Self::Root(a),
            (Self::Root(_), Self::Root(_)) => Self::Overdefined,
        }
    }

    fn into_root(self) -> ProvenanceRoot {
        match self {
            Self::Root(r) => r,
            Self::Unset | Self::Overdefined => ProvenanceRoot::Unknown,
        }
    }
}

/// Aliasing relationship between two memory accesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AliasResult {
    /// Proven never to refer to overlapping storage.
    NoAlias,
    /// Proven to refer to the exact same storage location.
    MustAlias,
    /// Could overlap; optimizations must treat as potentially aliased.
    MayAlias,
}

/// Function-local alias analysis with address-taken tracking and pointer provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceAliasAnalysis {
    address_taken: Vec<bool>,
    temp_provenance: Vec<ProvenanceRoot>,
    local_ptr_provenance: Vec<ProvenanceRoot>,
}

impl PlaceAliasAnalysis {
    /// Computes alias facts for `func` without needing type metadata.
    #[must_use]
    pub fn analyze(func: &AmirFunc) -> Self {
        Self::analyze_impl(func, None)
    }

    /// Computes alias facts refined by parameter/local types when `interner` is available.
    #[must_use]
    pub fn analyze_with_types(func: &AmirFunc, interner: &TypeInterner) -> Self {
        Self::analyze_impl(func, Some(interner))
    }

    fn analyze_impl(func: &AmirFunc, interner: Option<&TypeInterner>) -> Self {
        let n_locals = func.locals.len();
        let n_temps = func.temps.len();

        let mut address_taken = vec![false; n_locals];
        let mut temp_prov = vec![ProvLattice::Unset; n_temps];
        let mut local_prov = vec![ProvLattice::Unset; n_locals];

        // Mark receiver/parameter locals that enter already holding pointers/references,
        // and seed initial pointer provenance on entry params.
        let mark_param_local =
            |idx: usize, address_taken: &mut [bool], local_prov: &mut [ProvLattice]| {
                if idx >= address_taken.len() {
                    return;
                }
                let ty = func.locals[idx].ty;
                let may_hold_ref_or_ptr = match interner {
                    Some(interner) => matches!(
                        interner.resolve(ty),
                        ArType::Ref(_)
                            | ArType::RefMut(_)
                            | ArType::Ptr(_)
                            | ArType::Slice(_)
                            | ArType::MutSlice(_)
                    ),
                    // Without interner, remain conservative only on address-taken? Wait:
                    // parameters can pass references; only Deref accesses check Param provenance,
                    // while direct non-address-taken locals remain stack-only unless borrowed.
                    None => false,
                };
                if may_hold_ref_or_ptr {
                    local_prov[idx] =
                        ProvLattice::Root(ProvenanceRoot::Param(LocalId::from_usize(idx)));
                }
            };

        for (param_pos, &param_temp) in func.params.iter().enumerate() {
            if param_temp.as_usize() < temp_prov.len() {
                // Parameter temps map to param root using their associated local if present,
                // or conservative synthetic param root; mark Overdefined unless unambiguous.
                // Note: in AMIR `params` are TempId, and locals may store them early.
                let synth_local = LocalId::from_usize(param_pos.min(n_locals.saturating_sub(1)));
                let _ = synth_local;
            }
        }
        for li in 0..n_locals {
            mark_param_local(li, &mut address_taken, &mut local_prov);
        }

        // Collect all address-taken locals deterministically.
        for stmt_id in func.stmts.iter_ids() {
            let Some(stmt) = func.stmts.get(stmt_id) else {
                continue;
            };
            if let AmirStmt::Assign { rhs, .. } = stmt {
                match rhs {
                    AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place) => {
                        if let Some(slot) = address_taken.get_mut(place.local.as_usize()) {
                            *slot = true;
                        }
                    }
                    AmirRvalue::RelativeBorrow { local, .. } => {
                        if let Some(slot) = address_taken.get_mut(local.as_usize()) {
                            *slot = true;
                        }
                    }
                    _ => {}
                }
                for_each_rvalue_place(rhs, |place| {
                    if matches!(rhs, AmirRvalue::Borrow(_) | AmirRvalue::BorrowMut(_))
                        && let Some(slot) = address_taken.get_mut(place.local.as_usize())
                    {
                        *slot = true;
                    }
                });
            }
        }

        // Map block param index positions for deterministic propagation across CFG edges.
        let mut block_param_pos: Vec<Option<(crate::amir::BlockId, usize)>> = vec![None; n_temps];
        for block in &func.blocks {
            for (pos, param) in func.block_params(block.params).iter().enumerate() {
                if let Some(slot) = block_param_pos.get_mut(param.id.as_usize()) {
                    *slot = Some((block.id, pos));
                }
            }
        }

        // Bounded fixpoint propagating pointer provenance through assignments, stores/loads,
        // and block-parameter edges.
        let max_rounds = (n_temps + n_locals + 4).min(256);
        for _ in 0..max_rounds {
            let mut changed = false;

            for block in &func.blocks {
                for stmt_id in func.block_stmt_ids(block.id) {
                    let Some(stmt) = func.stmts.get(stmt_id) else {
                        continue;
                    };
                    match stmt {
                        AmirStmt::Assign { lhs, rhs } => {
                            let new_prov = match rhs {
                                AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place) => {
                                    // Borrowing through a deref derives from that pointer's provenance.
                                    if matches!(
                                        place.projections.first(),
                                        Some(AmirProjection::Deref)
                                    ) {
                                        local_prov
                                            .get(place.local.as_usize())
                                            .copied()
                                            .unwrap_or(ProvLattice::Overdefined)
                                    } else {
                                        ProvLattice::Root(ProvenanceRoot::Local(place.local))
                                    }
                                }
                                AmirRvalue::RelativeBorrow { local, .. } => {
                                    ProvLattice::Root(ProvenanceRoot::Local(*local))
                                }
                                AmirRvalue::StaticAddr(sym) => {
                                    ProvLattice::Root(ProvenanceRoot::Static(*sym))
                                }
                                AmirRvalue::Alloc(_) | AmirRvalue::ArenaAlloc { .. } => {
                                    ProvLattice::Root(ProvenanceRoot::HeapAlloc(stmt_id))
                                }
                                AmirRvalue::Use(op) => operand_prov(op, &temp_prov),
                                AmirRvalue::Load(place) if place.projections.is_empty() => {
                                    local_prov
                                        .get(place.local.as_usize())
                                        .copied()
                                        .unwrap_or(ProvLattice::Overdefined)
                                }
                                AmirRvalue::SliceView { owner, .. }
                                | AmirRvalue::StrView { owner } => operand_prov(owner, &temp_prov),
                                AmirRvalue::SliceSubslice { slice, .. } => {
                                    operand_prov(slice, &temp_prov)
                                }
                                AmirRvalue::SliceData(op)
                                | AmirRvalue::StrBytes { source: op }
                                | AmirRvalue::StrSubslice { source: op, .. } => {
                                    operand_prov(op, &temp_prov)
                                }
                                AmirRvalue::Select {
                                    if_true, if_false, ..
                                } => operand_prov(if_true, &temp_prov)
                                    .join(operand_prov(if_false, &temp_prov)),
                                _ => ProvLattice::Overdefined,
                            };
                            if let Some(slot) = temp_prov.get_mut(lhs.as_usize()) {
                                let joined = slot.join(new_prov);
                                if joined != *slot {
                                    *slot = joined;
                                    changed = true;
                                }
                            }
                        }
                        AmirStmt::Store { lhs, rhs } if lhs.projections.is_empty() => {
                            let val_prov = operand_prov(rhs, &temp_prov);
                            if let Some(slot) = local_prov.get_mut(lhs.local.as_usize()) {
                                // Only join if non-trivial; scalars stored do not poison local unless pointer.
                                let joined = slot.join(val_prov);
                                if joined != *slot {
                                    *slot = joined;
                                    changed = true;
                                }
                            }
                        }
                        AmirStmt::Store { .. } => {
                            // Indirect or projection stores could clobber a tracked pointer slot.
                        }
                        AmirStmt::Call { lhs: Some(lhs), .. } => {
                            if let Some(slot) = temp_prov.get_mut(lhs.as_usize())
                                && *slot != ProvLattice::Overdefined
                            {
                                *slot = ProvLattice::Overdefined;
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                }

                // Propagate across block-parameter arguments on outgoing terminator edges.
                let mut push_edge = |target: crate::amir::BlockId, args: &[AmirOperand]| {
                    let Some(target_block) = func.blocks.get(target.as_usize()) else {
                        return;
                    };
                    for (param, arg) in func.block_params(target_block.params).iter().zip(args) {
                        let arg_p = operand_prov(arg, &temp_prov);
                        if let Some(slot) = temp_prov.get_mut(param.id.as_usize()) {
                            let joined = slot.join(arg_p);
                            if joined != *slot {
                                *slot = joined;
                                changed = true;
                            }
                        }
                    }
                };

                match &block.terminator {
                    AmirTerminator::Goto { target, args } => push_edge(*target, args),
                    AmirTerminator::Branch {
                        if_true,
                        true_args,
                        if_false,
                        false_args,
                        ..
                    } => {
                        push_edge(*if_true, true_args);
                        push_edge(*if_false, false_args);
                    }
                    AmirTerminator::SwitchInt {
                        targets, otherwise, ..
                    } => {
                        for (_, target, args) in targets {
                            push_edge(*target, args);
                        }
                        push_edge(otherwise.0, &otherwise.1);
                    }
                    AmirTerminator::Suspend { resume, args, .. } => push_edge(*resume, args),
                    AmirTerminator::Return
                    | AmirTerminator::Unreachable
                    | AmirTerminator::Trap(_) => {}
                }
            }

            if !changed {
                break;
            }
        }

        // If any pointer-holding local had its own address taken (e.g., `&p` / `&mut p`),
        // indirect writes through references or raw pointers may overwrite its stored value.
        for (li, taken) in address_taken.iter().enumerate() {
            if *taken && matches!(local_prov[li], ProvLattice::Root(_)) {
                local_prov[li] = ProvLattice::Overdefined;
            }
        }

        Self {
            address_taken,
            temp_provenance: temp_prov.into_iter().map(ProvLattice::into_root).collect(),
            local_ptr_provenance: local_prov.into_iter().map(ProvLattice::into_root).collect(),
        }
    }

    /// Returns `true` if `local`'s address may have been taken via a borrow.
    #[must_use]
    pub fn is_address_taken(&self, local: LocalId) -> bool {
        self.address_taken
            .get(local.as_usize())
            .copied()
            .unwrap_or(true)
    }

    /// Returns the proven root object behind pointer/reference temporary `temp`.
    #[must_use]
    pub fn temp_provenance(&self, temp: TempId) -> ProvenanceRoot {
        self.temp_provenance
            .get(temp.as_usize())
            .copied()
            .unwrap_or(ProvenanceRoot::Unknown)
    }

    /// Returns the proven root object stored inside pointer/reference local `local`.
    #[must_use]
    pub fn local_ptr_provenance(&self, local: LocalId) -> ProvenanceRoot {
        self.local_ptr_provenance
            .get(local.as_usize())
            .copied()
            .unwrap_or(ProvenanceRoot::Unknown)
    }

    /// Computes whether two [`AmirPlace`] accesses may refer to overlapping memory.
    ///
    /// Crucial invariant: distinct locals (`a.local != b.local`) are **only**
    /// `NoAlias` when neither side dereferences a pointer whose provenance could
    /// reach the other.
    #[must_use]
    pub fn alias_places(&self, a: &AmirPlace, b: &AmirPlace) -> AliasResult {
        let a_deref = first_deref_pos(a);
        let b_deref = first_deref_pos(b);

        match (a_deref, b_deref) {
            // Case A: neither place dereferences a pointer — direct stack locals.
            (None, None) => {
                if a.local != b.local {
                    AliasResult::NoAlias
                } else {
                    compare_projection_tails(&a.projections, &b.projections)
                }
            }
            // Case B: one place dereferences a pointer, the other accesses a direct stack local.
            (Some(deref_pos), None) => {
                self.alias_deref_vs_direct(a, deref_pos, b.local, &b.projections)
            }
            (None, Some(deref_pos)) => {
                self.alias_deref_vs_direct(b, deref_pos, a.local, &a.projections)
            }
            // Case C: both places dereference a pointer. Never assume NoAlias from local != local!
            (Some(pos_a), Some(pos_b)) => self.alias_both_deref(a, pos_a, b, pos_b),
        }
    }

    /// Convenience helper testing aliasing of a bare `LocalId` against a place.
    #[must_use]
    pub fn alias_local_vs_place(&self, local: LocalId, place: &AmirPlace) -> AliasResult {
        let bare = AmirPlace {
            local,
            projections: smallvec::SmallVec::new(),
        };
        self.alias_places(&bare, place)
    }

    fn alias_deref_vs_direct(
        &self,
        deref_place: &AmirPlace,
        deref_pos: usize,
        direct_local: LocalId,
        direct_projs: &[AmirProjection],
    ) -> AliasResult {
        // A direct stack local whose address was never taken cannot be reached through any Deref.
        if !self.is_address_taken(direct_local) {
            return AliasResult::NoAlias;
        }
        // Nested derefs or pre-deref projections obscure pointer provenance.
        if deref_pos != 0 || has_more_derefs(&deref_place.projections[1..]) {
            return AliasResult::MayAlias;
        }
        match self.local_ptr_provenance(deref_place.local) {
            ProvenanceRoot::Local(target) if target != direct_local => AliasResult::NoAlias,
            ProvenanceRoot::Local(_) => {
                // Pointer definitely points to `direct_local`; compare remaining projections!
                compare_projection_tails(&deref_place.projections[1..], direct_projs)
            }
            ProvenanceRoot::Static(_) | ProvenanceRoot::HeapAlloc(_) => AliasResult::NoAlias,
            ProvenanceRoot::Param(_) | ProvenanceRoot::Unknown => {
                // External pointer parameter cannot alias an internal non-escaped local,
                // already filtered by `!is_address_taken` above; if address IS taken, be safe.
                AliasResult::MayAlias
            }
        }
    }

    fn alias_both_deref(
        &self,
        a: &AmirPlace,
        pos_a: usize,
        b: &AmirPlace,
        pos_b: usize,
    ) -> AliasResult {
        // Nested derefs (`**p`) or pointer loaded from field projection (`s.ptr.*`) fall back cleanly.
        if pos_a != 0
            || pos_b != 0
            || has_more_derefs(&a.projections[1..])
            || has_more_derefs(&b.projections[1..])
        {
            return AliasResult::MayAlias;
        }

        let root_a = self.local_ptr_provenance(a.local);
        let root_b = self.local_ptr_provenance(b.local);

        match (root_a, root_b) {
            (ProvenanceRoot::Local(la), ProvenanceRoot::Local(lb)) if la == lb => {
                compare_projection_tails(&a.projections[1..], &b.projections[1..])
            }
            (ProvenanceRoot::Static(sa), ProvenanceRoot::Static(sb)) if sa == sb => {
                compare_projection_tails(&a.projections[1..], &b.projections[1..])
            }
            (ProvenanceRoot::HeapAlloc(ia), ProvenanceRoot::HeapAlloc(ib)) if ia == ib => {
                compare_projection_tails(&a.projections[1..], &b.projections[1..])
            }
            (ProvenanceRoot::Local(la), ProvenanceRoot::Local(lb)) if la != lb => {
                AliasResult::NoAlias
            }
            (ProvenanceRoot::Static(sa), ProvenanceRoot::Static(sb)) if sa != sb => {
                AliasResult::NoAlias
            }
            (ProvenanceRoot::HeapAlloc(ia), ProvenanceRoot::HeapAlloc(ib)) if ia != ib => {
                AliasResult::NoAlias
            }
            // Distinct concrete allocation classes never alias.
            (
                ProvenanceRoot::Local(_) | ProvenanceRoot::Static(_) | ProvenanceRoot::HeapAlloc(_),
                ProvenanceRoot::Local(_) | ProvenanceRoot::Static(_) | ProvenanceRoot::HeapAlloc(_),
            ) => AliasResult::NoAlias,
            // Note: Param vs Param or Unknown can point to the exact same object!
            _ => {
                // Only if they are literally the same pointer variable AND same suffix, wait:
                // even then, `p` might not be mutated between two accesses only within single stmt;
                // PlaceAliasAnalysis is flow-insensitive, so two different instructions using `*p`
                // don't automatically MustAlias unless we know `p` is the same storage at that point.
                // However, for direct comparison when `a.local == b.local` and same provenance:
                // keep `MayAlias` for Unknown unless concrete root proved!
                AliasResult::MayAlias
            }
        }
    }
}

fn operand_prov(op: &AmirOperand, temp_prov: &[ProvLattice]) -> ProvLattice {
    match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => temp_prov
            .get(t.as_usize())
            .copied()
            .unwrap_or(ProvLattice::Overdefined),
        AmirOperand::GlobalRef(sym) => ProvLattice::Root(ProvenanceRoot::Static(*sym)),
        AmirOperand::Constant(_) | AmirOperand::FunctionRef(_) => ProvLattice::Overdefined,
    }
}

fn first_deref_pos(place: &AmirPlace) -> Option<usize> {
    place
        .projections
        .iter()
        .position(|p| matches!(p, AmirProjection::Deref))
}

fn has_more_derefs(projs: &[AmirProjection]) -> bool {
    projs.iter().any(|p| matches!(p, AmirProjection::Deref))
}

fn compare_projection_tails(a: &[AmirProjection], b: &[AmirProjection]) -> AliasResult {
    let min_len = a.len().min(b.len());
    let mut dynamic_index = false;
    for i in 0..min_len {
        match (a[i], b[i]) {
            (AmirProjection::Field(sa), AmirProjection::Field(sb)) => {
                if sa != sb {
                    return AliasResult::NoAlias;
                }
            }
            (AmirProjection::TupleField(ia), AmirProjection::TupleField(ib)) => {
                if ia != ib {
                    return AliasResult::NoAlias;
                }
            }
            (AmirProjection::IndexConstant(ca), AmirProjection::IndexConstant(cb)) => {
                if ca != cb {
                    return AliasResult::NoAlias;
                }
            }
            (
                AmirProjection::Payload {
                    variant_tag: va,
                    index: ia,
                    ..
                },
                AmirProjection::Payload {
                    variant_tag: vb,
                    index: ib,
                    ..
                },
            ) => {
                if va == vb && ia != ib {
                    return AliasResult::NoAlias;
                }
            }
            (AmirProjection::Variant(va), AmirProjection::Variant(vb)) => {
                if va != vb {
                    // Sum type payload memory can still overlap physically, stay MayAlias.
                    return AliasResult::MayAlias;
                }
            }
            (
                AmirProjection::Index { index: op_a, .. },
                AmirProjection::Index { index: op_b, .. },
            ) => {
                if op_a != op_b {
                    return AliasResult::MayAlias;
                }
                // Even identical SSA operand index can alias/match, wait: if `op_a == op_b`
                // and single-def SSA, it refers to same element, else conservative MayAlias
                // for Move or dynamic redef.
                if !matches!(op_a, AmirOperand::Constant(_)) {
                    dynamic_index = true;
                }
            }
            (AmirProjection::Deref, AmirProjection::Deref) => {}
            _ => return AliasResult::MayAlias,
        }
    }

    if a.len() == b.len() && !dynamic_index {
        AliasResult::MustAlias
    } else {
        AliasResult::MayAlias
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amir::{AmirBasicBlock, AmirLocal, AmirStmtTable, AmirTemp, BlockId};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::Primitive;

    fn place(local: usize, projections: Vec<AmirProjection>) -> AmirPlace {
        AmirPlace {
            local: LocalId::from_usize(local),
            projections: smallvec::SmallVec::from_vec(projections),
        }
    }

    fn make_func(locals: usize, temps: usize, stmts_vec: Vec<AmirStmt>) -> AmirFunc {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let mut stmts = AmirStmtTable::new();
        let mut range = DenseRange::empty();
        for s in stmts_vec {
            let id = stmts.push(s);
            crate::amir::program::extend_block_range(&mut range, id);
        }
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: range,
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: Vec::new(),
            locals: (0..locals)
                .map(|i| AmirLocal {
                    id: LocalId::from_usize(i),
                    symbol: None,
                    ty: int_ty,
                    is_memory: false,
                    span: crate::Span::new(0, 0, 0),
                    use_span: None,
                })
                .collect(),
            temps: (0..temps)
                .map(|i| AmirTemp {
                    id: TempId::from_usize(i),
                    ty: int_ty,
                    is_copy: true,
                    is_nullable: false,
                    span: crate::Span::new(0, 0, 0),
                })
                .collect(),
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        }
    }

    #[test]
    fn direct_locals_and_disjoint_fields() {
        let f0 = SymbolId::new(0, 1);
        let f1 = SymbolId::new(0, 2);
        let func = make_func(2, 1, Vec::new());
        let aa = PlaceAliasAnalysis::analyze(&func);

        assert_eq!(
            aa.alias_places(&place(0, vec![]), &place(1, vec![])),
            AliasResult::NoAlias
        );
        assert_eq!(
            aa.alias_places(
                &place(0, vec![AmirProjection::Field(f0)]),
                &place(0, vec![AmirProjection::Field(f0)])
            ),
            AliasResult::MustAlias
        );
        assert_eq!(
            aa.alias_places(
                &place(0, vec![AmirProjection::Field(f0)]),
                &place(0, vec![AmirProjection::Field(f1)])
            ),
            AliasResult::NoAlias
        );
        // Prefix overlap: x vs x.f0 -> MayAlias
        assert_eq!(
            aa.alias_places(
                &place(0, vec![]),
                &place(0, vec![AmirProjection::Field(f0)])
            ),
            AliasResult::MayAlias
        );
    }

    #[test]
    fn two_distinct_deref_locals_are_not_assumed_no_alias() {
        // locals: 0 (p1), 1 (p2) with unknown provenance -> *p1 vs *p2 MUST be MayAlias!
        let func = make_func(2, 0, Vec::new());
        let aa = PlaceAliasAnalysis::analyze(&func);

        assert_eq!(
            aa.alias_places(
                &place(0, vec![AmirProjection::Deref]),
                &place(1, vec![AmirProjection::Deref])
            ),
            AliasResult::MayAlias
        );
    }

    #[test]
    fn disjoint_provenance_borrows_yield_no_alias_across_deref() {
        // local 0 = a, local 1 = b, local 2 = p1 (&a), local 3 = p2 (&b), local 4 = not_taken
        let func = make_func(
            5,
            2,
            vec![
                AmirStmt::Assign {
                    lhs: TempId::from_usize(0),
                    rhs: AmirRvalue::Borrow(place(0, vec![])),
                },
                AmirStmt::Store {
                    lhs: place(2, vec![]),
                    rhs: AmirOperand::Copy(TempId::from_usize(0)),
                },
                AmirStmt::Assign {
                    lhs: TempId::from_usize(1),
                    rhs: AmirRvalue::Borrow(place(1, vec![])),
                },
                AmirStmt::Store {
                    lhs: place(3, vec![]),
                    rhs: AmirOperand::Copy(TempId::from_usize(1)),
                },
            ],
        );
        let aa = PlaceAliasAnalysis::analyze(&func);

        assert!(aa.is_address_taken(LocalId::from_usize(0)));
        assert!(aa.is_address_taken(LocalId::from_usize(1)));
        assert!(!aa.is_address_taken(LocalId::from_usize(4)));

        // *p1 vs *p2: proven Local(0) vs Local(1) -> NoAlias
        assert_eq!(
            aa.alias_places(
                &place(2, vec![AmirProjection::Deref]),
                &place(3, vec![AmirProjection::Deref])
            ),
            AliasResult::NoAlias
        );
        // *p1 vs local 0 (a): MustAlias!
        assert_eq!(
            aa.alias_places(&place(2, vec![AmirProjection::Deref]), &place(0, vec![])),
            AliasResult::MustAlias
        );
        // *p1 vs local 1 (b): NoAlias!
        assert_eq!(
            aa.alias_places(&place(2, vec![AmirProjection::Deref]), &place(1, vec![])),
            AliasResult::NoAlias
        );
        // *unknown vs non-address-taken local 4: NoAlias!
        assert_eq!(
            aa.alias_places(&place(3, vec![AmirProjection::Deref]), &place(4, vec![])),
            AliasResult::NoAlias
        );
        // Disjoint fields through same local provenance: (*p1).0 vs a.1 -> NoAlias
        assert_eq!(
            aa.alias_places(
                &place(
                    2,
                    vec![AmirProjection::Deref, AmirProjection::TupleField(0)]
                ),
                &place(0, vec![AmirProjection::TupleField(1)])
            ),
            AliasResult::NoAlias
        );
    }
}
