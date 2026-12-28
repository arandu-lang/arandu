//! Lazy per-function analysis cache with transitive invalidation (`OPT.1`).
//!
//! Analyses survive across mutating fixpoint rounds independently of the
//! per-round scratch `Bump` arena whenever passes declare preservation via
//! [`PreservedAnalyses`]. All tracking uses dense arrays indexed by
//! [`AnalysisId`] so statistics and invalidation order stay strictly
//! deterministic.

use crate::SymbolTable;
use crate::alias_analysis::PlaceAliasAnalysis;
use crate::amir::{AmirFunc, BlockId, Dominators, reverse_post_order};
use crate::borrow_facts::{FuncBorrowFacts, analyze_borrow_facts, analyze_borrow_facts_with_types};
use crate::loop_info::LoopForest;
use crate::memory_ssa::MemorySsa;
use crate::types::TypeInterner;

/// Stable dense identifier for analyses cached in [`AnalysisManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(usize)]
pub enum AnalysisId {
    Dominators = 0,
    ReversePostOrder = 1,
    LoopForest = 2,
    PlaceAlias = 3,
    BorrowFacts = 4,
    MemorySsa = 5,
}

impl AnalysisId {
    pub const COUNT: usize = 6;

    pub const ALL: [Self; Self::COUNT] = [
        Self::Dominators,
        Self::ReversePostOrder,
        Self::LoopForest,
        Self::PlaceAlias,
        Self::BorrowFacts,
        Self::MemorySsa,
    ];

    #[must_use]
    pub const fn as_usize(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn bit(self) -> u32 {
        1u32 << (self as u32)
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dominators => "dominators",
            Self::ReversePostOrder => "reverse_post_order",
            Self::LoopForest => "loop_forest",
            Self::PlaceAlias => "place_alias",
            Self::BorrowFacts => "borrow_facts",
            Self::MemorySsa => "memory_ssa",
        }
    }
}

/// Bitset describing which cached function analyses remain valid after a pass
/// mutates the IR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PreservedAnalyses(u32);

impl PreservedAnalyses {
    /// Invalidates all cached analyses.
    #[must_use]
    pub const fn none() -> Self {
        Self(0)
    }

    /// Preserves every cached analysis (only sound when IR is semantically unchanged).
    #[must_use]
    pub const fn all() -> Self {
        Self((1u32 << AnalysisId::COUNT) - 1)
    }

    /// Preserves purely structural CFG analyses while invalidating statement/data
    /// analyses (`PlaceAlias`, `BorrowFacts`).
    #[must_use]
    pub const fn cfg_only() -> Self {
        Self(
            AnalysisId::Dominators.bit()
                | AnalysisId::ReversePostOrder.bit()
                | AnalysisId::LoopForest.bit(),
        )
    }

    /// Marks `id` as preserved.
    #[must_use]
    pub const fn preserve(self, id: AnalysisId) -> Self {
        Self(self.0 | id.bit())
    }

    /// Marks `id` as invalidated.
    #[must_use]
    pub const fn abandon(self, id: AnalysisId) -> Self {
        Self(self.0 & !id.bit())
    }

    /// Returns `true` if `id` is marked preserved (before transitive closure).
    #[must_use]
    pub const fn contains(self, id: AnalysisId) -> bool {
        (self.0 & id.bit()) != 0
    }

    /// Enforces transitive analysis dependencies:
    /// - losing `ReversePostOrder` (CFG change) drops `Dominators` and `LoopForest`,
    /// - losing `Dominators` drops `LoopForest`.
    #[must_use]
    pub const fn normalized(mut self) -> Self {
        if !self.contains(AnalysisId::ReversePostOrder) {
            self = self.abandon(AnalysisId::Dominators);
        }
        if !self.contains(AnalysisId::Dominators) {
            self = self.abandon(AnalysisId::LoopForest);
            self = self.abandon(AnalysisId::MemorySsa);
        }
        if !self.contains(AnalysisId::PlaceAlias) {
            self = self.abandon(AnalysisId::MemorySsa);
        }
        self
    }
}

/// Build/hit/invalidation counters for a single cached analysis kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnalysisCounters {
    pub builds: u64,
    pub hits: u64,
    pub invalidations: u64,
}

impl AnalysisCounters {
    pub fn merge(&mut self, other: Self) {
        self.builds += other.builds;
        self.hits += other.hits;
        self.invalidations += other.invalidations;
    }
}

