//! Virtual `MemorySSA` side-table over AMIR (`OPT.6`).
//!
//! Builds a sparse graph of memory state versions (`LiveOnEntry`, `MemoryDef`,
//! `MemoryPhi`, `MemoryUse`) in a cached side-table without adding parameters or
//! synthetic instructions to AMIR basic blocks. All walkers are cycle-safe and
//! strictly bounded.

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::SymbolTable;
use crate::alias_analysis::PlaceAliasAnalysis;
use crate::amir::{AmirFunc, AmirPlace, BlockId, Dominators, InstrId};
use crate::memory_effects::stmt_memory_effects_with_summaries;

/// Bounded step budget for clobber queries across Def chains and Phis.
const MAX_CLOBBER_WALK_STEPS: usize = 64;

/// Dense identifier of a memory state version inside [`MemorySsa`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MemoryVersionId(pub u32);

impl MemoryVersionId {
    pub const LIVE_ON_ENTRY: Self = Self(0);

    #[must_use]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Node in the sparse [`MemorySsa`] graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryNode {
    LiveOnEntry,
    Def {
        id: MemoryVersionId,
        block: BlockId,
        stmt: InstrId,
        clobbers_prev: MemoryVersionId,
    },
    Phi {
        id: MemoryVersionId,
        block: BlockId,
        incoming: SmallVec<[(BlockId, MemoryVersionId); 2]>,
    },
}

/// Memory read access annotated with the reaching memory state version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryUse {
    pub block: BlockId,
    pub stmt: InstrId,
    pub reaching_def: MemoryVersionId,
}

/// Result of walking backwards from a memory version to locate a clobber for a `Place`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClobberResult {
    /// Reached function entry without encountering a conflicting write.
    LiveOnEntry,
    /// Found the closest statement that may or must write to the queried `Place`.
    Def {
        version: MemoryVersionId,
        block: BlockId,
        stmt: InstrId,
    },
    /// Hit a Phi merge with conflicting paths, loop cycle, or step budget limit.
    ClobberedUnknown,
}

/// Virtual MemorySSA side-table built on demand for one [`AmirFunc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySsa {
    pub nodes: Vec<MemoryNode>,
    pub uses: Vec<MemoryUse>,
    pub block_phis: Vec<Option<MemoryVersionId>>,
    stmt_def: FxHashMap<InstrId, MemoryVersionId>,
    stmt_use: FxHashMap<InstrId, MemoryVersionId>,
}

impl MemorySsa {
    /// Constructs a validated virtual `MemorySSA` graph over `func`.
    #[must_use]
    pub fn build(func: &AmirFunc, doms: &Dominators, symbols: Option<&SymbolTable>) -> Self {
        Self::build_with_summaries(func, doms, symbols, None)
    }

