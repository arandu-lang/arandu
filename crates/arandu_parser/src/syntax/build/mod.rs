//! CST-first green tree: lex once → ITEM green + token cache; lower AST without re-lex.

use super::kind::{SyntaxKind, SyntaxNode};
use arandu_lexer::{Token, TokenKind, lex_recovering};
use rowan::{GreenNode, GreenNodeBuilder, TextRange, TextSize};
use std::sync::Arc;

mod block;
mod items;

use block::emit_block_with_stmts;
pub use items::find_top_level_item_spans;
use items::{is_item_start_keyword, is_soft_from_tok, is_soft_item_tok};

/// Result of building a CST (authoritative text + green tree + token stream).
///
/// Tokens are produced by the **same** lex that builds the green tree. Lower
/// reuses them so typeck never pays a second full-file lex.
///
/// Cheap to clone: all heavy fields are `Arc` (or green Arc).
#[derive(Debug, Clone)]
pub struct SyntaxTree {
    pub(crate) green: GreenNode,
    pub(crate) text: Arc<str>,
    pub(crate) tokens: Arc<Vec<Token>>,
    /// Lex diagnostics from the same pass that produced [`Self::tokens`].
    pub(crate) lex_diagnostics: Arc<Vec<arandu_lexer::LexError>>,
}

