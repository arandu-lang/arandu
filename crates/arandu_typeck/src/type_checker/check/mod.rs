mod block;
mod collect;
mod condition;
mod contract_purity;
mod ctfe_block;
mod ctfe_root;
mod func;
mod lint_levels;
mod place;
mod prelude;
mod program;
pub mod program_items;
mod stmt;
mod validate;
pub(in crate::type_checker) use stmt::extract_condition_facts;
pub(crate) use validate::{validate_const_arguments, validate_const_result};

pub use block::{block_diverges, check_block, check_block_tail, expr_diverges};
pub use condition::check_condition;
pub(crate) use ctfe_block::check_closure_block;
pub use ctfe_block::{CtfeBlockType, check_ctfe_block};
pub use ctfe_root::{
    CtfeCapture, CtfeInitialRoot, check_ctfe_root, check_ctfe_root_with_substitution,
    find_ctfe_runtime_capture, find_ctfe_runtime_capture_except,
};
pub use func::check_func_body;
pub use program::{check_bodies, check_signatures};
pub use program_items::{
    body_item_symbols, check_func_body_only, check_item_body_only,
    check_item_body_with_substitution, check_non_func_bodies_only, check_residual_loop_body,
    free_func_symbols, item_source_span, primary_def_key,
};
pub use stmt::check_stmt;