    /// Constructs a validated virtual `MemorySSA` graph using interprocedural
    /// alias/memory summaries for direct user calls.
    #[must_use]
    pub fn build_with_summaries(
        func: &AmirFunc,
        doms: &Dominators,
        symbols: Option<&SymbolTable>,
        summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
    ) -> Self {
        let n_blocks = func.blocks.len();
        let mut nodes = vec![MemoryNode::LiveOnEntry];
        let mut block_phis = vec![None; n_blocks];

        if n_blocks == 0 {
            return Self {
                nodes,
                uses: Vec::new(),
                block_phis,
                stmt_def: FxHashMap::default(),
                stmt_use: FxHashMap::default(),
            };
        }

        // 1. Find blocks containing memory definitions and seed iterated dominance frontiers.
        let mut def_blocks = vec![false; n_blocks];
        let mut phi_blocks = vec![false; n_blocks];
        let mut worklist: Vec<BlockId> = Vec::new();

        for (bi, def_flag) in def_blocks.iter_mut().enumerate().take(n_blocks) {
            let bid = BlockId::from_usize(bi);
            if doms.immediate_dominator(bid).is_none() {
                continue;
            }
            let has_write = func.block_stmts(bid).any(|stmt| {
                stmt_memory_effects_with_summaries(stmt, symbols, summaries)
                    .global
                    .writes()
            });
            if has_write {
                *def_flag = true;
                worklist.push(bid);
            }
        }

        let frontiers = doms.frontiers(func);
        while let Some(b) = worklist.pop() {
            for target_idx in 0..n_blocks {
                let df_bid = BlockId::from_usize(target_idx);
                if frontiers.contains(b, df_bid)
                    && doms.immediate_dominator(df_bid).is_some()
                    && !phi_blocks[target_idx]
                {
                    phi_blocks[target_idx] = true;
                    if !def_blocks[target_idx] {
                        worklist.push(df_bid);
                    }
                }
            }
        }

        // Allocate Phi nodes in deterministic BlockId order.
        for (bi, &needs_phi) in phi_blocks.iter().enumerate() {
            if needs_phi {
                let id = MemoryVersionId(nodes.len() as u32);
                nodes.push(MemoryNode::Phi {
                    id,
                    block: BlockId::from_usize(bi),
                    incoming: SmallVec::new(),
                });
                block_phis[bi] = Some(id);
            }
        }

        // 2. Rename in iterative DomTree preorder using explicit Enter/Leave stack.
        let children = doms.children();
        let mut uses = Vec::new();
        let mut stmt_def = FxHashMap::default();
        let mut stmt_use = FxHashMap::default();
        let mut version_stack = vec![MemoryVersionId::LIVE_ON_ENTRY];

        enum Frame {
            Enter(BlockId),
            Leave(usize),
        }

        let mut dfs = vec![Frame::Enter(BlockId::from_usize(0))];
        while let Some(frame) = dfs.pop() {
            match frame {
                Frame::Leave(saved_len) => {
                    version_stack.truncate(saved_len);
                }
                Frame::Enter(bid) => {
                    let saved_len = version_stack.len();
                    dfs.push(Frame::Leave(saved_len));

                    let mut cur_ver = *version_stack
                        .last()
                        .unwrap_or(&MemoryVersionId::LIVE_ON_ENTRY);
                    if let Some(phi_id) = block_phis[bid.as_usize()] {
                        cur_ver = phi_id;
                        version_stack.push(phi_id);
                    }

                    for stmt_id in func.block_stmt_ids(bid) {
                        let eff = stmt_memory_effects_with_summaries(
                            func.stmt(stmt_id),
                            symbols,
                            summaries,
                        );
                        if eff.global.reads() {
                            stmt_use.insert(stmt_id, cur_ver);
                            uses.push(MemoryUse {
                                block: bid,
                                stmt: stmt_id,
                                reaching_def: cur_ver,
                            });
                        }
                        if eff.global.writes() {
                            let def_id = MemoryVersionId(nodes.len() as u32);
                            nodes.push(MemoryNode::Def {
                                id: def_id,
                                block: bid,
                                stmt: stmt_id,
                                clobbers_prev: cur_ver,
                            });
                            stmt_def.insert(stmt_id, def_id);
                            cur_ver = def_id;
                            version_stack.push(def_id);
                        }
                    }

                    for &succ in func.successors(bid) {
                        if let Some(Some(phi_id)) = block_phis.get(succ.as_usize()).copied()
                            && let Some(MemoryNode::Phi { incoming, .. }) =
                                nodes.get_mut(phi_id.as_usize())
                        {
                            incoming.push((bid, cur_ver));
                        }
                    }

                    if let Some(kids) = children.get(bid.as_usize()) {
                        for &kid in kids.iter().rev() {
                            dfs.push(Frame::Enter(kid));
                        }
                    }
                }
            }
        }

        Self {
            nodes,
            uses,
            block_phis,
            stmt_def,
            stmt_use,
        }
    }

    #[must_use]
    pub fn def_of(&self, stmt: InstrId) -> Option<MemoryVersionId> {
        self.stmt_def.get(&stmt).copied()
    }

    #[must_use]
    pub fn reaching_def_of(&self, stmt: InstrId) -> Option<MemoryVersionId> {
        self.stmt_use.get(&stmt).copied()
    }

    #[must_use]
    pub fn node(&self, id: MemoryVersionId) -> Option<&MemoryNode> {
        self.nodes.get(id.as_usize())
    }

    /// Walks backwards from `start` skipping memory definitions that provably do
    /// not write `place` according to `PlaceAliasAnalysis` and `MemoryEffects`.
    #[must_use]
    pub fn find_clobbering_def(
        &self,
        func: &AmirFunc,
        start: MemoryVersionId,
        place: &AmirPlace,
        alias: &PlaceAliasAnalysis,
        symbols: Option<&SymbolTable>,
    ) -> ClobberResult {
        self.find_clobbering_def_with_summaries(func, start, place, alias, symbols, None)
    }