impl SyntaxTree {
    #[must_use]
    pub fn green(&self) -> &GreenNode {
        &self.green
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Shared text buffer (can alias `SourceFile.text`).
    #[must_use]
    pub fn text_arc(&self) -> &Arc<str> {
        &self.text
    }

    /// Cached token stream from CST construction (includes ASI-inserted `;`).
    #[must_use]
    pub fn tokens(&self) -> &[Token] {
        &self.tokens
    }

    /// Shared token buffer for zero-copy lower.
    #[must_use]
    pub fn tokens_arc(&self) -> &Arc<Vec<Token>> {
        &self.tokens
    }

    /// Lex errors captured while building this tree (propagated by lower).
    #[must_use]
    pub fn lex_diagnostics(&self) -> &[arandu_lexer::LexError] {
        &self.lex_diagnostics
    }

    #[must_use]
    pub fn root(&self) -> SyntaxNode {
        SyntaxNode::new_root(self.green.clone())
    }

    /// Top-level item nodes (`FUNC_ITEM`, `STRUCT_ITEM`, … or generic `ITEM`).
    #[must_use]
    pub fn items(&self) -> Vec<SyntaxNode> {
        self.root()
            .children()
            .filter(|n| n.kind().is_top_level_item())
            .collect()
    }

    /// First `BLOCK` descendant of each top-level item (if any).
    #[must_use]
    pub fn item_blocks(&self) -> Vec<Option<SyntaxNode>> {
        self.items()
            .into_iter()
            .map(|item| item.descendants().find(|n| n.kind() == SyntaxKind::BLOCK))
            .collect()
    }

    /// Borrow item text as a slice of the shared source (no allocation).
    #[must_use]
    pub fn item_text(&self, index: usize) -> Option<&str> {
        let (s, e) = self.item_ranges().get(index).copied()?;
        let s = s as usize;
        let e = (e as usize).min(self.text.len()).max(s);
        Some(&self.text[s..e])
    }

    #[must_use]
    pub fn item_texts(&self) -> Vec<String> {
        self.item_ranges()
            .into_iter()
            .map(|(s, e)| {
                let s = s as usize;
                let e = (e as usize).min(self.text.len()).max(s);
                self.text[s..e].to_string()
            })
            .collect()
    }

    /// Byte range of each ITEM in source order.
    #[must_use]
    pub fn item_ranges(&self) -> Vec<(u32, u32)> {
        self.items()
            .into_iter()
            .map(|n| {
                let r = n.text_range();
                (u32::from(r.start()), u32::from(r.end()))
            })
            .collect()
    }

    /// Byte extent of each ITEM with the doc comments that precede it: the
    /// lowering attaches those to the item (`seek_to_item_start`) even when
    /// the CST keeps them outside the item node, as root trivia.
    #[must_use]
    pub fn item_extents(&self) -> Vec<(u32, u32)> {
        let ranges = self.item_ranges();
        let mut previous_end = 0;
        ranges
            .into_iter()
            .map(|(start, end)| {
                let mut extent = start;
                let first = self.tokens.partition_point(|token| token.start < start);
                for token in self.tokens[..first].iter().rev() {
                    if token.start < previous_end {
                        break;
                    }
                    match token.kind {
                        TokenKind::DocComment => extent = token.start,
                        TokenKind::Semicolon => {}
                        _ => break,
                    }
                }
                previous_end = end;
                (extent, end)
            })
            .collect()
    }

    /// Tree of one top-level item, positioned at offset 0: the root elements
    /// of its extent (leading doc comments and the item node) under a fresh
    /// `SOURCE_FILE`, its slice of the text, and the cached tokens and lex
    /// errors inside the extent, rebased. Lowering it yields the item's AST
    /// with spans relative to the extent start, without re-lexing.
    #[must_use]
    pub fn item_tree(&self, index: usize) -> Option<SyntaxTree> {
        let (start, end) = self.item_extents().get(index).copied()?;
        let text = self.text.get(start as usize..end as usize)?;
        let children = self
            .root()
            .children_with_tokens()
            .filter(|element| {
                let range = element.text_range();
                start <= u32::from(range.start()) && u32::from(range.end()) <= end
            })
            .map(|element| match element {
                rowan::NodeOrToken::Node(node) => rowan::NodeOrToken::Node(node.green().to_owned()),
                rowan::NodeOrToken::Token(token) => {
                    rowan::NodeOrToken::Token(token.green().to_owned())
                }
            })
            .collect::<Vec<_>>();
        let green = GreenNode::new(SyntaxKind::SOURCE_FILE.into(), children);
        // Tokens are in source order: slice the item's run instead of
        // scanning the whole file once per item.
        let first = self.tokens.partition_point(|token| token.start < start);
        let mut tokens: Vec<Token> = self.tokens[first..]
            .iter()
            .take_while(|token| token.start < end)
            .filter(|token| token.kind != TokenKind::Eof && token.end() <= end)
            .map(|token| Token {
                start: token.start - start,
                ..*token
            })
            .collect();
        tokens.push(Token {
            start: end - start,
            len: 0,
            kind: TokenKind::Eof,
            inserted: false,
        });
        let lex_diagnostics = self
            .lex_diagnostics
            .iter()
            .filter(|err| start <= err.span.start && err.span.end <= end)
            .map(|err| {
                let mut err = *err;
                err.span.start -= start;
                err.span.end -= start;
                err
            })
            .collect();
        Some(SyntaxTree {
            green,
            text: Arc::from(text),
            tokens: Arc::new(tokens),
            lex_diagnostics: Arc::new(lex_diagnostics),
        })
    }

    /// File AST composed from the ASTs lowered from [`Self::item_tree`], in
    /// item order, with the bases that map each item's IDs into it. Equal to
    /// lowering the whole tree when every item lowers cleanly.
    #[must_use]
    pub fn compose_program(
        &self,
        file_id: u32,
        items: &[&crate::Program],
    ) -> Option<(crate::Program, Vec<crate::ItemBases>)> {
        let extents = self.item_extents();
        if items.len() != extents.len() || items.is_empty() || !self.lex_diagnostics.is_empty() {
            return None;
        }
        // Tokens outside every item are lowered by the whole-file walk only.
        let mut extent = extents.iter().peekable();
        for token in self.tokens.iter() {
            while extent.next_if(|&&(_, end)| end <= token.start).is_some() {}
            let inside = extent
                .peek()
                .is_some_and(|&&(start, end)| start <= token.start && token.end() <= end);
            if !inside && !matches!(token.kind, TokenKind::Eof | TokenKind::Semicolon) {
                return None;
            }
        }
        let mut program = crate::Program {
            span: self.program_span(file_id, extents[extents.len() - 1].1),
            module: None,
            imports: Vec::new(),
            interface_impls: Vec::new(),
            decls: Vec::new(),
            docs: Vec::new(),
            pool: crate::ast_pool::AstPool::default(),
        };
        let bases = items
            .iter()
            .zip(&extents)
            .map(|(item, &(start, _))| program.append_item(item, start))
            .collect();
        Some((program, bases))
    }

    /// The span the item walk gives the file: from the first token to the
    /// last token before the end of the last item (`seek_past`).
    fn program_span(&self, file_id: u32, last_end: u32) -> arandu_lexer::Span {
        let tokens = &self.tokens;
        let Some(first) = tokens.first() else {
            return arandu_lexer::Span::new(file_id, 0, 0);
        };
        let pos = tokens
            .iter()
            .position(|token| token.kind != TokenKind::Eof && token.start >= last_end)
            .unwrap_or_else(|| tokens.len().saturating_sub(1));
        let end = tokens[pos.saturating_sub(1)].end();
        arandu_lexer::Span::new(file_id, first.start, end)
    }

    /// Index of the ITEM covering `offset` (byte), if any.
    #[must_use]
    pub fn item_index_at(&self, offset: u32) -> Option<usize> {
        let off = TextSize::from(offset);
        self.items().into_iter().position(|n| {
            let r = n.text_range();
            r.start() <= off && off < r.end() || (off == r.end() && r.start() < r.end())
        })
    }
}

fn tree_from_lexed(
    source: &str,
    lexed: arandu_lexer::Lexed<'_>,
    spans: &[(u32, u32)],
) -> SyntaxTree {
    let green = build_green(source, &lexed.tokens, spans);
    SyntaxTree {
        green,
        text: Arc::from(source),
        tokens: Arc::new(lexed.tokens),
        lex_diagnostics: Arc::new(lexed.diagnostics),
    }
}

/// Build a tree from an existing shared text buffer (Salsa path shares `SourceFile.text`).
///
/// Primary path: RD parse with [`crate::syntax::events`] → green.
/// Fallback: brace-aware heuristic items (same as pre-event sink).
#[must_use]
pub fn parse_syntax_arc(text: Arc<str>) -> SyntaxTree {
    let lexed = lex_recovering(text.as_ref());
    let tokens = Arc::new(lexed.tokens);
    let diags = Arc::new(lexed.diagnostics);

    let mut parser = crate::parser::Parser::new(text.as_ref(), Arc::clone(&tokens)).with_events();
    let parse_succeeded = parser.parse_program().is_ok() && parser.diagnostics.is_empty();
    let events = parser.take_events();

    let fallback = || {
        let spans = find_top_level_item_spans(&text, &tokens, text.len() as u32);
        let green = build_green(text.as_ref(), &tokens, &spans);
        if SyntaxNode::new_root(green.clone()).text() == text.as_ref() {
            green
        } else {
            // Malformed item structure can make the heuristic sink omit a
            // token. A flat token tree still preserves every source byte.
            build_green(text.as_ref(), &tokens, &[])
        }
    };
    let flat_fallback = || build_green(text.as_ref(), &tokens, &[]);
    let green = super::events::build_green_from_events(text.as_ref(), &events)
        .filter(|green| SyntaxNode::new_root(green.clone()).text() == text.as_ref())
        .unwrap_or_else(|| {
            if parse_succeeded {
                fallback()
            } else {
                flat_fallback()
            }
        });

    #[cfg(debug_assertions)]
    {
        if diags.is_empty() && parser.diagnostics.is_empty() {
            let root = SyntaxNode::new_root(green.clone());
            let tree_text = root.text().to_string();
            debug_assert_eq!(
                tree_text,
                text.as_ref(),
                "CST is not lossless: the reconstructed CST tree diverged from the original source text without syntax errors. Likely a leak or duplication of parser events!"
            );
        }
    }

    SyntaxTree {
        green,
        text,
        tokens,
        lex_diagnostics: diags,
    }
}

/// CST-first parse: one lex → **RD with event sink** → green + token cache.
///
/// Falls back to heuristic ITEM spans if events are unbalanced (severe recovery).
#[must_use]
pub fn parse_syntax(source: &str) -> SyntaxTree {
    parse_syntax_arc(Arc::from(source))
}

/// Build CST with explicit item spans (advanced / tests) — heuristic builder.
#[must_use]
pub fn parse_syntax_with_item_spans(source: &str, item_spans: &[(u32, u32)]) -> SyntaxTree {
    let lexed = lex_recovering(source);
    tree_from_lexed(source, lexed, item_spans)
}

pub(crate) fn lex_diags_as_parse(tree: &SyntaxTree, file_id: u32) -> Vec<crate::ParseError> {
    tree.lex_diagnostics()
        .iter()
        .copied()
        .map(|err| crate::ParseError::from_lex(err, file_id))
        .collect()
}

/// Lower CST → AST: **green-guided walk** (F1b) with RD at each top-level item.
///
/// Falls back to a full linear RD pass when the green tree has no items or the walk
/// cannot recover a complete program. No re-lex; tokens come from the CST cache.
pub fn lower_syntax_to_program(
    tree: &SyntaxTree,
    file_id: u32,
) -> Result<crate::Program, crate::ParseError> {
    super::lower::lower_from_green(tree, file_id)
}

/// Linear RD lower (no green walk) — tests / explicit fallback.
pub fn lower_syntax_to_program_rd_only(
    tree: &SyntaxTree,
    file_id: u32,
) -> Result<crate::Program, crate::ParseError> {
    let output = lower_syntax_to_program_recovering_rd_only(tree, file_id);
    if let Some(err) = output.diagnostics.into_iter().next() {
        Err(err)
    } else {
        Ok(output.program)
    }
}

/// Recovering lower via green-guided walk (keeps diagnostics).
#[must_use]
pub fn lower_syntax_to_program_recovering(tree: &SyntaxTree, file_id: u32) -> crate::ParseOutput {
    super::lower::lower_from_green_recovering(tree, file_id)
}

/// Recovering linear RD lower (no green walk).
#[must_use]
pub fn lower_syntax_to_program_recovering_rd_only(
    tree: &SyntaxTree,
    file_id: u32,
) -> crate::ParseOutput {
    crate::parser::parse_token_stream(
        tree.text(),
        Arc::clone(tree.tokens_arc()),
        file_id,
        lex_diags_as_parse(tree, file_id),
    )
}

fn build_green(source: &str, tokens: &[Token], item_spans: &[(u32, u32)]) -> GreenNode {
    let mut builder = GreenNodeBuilder::new();
    builder.start_node(SyntaxKind::SOURCE_FILE.into());

    if item_spans.is_empty() {
        emit_tokens(&mut builder, source, tokens, 0, source.len() as u32);
    } else {
        let mut spans: Vec<(u32, u32)> = item_spans
            .iter()
            .copied()
            .filter(|(s, e)| e > s && (*s as usize) <= source.len())
            .collect();
        spans.sort_by_key(|(s, _)| *s);

        let mut cursor = 0u32;
        for (start, end) in spans {
            let start = start.max(cursor);
            let end = end.min(source.len() as u32).max(start);
            if start > cursor {
                emit_tokens(&mut builder, source, tokens, cursor, start);
            }
            if end > start {
                emit_structured_item(&mut builder, source, tokens, start, end);
            }
            cursor = end;
        }
        if (cursor as usize) < source.len() {
            emit_tokens(&mut builder, source, tokens, cursor, source.len() as u32);
        }
    }

    builder.finish_node();
    builder.finish()
}

/// Classify top-level item from the first item-start keyword in range.
#[must_use]
pub fn classify_item_kind(
    source: &str,
    tokens: &[Token],
    range_start: u32,
    range_end: u32,
) -> SyntaxKind {
    for tok in tokens {
        if matches!(tok.kind, TokenKind::Eof | TokenKind::Error(_)) {
            continue;
        }
        let te = tok.start.saturating_add(tok.len);
        if te <= range_start || tok.start >= range_end {
            continue;
        }
        if is_item_start_keyword(tok.kind)
            || is_soft_from_tok(source, tok)
            || is_soft_item_tok(source, tok)
        {
            return match tok.kind {
                TokenKind::KwModule => {
                    let mut is_submodule = false;
                    let mut tok_idx = 0;
                    while tok_idx < tokens.len() && tokens[tok_idx].start < tok.start {
                        tok_idx += 1;
                    }
                    if tok_idx + 1 < tokens.len()
                        && matches!(tokens[tok_idx + 1].kind, TokenKind::IdentValue)
                    {
                        let mut next = tok_idx + 2;
                        while next < tokens.len()
                            && matches!(tokens[next].kind, TokenKind::Semicolon)
                        {
                            next += 1;
                        }
                        if next < tokens.len() && matches!(tokens[next].kind, TokenKind::LBrace) {
                            is_submodule = true;
                        }
                    }
                    if is_submodule {
                        SyntaxKind::SUBMODULE_ITEM
                    } else {
                        SyntaxKind::MODULE_ITEM
                    }
                }
                TokenKind::KwImport | TokenKind::KwFrom => SyntaxKind::IMPORT_ITEM,
                TokenKind::KwFunc | TokenKind::KwAsync => SyntaxKind::FUNC_ITEM,
                TokenKind::KwStruct => SyntaxKind::STRUCT_ITEM,
                TokenKind::KwEnum => SyntaxKind::ENUM_ITEM,
                TokenKind::KwInterface => SyntaxKind::INTERFACE_ITEM,
                TokenKind::KwConst => SyntaxKind::CONST_ITEM,
                TokenKind::KwType => SyntaxKind::TYPE_ALIAS_ITEM,
                TokenKind::KwExtern => SyntaxKind::EXTERN_ITEM,
                TokenKind::IdentValue if tok.lexeme(source) == "static" => SyntaxKind::CONST_ITEM,
                TokenKind::IdentValue if tok.lexeme(source) == "union" => SyntaxKind::STRUCT_ITEM,
                // `from` is a soft keyword: it only opens an import when found
                // as a standalone identifier, never when a preceding `func` /
                // `public` / receiver already consumed the name.
                TokenKind::IdentValue if is_soft_from_tok(source, tok) => SyntaxKind::IMPORT_ITEM,
                _ => SyntaxKind::ITEM,
            };
        }
    }
    SyntaxKind::ITEM
}

/// Emit one top-level item with optional nested [`SyntaxKind::BLOCK`] for `{…}`.
fn emit_structured_item(
    builder: &mut GreenNodeBuilder<'_>,
    source: &str,
    tokens: &[Token],
    range_start: u32,
    range_end: u32,
) {
    let item_kind = classify_item_kind(source, tokens, range_start, range_end);
    builder.start_node(item_kind.into());

    // First `{` in this item range opens the body BLOCK (func/struct/enum/…).
    // For `FUNC_ITEM` with an `ensures match ... { ... } { body }` contract,
    // pick the last depth-0 `{` unless a depth-0 `=` precedes the first `{`
    // (expression-bodied function).
    let brace_start = if item_kind == SyntaxKind::FUNC_ITEM {
        let mut depth = 0i32;
        let mut first_brace: Option<u32> = None;
        let mut last_top_brace: Option<u32> = None;
        let mut eq_before_first_brace = false;
        for tok in tokens {
            if tok.start < range_start || tok.start >= range_end {
                continue;
            }
            match tok.kind {
                TokenKind::LParen | TokenKind::LBracket => depth += 1,
                TokenKind::RParen | TokenKind::RBracket => depth = depth.saturating_sub(1),
                TokenKind::Equal if depth == 0 && first_brace.is_none() => {
                    eq_before_first_brace = true;
                }
                TokenKind::LBrace => {
                    if depth == 0 {
                        if first_brace.is_none() {
                            first_brace = Some(tok.start);
                        }
                        last_top_brace = Some(tok.start);
                    }
                    depth += 1;
                }
                TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        if eq_before_first_brace {
            first_brace
        } else {
            last_top_brace
        }
    } else {
        tokens.iter().find_map(|tok| {
            if matches!(tok.kind, TokenKind::LBrace)
                && tok.start >= range_start
                && tok.start < range_end
            {
                Some(tok.start)
            } else {
                None
            }
        })
    };

    let Some(open_brace) = brace_start else {
        emit_tokens(builder, source, tokens, range_start, range_end);
        builder.finish_node();
        return;
    };

    // Header (before body `{`).
    if open_brace > range_start {
        emit_tokens(builder, source, tokens, range_start, open_brace);
    }

    // Match closing `}` at depth 0 relative to this brace.
    let mut depth = 0i32;
    let mut close_end = range_end;
    for tok in tokens {
        if tok.start < open_brace || tok.start >= range_end {
            continue;
        }
        match tok.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    close_end = tok.start.saturating_add(tok.len).min(range_end);
                    break;
                }
            }
            _ => {}
        }
    }

