pub mod aggregate_storage;
pub mod alias_analysis;
pub mod alias_metadata;
pub mod analysis_limits;
pub mod borrow_audit;
pub mod borrow_check;
pub mod borrow_facts;
pub mod borrow_interface;
pub mod bounds_check_elim;
pub mod contract_lower;
pub mod contract_purity;
pub mod copy_elision;
pub mod ctfe;
pub mod dataflow;
pub(crate) mod dce;
pub mod definite_init;
pub mod drop_elaborate;
pub mod dual_locus;
pub mod escape_analysis;
pub mod gen_promote;
pub(crate) mod gvn;
pub mod inlining;
pub(crate) mod inst_simplify;
pub mod licm;
pub mod liveness;
pub(crate) mod loop_deletion;
pub mod loop_info;
pub mod loop_vectorize;
pub mod memory_effects;
pub mod memory_opt;
pub mod memory_ssa;
pub mod move_checker;
pub mod optimize;
pub mod partial_escape;
pub mod pass_manager;
pub mod pin_free;
pub mod reachability;
pub use arandu_middle::runtime_requirements;
mod scalarize_locals;
pub(crate) mod sccp;
pub(crate) mod simplify_cfg;
pub mod slp_vectorize;
pub(crate) mod sroa;
pub mod static_data;
pub mod suspend_check;
mod tail_calls;
mod tail_merge;
pub mod verify;

pub use borrow_check::check_borrows;
pub use inlining::inline_leaf_functions;
pub use licm::licm;
pub use move_checker::check_moves;
pub use optimize::{
    optimize_amir, optimize_amir_checked, optimize_amir_checked_with_context,
    optimize_amir_checked_with_level, optimize_amir_checked_with_remarks, optimize_amir_with_level,
};
pub use pass_manager::{
    AnalysisCounters, AnalysisId, AnalysisManager, AnalysisStats, FunctionPass, OptLevel,
    PassManager, PassOutcome, PassStats, PreservedAnalyses,
};
pub use pin_free::apply_pin_free_refs;
pub use suspend_check::check_borrow_across_suspend;
pub use verify::verify_ssa;

pub use arandu_middle::{
    BitMatrix, BitSet, CodeReplacement, DiagCode, Diagnostic, DocCommentMap, Label,
    NO_GENERATIONAL_FALLBACK, NodeKey, ScopeId, Severity, Span, SymbolId, SymbolKind, SymbolTable,
    amir, amir_validate, cfg, diagnostics, hir, layout, literal_pool, ops, remarks, types,
};
