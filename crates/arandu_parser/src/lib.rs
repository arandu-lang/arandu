#![allow(clippy::unnecessary_wraps)] // recovery parsers use Result for local error handling

#[cfg(test)]
mod tests;

mod ast;
mod parser;
pub mod syntax;

pub use ast::*;
pub use parser::{
    ParseError, ParseErrorCode, ParseOutput, Parser, parse, parse_recovering,
    parse_recovering_with_file_id, parse_to_string, parse_token_stream, parse_with_file_id,
};
pub use syntax::lower;
pub use syntax::{
    GreenStructure, ParseEvent, SyntaxKind, SyntaxNode, SyntaxTree, build_green_from_events,
    events_balanced, for_each_highlight_token, highlight_spans, inspect_green_structure,
    lower_syntax_to_program, parse_dual, parse_dual_with_file_id, parse_from_cst,
    parse_from_cst_with_file_id, parse_syntax, parse_syntax_arc, parse_syntax_with_item_spans,
    reparse_edit, reparse_subtree, single_contiguous_edit, splice_tokens_for_item_edit,
};
