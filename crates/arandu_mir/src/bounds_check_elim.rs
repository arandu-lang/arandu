//! Bounds-check elimination from dominating guards and Value-Range Analysis (`OPT.4`).
//!
//! The design follows Go's `prove` pass and LLVM's `ConstraintElimination`: a
//! fact `a < b` holds in every block dominated by the edge of a branch that
//! tested it. An index access `s[i]` is proven when such a fact says
//! `i < len(s)` for the very same SSA values, and either `i` is unsigned OR
//! [`crate::dataflow::ValueRangeInfo`] proves `i >= 0` at the access block.
//!
//! Both Go and LLVM had to retract proofs built from arithmetic: `+`, `-`
//! and `*` wrap in Arandu, so `pos + n <= len` says nothing about `pos + k`.
//! This pass therefore derives no relational guard fact through wrapping
//! arithmetic and only discharges signed indices when non-negativity is
//! independently proven by range analysis without overflow.

use std::collections::HashMap;

use crate::amir::{
    AmirBasicBlock, AmirConstant, AmirFunc, AmirOperand, AmirProjection, AmirRvalue, AmirStmt,
    AmirTerminator, BlockId, Dominators, LocalId, TempId,
};
use crate::dataflow::ValueRangeInfo;
use crate::layout::StructLayoutProvider;
use crate::literal_pool::{AmirLiteralEntry, AmirLiteralPool, parse_int_literal};
use crate::loop_info::LoopForest;
use crate::ops::BinaryOp;
use crate::types::{ArType, TypeId, TypeInterner};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardFact {
    Lt(TempId, TempId),
    Le(TempId, TempId),
    Eq(TempId, TempId),
    LtConst(TempId, u64),
    GeConst(TempId, u64),
}

/// Zero-search proof certificate replayed before any `in_bounds = true` edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundsWitness {
    ConstInArray {
        k: u64,
        arr_len: u64,
    },
    ConstInSlice {
        k: u64,
        len_temp: TempId,
        min_len: u64,
    },
    GuardedLtSlice {
        len_temp: TempId,
        nonneg_proven: bool,
    },
    GuardedLtConstArray {
        strict_upper: u64,
        arr_len: u64,
        nonneg_proven: bool,
    },
    GuardedLtConstSlice {
        strict_upper: u64,
        len_temp: TempId,
        min_len: u64,
        nonneg_proven: bool,
    },
    OffsetSubBound {
        k: u64,
        bound: TempId,
        m: u64,
        strict_guard: bool,
    },
    OffsetInductiveWindow {
        k: u64,
        bound: TempId,
        m: u64,
        strict_guard: bool,
    },
}

/// Persistent Layer-1 bounds-check proof certificate stored under
/// `CompilerArtifactKind::Proof` in `ARANCAS`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundsProofCertificate {
    pub proven_checks: u32,
    /// Deterministic `(stmt_id, witness)` entries that passed `verify_bounds_witness`.
    pub witnesses: Vec<(u32, BoundsWitness)>,
}

impl BoundsProofCertificate {
    const MAGIC: [u8; 5] = *b"ABND\x01";

    /// Encodes this certificate deterministically as little-endian bytes.
    #[must_use]
    pub fn encode_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(13 + self.witnesses.len() * 32);
        out.extend_from_slice(&Self::MAGIC);
        out.extend_from_slice(&self.proven_checks.to_le_bytes());
        out.extend_from_slice(&(self.witnesses.len() as u32).to_le_bytes());
        for &(stmt_id, witness) in &self.witnesses {
            out.extend_from_slice(&stmt_id.to_le_bytes());
            match witness {
                BoundsWitness::ConstInArray { k, arr_len } => {
                    out.push(1);
                    out.extend_from_slice(&k.to_le_bytes());
                    out.extend_from_slice(&arr_len.to_le_bytes());
                }
                BoundsWitness::ConstInSlice {
                    k,
                    len_temp,
                    min_len,
                } => {
                    out.push(2);
                    out.extend_from_slice(&k.to_le_bytes());
                    out.extend_from_slice(&(len_temp.as_usize() as u32).to_le_bytes());
                    out.extend_from_slice(&min_len.to_le_bytes());
                }
                BoundsWitness::GuardedLtSlice {
                    len_temp,
                    nonneg_proven,
                } => {
                    out.push(3);
                    out.extend_from_slice(&(len_temp.as_usize() as u32).to_le_bytes());
                    out.push(u8::from(nonneg_proven));
                }
                BoundsWitness::GuardedLtConstArray {
                    strict_upper,
                    arr_len,
                    nonneg_proven,
                } => {
                    out.push(4);
                    out.extend_from_slice(&strict_upper.to_le_bytes());
                    out.extend_from_slice(&arr_len.to_le_bytes());
                    out.push(u8::from(nonneg_proven));
                }
                BoundsWitness::GuardedLtConstSlice {
                    strict_upper,
                    len_temp,
                    min_len,
                    nonneg_proven,
                } => {
                    out.push(5);
                    out.extend_from_slice(&strict_upper.to_le_bytes());
                    out.extend_from_slice(&(len_temp.as_usize() as u32).to_le_bytes());
                    out.extend_from_slice(&min_len.to_le_bytes());
                    out.push(u8::from(nonneg_proven));
                }
                BoundsWitness::OffsetSubBound {
                    k,
                    bound,
                    m,
                    strict_guard,
                } => {
                    out.push(6);
                    out.extend_from_slice(&k.to_le_bytes());
                    out.extend_from_slice(&(bound.as_usize() as u32).to_le_bytes());
                    out.extend_from_slice(&m.to_le_bytes());
                    out.push(u8::from(strict_guard));
                }
                BoundsWitness::OffsetInductiveWindow {
                    k,
                    bound,
                    m,
                    strict_guard,
                } => {
                    out.push(7);
                    out.extend_from_slice(&k.to_le_bytes());
                    out.extend_from_slice(&(bound.as_usize() as u32).to_le_bytes());
                    out.extend_from_slice(&m.to_le_bytes());
                    out.push(u8::from(strict_guard));
                }
            }
        }
        out
    }

    /// Decodes a certificate, failing closed (`None`) on any corruption or trailing bytes.
    #[must_use]
    pub fn decode_bytes(bytes: &[u8]) -> Option<Self> {
        let mut cursor = 0usize;
        let take = |c: &mut usize, n: usize| -> Option<&[u8]> {
            let slice = bytes.get(*c..c.checked_add(n)?)?;
            *c += n;
            Some(slice)
        };
        let magic = take(&mut cursor, Self::MAGIC.len())?;
        if magic != Self::MAGIC {
            return None;
        }
        let read_u32 = |c: &mut usize| -> Option<u32> {
            let b: [u8; 4] = take(c, 4)?.try_into().ok()?;
            Some(u32::from_le_bytes(b))
        };
        let read_u64 = |c: &mut usize| -> Option<u64> {
            let b: [u8; 8] = take(c, 8)?.try_into().ok()?;
            Some(u64::from_le_bytes(b))
        };
        let read_bool = |c: &mut usize| -> Option<bool> {
            match *take(c, 1)?.first()? {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            }
        };
        let proven_checks = read_u32(&mut cursor)?;
        let count = read_u32(&mut cursor)? as usize;
        if count > bytes.len() {
            return None;
        }
        let mut witnesses = Vec::with_capacity(count);
        for _ in 0..count {
            let stmt_id = read_u32(&mut cursor)?;
            let tag = *take(&mut cursor, 1)?.first()?;
            let witness = match tag {
                1 => BoundsWitness::ConstInArray {
                    k: read_u64(&mut cursor)?,
                    arr_len: read_u64(&mut cursor)?,
                },
                2 => BoundsWitness::ConstInSlice {
                    k: read_u64(&mut cursor)?,
                    len_temp: TempId::from_usize(read_u32(&mut cursor)? as usize),
                    min_len: read_u64(&mut cursor)?,
                },
                3 => BoundsWitness::GuardedLtSlice {
                    len_temp: TempId::from_usize(read_u32(&mut cursor)? as usize),
                    nonneg_proven: read_bool(&mut cursor)?,
                },
                4 => BoundsWitness::GuardedLtConstArray {
                    strict_upper: read_u64(&mut cursor)?,
                    arr_len: read_u64(&mut cursor)?,
                    nonneg_proven: read_bool(&mut cursor)?,
                },
                5 => BoundsWitness::GuardedLtConstSlice {
                    strict_upper: read_u64(&mut cursor)?,
                    len_temp: TempId::from_usize(read_u32(&mut cursor)? as usize),
                    min_len: read_u64(&mut cursor)?,
                    nonneg_proven: read_bool(&mut cursor)?,
                },
                6 => BoundsWitness::OffsetSubBound {
                    k: read_u64(&mut cursor)?,
                    bound: TempId::from_usize(read_u32(&mut cursor)? as usize),
                    m: read_u64(&mut cursor)?,
                    strict_guard: read_bool(&mut cursor)?,
                },
                7 => BoundsWitness::OffsetInductiveWindow {
                    k: read_u64(&mut cursor)?,
                    bound: TempId::from_usize(read_u32(&mut cursor)? as usize),
                    m: read_u64(&mut cursor)?,
                    strict_guard: read_bool(&mut cursor)?,
                },
                _ => return None,
            };
            witnesses.push((stmt_id, witness));
        }
        if cursor != bytes.len() {
            return None;
        }
        Some(Self {
            proven_checks,
            witnesses,
        })
    }
}

/// Runs Layer-1 bounds-check proof verification non-destructively and returns
/// a deterministic [`BoundsProofCertificate`] of every witness that passed
/// zero-search replay (`verify_bounds_witness`).
#[must_use]
pub fn collect_verified_bounds_proofs(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
) -> BoundsProofCertificate {
    let mut analyses = crate::pass_manager::AnalysisManager::default();
    let mut out = BoundsProofCertificate::default();
    eliminate_bounds_checks_inner(
        func,
        interner,
        literal_pool,
        None,
        &mut analyses,
        None,
        Some(&mut out),
    );
    out
}