/// Deterministic telemetry for all analyses managed by [`AnalysisManager`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnalysisStats {
    counters: [AnalysisCounters; AnalysisId::COUNT],
}

impl AnalysisStats {
    #[must_use]
    pub const fn get(&self, id: AnalysisId) -> AnalysisCounters {
        self.counters[id.as_usize()]
    }

    #[must_use]
    pub fn total_builds(&self) -> u64 {
        self.counters.iter().map(|c| c.builds).sum()
    }

    #[must_use]
    pub fn total_hits(&self) -> u64 {
        self.counters.iter().map(|c| c.hits).sum()
    }

    #[must_use]
    pub fn total_invalidations(&self) -> u64 {
        self.counters.iter().map(|c| c.invalidations).sum()
    }

    pub fn merge(&mut self, other: Self) {
        for (dst, src) in self.counters.iter_mut().zip(other.counters) {
            dst.merge(src);
        }
    }
}

/// Result of executing a [`super::FunctionPass`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassOutcome {
    /// The IR was not modified; every cached analysis remains valid.
    Unchanged,
    /// The IR changed and only analyses matching the mask remain valid.
    Changed(PreservedAnalyses),
}

impl PassOutcome {
    #[must_use]
    pub const fn changed(self) -> bool {
        matches!(self, Self::Changed(_))
    }
}

/// Lazy per-function analysis cache shared across passes in a fixpoint run.
#[derive(Default)]
pub struct AnalysisManager {
    dominators: Option<Dominators>,
    rpo: Option<Vec<BlockId>>,
    loop_forest: Option<LoopForest>,
    place_alias: Option<PlaceAliasAnalysis>,
    borrow_facts: Option<FuncBorrowFacts>,
    memory_ssa: Option<MemorySsa>,
    stats: AnalysisStats,
}