    /// Like [`Self::find_clobbering_def`], refining user calls via `summaries`.
    #[must_use]
    pub fn find_clobbering_def_with_summaries(
        &self,
        func: &AmirFunc,
        start: MemoryVersionId,
        place: &AmirPlace,
        alias: &PlaceAliasAnalysis,
        symbols: Option<&SymbolTable>,
        summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
    ) -> ClobberResult {
        let mut cur = start;
        let mut visited: SmallVec<[MemoryVersionId; 8]> = SmallVec::new();

        for _ in 0..MAX_CLOBBER_WALK_STEPS {
            if visited.contains(&cur) {
                return ClobberResult::ClobberedUnknown;
            }
            visited.push(cur);

            let Some(node) = self.node(cur) else {
                return ClobberResult::ClobberedUnknown;
            };
            match node {
                MemoryNode::LiveOnEntry => return ClobberResult::LiveOnEntry,
                MemoryNode::Def {
                    id,
                    block,
                    stmt,
                    clobbers_prev,
                } => {
                    let mod_ref = crate::memory_effects::stmt_mod_ref_place_with_summaries(
                        func.stmt(*stmt),
                        place,
                        alias,
                        symbols,
                        summaries,
                    );
                    if mod_ref.writes() {
                        return ClobberResult::Def {
                            version: *id,
                            block: *block,
                            stmt: *stmt,
                        };
                    }
                    cur = *clobbers_prev;
                }
                MemoryNode::Phi { id, incoming, .. } => {
                    // Only pass through a Phi when every non-self incoming arm
                    // resolves to the exact same version or all arms have identical
                    // non-clobbering paths (handled cleanly without speculation).
                    let non_self: SmallVec<[MemoryVersionId; 4]> = incoming
                        .iter()
                        .map(|&(_, v)| v)
                        .filter(|&v| v != *id)
                        .collect();
                    let Some(&first) = non_self.first() else {
                        return ClobberResult::ClobberedUnknown;
                    };
                    if non_self.iter().all(|&v| v == first) {
                        cur = first;
                    } else {
                        return ClobberResult::ClobberedUnknown;
                    }
                }
            }
        }

        ClobberResult::ClobberedUnknown
    }