/// Linear, non-allocating, non-recursive witness checker (fail-closed).
#[must_use]
fn verify_bounds_witness(
    witness: BoundsWitness,
    target: AccessTarget,
    facts: &[GuardFact],
    values: &Values<'_>,
    literal_pool: &AmirLiteralPool,
) -> bool {
    match (witness, target) {
        (BoundsWitness::ConstInArray { k, arr_len }, AccessTarget::Array(actual_len)) => {
            arr_len == actual_len && k < actual_len
        }
        (
            BoundsWitness::ConstInSlice {
                k,
                len_temp,
                min_len,
            },
            AccessTarget::Slice(Some(slice)),
        ) => {
            min_len > k
                && values.len_of(len_temp) == Some(slice)
                && facts.iter().any(
                    |f| matches!(*f, GuardFact::GeConst(t, m) if t == len_temp && m == min_len),
                )
        }
        (
            BoundsWitness::GuardedLtSlice {
                len_temp,
                nonneg_proven,
            },
            AccessTarget::Slice(Some(slice)),
        ) => {
            nonneg_proven
                && values.len_of(len_temp) == Some(slice)
                && facts.iter().any(|f| {
                    matches!(
                        *f,
                        GuardFact::Lt(_, t)
                            | GuardFact::Le(_, t)
                            | GuardFact::Eq(_, t)
                            if t == len_temp
                    ) || matches!(*f, GuardFact::Eq(t, _) if t == len_temp)
                })
        }
        (
            BoundsWitness::GuardedLtConstArray {
                strict_upper,
                arr_len,
                nonneg_proven,
            },
            AccessTarget::Array(actual_len),
        ) => nonneg_proven && arr_len == actual_len && strict_upper <= actual_len,
        (
            BoundsWitness::GuardedLtConstSlice {
                strict_upper,
                len_temp,
                min_len,
                nonneg_proven,
            },
            AccessTarget::Slice(Some(slice)),
        ) => {
            nonneg_proven
                && strict_upper <= min_len
                && values.len_of(len_temp) == Some(slice)
                && facts.iter().any(
                    |f| matches!(*f, GuardFact::GeConst(t, m) if t == len_temp && m == min_len),
                )
        }
        (
            BoundsWitness::OffsetSubBound {
                k,
                bound,
                m,
                strict_guard,
            },
            _,
        ) => {
            let fits = if strict_guard { k <= m } else { k < m };
            fits && has_ge_const(bound, m, facts)
                && bound_within_target(bound, target, facts, values, literal_pool)
        }
        (
            BoundsWitness::OffsetInductiveWindow {
                k,
                bound,
                m,
                strict_guard,
            },
            AccessTarget::Slice(Some(_)),
        ) => {
            let fits = if strict_guard { k <= m } else { k < m };
            m > 0
                && m <= 65_536
                && fits
                && bound_within_target(bound, target, facts, values, literal_pool)
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug)]
enum AccessTarget {
    Slice(Option<TempId>),
    Array(u64),
}

fn unwrap_ref_ty(mut ty_id: crate::types::TypeId, interner: &TypeInterner) -> ArType {
    for _ in 0..8 {
        match interner.resolve(ty_id) {
            ArType::Ref(inner) | ArType::RefMut(inner) => ty_id = inner,
            other => return other,
        }
    }
    interner.resolve(ty_id)
}

fn advance_projection_ty(
    cur_ty_id: TypeId,
    proj: &AmirProjection,
    interner: &TypeInterner,
    types: Option<&dyn StructLayoutProvider>,
) -> Option<TypeId> {
    match proj {
        AmirProjection::Deref => match interner.resolve(cur_ty_id) {
            ArType::Ref(inner) | ArType::RefMut(inner) | ArType::Ptr(inner) => Some(inner),
            _ => None,
        },
        AmirProjection::Field(field_sym) => {
            let provider = types?;
            let cur_ty = unwrap_ref_ty(cur_ty_id, interner);
            let fields = provider.get_struct_fields_for_type(&cur_ty, interner)?;
            fields
                .fields
                .iter()
                .find(|f| f.symbol == Some(*field_sym))
                .map(|f| f.ty)
        }
        AmirProjection::TupleField(idx) => match unwrap_ref_ty(cur_ty_id, interner) {
            ArType::Tuple(elems) => interner.type_arg(elems, *idx),
            _ => None,
        },
        AmirProjection::Payload { field_ty, .. } => Some(*field_ty),
        AmirProjection::Variant(_) => Some(cur_ty_id),
        AmirProjection::Index { .. } | AmirProjection::IndexConstant(_) => {
            match unwrap_ref_ty(cur_ty_id, interner) {
                ArType::Slice(elem)
                | ArType::MutSlice(elem)
                | ArType::Array(_, elem)
                | ArType::ConstArray(_, elem) => Some(elem),
                _ => None,
            }
        }
    }
}

fn scan_place_for_signed_index(
    func: &AmirFunc,
    interner: &TypeInterner,
    types: Option<&dyn StructLayoutProvider>,
    place: &crate::amir::AmirPlace,
) -> bool {
    let mut cur_ty_id = func.locals[place.local.as_usize()].ty;
    for proj in &place.projections {
        if let AmirProjection::Index {
            index,
            in_bounds: false,
        } = proj
            && matches!(index, AmirOperand::Copy(t) | AmirOperand::Move(t) if is_signed_integer(func, *t, interner))
        {
            return true;
        }
        let Some(next) = advance_projection_ty(cur_ty_id, proj, interner, types) else {
            break;
        };
        cur_ty_id = next;
    }
    false
}

/// Marks every slice or fixed-array index access proven in bounds, reusing cached
/// analyses and returning how many bounds checks were discharged.
#[cfg(test)]
pub(crate) fn eliminate_bounds_checks_with_analyses(
    func: &mut AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    analyses: &mut crate::pass_manager::AnalysisManager,
) -> usize {
    eliminate_bounds_checks_with_analyses_and_types(func, interner, literal_pool, None, analyses)
}

/// Like [`eliminate_bounds_checks_with_analyses`], additionally resolving struct
/// fields in place projections via `types`.
#[cfg(test)]
pub(crate) fn eliminate_bounds_checks_with_analyses_and_types(
    func: &mut AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    types: Option<&dyn StructLayoutProvider>,
    analyses: &mut crate::pass_manager::AnalysisManager,
) -> usize {
    eliminate_bounds_checks_with_summaries(func, interner, literal_pool, types, analyses, None)
}

/// Like [`eliminate_bounds_checks_with_analyses_and_types`], additionally
/// seeding `ValueRangeInfo` and dominating guard facts with interprocedural
/// `return_range` facts from `call_summaries`.
pub(crate) fn eliminate_bounds_checks_with_summaries(
    func: &mut AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    types: Option<&dyn StructLayoutProvider>,
    analyses: &mut crate::pass_manager::AnalysisManager,
    call_summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
) -> usize {
    let (proven, proven_places) = eliminate_bounds_checks_inner(
        func,
        interner,
        literal_pool,
        types,
        analyses,
        call_summaries,
        None,
    );
    for stmt_id in &proven {
        if let AmirStmt::Assign {
            rhs: AmirRvalue::IndexAccess { in_bounds, .. },
            ..
        } = func.stmt_mut(*stmt_id)
        {
            *in_bounds = true;
        }
    }
    for &(stmt_id, proj_idx) in &proven_places {
        match func.stmt_mut(stmt_id) {
            AmirStmt::Store { lhs: place, .. }
            | AmirStmt::Assign {
                rhs:
                    AmirRvalue::Load(place) | AmirRvalue::Borrow(place) | AmirRvalue::BorrowMut(place),
                ..
            } => {
                if let Some(AmirProjection::Index { in_bounds, .. }) =
                    place.projections.get_mut(proj_idx)
                {
                    *in_bounds = true;
                }
            }
            _ => {}
        }
    }
    proven.len() + proven_places.len()
}

fn eliminate_bounds_checks_inner(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    types: Option<&dyn StructLayoutProvider>,
    analyses: &mut crate::pass_manager::AnalysisManager,
    call_summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
    mut cert_out: Option<&mut BoundsProofCertificate>,
) -> (
    Vec<crate::amir::InstrId>,
    Vec<(crate::amir::InstrId, usize)>,
) {
    let values = Values::new(func, interner);
    let guards = guard_facts(func, &values, literal_pool, interner);
    let mut block_call_facts: Vec<Vec<GuardFact>> = vec![Vec::new(); func.blocks.len()];
    if let Some(summaries) = call_summaries {
        for block in &func.blocks {
            for stmt_id in func.block_stmt_ids(block.id) {
                if let AmirStmt::Call {
                    lhs: Some(lhs),
                    callee: AmirOperand::FunctionRef(callee_sym),
                    ..
                } = func.stmt(stmt_id)
                    && let Some((min, max)) = summaries
                        .for_func(*callee_sym)
                        .and_then(|m| m.memory_attrs.return_range)
                    && min >= 0
                    && min <= max
                    && let Ok(max_u64) = u64::try_from(max)
                    && let Some(strict_upper) = max_u64.checked_add(1)
                {
                    let min_u64 = min as u64;
                    block_call_facts[block.id.as_usize()].push(GuardFact::GeConst(*lhs, min_u64));
                    block_call_facts[block.id.as_usize()]
                        .push(GuardFact::LtConst(*lhs, strict_upper));
                }
            }
        }
    }

    let (dominators, rpo, loops) = analyses.cfg_analyses(func);
    let mut needs_signed_vra = call_summaries.is_some_and(|s| !s.funcs.is_empty());
    for block in &func.blocks {
        for stmt_id in func.block_stmt_ids(block.id) {
            match func.stmt(stmt_id) {
                AmirStmt::Assign {
                    rhs:
                        AmirRvalue::IndexAccess {
                            index: AmirOperand::Copy(index) | AmirOperand::Move(index),
                            in_bounds: false,
                            ..
                        },
                    ..
                } if is_signed_integer(func, *index, interner) => {
                    needs_signed_vra = true;
                    break;
                }
                AmirStmt::Store { lhs: place, .. }
                | AmirStmt::Assign {
                    rhs:
                        AmirRvalue::Load(place)
                        | AmirRvalue::Borrow(place)
                        | AmirRvalue::BorrowMut(place),
                    ..
                } if scan_place_for_signed_index(func, interner, types, place) => {
                    needs_signed_vra = true;
                    break;
                }
                _ => {}
            }
        }
        if needs_signed_vra {
            break;
        }
    }

    let vra = needs_signed_vra.then(|| {
        ValueRangeInfo::analyze_with_summaries(func, rpo, interner, literal_pool, call_summaries)
    });

    let mut proven = Vec::new();
    let mut proven_places: Vec<(crate::amir::InstrId, usize)> = Vec::new();
    for block in &func.blocks {
        let mut facts = dominating_facts(block.id, dominators, &guards);
        if let Some(call_facts) = block_call_facts.get(block.id.as_usize()) {
            facts.extend_from_slice(call_facts);
        }
        for stmt_id in func.block_stmt_ids(block.id) {
            match func.stmt(stmt_id) {
                AmirStmt::Assign {
                    rhs:
                        AmirRvalue::IndexAccess {
                            base: AmirOperand::Copy(base) | AmirOperand::Move(base),
                            index,
                            in_bounds: false,
                        },
                    ..
                } => {
                    let target = match unwrap_ref_ty(func.temps[base.as_usize()].ty, interner) {
                        ArType::Slice(_) | ArType::MutSlice(_) => {
                            AccessTarget::Slice(values.root(*base))
                        }
                        ArType::Array(len, _) => AccessTarget::Array(len),
                        _ => continue,
                    };
                    if let Some(witness) = operand_proven_in_bounds(
                        func,
                        interner,
                        literal_pool,
                        &values,
                        &vra,
                        loops,
                        &facts,
                        block.id,
                        target,
                        *index,
                    ) && verify_bounds_witness(witness, target, &facts, &values, literal_pool)
                    {
                        if let Some(cert) = cert_out.as_deref_mut() {
                            cert.proven_checks = cert.proven_checks.saturating_add(1);
                            cert.witnesses.push((stmt_id.as_usize() as u32, witness));
                        }
                        proven.push(stmt_id);
                    }
                }
                AmirStmt::Store { lhs: place, .. }
                | AmirStmt::Assign {
                    rhs:
                        AmirRvalue::Load(place)
                        | AmirRvalue::Borrow(place)
                        | AmirRvalue::BorrowMut(place),
                    ..
                } => {
                    let mut cur_ty_id = func.locals[place.local.as_usize()].ty;
                    for (proj_idx, proj) in place.projections.iter().enumerate() {
                        match proj {
                            AmirProjection::Index {
                                index,
                                in_bounds: false,
                            } => {
                                let target = match unwrap_ref_ty(cur_ty_id, interner) {
                                    ArType::Slice(_) | ArType::MutSlice(_) if proj_idx == 0 => {
                                        AccessTarget::Slice(values.local_root(place.local))
                                    }
                                    ArType::Array(len, _) => AccessTarget::Array(len),
                                    _ => break,
                                };
                                if let Some(witness) = operand_proven_in_bounds(
                                    func,
                                    interner,
                                    literal_pool,
                                    &values,
                                    &vra,
                                    loops,
                                    &facts,
                                    block.id,
                                    target,
                                    *index,
                                ) && verify_bounds_witness(
                                    witness,
                                    target,
                                    &facts,
                                    &values,
                                    literal_pool,
                                ) {
                                    if let Some(cert) = cert_out.as_deref_mut() {
                                        cert.proven_checks = cert.proven_checks.saturating_add(1);
                                        cert.witnesses.push((stmt_id.as_usize() as u32, witness));
                                    }
                                    proven_places.push((stmt_id, proj_idx));
                                }
                                let Some(next) =
                                    advance_projection_ty(cur_ty_id, proj, interner, types)
                                else {
                                    break;
                                };
                                cur_ty_id = next;
                            }
                            _ => {
                                let Some(next) =
                                    advance_projection_ty(cur_ty_id, proj, interner, types)
                                else {
                                    break;
                                };
                                cur_ty_id = next;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (proven, proven_places)
}

#[allow(clippy::too_many_arguments)]
fn operand_proven_in_bounds(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    values: &Values<'_>,
    vra: &Option<ValueRangeInfo>,
    loops: &LoopForest,
    facts: &[GuardFact],
    block_id: BlockId,
    target: AccessTarget,
    index_temp: AmirOperand,
) -> Option<BoundsWitness> {
    if let Some(k) = const_nonneg_int(&index_temp, values, literal_pool) {
        match target {
            AccessTarget::Array(arr_len) => {
                if k < arr_len {
                    return Some(BoundsWitness::ConstInArray { k, arr_len });
                }
            }
            AccessTarget::Slice(Some(slice)) => {
                if let Some(&GuardFact::GeConst(len_t, min_len)) = facts.iter().find(|f| {
                    matches!(
                        **f,
                        GuardFact::GeConst(len_t, min_len)
                            if min_len > k && values.len_of(len_t) == Some(slice)
                    )
                }) {
                    return Some(BoundsWitness::ConstInSlice {
                        k,
                        len_temp: len_t,
                        min_len,
                    });
                }
            }
            AccessTarget::Slice(None) => return None,
        }
    }
    match index_temp {
        AmirOperand::Copy(index_temp) | AmirOperand::Move(index_temp) => {
            if let Some(witness) = index_proven_in_bounds(
                func,
                interner,
                literal_pool,
                values,
                vra,
                facts,
                block_id,
                target,
                index_temp,
            ) {
                return Some(witness);
            }
            offset_index_proven_in_bounds(
                func,
                interner,
                literal_pool,
                values,
                loops,
                facts,
                target,
                index_temp,
            )
        }
        _ => None,
    }
}

fn split_add_const(
    temp: TempId,
    values: &Values<'_>,
    pool: &AmirLiteralPool,
) -> Option<(TempId, u64)> {
    let root = values.root(temp)?;
    if values.single[root.as_usize()]
        && let Some(AmirRvalue::Binary {
            op: BinaryOp::Add,
            left,
            right,
        }) = values.definition[root.as_usize()]
    {
        if let (AmirOperand::Copy(lt) | AmirOperand::Move(lt), Some(k)) =
            (left, const_nonneg_int(right, values, pool))
            && let Some(lr) = values.root(*lt)
        {
            return Some((lr, k));
        }
        if let (Some(k), AmirOperand::Copy(rt) | AmirOperand::Move(rt)) =
            (const_nonneg_int(left, values, pool), right)
            && let Some(rr) = values.root(*rt)
        {
            return Some((rr, k));
        }
    }
    None
}

fn split_sub_const(
    temp: TempId,
    values: &Values<'_>,
    pool: &AmirLiteralPool,
) -> Option<(TempId, u64)> {
    let root = values.root(temp)?;
    if values.single[root.as_usize()]
        && let Some(AmirRvalue::Binary {
            op: BinaryOp::Sub,
            left: AmirOperand::Copy(lt) | AmirOperand::Move(lt),
            right,
        }) = values.definition[root.as_usize()]
        && let Some(m) = const_nonneg_int(right, values, pool)
        && m >= 1
        && let Some(lr) = values.root(*lt)
    {
        return Some((lr, m));
    }
    None
}

fn reach_upper_bounds(start: TempId, facts: &[GuardFact]) -> Vec<(TempId, bool)> {
    let mut best_strict: HashMap<TempId, bool> = HashMap::new();
    best_strict.insert(start, false);
    let mut frontier: Vec<(TempId, bool)> = vec![(start, false)];
    for _ in 0..4 {
        let mut next = Vec::new();
        for (curr, is_strict) in frontier {
            for &fact in facts {
                match fact {
                    GuardFact::Eq(a, b) => {
                        let peer = if curr == a {
                            Some(b)
                        } else if curr == b {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(p) = peer {
                            let prev = best_strict.get(&p).copied();
                            if prev.is_none() || (is_strict && prev == Some(false)) {
                                best_strict.insert(p, is_strict);
                                next.push((p, is_strict));
                            }
                        }
                    }
                    GuardFact::Le(a, b) if curr == a => {
                        let prev = best_strict.get(&b).copied();
                        if prev.is_none() || (is_strict && prev == Some(false)) {
                            best_strict.insert(b, is_strict);
                            next.push((b, is_strict));
                        }
                    }
                    GuardFact::Lt(a, b) if curr == a => {
                        let prev = best_strict.get(&b).copied();
                        if prev.is_none() || prev == Some(false) {
                            best_strict.insert(b, true);
                            next.push((b, true));
                        }
                    }
                    _ => {}
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    best_strict.remove(&start);
    let mut out: Vec<(TempId, bool)> = best_strict.into_iter().collect();
    out.sort_unstable_by_key(|(t, _)| t.as_usize());
    out
}

fn bound_within_target(
    bound: TempId,
    target: AccessTarget,
    facts: &[GuardFact],
    values: &Values<'_>,
    pool: &AmirLiteralPool,
) -> bool {
    let hits = |node: TempId| -> bool {
        match target {
            AccessTarget::Slice(Some(slice)) => values.len_of(node) == Some(slice),
            AccessTarget::Array(arr_len) => {
                const_nonneg_int(&AmirOperand::Copy(node), values, pool)
                    .is_some_and(|c| c <= arr_len)
                    || facts.iter().any(|f| {
                        matches!(
                            *f,
                            GuardFact::LtConst(t, u) if t == node && u > 0 && u - 1 <= arr_len
                        )
                    })
            }
            AccessTarget::Slice(None) => false,
        }
    };
    if hits(bound) {
        return true;
    }
    for (upper, _) in reach_upper_bounds(bound, facts) {
        if hits(upper) {
            return true;
        }
    }
    false
}

fn has_ge_const(node: TempId, min_needed: u64, facts: &[GuardFact]) -> bool {
    let mut visited = vec![node];
    let mut frontier = vec![node];
    for _ in 0..4 {
        let mut next = Vec::new();
        for curr in frontier {
            for &fact in facts {
                match fact {
                    GuardFact::GeConst(t, c) if t == curr && c >= min_needed => return true,
                    GuardFact::Eq(a, b) => {
                        let peer = if curr == a {
                            Some(b)
                        } else if curr == b {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(p) = peer
                            && !visited.contains(&p)
                        {
                            visited.push(p);
                            next.push(p);
                        }
                    }
                    _ => {}
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    false
}

fn collect_edge_args_to(
    block: &AmirBasicBlock,
    target: BlockId,
    param_idx: usize,
) -> Vec<AmirOperand> {
    let mut out = Vec::new();
    let push_args = |t: BlockId, args: &[AmirOperand], out: &mut Vec<AmirOperand>| {
        if t == target
            && let Some(op) = args.get(param_idx)
        {
            out.push(*op);
        }
    };
    match &block.terminator {
        AmirTerminator::Goto { target: t, args } => push_args(*t, args, &mut out),
        AmirTerminator::Branch {
            if_true,
            true_args,
            if_false,
            false_args,
            ..
        } => {
            push_args(*if_true, true_args, &mut out);
            push_args(*if_false, false_args, &mut out);
        }
        AmirTerminator::SwitchInt {
            targets,
            otherwise: (default, default_args),
            ..
        } => {
            for (_, tgt, args) in targets {
                push_args(*tgt, args, &mut out);
            }
            push_args(*default, default_args, &mut out);
        }
        AmirTerminator::Suspend { resume, args, .. } => push_args(*resume, args, &mut out),
        AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
    }
    out
}

fn is_inductive_zero_loop_counter(
    func: &AmirFunc,
    counter: TempId,
    max_step: u64,
    loops: &LoopForest,
    values: &Values<'_>,
    pool: &AmirLiteralPool,
) -> bool {
    for lp in &loops.loops {
        let header = lp.header;
        let Some(param_idx) = func
            .block_params(func.blocks[header.as_usize()].params)
            .iter()
            .position(|p| p.id == counter)
        else {
            continue;
        };
        let mut saw_entry = false;
        let mut saw_backedge = false;
        let mut valid = true;
        for &pred in &func.cfg.predecessors[header.as_usize()] {
            let args = collect_edge_args_to(&func.blocks[pred.as_usize()], header, param_idx);
            if args.is_empty() {
                valid = false;
                break;
            }
            let in_loop = lp.body.contains(&pred);
            for arg in args {
                if !in_loop {
                    if const_nonneg_int(&arg, values, pool) == Some(0) {
                        saw_entry = true;
                    } else {
                        valid = false;
                        break;
                    }
                } else {
                    let is_valid_step = match arg {
                        AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                            values.root(t) == Some(counter)
                                || split_add_const(t, values, pool)
                                    .is_some_and(|(b, step)| b == counter && step <= max_step)
                        }
                        _ => false,
                    };
                    if is_valid_step {
                        saw_backedge = true;
                    } else {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                break;
            }
        }
        if valid && saw_entry && saw_backedge {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn offset_index_proven_in_bounds(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    values: &Values<'_>,
    loops: &LoopForest,
    facts: &[GuardFact],
    target: AccessTarget,
    index_temp: TempId,
) -> Option<BoundsWitness> {
    let index_root = values.root(index_temp)?;
    if !is_unsigned(func, index_temp, interner) {
        return None;
    }
    let (base, k) = split_add_const(index_root, values, literal_pool).unwrap_or((index_root, 0));
    if !is_unsigned(func, base, interner) {
        return None;
    }

    // Rule 1: `base < (bound - M)` (or `<= bound - M`) with dominating `bound >= M`
    // and `bound <= target_len`. Discharges `(base + k)` when `k <= M` (`<`) or `k < M` (`<=`).
    for (lim, is_strict) in reach_upper_bounds(base, facts) {
        if let Some((bound, m)) = split_sub_const(lim, values, literal_pool)
            && ((is_strict && k <= m) || (!is_strict && k < m))
            && has_ge_const(bound, m, facts)
            && bound_within_target(bound, target, facts, values, literal_pool)
        {
            return Some(BoundsWitness::OffsetSubBound {
                k,
                bound,
                m,
                strict_guard: is_strict,
            });
        }
    }

    // Rule 2: Inductive SIMD window loop `i = 0; while (i + M <= bound) { ... s[i + k] ...; i += step }`.
    // Because real slices satisfy `len <= isize::MAX` and `0 <= step <= M <= 65_536`,
    // `i <= len <= isize::MAX` holds inductively so `i + M` never wraps.
    if let AccessTarget::Slice(Some(_)) = target {
        for &fact in facts {
            let (lhs, bound, strict_guard) = match fact {
                GuardFact::Le(lhs, bound) => (lhs, bound, false),
                GuardFact::Lt(lhs, bound) => (lhs, bound, true),
                _ => continue,
            };
            let Some((guard_base, m)) = split_add_const(lhs, values, literal_pool) else {
                continue;
            };
            if guard_base != base || m == 0 || m > 65_536 {
                continue;
            }
            let fits = if strict_guard { k <= m } else { k < m };
            if fits
                && bound_within_target(bound, target, facts, values, literal_pool)
                && is_inductive_zero_loop_counter(func, base, m, loops, values, literal_pool)
            {
                return Some(BoundsWitness::OffsetInductiveWindow {
                    k,
                    bound,
                    m,
                    strict_guard,
                });
            }
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn index_proven_in_bounds(
    func: &AmirFunc,
    interner: &TypeInterner,
    literal_pool: &AmirLiteralPool,
    values: &Values<'_>,
    vra: &Option<ValueRangeInfo>,
    facts: &[GuardFact],
    block_id: BlockId,
    target: AccessTarget,
    index_temp: TempId,
) -> Option<BoundsWitness> {
    if matches!(target, AccessTarget::Slice(None)) {
        return None;
    }
    let index = values.root(index_temp)?;

    // Reverse-loop non-underflow: `index = k - 1` where `k >= 1` holds on dominating path.
    let reverse_pred = if values.single[index.as_usize()]
        && let Some(AmirRvalue::Binary {
            op: BinaryOp::Sub,
            left: AmirOperand::Copy(k_t) | AmirOperand::Move(k_t),
            right,
        }) = values.definition[index.as_usize()]
        && const_nonneg_int(right, values, literal_pool) == Some(1)
        && let Some(k) = values.root(*k_t)
        && facts
            .iter()
            .any(|f| matches!(*f, GuardFact::GeConst(t, min_k) if t == k && min_k >= 1))
    {
        Some(k)
    } else {
        None
    };

    let nonneg_bitand = matches!(
        values.definition[index.as_usize()],
        Some(AmirRvalue::Binary {
            op: BinaryOp::BitAnd,
            ..
        })
    ) && facts.iter().any(|f| {
        matches!(
            *f,
            GuardFact::LtConst(t, limit) if t == index && limit <= i64::MAX as u64
        )
    });
    let non_negative = is_unsigned(func, index_temp, interner)
        || reverse_pred.is_some()
        || nonneg_bitand
        || facts
            .iter()
            .any(|f| matches!(*f, GuardFact::GeConst(t, _) if t == index))
        || (is_signed_integer(func, index_temp, interner)
            && vra.as_ref().is_some_and(|info| {
                info.is_non_negative(block_id, index_temp)
                    || values
                        .root(index_temp)
                        .is_some_and(|root| info.is_non_negative(block_id, root))
            }));
    if !non_negative {
        return None;
    }

    let check_hit = |curr: TempId, is_strict: bool| -> Option<BoundsWitness> {
        if !is_strict {
            return None;
        }
        match target {
            AccessTarget::Slice(Some(slice)) if values.len_of(curr) == Some(slice) => {
                Some(BoundsWitness::GuardedLtSlice {
                    len_temp: curr,
                    nonneg_proven: non_negative,
                })
            }
            _ => None,
        }
    };

    // Bounded 4-hop closure over dominating Lt / Le / Eq / LtConst facts.
    // `best_strict[t]` tracks whether we reached `index < t` (true) or `index <= t` (false).
    let mut best_strict: HashMap<TempId, bool> = HashMap::new();
    best_strict.insert(index, false);
    let mut frontier: Vec<(TempId, bool)> = vec![(index, false)];
    if let Some(k) = reverse_pred {
        if let Some(w) = check_hit(k, true) {
            return Some(w);
        }
        best_strict.insert(k, true);
        frontier.push((k, true));
    }

    for _hop in 0..4 {
        let mut next_frontier: Vec<(TempId, bool)> = Vec::new();
        for (curr, is_strict) in frontier {
            for &fact in facts {
                match fact {
                    GuardFact::Eq(a, b) => {
                        let peer = if curr == a {
                            Some(b)
                        } else if curr == b {
                            Some(a)
                        } else {
                            None
                        };
                        if let Some(p) = peer {
                            if let Some(w) = check_hit(p, is_strict) {
                                return Some(w);
                            }
                            let prev = best_strict.get(&p).copied();
                            if prev.is_none() || (is_strict && prev == Some(false)) {
                                best_strict.insert(p, is_strict);
                                next_frontier.push((p, is_strict));
                            }
                        }
                    }
                    GuardFact::Le(a, b) if curr == a => {
                        if let Some(w) = check_hit(b, is_strict) {
                            return Some(w);
                        }
                        let prev = best_strict.get(&b).copied();
                        if prev.is_none() || (is_strict && prev == Some(false)) {
                            best_strict.insert(b, is_strict);
                            next_frontier.push((b, is_strict));
                        }
                    }
                    GuardFact::Lt(a, b) if curr == a => {
                        if let Some(w) = check_hit(b, true) {
                            return Some(w);
                        }
                        let prev = best_strict.get(&b).copied();
                        if prev.is_none() || prev == Some(false) {
                            best_strict.insert(b, true);
                            next_frontier.push((b, true));
                        }
                    }
                    GuardFact::LtConst(a, limit) if curr == a => {
                        let strict_upper = if is_strict {
                            let Some(dec) = limit.checked_sub(1) else {
                                continue;
                            };
                            dec
                        } else {
                            limit
                        };
                        if let AccessTarget::Array(arr_len) = target
                            && strict_upper <= arr_len
                        {
                            return Some(BoundsWitness::GuardedLtConstArray {
                                strict_upper,
                                arr_len,
                                nonneg_proven: non_negative,
                            });
                        }
                        if let AccessTarget::Slice(Some(slice)) = target
                            && let Some(&GuardFact::GeConst(len_t, min_len)) =
                                facts.iter().find(|gf| {
                                    matches!(
                                        **gf,
                                        GuardFact::GeConst(len_t, min_len)
                                            if strict_upper <= min_len
                                                && values.len_of(len_t) == Some(slice)
                                    )
                                })
                        {
                            return Some(BoundsWitness::GuardedLtConstSlice {
                                strict_upper,
                                len_temp: len_t,
                                min_len,
                                nonneg_proven: non_negative,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
    }

    None
}

/// Definitions of each temp; only single-definition temps carry facts.
struct Values<'f> {
    func: &'f AmirFunc,
    interner: &'f TypeInterner,
    definition: Vec<Option<&'f AmirRvalue>>,
    trivial_param: Vec<Option<TempId>>,
    single: Vec<bool>,
    local_def: Vec<Option<AmirOperand>>,
    local_single: Vec<bool>,
}

fn int_cast_preserves_order(
    src_ty: crate::types::TypeId,
    dst_ty: crate::types::TypeId,
    interner: &TypeInterner,
) -> bool {
    if src_ty == dst_ty {
        return true;
    }
    use crate::types::Primitive as P;
    match (interner.resolve(src_ty), interner.resolve(dst_ty)) {
        (ArType::Primitive(s), ArType::Primitive(d)) => match s {
            P::U8 | P::Byte => matches!(
                d,
                P::U8 | P::Byte | P::U16 | P::U32 | P::Uint | P::U64 | P::USize
            ),
            P::U16 => matches!(d, P::U16 | P::U32 | P::Uint | P::U64 | P::USize),
            P::U32 | P::Uint => matches!(d, P::U32 | P::Uint | P::U64 | P::USize),
            P::U64 => matches!(d, P::U64),
            P::I8 => matches!(d, P::I8 | P::I16 | P::I32 | P::Int | P::I64 | P::ISize),
            P::I16 => matches!(d, P::I16 | P::I32 | P::Int | P::I64 | P::ISize),
            P::I32 => matches!(d, P::I32 | P::Int | P::I64 | P::ISize),
            P::Int => matches!(d, P::Int | P::I64 | P::ISize),
            P::I64 => matches!(d, P::I64),
            _ => false,
        },
        _ => false,
    }
}

impl<'f> Values<'f> {
    fn new(func: &'f AmirFunc, interner: &'f TypeInterner) -> Self {
        let mut count = vec![0u32; func.temps.len()];
        let mut definition = vec![None; func.temps.len()];
        let mut local_count = vec![0u32; func.locals.len()];
        let mut local_def = vec![None; func.locals.len()];
        for &param in &func.params {
            count[param.as_usize()] += 1;
        }
        for param in &func.block_params {
            count[param.id.as_usize()] += 1;
        }
        for stmt in func.stmts.payloads.iter() {
            match stmt {
                AmirStmt::Assign { lhs, rhs } => {
                    count[lhs.as_usize()] += 1;
                    definition[lhs.as_usize()] = Some(rhs);
                    if let AmirRvalue::BorrowMut(place) = rhs
                        && place.projections.is_empty()
                    {
                        local_count[place.local.as_usize()] += 1;
                    }
                    if let AmirRvalue::RelativeBorrow {
                        local,
                        mutable: true,
                    } = rhs
                    {
                        local_count[local.as_usize()] += 1;
                    }
                }
                AmirStmt::Store { lhs, rhs } => {
                    if lhs.projections.is_empty() {
                        local_count[lhs.local.as_usize()] += 1;
                        local_def[lhs.local.as_usize()] = Some(*rhs);
                    }
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => count[lhs.as_usize()] += 1,
                _ => {}
            }
        }
        let single: Vec<bool> = count.iter().map(|&defs| defs == 1).collect();
        let local_single = local_count.iter().map(|&defs| defs == 1).collect();
        let mut trivial_param = vec![None; func.temps.len()];
        for block in &func.blocks {
            let params = func.block_params(block.params);
            if params.is_empty() {
                continue;
            }
            let Some(pred_id) = only_predecessor(func, block.id) else {
                continue;
            };
            let Some(pred) = func.blocks.get(pred_id.as_usize()) else {
                continue;
            };
            let incoming_args: &[AmirOperand] = match &pred.terminator {
                AmirTerminator::Goto { target, args } if *target == block.id => args,
                AmirTerminator::Branch {
                    if_true,
                    if_false,
                    true_args,
                    false_args,
                    ..
                } if if_true != if_false => {
                    if *if_true == block.id {
                        true_args
                    } else if *if_false == block.id {
                        false_args
                    } else {
                        continue;
                    }
                }
                _ => continue,
            };
            for (idx, bp) in params.iter().enumerate() {
                if single.get(bp.id.as_usize()).copied() == Some(true)
                    && let Some(AmirOperand::Copy(src) | AmirOperand::Move(src)) =
                        incoming_args.get(idx)
                {
                    trivial_param[bp.id.as_usize()] = Some(*src);
                }
            }
        }
        Self {
            func,
            interner,
            definition,
            trivial_param,
            single,
            local_def,
            local_single,
        }
    }

    fn local_root(&self, local: LocalId) -> Option<TempId> {
        if !*self.local_single.get(local.as_usize())? {
            return None;
        }
        match self.local_def.get(local.as_usize()).copied().flatten()? {
            AmirOperand::Copy(source) | AmirOperand::Move(source) => self.root(source),
            _ => None,
        }
    }

    /// The value a temp holds, following single-definition copies, widening same-signedness
    /// casts, and immutable local stores.
    fn root(&self, temp: TempId) -> Option<TempId> {
        let mut current = temp;
        for _ in 0..=self.func.temps.len() {
            if !self.single[current.as_usize()] {
                return None;
            }
            match self.definition[current.as_usize()] {
                Some(AmirRvalue::Use(AmirOperand::Copy(source) | AmirOperand::Move(source))) => {
                    let cur_ty = self.func.temps[current.as_usize()].ty;
                    let src_ty = self.func.temps[source.as_usize()].ty;
                    if int_cast_preserves_order(src_ty, cur_ty, self.interner)
                        || !is_integer(self.func, current, self.interner)
                    {
                        current = *source;
                    } else {
                        return Some(current);
                    }
                }
                Some(AmirRvalue::Load(place)) if place.projections.is_empty() => {
                    if !*self.local_single.get(place.local.as_usize())? {
                        return None;
                    }
                    match self.local_def[place.local.as_usize()] {
                        Some(AmirOperand::Copy(source) | AmirOperand::Move(source)) => {
                            let cur_ty = self.func.temps[current.as_usize()].ty;
                            let src_ty = self.func.temps[source.as_usize()].ty;
                            if int_cast_preserves_order(src_ty, cur_ty, self.interner)
                                || !is_integer(self.func, current, self.interner)
                            {
                                current = source;
                            } else {
                                return Some(current);
                            }
                        }
                        _ => return None,
                    }
                }
                None => {
                    let Some(source) = self.trivial_param[current.as_usize()] else {
                        return Some(current);
                    };
                    let cur_ty = self.func.temps[current.as_usize()].ty;
                    let src_ty = self.func.temps[source.as_usize()].ty;
                    if int_cast_preserves_order(src_ty, cur_ty, self.interner)
                        || !is_integer(self.func, current, self.interner)
                    {
                        current = source;
                    } else {
                        return Some(current);
                    }
                }
                _ => return Some(current),
            }
        }
        None
    }

    fn resolve_rvalue(&self, temp: TempId) -> Option<&'f AmirRvalue> {
        let mut current = temp;
        for _ in 0..16 {
            if !self
                .single
                .get(current.as_usize())
                .copied()
                .unwrap_or(false)
            {
                return None;
            }
            match self.definition[current.as_usize()] {
                Some(AmirRvalue::Use(AmirOperand::Copy(src) | AmirOperand::Move(src)))
                    if self.func.temps[current.as_usize()].ty
                        == self.func.temps[src.as_usize()].ty =>
                {
                    current = *src;
                }
                Some(AmirRvalue::Load(place)) if place.projections.is_empty() => {
                    if self.local_single.get(place.local.as_usize()).copied() != Some(true) {
                        return None;
                    }
                    match self.local_def[place.local.as_usize()] {
                        Some(AmirOperand::Copy(src) | AmirOperand::Move(src)) => {
                            current = src;
                        }
                        _ => return None,
                    }
                }
                Some(rvalue) => return Some(rvalue),
                None => {
                    current = self.trivial_param[current.as_usize()]?;
                }
            }
        }
        None
    }

    /// The slice whose length `temp` holds.
    fn len_of(&self, temp: TempId) -> Option<TempId> {
        match self.definition[temp.as_usize()] {
            Some(AmirRvalue::Len(AmirOperand::Copy(slice) | AmirOperand::Move(slice))) => {
                self.root(*slice)
            }
            _ => None,
        }
    }
}

fn fixed_unsigned_or_signed_max(ty: TypeId, interner: &TypeInterner) -> Option<i128> {
    use crate::types::Primitive as P;
    match interner.resolve(ty) {
        ArType::Primitive(P::U8 | P::Byte) => Some(i128::from(u8::MAX)),
        ArType::Primitive(P::U16) => Some(i128::from(u16::MAX)),
        ArType::Primitive(P::U32 | P::Uint) => Some(i128::from(u32::MAX)),
        ArType::Primitive(P::U64) => Some(i128::from(u64::MAX)),
        ArType::Primitive(P::I8) => Some(i128::from(i8::MAX)),
        ArType::Primitive(P::I16) => Some(i128::from(i16::MAX)),
        ArType::Primitive(P::I32 | P::Int) => Some(i128::from(i32::MAX)),
        ArType::Primitive(P::I64) => Some(i128::from(i64::MAX)),
        _ => None,
    }
}

fn const_nonneg_int(op: &AmirOperand, values: &Values<'_>, pool: &AmirLiteralPool) -> Option<u64> {
    let mut cur = *op;
    for _ in 0..8 {
        match cur {
            AmirOperand::Constant(AmirConstant::Pool(id)) => {
                let AmirLiteralEntry::Int(text) = pool.get(id) else {
                    return None;
                };
                let raw = parse_int_literal(text)?;
                return u64::try_from(raw).ok();
            }
            AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                if !values.single[t.as_usize()] {
                    return None;
                }
                if let Some(AmirRvalue::Use(inner)) = values.definition[t.as_usize()] {
                    let cur_ty = values.func.temps[t.as_usize()].ty;
                    match inner {
                        AmirOperand::Copy(src) | AmirOperand::Move(src) => {
                            let src_ty = values.func.temps[src.as_usize()].ty;
                            if !int_cast_preserves_order(src_ty, cur_ty, values.interner) {
                                return None;
                            }
                        }
                        AmirOperand::Constant(_) => {
                            // Do not peel a narrowed/reinterpreted constant without verifying bounds.
                            if let AmirOperand::Constant(AmirConstant::Pool(id)) = inner
                                && let AmirLiteralEntry::Int(text) = pool.get(*id)
                                && let Some(raw) = parse_int_literal(text)
                                && let Some(max) =
                                    fixed_unsigned_or_signed_max(cur_ty, values.interner)
                                && (raw < 0 || raw > max)
                            {
                                return None;
                            }
                        }
                        _ => return None,
                    }
                    cur = *inner;
                } else if let Some(AmirRvalue::Load(place)) = values.definition[t.as_usize()]
                    && place.projections.is_empty()
                    && values.local_single.get(place.local.as_usize()).copied() == Some(true)
                    && let Some(inner) = values.local_def[place.local.as_usize()]
                {
                    cur = inner;
                } else {
                    let src = values.trivial_param.get(t.as_usize()).copied().flatten()?;
                    cur = AmirOperand::Copy(src);
                }
            }
            _ => return None,
        }
    }
    None
}

/// Relational facts established on entry to dominated blocks (and at `Select` / `BitAnd` definitions).
fn guard_facts(
    func: &AmirFunc,
    values: &Values<'_>,
    pool: &AmirLiteralPool,
    interner: &TypeInterner,
) -> Vec<Vec<GuardFact>> {
    let mut facts = vec![Vec::new(); func.blocks.len()];
    for block in &func.blocks {
        for stmt in func.block_stmts(block.id) {
            if let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::Binary {
                        op: BinaryOp::BitAnd,
                        left,
                        right,
                    },
            } = stmt
                && values.single[lhs.as_usize()]
                && is_integer(func, *lhs, interner)
            {
                let mask = const_nonneg_int(right, values, pool)
                    .or_else(|| const_nonneg_int(left, values, pool));
                if let Some(mask) = mask
                    && let Some(limit) = mask.checked_add(1)
                {
                    let fits_nonneg = is_unsigned(func, *lhs, interner) || mask <= i32::MAX as u64;
                    if fits_nonneg {
                        facts[block.id.as_usize()].push(GuardFact::LtConst(*lhs, limit));
                        if let Some(root) = values.root(*lhs)
                            && root != *lhs
                        {
                            facts[block.id.as_usize()].push(GuardFact::LtConst(root, limit));
                        }
                    }
                }
            }

            // Derive `min` upper bounds from pure `Select` expressions defined in this block.
            let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::Select {
                        condition: AmirOperand::Copy(cond) | AmirOperand::Move(cond),
                        if_true: AmirOperand::Copy(t_op) | AmirOperand::Move(t_op),
                        if_false: AmirOperand::Copy(f_op) | AmirOperand::Move(f_op),
                    },
            } = stmt
            else {
                continue;
            };
            if !values.single[lhs.as_usize()] || !values.single[cond.as_usize()] {
                continue;
            }
            let Some(AmirRvalue::Binary {
                op,
                left: AmirOperand::Copy(left) | AmirOperand::Move(left),
                right: AmirOperand::Copy(right) | AmirOperand::Move(right),
            }) = values.definition[cond.as_usize()]
            else {
                continue;
            };
            if !is_integer(func, *left, interner) || !is_integer(func, *right, interner) {
                continue;
            }
            let (Some(res), Some(l), Some(r), Some(tv), Some(fv)) = (
                values.root(*lhs),
                values.root(*left),
                values.root(*right),
                values.root(*t_op),
                values.root(*f_op),
            ) else {
                continue;
            };
            let is_min = (tv == l && fv == r && matches!(op, BinaryOp::Lt | BinaryOp::LtEqual))
                || (tv == r && fv == l && matches!(op, BinaryOp::Gt | BinaryOp::GtEqual));
            if is_min {
                facts[block.id.as_usize()].push(GuardFact::Le(res, l));
                facts[block.id.as_usize()].push(GuardFact::Le(res, r));
            }
        }

        let AmirTerminator::Branch {
            condition: AmirOperand::Copy(condition) | AmirOperand::Move(condition),
            if_true,
            if_false,
            ..
        } = &block.terminator
        else {
            continue;
        };
        if if_true == if_false {
            continue;
        }
        if only_predecessor(func, *if_true) == Some(block.id) {
            let mut true_facts = Vec::new();
            collect_branch_facts(
                *condition,
                true,
                0,
                func,
                values,
                pool,
                interner,
                &mut true_facts,
            );
            facts[if_true.as_usize()].extend(true_facts);
        }
        if only_predecessor(func, *if_false) == Some(block.id) {
            let mut false_facts = Vec::new();
            collect_branch_facts(
                *condition,
                false,
                0,
                func,
                values,
                pool,
                interner,
                &mut false_facts,
            );
            facts[if_false.as_usize()].extend(false_facts);
        }
    }
    facts
}

fn const_bool(op: &AmirOperand, values: &Values<'_>) -> Option<bool> {
    let mut cur = *op;
    for _ in 0..8 {
        match cur {
            AmirOperand::Constant(AmirConstant::Bool(b)) => return Some(b),
            AmirOperand::Copy(t) | AmirOperand::Move(t) => {
                if values.single.get(t.as_usize()).copied() != Some(true) {
                    return None;
                }
                match values.definition[t.as_usize()] {
                    Some(AmirRvalue::Use(inner)) => cur = *inner,
                    Some(AmirRvalue::Load(place))
                        if place.projections.is_empty()
                            && values.local_single.get(place.local.as_usize()).copied()
                                == Some(true) =>
                    {
                        cur = values.local_def[place.local.as_usize()]?;
                    }
                    None => {
                        cur = AmirOperand::Copy(values.trivial_param[t.as_usize()]?);
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_branch_facts(
    cond: TempId,
    holds_true: bool,
    depth: usize,
    func: &AmirFunc,
    values: &Values<'_>,
    pool: &AmirLiteralPool,
    interner: &TypeInterner,
    out: &mut Vec<GuardFact>,
) {
    if depth >= 6 {
        return;
    }
    let Some(rvalue) = values.resolve_rvalue(cond) else {
        return;
    };
    let operand_temp = |op: &AmirOperand| match op {
        AmirOperand::Copy(t) | AmirOperand::Move(t) => Some(*t),
        _ => None,
    };
    match rvalue {
        AmirRvalue::Unary {
            op: crate::ops::UnaryOp::Not,
            operand,
        } => {
            if let Some(inner) = operand_temp(operand) {
                collect_branch_facts(
                    inner,
                    !holds_true,
                    depth + 1,
                    func,
                    values,
                    pool,
                    interner,
                    out,
                );
            }
        }
        AmirRvalue::Select {
            condition,
            if_true,
            if_false,
        } => {
            let t_const = const_bool(if_true, values);
            let f_const = const_bool(if_false, values);
            if t_const == Some(true) && !holds_true {
                // `(c ? true : f) == false`  <=>  `c == false && f == false`
                if let Some(c) = operand_temp(condition) {
                    collect_branch_facts(c, false, depth + 1, func, values, pool, interner, out);
                }
                if let Some(f) = operand_temp(if_false) {
                    collect_branch_facts(f, false, depth + 1, func, values, pool, interner, out);
                }
            } else if f_const == Some(false) && holds_true {
                // `(c ? t : false) == true`  <=>  `c == true && t == true`
                if let Some(c) = operand_temp(condition) {
                    collect_branch_facts(c, true, depth + 1, func, values, pool, interner, out);
                }
                if let Some(t) = operand_temp(if_true) {
                    collect_branch_facts(t, true, depth + 1, func, values, pool, interner, out);
                }
            } else if f_const == Some(true) && !holds_true {
                // `(c ? t : true) == false`  <=>  `c == true && t == false`
                if let Some(c) = operand_temp(condition) {
                    collect_branch_facts(c, true, depth + 1, func, values, pool, interner, out);
                }
                if let Some(t) = operand_temp(if_true) {
                    collect_branch_facts(t, false, depth + 1, func, values, pool, interner, out);
                }
            } else if t_const == Some(false) && holds_true {
                // `(c ? false : f) == true`  <=>  `c == false && f == true`
                if let Some(c) = operand_temp(condition) {
                    collect_branch_facts(c, false, depth + 1, func, values, pool, interner, out);
                }
                if let Some(f) = operand_temp(if_false) {
                    collect_branch_facts(f, true, depth + 1, func, values, pool, interner, out);
                }
            }
        }
        AmirRvalue::Binary {
            op: BinaryOp::And,
            left,
            right,
        } if holds_true => {
            if let Some(l) = operand_temp(left) {
                collect_branch_facts(l, true, depth + 1, func, values, pool, interner, out);
            }
            if let Some(r) = operand_temp(right) {
                collect_branch_facts(r, true, depth + 1, func, values, pool, interner, out);
            }
        }
        AmirRvalue::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } if !holds_true => {
            if let Some(l) = operand_temp(left) {
                collect_branch_facts(l, false, depth + 1, func, values, pool, interner, out);
            }
            if let Some(r) = operand_temp(right) {
                collect_branch_facts(r, false, depth + 1, func, values, pool, interner, out);
            }
        }
        AmirRvalue::Binary { op, left, right } => {
            let left_temp = match left {
                AmirOperand::Copy(t) | AmirOperand::Move(t) if is_integer(func, *t, interner) => {
                    values.root(*t)
                }
                _ => None,
            };
            let right_temp = match right {
                AmirOperand::Copy(t) | AmirOperand::Move(t) if is_integer(func, *t, interner) => {
                    values.root(*t)
                }
                _ => None,
            };
            let left_const = const_nonneg_int(left, values, pool);
            let right_const = const_nonneg_int(right, values, pool);

            if let (Some(l), Some(c)) = (left_temp, right_const) {
                match (op, holds_true) {
                    (BinaryOp::Lt, true) | (BinaryOp::GtEqual, false) => {
                        out.push(GuardFact::LtConst(l, c));
                    }
                    (BinaryOp::Lt, false) | (BinaryOp::GtEqual, true) => {
                        out.push(GuardFact::GeConst(l, c));
                    }
                    (BinaryOp::LtEqual, true) | (BinaryOp::Gt, false) => {
                        if let Some(u) = c.checked_add(1) {
                            out.push(GuardFact::LtConst(l, u));
                        }
                    }
                    (BinaryOp::LtEqual, false) | (BinaryOp::Gt, true) => {
                        if let Some(u) = c.checked_add(1) {
                            out.push(GuardFact::GeConst(l, u));
                        }
                    }
                    (BinaryOp::NotEqual, true) | (BinaryOp::Equal, false)
                        if c == 0 && is_unsigned(func, l, interner) =>
                    {
                        out.push(GuardFact::GeConst(l, 1));
                    }
                    _ => {}
                }
            } else if let (Some(c), Some(r)) = (left_const, right_temp) {
                match (op, holds_true) {
                    (BinaryOp::Gt, true) | (BinaryOp::LtEqual, false) => {
                        out.push(GuardFact::LtConst(r, c));
                    }
                    (BinaryOp::Gt, false) | (BinaryOp::LtEqual, true) => {
                        out.push(GuardFact::GeConst(r, c));
                    }
                    (BinaryOp::GtEqual, true) | (BinaryOp::Lt, false) => {
                        if let Some(u) = c.checked_add(1) {
                            out.push(GuardFact::LtConst(r, u));
                        }
                    }
                    (BinaryOp::GtEqual, false) | (BinaryOp::Lt, true) => {
                        if let Some(u) = c.checked_add(1) {
                            out.push(GuardFact::GeConst(r, u));
                        }
                    }
                    (BinaryOp::NotEqual, true) | (BinaryOp::Equal, false)
                        if c == 0 && is_unsigned(func, r, interner) =>
                    {
                        out.push(GuardFact::GeConst(r, 1));
                    }
                    _ => {}
                }
            } else if let (Some(l), Some(r)) = (left_temp, right_temp) {
                match (op, holds_true) {
                    (BinaryOp::Lt, true) | (BinaryOp::GtEqual, false) => {
                        out.push(GuardFact::Lt(l, r));
                    }
                    (BinaryOp::Lt, false) | (BinaryOp::GtEqual, true) => {
                        out.push(GuardFact::Le(r, l));
                    }
                    (BinaryOp::Gt, true) | (BinaryOp::LtEqual, false) => {
                        out.push(GuardFact::Lt(r, l));
                    }
                    (BinaryOp::Gt, false) | (BinaryOp::LtEqual, true) => {
                        out.push(GuardFact::Le(l, r));
                    }
                    (BinaryOp::Equal, true) | (BinaryOp::NotEqual, false) => {
                        out.push(GuardFact::Eq(l, r));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn only_predecessor(func: &AmirFunc, block: BlockId) -> Option<BlockId> {
    match func.cfg.predecessors.get(block.as_usize())?.as_slice() {
        [predecessor] => Some(*predecessor),
        _ => None,
    }
}

fn dominating_facts(
    block: BlockId,
    dominators: &Dominators,
    guards: &[Vec<GuardFact>],
) -> Vec<GuardFact> {
    let mut facts = Vec::new();
    let mut current = block;
    for _ in 0..guards.len() {
        facts.extend_from_slice(&guards[current.as_usize()]);
        match dominators.immediate_dominator(current) {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    facts
}

fn is_integer(func: &AmirFunc, temp: TempId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(func.temps[temp.as_usize()].ty),
        ArType::Primitive(primitive) if primitive.is_integer()
    )
}

fn is_unsigned(func: &AmirFunc, temp: TempId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(func.temps[temp.as_usize()].ty),
        ArType::Primitive(primitive) if primitive.is_integer() && !primitive.is_signed()
    )
}

fn is_signed_integer(func: &AmirFunc, temp: TempId, interner: &TypeInterner) -> bool {
    matches!(
        interner.resolve(func.temps[temp.as_usize()].ty),
        ArType::Primitive(primitive) if primitive.is_integer() && primitive.is_signed()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirConstant, AmirStmtTable, AmirTemp};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::Primitive;

    fn mk_temp(id: usize, ty: crate::types::TypeId) -> AmirTemp {
        AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        }
    }

    #[test]
    fn signed_index_requires_non_negative_range_before_discharging() {
        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let zero = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));

        // Build CFG:
        // b0: t2 = i >= 0; branch(t2, b1, b3)
        // b1: t3 = len(s); t4 = i < t3; branch(t4, b2, b3)
        // b2: t5 = s[i]  -> MUST be discharged (`in_bounds = true`)!
        // b3: return
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::GtEqual,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: zero,
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s0);

        let mut r1 = DenseRange::empty();
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: AmirOperand::Copy(TempId::from_usize(3)),
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s1);
        crate::amir::program::extend_block_range(&mut r1, s2);

        let mut r2 = DenseRange::empty();
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(1)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r2, s3);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(2)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(4)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: u8_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, slice_ty),
                mk_temp(1, i32_ty),
                mk_temp(2, bool_ty),
                mk_temp(3, i32_ty),
                mk_temp(4, bool_ty),
                mk_temp(5, u8_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 1);

        // If the non-negativity guard is removed (b0 jumps unconditionally to b1),
        // negative `i < len(s)` MUST NOT be discharged!
        func.blocks[0].terminator = AmirTerminator::Goto {
            target: BlockId::from_usize(1),
            args: Vec::new(),
        };
        if let AmirStmt::Assign {
            rhs: AmirRvalue::IndexAccess { in_bounds, .. },
            ..
        } = func.stmt_mut(s3)
        {
            *in_bounds = false;
        }
        func.cfg = compute_cfg_edges(&func.blocks);
        am.invalidate(crate::pass_manager::PreservedAnalyses::none());
        let discharged_unguarded =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged_unguarded, 0);
    }

    #[test]
    fn store_projection_index_discharged_when_guarded() {
        use crate::amir::{AmirLocal, AmirPlace};
        let interner = TypeInterner::new();
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let mut_slice_ty = interner.intern(ArType::MutSlice(u8_ty));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = AmirLiteralPool::default();
        let val_lit = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("7")));

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // Store param t0 into local l0 (`let mut y`), compute len(l0), test i < len
        let s0 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::SmallVec::new(),
            },
            rhs: AmirOperand::Copy(TempId::from_usize(0)),
        });
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(2),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(3),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(1)),
                right: AmirOperand::Copy(TempId::from_usize(2)),
            },
        });
        crate::amir::program::extend_block_range(&mut r0, s0);
        crate::amir::program::extend_block_range(&mut r0, s1);
        crate::amir::program::extend_block_range(&mut r0, s2);

        let mut r1 = DenseRange::empty();
        let s3 = stmts.push(AmirStmt::Store {
            lhs: AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![AmirProjection::Index {
                    index: AmirOperand::Copy(TempId::from_usize(1)),
                    in_bounds: false,
                }],
            },
            rhs: val_lit,
        });
        crate::amir::program::extend_block_range(&mut r1, s3);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(3)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(2),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: u8_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: vec![AmirLocal {
                id: LocalId::from_usize(0),
                symbol: Some(SymbolId::new(0, 2)),
                ty: mut_slice_ty,
                is_memory: true,
                span: crate::Span::new(0, 0, 0),
                use_span: None,
            }],
            temps: vec![
                mk_temp(0, mut_slice_ty),
                mk_temp(1, usize_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, bool_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 1);
        match func.stmt(s3) {
            AmirStmt::Store { lhs, .. } => match lhs.projections.first() {
                Some(AmirProjection::Index { in_bounds, .. }) => assert!(*in_bounds),
                other => panic!("expected Index projection, got {other:?}"),
            },
            other => panic!("expected Store, got {other:?}"),
        }
    }

    #[test]
    fn discharges_multi_slice_min_select_and_equality_and_fixed_array() {
        let interner = TypeInterner::new();
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let arr_ty = interner.intern(ArType::Array(4, u8_ty));
        let mut pool = AmirLiteralPool::default();
        let c4 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("4")));

        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // t3 = len(a), t4 = len(b), t5 = t3 < t4, t6 = select(t5, t3, t4), t7 = i < t6
        // AND len(b) == len(c) checked on true branch -> indexing a[i], b[i], c[i], arr[i_arr] (where i_arr < 4).
        let s0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
        });
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(1))),
        });
        let s2 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(6),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(4)),
                right: AmirOperand::Copy(TempId::from_usize(5)),
            },
        });
        let s3 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(7),
            rhs: AmirRvalue::Select {
                condition: AmirOperand::Copy(TempId::from_usize(6)),
                if_true: AmirOperand::Copy(TempId::from_usize(4)),
                if_false: AmirOperand::Copy(TempId::from_usize(5)),
            },
        });
        let s4 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(8),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: AmirOperand::Copy(TempId::from_usize(7)),
            },
        });
        for s in [s0, s1, s2, s3, s4] {
            crate::amir::program::extend_block_range(&mut r0, s);
        }

        let mut r1 = DenseRange::empty();
        let s5 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Lt,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: c4,
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s5);

        let mut r2 = DenseRange::empty();
        let idx_a = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(10),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        let idx_b = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        let idx_arr = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(12),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(3)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        for s in [idx_a, idx_b, idx_arr] {
            crate::amir::program::extend_block_range(&mut r2, s);
        }

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(8)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(9)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 2),
            return_type: u8_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
                TempId::from_usize(3),
            ],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, slice_ty),
                mk_temp(1, slice_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, arr_ty),
                mk_temp(4, usize_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, bool_ty),
                mk_temp(7, usize_ty),
                mk_temp(8, bool_ty),
                mk_temp(9, bool_ty),
                mk_temp(10, u8_ty),
                mk_temp(11, u8_ty),
                mk_temp(12, u8_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 3);
        for sid in [idx_a, idx_b, idx_arr] {
            match func.stmt(sid) {
                AmirStmt::Assign {
                    rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                    ..
                } => assert!(*in_bounds),
                other => panic!("expected IndexAccess, got {other:?}"),
            }
        }
    }

    #[test]
    fn discharges_constant_array_guarded_slice_const_bitmask_and_reverse_loop_and_rejects_unsafe() {
        let interner = TypeInterner::new();
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let arr_ty = interner.intern(ArType::Array(4, u8_ty));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let mut pool = AmirLiteralPool::default();
        let c0 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c1 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("1")));
        let c3 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("3")));
        let c4 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("4")));

        // bb0:
        //   t4 = arr[3]                    (const index on [4]u8 -> IN BOUNDS)
        //   t5 = raw & 3
        //   t6 = arr[t5]                   (bitmask & 3 on [4]u8 -> IN BOUNDS)
        //   t7 = k - 1                     (unguarded k - 1 -> MUST STAY in_bounds = false)
        //   t8 = slice[t7]
        //   t9 = len(slice)
        //   t10 = t9 >= 4
        //   branch(t10, bb1, bb3)
        // bb1:
        //   t11 = slice[3]                 (const 3 under len >= 4 -> IN BOUNDS)
        //   t12 = k > 0
        //   branch(t12, bb2, bb3)
        // bb2:
        //   t13 = k <= t9
        //   branch(t13, bb4, bb3)
        // bb4:
        //   t14 = k - 1
        //   t15 = slice[t14]               (k > 0 && k <= len -> IN BOUNDS)
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let s_const_arr = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(4),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: c3,
                in_bounds: false,
            },
        });
        let s_mask_def = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(5),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::BitAnd,
                left: AmirOperand::Copy(TempId::from_usize(2)),
                right: c3,
            },
        });
        let s_mask_idx = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(6),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(5)),
                in_bounds: false,
            },
        });
        let s_unguarded_sub = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(7),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Sub,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: c1,
            },
        });
        let s_unguarded_idx = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(8),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(7)),
                in_bounds: false,
            },
        });
        let s_len = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(1))),
        });
        let s_ge4 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(10),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::GtEqual,
                left: AmirOperand::Copy(TempId::from_usize(9)),
                right: c4,
            },
        });
        for s in [
            s_const_arr,
            s_mask_def,
            s_mask_idx,
            s_unguarded_sub,
            s_unguarded_idx,
            s_len,
            s_ge4,
        ] {
            crate::amir::program::extend_block_range(&mut r0, s);
        }

        let mut r1 = DenseRange::empty();
        let s_const_slice = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: c3,
                in_bounds: false,
            },
        });
        let s_k_gt0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(12),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Gt,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: c0,
            },
        });
        crate::amir::program::extend_block_range(&mut r1, s_const_slice);
        crate::amir::program::extend_block_range(&mut r1, s_k_gt0);

        let mut r2 = DenseRange::empty();
        let s_k_le_len = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(13),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::LtEqual,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: AmirOperand::Copy(TempId::from_usize(9)),
            },
        });
        crate::amir::program::extend_block_range(&mut r2, s_k_le_len);

        let mut r4 = DenseRange::empty();
        let s_rev_sub = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(14),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Sub,
                left: AmirOperand::Copy(TempId::from_usize(3)),
                right: c1,
            },
        });
        let s_rev_idx = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(15),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(14)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r4, s_rev_sub);
        crate::amir::program::extend_block_range(&mut r4, s_rev_idx);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(10)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(12)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(13)),
                    if_true: BlockId::from_usize(4),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(4),
                params: DenseRange::empty(),
                statements: r4,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 3),
            return_type: u8_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
                TempId::from_usize(3),
            ],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, arr_ty),
                mk_temp(1, slice_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, usize_ty),
                mk_temp(4, u8_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, u8_ty),
                mk_temp(7, usize_ty),
                mk_temp(8, u8_ty),
                mk_temp(9, usize_ty),
                mk_temp(10, bool_ty),
                mk_temp(11, u8_ty),
                mk_temp(12, bool_ty),
                mk_temp(13, bool_ty),
                mk_temp(14, usize_ty),
                mk_temp(15, u8_ty),
            ],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged =
            eliminate_bounds_checks_with_analyses(&mut func, &interner, &pool, &mut am);
        assert_eq!(discharged, 4);
        let is_ib = |sid| match func.stmt(sid) {
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                ..
            } => *in_bounds,
            other => panic!("expected IndexAccess, got {other:?}"),
        };
        assert!(is_ib(s_const_arr));
        assert!(is_ib(s_mask_idx));
        assert!(!is_ib(s_unguarded_idx));
        assert!(is_ib(s_const_slice));
        assert!(is_ib(s_rev_idx));
    }

    #[test]
    fn field_projection_and_offset_window_bce_rules() {
        use crate::amir::{AmirPlace, AmirProjection, AmirStmtTable, AmirTemp};
        use crate::layout::{StructFieldInfo, StructFields, StructLayoutProvider};
        use crate::types::Primitive;

        struct TestLayout {
            sym: SymbolId,
            fields: StructFields,
        }
        impl StructLayoutProvider for TestLayout {
            fn get_struct_fields(&self, struct_id: SymbolId) -> Option<&StructFields> {
                (struct_id == self.sym).then_some(&self.fields)
            }
            fn get_generic_params(&self, _: SymbolId) -> Option<&[SymbolId]> {
                None
            }
            fn get_enum_variants(
                &self,
                _: SymbolId,
            ) -> Option<Vec<crate::layout::EnumPayloadShape>> {
                None
            }
        }

        let interner = TypeInterner::new();
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let usize_ty = interner.intern(ArType::Primitive(Primitive::USize));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));
        let arr16_ty = interner.intern(ArType::Array(16, u8_ty));
        let struct_sym = SymbolId::new(1, 1);
        let field_sym = SymbolId::new(1, 2);
        let struct_ty = interner.intern(ArType::Named(struct_sym, crate::hir::IndexRange::empty()));
        let ref_struct_ty = interner.intern(ArType::Ref(struct_ty));
        let layout = TestLayout {
            sym: struct_sym,
            fields: StructFields::from_entries([StructFieldInfo {
                name: "regs".into(),
                symbol: Some(field_sym),
                ty: arr16_ty,
                index: 0,
            }]),
        };

        let mut pool = AmirLiteralPool::default();
        let c0 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0")));
        let c4 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("4")));
        let c15 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("15")));
        let c16 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("16")));
        let c17 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("17")));

        let mk_temp = |id: usize, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        };
        let mk_local = |id: usize, ty| crate::amir::AmirLocal {
            id: LocalId::from_usize(id),
            ty,
            is_memory: false,
            symbol: None,
            span: crate::Span::new(0, 0, 0),
            use_span: None,
        };

        // Test 1: Field projection `(*s).regs[i & 15]` (Array(16) via Ref(Struct) -> Field -> Index)
        // + Rule 1 `i < len - 4` (with `len >= 4` -> `a[i + 4]` safe, `a[i + 4]` unsafe without `len >= 4`).
        let mut stmts = AmirStmtTable::new();
        // bb0: r2 = t1 + 4; c = (t2 < t3_len_minus_4); -> bb1 else bb4
        let mut r0 = crate::layout::DenseRange::empty();
        // t5 = t1 + 4 (for a[i+4]), t6 = len - 4, t7 = t2 < t6, t8 = len >= 4
        crate::amir::program::extend_block_range(
            &mut r0,
            stmts.push(AmirStmt::Store {
                lhs: AmirPlace {
                    local: LocalId::from_usize(0),
                    projections: smallvec::SmallVec::new(),
                },
                rhs: AmirOperand::Copy(TempId::from_usize(0)),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r0,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(4),
                rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(1))),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r0,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(5),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Sub,
                    left: AmirOperand::Copy(TempId::from_usize(4)),
                    right: c4,
                },
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r0,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(6),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: AmirOperand::Copy(TempId::from_usize(5)),
                },
            }),
        );
        // bb1: check t8 = (t4 >= 4) -> bb2 (guarded) else bb3 (unguarded len)
        let mut r1 = crate::layout::DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r1,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(7),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::GtEqual,
                    left: AmirOperand::Copy(TempId::from_usize(4)),
                    right: c4,
                },
            }),
        );
        // bb2: masked = t2 & 15; load (*s).regs[masked]; idx4 = t2 + 4; a[idx4] (proven!)
        let mut r2 = crate::layout::DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r2,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(8),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::BitAnd,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: c15,
                },
            }),
        );
        let s_field_arr = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::Load(AmirPlace {
                local: LocalId::from_usize(0),
                projections: smallvec::smallvec![
                    AmirProjection::Deref,
                    AmirProjection::Field(field_sym),
                    AmirProjection::Index {
                        index: AmirOperand::Copy(TempId::from_usize(8)),
                        in_bounds: false,
                    }
                ],
            }),
        });
        crate::amir::program::extend_block_range(&mut r2, s_field_arr);
        crate::amir::program::extend_block_range(
            &mut r2,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(10),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: c4,
                },
            }),
        );
        let s_sub_proven = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(10)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r2, s_sub_proven);
        // bb3: idx4_unguarded = t2 + 4 without `len >= 4` (must remain false!)
        let mut r3 = crate::layout::DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r3,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(12),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: c4,
                },
            }),
        );
        let s_sub_unguarded = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(13),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(12)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r3, s_sub_unguarded);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(6)),
                    if_true: BlockId::from_usize(1),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(4),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(7)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: r3,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(4),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let mut func1 = AmirFunc {
            symbol: SymbolId::new(0, 10),
            return_type: u8_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
            ],
            locals: vec![mk_local(0, ref_struct_ty)],
            temps: vec![
                mk_temp(0, ref_struct_ty),
                mk_temp(1, slice_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, u8_ty),
                mk_temp(4, usize_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, bool_ty),
                mk_temp(7, bool_ty),
                mk_temp(8, usize_ty),
                mk_temp(9, u8_ty),
                mk_temp(10, usize_ty),
                mk_temp(11, u8_ty),
                mk_temp(12, usize_ty),
                mk_temp(13, u8_ty),
            ],
            cfg: compute_cfg_edges(&blocks),
            blocks,
            block_params: Vec::new(),
            stmts,
        };
        let mut am = crate::pass_manager::AnalysisManager::new();
        let discharged1 = eliminate_bounds_checks_with_analyses_and_types(
            &mut func1,
            &interner,
            &pool,
            Some(&layout),
            &mut am,
        );
        assert_eq!(discharged1, 2);
        let load_ib = |sid| match func1.stmt(sid) {
            AmirStmt::Assign {
                rhs: AmirRvalue::Load(p),
                ..
            } => matches!(
                p.projections[2],
                AmirProjection::Index {
                    in_bounds: true,
                    ..
                }
            ),
            _ => unreachable!(),
        };
        let idx_ib = |sid| match func1.stmt(sid) {
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                ..
            } => *in_bounds,
            _ => unreachable!(),
        };
        assert!(load_ib(s_field_arr));
        assert!(idx_ib(s_sub_proven));
        assert!(!idx_ib(s_sub_unguarded));

        // Test 2: Inductive SIMD window `i = 0; while i + 16 <= min(a.len, b.len)`:
        // `a[i]` (k=0), `b[i + 15]` (k=15) MUST discharge; `a[i + 16]` (k=16 >= 16) MUST NOT.
        let mut stmts2 = AmirStmtTable::new();
        let mut b0 = crate::layout::DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut b0,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(2),
                rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b0,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(3),
                rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(1))),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b0,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(4),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: AmirOperand::Copy(TempId::from_usize(3)),
                },
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b0,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(5),
                rhs: AmirRvalue::Select {
                    condition: AmirOperand::Copy(TempId::from_usize(4)),
                    if_true: AmirOperand::Copy(TempId::from_usize(2)),
                    if_false: AmirOperand::Copy(TempId::from_usize(3)),
                },
            }),
        );
        let mut b1 = crate::layout::DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut b1,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(7),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId::from_usize(6)),
                    right: c16,
                },
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b1,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(8),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::LtEqual,
                    left: AmirOperand::Copy(TempId::from_usize(7)),
                    right: AmirOperand::Copy(TempId::from_usize(5)),
                },
            }),
        );
        let mut b2 = crate::layout::DenseRange::empty();
        let s_win_0 = stmts2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(6)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut b2, s_win_0);
        crate::amir::program::extend_block_range(
            &mut b2,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(10),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId::from_usize(6)),
                    right: c15,
                },
            }),
        );
        let s_win_15 = stmts2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(1)),
                index: AmirOperand::Copy(TempId::from_usize(10)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut b2, s_win_15);
        crate::amir::program::extend_block_range(
            &mut b2,
            stmts2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(12),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Add,
                    left: AmirOperand::Copy(TempId::from_usize(6)),
                    right: c16,
                },
            }),
        );
        let s_win_oob = stmts2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(13),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(12)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut b2, s_win_oob);
        let s_step_too_big = stmts2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(14),
            rhs: AmirRvalue::Binary {
                op: BinaryOp::Add,
                left: AmirOperand::Copy(TempId::from_usize(6)),
                right: c16,
            },
        });
        crate::amir::program::extend_block_range(&mut b2, s_step_too_big);
        let mut param_range = crate::layout::DenseRange::empty();
        param_range.start = 0;
        param_range.len = 1;
        let blocks2 = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: b0,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![c0],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: param_range,
                statements: b1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(8)),
                    if_true: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    if_false: BlockId::from_usize(3),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: b2,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(TempId::from_usize(14))],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let mut func2 = AmirFunc {
            symbol: SymbolId::new(0, 11),
            return_type: u8_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, slice_ty),
                mk_temp(1, slice_ty),
                mk_temp(2, usize_ty),
                mk_temp(3, usize_ty),
                mk_temp(4, bool_ty),
                mk_temp(5, usize_ty),
                mk_temp(6, usize_ty),
                mk_temp(7, usize_ty),
                mk_temp(8, bool_ty),
                mk_temp(9, u8_ty),
                mk_temp(10, usize_ty),
                mk_temp(11, u8_ty),
                mk_temp(12, usize_ty),
                mk_temp(13, u8_ty),
                mk_temp(14, usize_ty),
            ],
            cfg: compute_cfg_edges(&blocks2),
            blocks: blocks2,
            block_params: vec![crate::amir::BlockParam {
                id: TempId::from_usize(6),
                local: LocalId::from_usize(0),
                ty: usize_ty,
                from: None,
                moved: false,
            }],
            stmts: stmts2,
        };
        let mut am2 = crate::pass_manager::AnalysisManager::new();
        let discharged2 = eliminate_bounds_checks_with_analyses_and_types(
            &mut func2,
            &interner,
            &pool,
            Some(&layout),
            &mut am2,
        );
        assert_eq!(discharged2, 2);
        let win_ib = |sid| match func2.stmt(sid) {
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                ..
            } => *in_bounds,
            _ => unreachable!(),
        };
        assert!(win_ib(s_win_0));
        assert!(win_ib(s_win_15));
        assert!(!win_ib(s_win_oob));

        // Negative test: backedge step = 17 (> M = 16) MUST NOT discharge anything.
        if let AmirStmt::Assign {
            rhs: AmirRvalue::Binary { right, .. },
            ..
        } = func2.stmt_mut(s_step_too_big)
        {
            *right = c17;
        }
        // Reset discharged flags to test step=17 cleanly
        for sid in [s_win_0, s_win_15, s_win_oob] {
            if let AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess { in_bounds, .. },
                ..
            } = func2.stmt_mut(sid)
            {
                *in_bounds = false;
            }
        }
        let mut am3 = crate::pass_manager::AnalysisManager::new();
        let discharged3 = eliminate_bounds_checks_with_analyses_and_types(
            &mut func2,
            &interner,
            &pool,
            Some(&layout),
            &mut am3,
        );
        assert_eq!(discharged3, 0);
    }

    #[test]
    fn strict_lt_const_upper_bound_discharges_and_rejects_boundary() {
        let interner = TypeInterner::new();
        let u64_ty = interner.intern(ArType::Primitive(Primitive::U64));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let arr8_ty = interner.intern(ArType::Array(8, u8_ty));

        let mut pool = AmirLiteralPool::default();
        let c8 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("8")));
        let c9 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("9")));

        let build_func = |use_strict_lt: bool, max_op: AmirOperand| {
            // t0 = count (u64), t1 = p (u64), t2 = arr ([8]u8)
            // t3 = (count <= max_op), t4 = (p < count) or (p <= count), t5 = arr[p]
            let mut stmts = AmirStmtTable::new();
            let mut r0 = DenseRange::empty();
            crate::amir::program::extend_block_range(
                &mut r0,
                stmts.push(AmirStmt::Assign {
                    lhs: TempId::from_usize(3),
                    rhs: AmirRvalue::Binary {
                        op: BinaryOp::LtEqual,
                        left: AmirOperand::Copy(TempId::from_usize(0)),
                        right: max_op,
                    },
                }),
            );
            let mut r1 = DenseRange::empty();
            crate::amir::program::extend_block_range(
                &mut r1,
                stmts.push(AmirStmt::Assign {
                    lhs: TempId::from_usize(4),
                    rhs: AmirRvalue::Binary {
                        op: if use_strict_lt {
                            BinaryOp::Lt
                        } else {
                            BinaryOp::LtEqual
                        },
                        left: AmirOperand::Copy(TempId::from_usize(1)),
                        right: AmirOperand::Copy(TempId::from_usize(0)),
                    },
                }),
            );
            let mut r2 = DenseRange::empty();
            let idx_stmt = stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(5),
                rhs: AmirRvalue::IndexAccess {
                    base: AmirOperand::Copy(TempId::from_usize(2)),
                    index: AmirOperand::Copy(TempId::from_usize(1)),
                    in_bounds: false,
                },
            });
            crate::amir::program::extend_block_range(&mut r2, idx_stmt);

            let blocks = vec![
                AmirBasicBlock {
                    id: BlockId::from_usize(0),
                    params: DenseRange::empty(),
                    statements: r0,
                    terminator: AmirTerminator::Branch {
                        condition: AmirOperand::Copy(TempId::from_usize(3)),
                        if_true: BlockId::from_usize(1),
                        if_false: BlockId::from_usize(3),
                        true_args: Vec::new(),
                        false_args: Vec::new(),
                    },
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(1),
                    params: DenseRange::empty(),
                    statements: r1,
                    terminator: AmirTerminator::Branch {
                        condition: AmirOperand::Copy(TempId::from_usize(4)),
                        if_true: BlockId::from_usize(2),
                        if_false: BlockId::from_usize(3),
                        true_args: Vec::new(),
                        false_args: Vec::new(),
                    },
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(2),
                    params: DenseRange::empty(),
                    statements: r2,
                    terminator: AmirTerminator::Return,
                },
                AmirBasicBlock {
                    id: BlockId::from_usize(3),
                    params: DenseRange::empty(),
                    statements: DenseRange::empty(),
                    terminator: AmirTerminator::Return,
                },
            ];
            let func = AmirFunc {
                symbol: SymbolId::new(0, 77),
                return_type: u8_ty,
                receiver: None,
                params: vec![
                    TempId::from_usize(0),
                    TempId::from_usize(1),
                    TempId::from_usize(2),
                ],
                locals: Vec::new(),
                temps: vec![
                    mk_temp(0, u64_ty),
                    mk_temp(1, u64_ty),
                    mk_temp(2, arr8_ty),
                    mk_temp(3, bool_ty),
                    mk_temp(4, bool_ty),
                    mk_temp(5, u8_ty),
                ],
                cfg: compute_cfg_edges(&blocks),
                blocks,
                block_params: Vec::new(),
                stmts,
            };
            (func, idx_stmt)
        };

        // Case (a): count <= 8 && p < count  =>  p <= 7 < 8  => MUST discharge.
        let (mut f_ok, s_ok) = build_func(true, c8);
        let mut am_ok = crate::pass_manager::AnalysisManager::new();
        assert_eq!(
            eliminate_bounds_checks_with_analyses_and_types(
                &mut f_ok, &interner, &pool, None, &mut am_ok
            ),
            1
        );
        assert!(matches!(
            f_ok.stmt(s_ok),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: true,
                    ..
                },
                ..
            }
        ));

        // Case (b): count <= 8 && p <= count  =>  p can equal 8 (OOB!) => MUST NOT discharge.
        let (mut f_non_strict, s_non_strict) = build_func(false, c8);
        let mut am_ns = crate::pass_manager::AnalysisManager::new();
        assert_eq!(
            eliminate_bounds_checks_with_analyses_and_types(
                &mut f_non_strict,
                &interner,
                &pool,
                None,
                &mut am_ns
            ),
            0
        );
        assert!(matches!(
            f_non_strict.stmt(s_non_strict),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: false,
                    ..
                },
                ..
            }
        ));

        // Case (c): count <= 9 && p < count  =>  p can equal 8 (OOB!) => MUST NOT discharge.
        let (mut f_oob, s_oob) = build_func(true, c9);
        let mut am_oob = crate::pass_manager::AnalysisManager::new();
        assert_eq!(
            eliminate_bounds_checks_with_analyses_and_types(
                &mut f_oob,
                &interner,
                &pool,
                None,
                &mut am_oob
            ),
            0
        );
        assert!(matches!(
            f_oob.stmt(s_oob),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: false,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn compound_select_or_and_trivial_block_param_discharge_and_reject_unsafe_or() {
        let interner = TypeInterner::new();
        let u64_ty = interner.intern(ArType::Primitive(Primitive::U64));
        let u8_ty = interner.intern(ArType::Primitive(Primitive::U8));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let arr8_ty = interner.intern(ArType::Array(8, u8_ty));
        let slice_ty = interner.intern(ArType::Slice(u8_ty));

        let mut pool = AmirLiteralPool::default();
        let c8 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("8")));

        // Part 1: `(count > 8) || (active >= count)` lowered via `Select(a, true, b)`
        // + 1-pred `BlockParam` (`bb1` passes `t4` to `t5`). On `if_false`, `count <= 8` holds!
        // Under `p < count` (`bb3`), `arr8[p]` MUST discharge!
        // On `if_true` (`bb4`), `(a || b) == true` MUST NOT discharge `arr8[p]`!
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        // t4 = count > 8, t5 = trivial_param(t4), t6 = active >= count, t7 = Select(t5, true, t6)
        crate::amir::program::extend_block_range(
            &mut r0,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(4),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Gt,
                    left: AmirOperand::Copy(TempId::from_usize(0)),
                    right: c8,
                },
            }),
        );
        let mut r1 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r1,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(6),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::GtEqual,
                    left: AmirOperand::Copy(TempId::from_usize(1)),
                    right: AmirOperand::Copy(TempId::from_usize(0)),
                },
            }),
        );
        crate::amir::program::extend_block_range(
            &mut r1,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(7),
                rhs: AmirRvalue::Select {
                    condition: AmirOperand::Copy(TempId::from_usize(5)),
                    if_true: AmirOperand::Constant(AmirConstant::Bool(true)),
                    if_false: AmirOperand::Copy(TempId::from_usize(6)),
                },
            }),
        );
        let mut r2 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r2,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(8),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: AmirOperand::Copy(TempId::from_usize(0)),
                },
            }),
        );
        let mut r3 = DenseRange::empty();
        let s_safe = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(9),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(3)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r3, s_safe);

        let mut r4 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut r4,
            stmts.push(AmirStmt::Assign {
                lhs: TempId::from_usize(10),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: AmirOperand::Copy(TempId::from_usize(0)),
                },
            }),
        );
        let mut r5 = DenseRange::empty();
        let s_unsafe = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(11),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(3)),
                index: AmirOperand::Copy(TempId::from_usize(2)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut r5, s_unsafe);

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(1),
                    args: vec![AmirOperand::Copy(TempId::from_usize(4))],
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::new(0, 1),
                statements: r1,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(7)),
                    if_true: BlockId::from_usize(4),
                    if_false: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: r2,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(8)),
                    if_true: BlockId::from_usize(3),
                    if_false: BlockId::from_usize(6),
                    true_args: Vec::new(),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: r3,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(4),
                params: DenseRange::empty(),
                statements: r4,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(10)),
                    if_true: BlockId::from_usize(5),
                    if_false: BlockId::from_usize(6),
                    true_args: Vec::new(),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(5),
                params: DenseRange::empty(),
                statements: r5,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(6),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 88),
            return_type: u8_ty,
            receiver: None,
            params: vec![
                TempId::from_usize(0),
                TempId::from_usize(1),
                TempId::from_usize(2),
                TempId::from_usize(3),
            ],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, u64_ty),
                mk_temp(1, u64_ty),
                mk_temp(2, u64_ty),
                mk_temp(3, arr8_ty),
                mk_temp(4, bool_ty),
                mk_temp(5, bool_ty),
                mk_temp(6, bool_ty),
                mk_temp(7, bool_ty),
                mk_temp(8, bool_ty),
                mk_temp(9, u8_ty),
                mk_temp(10, bool_ty),
                mk_temp(11, u8_ty),
            ],
            cfg: compute_cfg_edges(&blocks),
            blocks,
            block_params: vec![crate::amir::BlockParam {
                id: TempId::from_usize(5),
                local: LocalId::from_usize(0),
                ty: bool_ty,
                from: None,
                moved: false,
            }],
            stmts,
        };
        let mut am = crate::pass_manager::AnalysisManager::new();
        assert_eq!(
            eliminate_bounds_checks_with_analyses_and_types(
                &mut func, &interner, &pool, None, &mut am
            ),
            1
        );
        assert!(matches!(
            func.stmt(s_safe),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: true,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            func.stmt(s_unsafe),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: false,
                    ..
                },
                ..
            }
        ));

        // Part 2: `Select(i < len, len > 0, false)` on `if_true` discharges `slice[i]`.
        let mut s2 = AmirStmtTable::new();
        let mut b2_r0 = DenseRange::empty();
        crate::amir::program::extend_block_range(
            &mut b2_r0,
            s2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(2),
                rhs: AmirRvalue::Len(AmirOperand::Copy(TempId::from_usize(0))),
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b2_r0,
            s2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(3),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Lt,
                    left: AmirOperand::Copy(TempId::from_usize(1)),
                    right: AmirOperand::Copy(TempId::from_usize(2)),
                },
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b2_r0,
            s2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(4),
                rhs: AmirRvalue::Binary {
                    op: BinaryOp::Gt,
                    left: AmirOperand::Copy(TempId::from_usize(2)),
                    right: AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("0"))),
                },
            }),
        );
        crate::amir::program::extend_block_range(
            &mut b2_r0,
            s2.push(AmirStmt::Assign {
                lhs: TempId::from_usize(5),
                rhs: AmirRvalue::Select {
                    condition: AmirOperand::Copy(TempId::from_usize(3)),
                    if_true: AmirOperand::Copy(TempId::from_usize(4)),
                    if_false: AmirOperand::Constant(AmirConstant::Bool(false)),
                },
            }),
        );
        let mut b2_r1 = DenseRange::empty();
        let s_and_slice = s2.push(AmirStmt::Assign {
            lhs: TempId::from_usize(6),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId::from_usize(0)),
                index: AmirOperand::Copy(TempId::from_usize(1)),
                in_bounds: false,
            },
        });
        crate::amir::program::extend_block_range(&mut b2_r1, s_and_slice);
        let blocks2 = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: b2_r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(5)),
                    if_true: BlockId::from_usize(1),
                    if_false: BlockId::from_usize(2),
                    true_args: Vec::new(),
                    false_args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(1),
                params: DenseRange::empty(),
                statements: b2_r1,
                terminator: AmirTerminator::Return,
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let mut func2 = AmirFunc {
            symbol: SymbolId::new(0, 89),
            return_type: u8_ty,
            receiver: None,
            params: vec![TempId::from_usize(0), TempId::from_usize(1)],
            locals: Vec::new(),
            temps: vec![
                mk_temp(0, slice_ty),
                mk_temp(1, u64_ty),
                mk_temp(2, u64_ty),
                mk_temp(3, bool_ty),
                mk_temp(4, bool_ty),
                mk_temp(5, bool_ty),
                mk_temp(6, u8_ty),
            ],
            cfg: compute_cfg_edges(&blocks2),
            blocks: blocks2,
            block_params: Vec::new(),
            stmts: s2,
        };
        let mut am2 = crate::pass_manager::AnalysisManager::new();
        assert_eq!(
            eliminate_bounds_checks_with_analyses_and_types(
                &mut func2, &interner, &pool, None, &mut am2
            ),
            1
        );
        assert!(matches!(
            func2.stmt(s_and_slice),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: true,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn witness_verifier_fails_closed_for_invalid_certificates() {
        let interner = TypeInterner::new();
        let pool = AmirLiteralPool::default();
        let func = AmirFunc {
            symbol: crate::SymbolId::new(0, 1),
            return_type: interner.intern(ArType::Void),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: Vec::new(),
            cfg: compute_cfg_edges(&[]),
            blocks: Vec::new(),
            block_params: Vec::new(),
            stmts: AmirStmtTable::default(),
        };
        let values = Values::new(&func, &interner);

        // Out-of-range array constant fails closed.
        assert!(!verify_bounds_witness(
            BoundsWitness::ConstInArray { k: 8, arr_len: 8 },
            AccessTarget::Array(8),
            &[],
            &values,
            &pool,
        ));
        // Mismatched array length fails closed.
        assert!(!verify_bounds_witness(
            BoundsWitness::ConstInArray { k: 1, arr_len: 16 },
            AccessTarget::Array(8),
            &[],
            &values,
            &pool,
        ));
        // Valid array constant passes.
        assert!(verify_bounds_witness(
            BoundsWitness::ConstInArray { k: 7, arr_len: 8 },
            AccessTarget::Array(8),
            &[],
            &values,
            &pool,
        ));
        // Guarded witness without nonneg proof fails closed.
        assert!(!verify_bounds_witness(
            BoundsWitness::GuardedLtConstArray {
                strict_upper: 4,
                arr_len: 8,
                nonneg_proven: false,
            },
            AccessTarget::Array(8),
            &[],
            &values,
            &pool,
        ));
        // Unknown slice target fails closed.
        assert!(!verify_bounds_witness(
            BoundsWitness::GuardedLtSlice {
                len_temp: TempId(0),
                nonneg_proven: true,
            },
            AccessTarget::Slice(None),
            &[],
            &values,
            &pool,
        ));
    }

    #[test]
    fn bounds_proof_certificate_round_trips_and_fails_closed() {
        let cert = BoundsProofCertificate {
            proven_checks: 3,
            witnesses: vec![
                (1, BoundsWitness::ConstInArray { k: 2, arr_len: 8 }),
                (
                    4,
                    BoundsWitness::GuardedLtSlice {
                        len_temp: TempId(7),
                        nonneg_proven: true,
                    },
                ),
                (
                    9,
                    BoundsWitness::OffsetInductiveWindow {
                        k: 1,
                        bound: TempId(5),
                        m: 2,
                        strict_guard: true,
                    },
                ),
            ],
        };
        let encoded = cert.encode_bytes();
        assert_eq!(BoundsProofCertificate::decode_bytes(&encoded), Some(cert));

        // Truncation fails closed.
        assert_eq!(
            BoundsProofCertificate::decode_bytes(&encoded[..encoded.len() - 1]),
            None
        );
        // Trailing bytes fail closed.
        let mut with_tail = encoded.clone();
        with_tail.push(0xAA);
        assert_eq!(BoundsProofCertificate::decode_bytes(&with_tail), None);
        // Bad magic fails closed.
        let mut bad_magic = encoded;
        bad_magic[0] ^= 0xFF;
        assert_eq!(BoundsProofCertificate::decode_bytes(&bad_magic), None);
    }

    #[test]
    fn interprocedural_return_range_discharges_array_bounds_check() {
        use arandu_middle::SymbolId;
        use arandu_middle::alias_metadata::{
            FuncAliasMetadata, FuncMemoryAttrs, ProgramAliasMetadata,
        };
        use arandu_middle::layout::DenseRange;
        use arandu_middle::types::Primitive;
        use std::collections::BTreeMap;

        let interner = TypeInterner::new();
        let i32_ty = interner.intern(ArType::Primitive(Primitive::I32));
        let arr_ty = interner.intern(ArType::Array(8, i32_ty));
        let span = arandu_middle::Span::new(0, 0, 0);
        let pool = AmirLiteralPool::default();
        let helper_sym = SymbolId::new(0, 1);

        let mut stmts = crate::amir::AmirStmtTable::new();
        let s0 = stmts.push(AmirStmt::Call {
            lhs: Some(TempId(2)),
            callee: AmirOperand::FunctionRef(helper_sym),
            args: smallvec::smallvec![],
            return_borrow: None,
        });
        let s1 = stmts.push(AmirStmt::Assign {
            lhs: TempId(0),
            rhs: AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(TempId(1)),
                index: AmirOperand::Copy(TempId(2)),
                in_bounds: false,
            },
        });
        let blocks = vec![AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(s0.as_usize(), 2),
            terminator: AmirTerminator::Return,
        }];
        let cfg = crate::cfg::compute_cfg_edges(&blocks);
        let mut func = AmirFunc {
            symbol: SymbolId::new(0, 2),
            return_type: i32_ty,
            receiver: None,
            params: vec![TempId(1)],
            locals: vec![],
            temps: vec![
                crate::amir::AmirTemp {
                    id: TempId(0),
                    ty: i32_ty,
                    is_copy: true,
                    is_nullable: false,
                    span,
                },
                crate::amir::AmirTemp {
                    id: TempId(1),
                    ty: arr_ty,
                    is_copy: true,
                    is_nullable: false,
                    span,
                },
                crate::amir::AmirTemp {
                    id: TempId(2),
                    ty: i32_ty,
                    is_copy: true,
                    is_nullable: false,
                    span,
                },
            ],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        };

        let mut funcs = BTreeMap::new();
        funcs.insert(
            helper_sym,
            FuncAliasMetadata {
                memory_attrs: FuncMemoryAttrs {
                    return_range: Some((0, 4)),
                    ..FuncMemoryAttrs::default()
                },
                ..FuncAliasMetadata::default()
            },
        );
        let summaries = ProgramAliasMetadata { funcs };

        let mut am = crate::pass_manager::AnalysisManager::default();
        let discharged = eliminate_bounds_checks_with_summaries(
            &mut func,
            &interner,
            &pool,
            None,
            &mut am,
            Some(&summaries),
        );
        assert_eq!(discharged, 1);
        assert!(matches!(
            func.stmt(s1),
            AmirStmt::Assign {
                rhs: AmirRvalue::IndexAccess {
                    in_bounds: true,
                    ..
                },
                ..
            }
        ));
    }
}