impl AnalysisManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns cached [`Dominators`], building them lazily if invalidated or absent.
    pub fn dominators(&mut self, func: &AmirFunc) -> &Dominators {
        let idx = AnalysisId::Dominators.as_usize();
        if self.dominators.is_some() {
            self.stats.counters[idx].hits += 1;
        } else {
            self.stats.counters[idx].builds += 1;
        }
        self.dominators.get_or_insert_with(|| Dominators::new(func))
    }

    /// Returns cached reverse post-order block list, computing lazily if needed.
    pub fn rpo(&mut self, func: &AmirFunc) -> &[BlockId] {
        let idx = AnalysisId::ReversePostOrder.as_usize();
        if self.rpo.is_some() {
            self.stats.counters[idx].hits += 1;
        } else {
            self.stats.counters[idx].builds += 1;
        }
        self.rpo
            .get_or_insert_with(|| reverse_post_order(func))
            .as_slice()
    }

    /// Returns cached [`LoopForest`], lazily computing `Dominators` first if needed.
    pub fn loop_forest(&mut self, func: &AmirFunc) -> &LoopForest {
        let (_, loops) = self.doms_and_loops(func);
        loops
    }

    /// Borrows [`Dominators`], reverse post-order, and [`LoopForest`] simultaneously.
    pub fn cfg_analyses(&mut self, func: &AmirFunc) -> (&Dominators, &[BlockId], &LoopForest) {
        let dom_idx = AnalysisId::Dominators.as_usize();
        if self.dominators.is_some() {
            self.stats.counters[dom_idx].hits += 1;
        } else {
            self.stats.counters[dom_idx].builds += 1;
        }
        let doms = self.dominators.get_or_insert_with(|| Dominators::new(func));

        let rpo_idx = AnalysisId::ReversePostOrder.as_usize();
        if self.rpo.is_some() {
            self.stats.counters[rpo_idx].hits += 1;
        } else {
            self.stats.counters[rpo_idx].builds += 1;
        }
        let rpo = self.rpo.get_or_insert_with(|| reverse_post_order(func));

        let loop_idx = AnalysisId::LoopForest.as_usize();
        if self.loop_forest.is_some() {
            self.stats.counters[loop_idx].hits += 1;
        } else {
            self.stats.counters[loop_idx].builds += 1;
        }
        let loops = self
            .loop_forest
            .get_or_insert_with(|| LoopForest::compute(func, doms));
        (doms, rpo.as_slice(), loops)
    }

    /// Borrows [`Dominators`], reverse post-order, [`LoopForest`], and [`PlaceAliasAnalysis`] simultaneously.
    pub fn licm_analyses(
        &mut self,
        func: &AmirFunc,
        interner: Option<&TypeInterner>,
    ) -> (&Dominators, &[BlockId], &LoopForest, &PlaceAliasAnalysis) {
        let dom_idx = AnalysisId::Dominators.as_usize();
        if self.dominators.is_some() {
            self.stats.counters[dom_idx].hits += 1;
        } else {
            self.stats.counters[dom_idx].builds += 1;
        }
        let doms = self.dominators.get_or_insert_with(|| Dominators::new(func));

        let rpo_idx = AnalysisId::ReversePostOrder.as_usize();
        if self.rpo.is_some() {
            self.stats.counters[rpo_idx].hits += 1;
        } else {
            self.stats.counters[rpo_idx].builds += 1;
        }
        let rpo = self.rpo.get_or_insert_with(|| reverse_post_order(func));

        let loop_idx = AnalysisId::LoopForest.as_usize();
        if self.loop_forest.is_some() {
            self.stats.counters[loop_idx].hits += 1;
        } else {
            self.stats.counters[loop_idx].builds += 1;
        }
        let loops = self
            .loop_forest
            .get_or_insert_with(|| LoopForest::compute(func, doms));

        let aa_idx = AnalysisId::PlaceAlias.as_usize();
        if self.place_alias.is_some() {
            self.stats.counters[aa_idx].hits += 1;
        } else {
            self.stats.counters[aa_idx].builds += 1;
        }
        let aa = self.place_alias.get_or_insert_with(|| match interner {
            Some(interner) => PlaceAliasAnalysis::analyze_with_types(func, interner),
            None => PlaceAliasAnalysis::analyze(func),
        });

        (doms, rpo.as_slice(), loops, aa)
    }

    /// Borrows [`Dominators`], [`PlaceAliasAnalysis`], and optionally virtual [`MemorySsa`] together.
    pub fn mem_opt_analyses(
        &mut self,
        func: &AmirFunc,
        interner: Option<&TypeInterner>,
        symbols: Option<&SymbolTable>,
        with_memory_ssa: bool,
    ) -> (&Dominators, &PlaceAliasAnalysis, Option<&MemorySsa>) {
        self.mem_opt_analyses_with_summaries(func, interner, symbols, with_memory_ssa, None)
    }

    /// Like [`Self::mem_opt_analyses`], building `MemorySsa` with interprocedural
    /// user-call summaries when supplied.
    pub fn mem_opt_analyses_with_summaries(
        &mut self,
        func: &AmirFunc,
        interner: Option<&TypeInterner>,
        symbols: Option<&SymbolTable>,
        with_memory_ssa: bool,
        summaries: Option<&arandu_middle::alias_metadata::ProgramAliasMetadata>,
    ) -> (&Dominators, &PlaceAliasAnalysis, Option<&MemorySsa>) {
        let dom_idx = AnalysisId::Dominators.as_usize();
        if self.dominators.is_some() {
            self.stats.counters[dom_idx].hits += 1;
        } else {
            self.stats.counters[dom_idx].builds += 1;
        }
        let doms = self.dominators.get_or_insert_with(|| Dominators::new(func));

        let aa_idx = AnalysisId::PlaceAlias.as_usize();
        if self.place_alias.is_some() {
            self.stats.counters[aa_idx].hits += 1;
        } else {
            self.stats.counters[aa_idx].builds += 1;
        }
        let aa = self.place_alias.get_or_insert_with(|| match interner {
            Some(interner) => PlaceAliasAnalysis::analyze_with_types(func, interner),
            None => PlaceAliasAnalysis::analyze(func),
        });

        let mssa = if with_memory_ssa {
            let m_idx = AnalysisId::MemorySsa.as_usize();
            if self.memory_ssa.is_some() {
                self.stats.counters[m_idx].hits += 1;
            } else {
                self.stats.counters[m_idx].builds += 1;
            }
            Some(&*self.memory_ssa.get_or_insert_with(|| {
                MemorySsa::build_with_summaries(func, doms, symbols, summaries)
            }))
        } else {
            None
        };

        (doms, aa, mssa)
    }

    /// Borrows both [`Dominators`] and [`LoopForest`] simultaneously.
    pub fn doms_and_loops(&mut self, func: &AmirFunc) -> (&Dominators, &LoopForest) {
        let dom_idx = AnalysisId::Dominators.as_usize();
        if self.dominators.is_some() {
            self.stats.counters[dom_idx].hits += 1;
        } else {
            self.stats.counters[dom_idx].builds += 1;
        }
        let doms = self.dominators.get_or_insert_with(|| Dominators::new(func));

        let loop_idx = AnalysisId::LoopForest.as_usize();
        if self.loop_forest.is_some() {
            self.stats.counters[loop_idx].hits += 1;
        } else {
            self.stats.counters[loop_idx].builds += 1;
        }
        let loops = self
            .loop_forest
            .get_or_insert_with(|| LoopForest::compute(func, doms));
        (doms, loops)
    }

    /// Returns cached [`PlaceAliasAnalysis`], computing lazily if needed.
    pub fn place_alias(
        &mut self,
        func: &AmirFunc,
        interner: Option<&TypeInterner>,
    ) -> &PlaceAliasAnalysis {
        let idx = AnalysisId::PlaceAlias.as_usize();
        if self.place_alias.is_some() {
            self.stats.counters[idx].hits += 1;
        } else {
            self.stats.counters[idx].builds += 1;
        }
        self.place_alias.get_or_insert_with(|| match interner {
            Some(interner) => PlaceAliasAnalysis::analyze_with_types(func, interner),
            None => PlaceAliasAnalysis::analyze(func),
        })
    }

    /// Returns cached F2.2 [`FuncBorrowFacts`], computing lazily if needed.
    pub fn borrow_facts(
        &mut self,
        func: &AmirFunc,
        interner: Option<&TypeInterner>,
    ) -> &FuncBorrowFacts {
        let idx = AnalysisId::BorrowFacts.as_usize();
        if self.borrow_facts.is_some() {
            self.stats.counters[idx].hits += 1;
        } else {
            self.stats.counters[idx].builds += 1;
        }
        self.borrow_facts.get_or_insert_with(|| match interner {
            Some(interner) => analyze_borrow_facts_with_types(func, interner),
            None => analyze_borrow_facts(func),
        })
    }

    /// Invalidates every cached analysis not included in `preserved.normalized()`.
    pub fn invalidate(&mut self, preserved: PreservedAnalyses) {
        let mask = preserved.normalized();
        if !mask.contains(AnalysisId::Dominators) && self.dominators.take().is_some() {
            self.stats.counters[AnalysisId::Dominators.as_usize()].invalidations += 1;
        }
        if !mask.contains(AnalysisId::ReversePostOrder) && self.rpo.take().is_some() {
            self.stats.counters[AnalysisId::ReversePostOrder.as_usize()].invalidations += 1;
        }
        if !mask.contains(AnalysisId::LoopForest) && self.loop_forest.take().is_some() {
            self.stats.counters[AnalysisId::LoopForest.as_usize()].invalidations += 1;
        }
        if !mask.contains(AnalysisId::PlaceAlias) && self.place_alias.take().is_some() {
            self.stats.counters[AnalysisId::PlaceAlias.as_usize()].invalidations += 1;
        }
        if !mask.contains(AnalysisId::BorrowFacts) && self.borrow_facts.take().is_some() {
            self.stats.counters[AnalysisId::BorrowFacts.as_usize()].invalidations += 1;
        }
        if !mask.contains(AnalysisId::MemorySsa) && self.memory_ssa.take().is_some() {
            self.stats.counters[AnalysisId::MemorySsa.as_usize()].invalidations += 1;
        }
    }

    #[must_use]
    pub const fn stats(&self) -> &AnalysisStats {
        &self.stats
    }

    pub fn take_stats(&mut self) -> AnalysisStats {
        std::mem::take(&mut self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{AmirBasicBlock, AmirStmtTable, AmirTerminator};
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::types::ArType;

    fn empty_func() -> AmirFunc {
        let blocks = vec![AmirBasicBlock {
            id: BlockId::from_usize(0),
            statements: DenseRange::empty(),
            params: DenseRange::empty(),
            terminator: AmirTerminator::Return,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 0),
            return_type: TypeInterner::new().intern(ArType::Void),
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: Vec::new(),
            blocks,
            block_params: Vec::new(),
            stmts: AmirStmtTable::new(),
            cfg,
        }
    }

    #[test]
    fn lazy_builds_hits_and_transitive_invalidation() {
        let func = empty_func();
        let mut am = AnalysisManager::new();

        let _ = am.loop_forest(&func);
        assert_eq!(am.stats().get(AnalysisId::Dominators).builds, 1);
        assert_eq!(am.stats().get(AnalysisId::LoopForest).builds, 1);
        assert_eq!(am.stats().get(AnalysisId::ReversePostOrder).builds, 0);

        // Second lookup hits both cached Dominators and LoopForest.
        let _ = am.loop_forest(&func);
        assert_eq!(am.stats().get(AnalysisId::Dominators).hits, 1);
        assert_eq!(am.stats().get(AnalysisId::LoopForest).hits, 1);

        // Preserving ReversePostOrder + LoopForest WITHOUT Dominators must transitively
        // invalidate LoopForest as well.
        am.invalidate(
            PreservedAnalyses::none()
                .preserve(AnalysisId::ReversePostOrder)
                .preserve(AnalysisId::LoopForest),
        );
        assert_eq!(am.stats().get(AnalysisId::Dominators).invalidations, 1);
        assert_eq!(am.stats().get(AnalysisId::LoopForest).invalidations, 1);
        assert_eq!(
            am.stats().get(AnalysisId::ReversePostOrder).invalidations,
            0,
            "uncached slot must not record a spurious invalidation"
        );

        let _ = am.loop_forest(&func);
        assert_eq!(am.stats().get(AnalysisId::Dominators).builds, 2);
        assert_eq!(am.stats().get(AnalysisId::LoopForest).builds, 2);

        // Preserving cfg_only keeps Dominators & LoopForest warm, only dropping data analyses.
        let _ = am.place_alias(&func, None);
        am.invalidate(PreservedAnalyses::cfg_only());
        assert_eq!(am.stats().get(AnalysisId::PlaceAlias).invalidations, 1);
        assert_eq!(am.stats().get(AnalysisId::Dominators).invalidations, 1);
        assert_eq!(am.stats().get(AnalysisId::LoopForest).invalidations, 1);
    }

    #[test]
    fn rpo_invalidation_cascades_to_dominators_and_loops() {
        let func = empty_func();
        let mut am = AnalysisManager::new();
        let _ = am.rpo(&func);
        let _ = am.loop_forest(&func);

        // Claiming Dominators & LoopForest preserved without RPO must drop both.
        am.invalidate(
            PreservedAnalyses::none()
                .preserve(AnalysisId::Dominators)
                .preserve(AnalysisId::LoopForest),
        );
        assert_eq!(
            am.stats().get(AnalysisId::ReversePostOrder).invalidations,
            1
        );
        assert_eq!(am.stats().get(AnalysisId::Dominators).invalidations, 1);
        assert_eq!(am.stats().get(AnalysisId::LoopForest).invalidations, 1);
    }

    #[test]
    fn memory_ssa_invalidates_when_dominators_or_place_alias_are_dropped() {
        let func = empty_func();
        let mut am = AnalysisManager::new();

        let _ = am.mem_opt_analyses(&func, None, None, true);
        assert_eq!(am.stats().get(AnalysisId::MemorySsa).builds, 1);

        // Dropping PlaceAlias (e.g., preserving only CFG + Dominators) must drop MemorySsa.
        am.invalidate(PreservedAnalyses::cfg_only());
        assert_eq!(am.stats().get(AnalysisId::PlaceAlias).invalidations, 1);
        assert_eq!(am.stats().get(AnalysisId::MemorySsa).invalidations, 1);

        let _ = am.mem_opt_analyses(&func, None, None, true);
        assert_eq!(am.stats().get(AnalysisId::MemorySsa).builds, 2);

        // Claiming PlaceAlias & MemorySsa preserved without Dominators must drop MemorySsa.
        am.invalidate(
            PreservedAnalyses::none()
                .preserve(AnalysisId::ReversePostOrder)
                .preserve(AnalysisId::PlaceAlias)
                .preserve(AnalysisId::MemorySsa),
        );
        assert_eq!(am.stats().get(AnalysisId::Dominators).invalidations, 1);
        assert_eq!(am.stats().get(AnalysisId::MemorySsa).invalidations, 2);
    }
}