    emit_block_with_stmts(builder, source, tokens, open_brace, close_end);

    if close_end < range_end {
        emit_tokens(builder, source, tokens, close_end, range_end);
    }
    builder.finish_node();
}

/// Build a single item green node (for [`crate::syntax::incremental::reparse_subtree`]).
#[must_use]
pub fn build_item_green(item_text: &str, tokens: &[Token]) -> GreenNode {
    let mut builder = GreenNodeBuilder::new();
    let end = item_text.len() as u32;
    emit_structured_item(&mut builder, item_text, tokens, 0, end);
    // emit_structured_item already finished the item node; wrap is not needed.
    // GreenNodeBuilder::finish requires exactly one root — the item node is the only child of empty parents.
    // Actually start_node ITEM was finished — stack should have one element. finish() returns it.
    builder.finish()
}

fn emit_tokens(
    builder: &mut GreenNodeBuilder<'_>,
    source: &str,
    tokens: &[Token],
    range_start: u32,
    range_end: u32,
) {
    let mut cursor = range_start;
    for tok in tokens {
        if matches!(tok.kind, TokenKind::Eof | TokenKind::Error(_)) {
            continue;
        }
        let ts = tok.start;
        let te = tok.start.saturating_add(tok.len);
        if te <= range_start || ts >= range_end {
            continue;
        }
        if ts > cursor {
            let gs = cursor as usize;
            let ge = ts.min(range_end) as usize;
            if ge > gs {
                let gap = &source[gs..ge];
                if !gap.is_empty() {
                    builder.token(SyntaxKind::WHITESPACE.into(), gap);
                }
            }
            cursor = ts.min(range_end);
        }
        let s = ts.max(range_start) as usize;
        let e = te.min(range_end) as usize;
        if e <= s {
            continue;
        }
        let text = &source[s..e];
        let kind = map_token_kind(tok.kind);
        builder.token(kind.into(), text);
        cursor = te.min(range_end);
    }
    if cursor < range_end {
        let gap = &source[cursor as usize..range_end as usize];
        if !gap.is_empty() {
            builder.token(SyntaxKind::WHITESPACE.into(), gap);
        }
    }
}