    /// Validates internal consistency and SSA dominance of this MemorySSA graph.
    pub fn validate(&self, func: &AmirFunc, doms: &Dominators) -> Result<(), String> {
        if !matches!(self.nodes.first(), Some(MemoryNode::LiveOnEntry)) {
            return Err("MemorySSA node 0 must be LiveOnEntry".to_string());
        }

        let block_of = |ver: MemoryVersionId| -> Option<BlockId> {
            match self.node(ver)? {
                MemoryNode::LiveOnEntry => Some(BlockId::from_usize(0)),
                MemoryNode::Def { block, .. } | MemoryNode::Phi { block, .. } => Some(*block),
            }
        };

        for (idx, node) in self.nodes.iter().enumerate() {
            match node {
                MemoryNode::LiveOnEntry => {
                    if idx != 0 {
                        return Err(format!("unexpected LiveOnEntry at index {idx}"));
                    }
                }
                MemoryNode::Def {
                    id,
                    block,
                    clobbers_prev,
                    ..
                } => {
                    if id.as_usize() != idx {
                        return Err(format!("Def id {} mismatches table index {idx}", id.0));
                    }
                    let Some(prev_block) = block_of(*clobbers_prev) else {
                        return Err(format!("Def {} points to missing prev version", id.0));
                    };
                    if !doms.dominates(prev_block, *block) {
                        return Err(format!(
                            "Def {} prev block {:?} does not dominate {:?}",
                            id.0, prev_block, block
                        ));
                    }
                }
                MemoryNode::Phi {
                    id,
                    block,
                    incoming,
                } => {
                    if id.as_usize() != idx {
                        return Err(format!("Phi id {} mismatches table index {idx}", id.0));
                    }
                    let reachable_preds: usize = func
                        .predecessors(*block)
                        .iter()
                        .filter(|&&p| doms.immediate_dominator(p).is_some())
                        .count();
                    if incoming.len() != reachable_preds {
                        return Err(format!(
                            "Phi {} at {:?} has {} incoming edges for {reachable_preds} reachable preds",
                            id.0,
                            block,
                            incoming.len()
                        ));
                    }
                    for &(_, ver) in incoming {
                        if self.node(ver).is_none() {
                            return Err(format!(
                                "Phi {} references invalid version {}",
                                id.0, ver.0
                            ));
                        }
                    }
                }
            }
        }

        for u in &self.uses {
            let Some(def_block) = block_of(u.reaching_def) else {
                return Err(format!(
                    "MemoryUse in {:?} references invalid version {}",
                    u.block, u.reaching_def.0
                ));
            };
            if !doms.dominates(def_block, u.block) {
                return Err(format!(
                    "MemoryUse reaching_def block {:?} does not dominate use block {:?}",
                    def_block, u.block
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirLocal, AmirOperand, AmirPlace, AmirRvalue, AmirStmt,
        AmirStmtTable, AmirTemp, AmirTerminator, LocalId, TempId,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::{ArType, Primitive, TypeInterner};
    use smallvec::smallvec;

    #[test]
    fn memory_ssa_builds_valid_diamond_and_skips_non_aliasing_stores() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let bool_ty = interner.intern(ArType::Primitive(Primitive::Bool));
        let mut pool = crate::literal_pool::AmirLiteralPool::default();
        let c10 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("10")));
        let c20 = AmirOperand::Constant(AmirConstant::Pool(pool.intern_int("20")));

        let p0 = AmirPlace {
            local: LocalId::from_usize(0),
            projections: smallvec![],
        };
        let p1 = AmirPlace {
            local: LocalId::from_usize(1),
            projections: smallvec![],
        };

        // Diamond:
        // b0: store p0 = 10; branch(cond, b1, b2)
        // b1: store p1 = 20; goto b3  (modifies p1, NOT p0!)
        // b2: goto b3
        // b3: t1 = load p0; return
        let mut stmts = AmirStmtTable::new();
        let mut r0 = DenseRange::empty();
        let st_p0 = stmts.push(AmirStmt::Store {
            lhs: p0.clone(),
            rhs: c10,
        });
        crate::amir::program::extend_block_range(&mut r0, st_p0);

        let mut r1 = DenseRange::empty();
        let st_p1 = stmts.push(AmirStmt::Store {
            lhs: p1.clone(),
            rhs: c20,
        });
        crate::amir::program::extend_block_range(&mut r1, st_p1);

        let mut r3 = DenseRange::empty();
        let ld_p0 = stmts.push(AmirStmt::Assign {
            lhs: TempId::from_usize(1),
            rhs: AmirRvalue::Load(p0.clone()),
        });
        crate::amir::program::extend_block_range(&mut r3, ld_p0);

        let mk_temp = |id, ty| AmirTemp {
            id: TempId::from_usize(id),
            ty,
            is_copy: true,
            is_nullable: false,
            span: crate::Span::new(0, 0, 0),
        };
        let mk_local = |id| AmirLocal {
            id: LocalId::from_usize(id),
            ty: int_ty,
            is_memory: false,
            symbol: None,
            span: crate::Span::new(0, 0, 0),
            use_span: None,
        };

        let blocks = vec![
            AmirBasicBlock {
                id: BlockId::from_usize(0),
                params: DenseRange::empty(),
                statements: r0,
                terminator: AmirTerminator::Branch {
                    condition: AmirOperand::Copy(TempId::from_usize(0)),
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
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(2),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Goto {
                    target: BlockId::from_usize(3),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId::from_usize(3),
                params: DenseRange::empty(),
                statements: r3,
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let func = AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: int_ty,
            receiver: None,
            params: vec![TempId::from_usize(0)],
            locals: vec![mk_local(0), mk_local(1)],
            temps: vec![mk_temp(0, bool_ty), mk_temp(1, int_ty)],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };

        let doms = Dominators::new(&func);
        let mssa = MemorySsa::build(&func, &doms, None);
        assert_eq!(mssa.validate(&func, &doms), Ok(()));
        assert!(mssa.block_phis[3].is_some());

        // Reaching def of ld_p0 is the Phi at b3, whose clobbering def for p1 would be st_p1
        // on b1 or st_p0 on b0, and for p0 across b1 directly skips st_p1!
        let def_b1 = mssa.def_of(st_p1).unwrap();
        let aa = PlaceAliasAnalysis::analyze(&func);
        assert_eq!(
            mssa.find_clobbering_def(&func, def_b1, &p0, &aa, None),
            ClobberResult::Def {
                version: mssa.def_of(st_p0).unwrap(),
                block: BlockId::from_usize(0),
                stmt: st_p0,
            }
        );
    }
}