/// Map lexer token kinds to CST token kinds (shared with event sink).
#[must_use]
pub fn map_token_kind(kind: TokenKind) -> SyntaxKind {
    use TokenKind::*;
    match kind {
        DocComment => SyntaxKind::COMMENT,
        IdentValue | Label | KwSelf => SyntaxKind::IDENT,
        IdentType => SyntaxKind::TYPE_IDENT,
        IntDec | IntHex | IntBin | IntOct | Float => SyntaxKind::NUMBER,
        StringStart | StringText | StringEscape | InterpStart | InterpEnd | StringEnd
        | RawString | ByteString | CString | MultilineStringStart | MultilineStringEnd => {
            SyntaxKind::STRING
        }
        Char | ByteChar => SyntaxKind::CHAR,
        TypeInt | TypeUint | TypeIsize | TypeUsize | TypeFloat | TypeI8 | TypeI16 | TypeI32
        | TypeI64 | TypeU8 | TypeU16 | TypeU32 | TypeU64 | TypeF32 | TypeF64 | TypeBool
        | TypeByte | TypeChar | TypeStr | TypeAny | TypeErr => SyntaxKind::TYPE_IDENT,
        BoolTrue | BoolFalse | Nil => SyntaxKind::KEYWORD,
        k if k.is_keyword() => SyntaxKind::KEYWORD,
        Error(_) => SyntaxKind::ERROR_TOKEN,
        Eof => SyntaxKind::WHITESPACE,
        _ => SyntaxKind::PUNCT,
    }
}

#[must_use]
pub fn text_range(start: u32, end: u32) -> TextRange {
    TextRange::new(TextSize::from(start), TextSize::from(end))
}
