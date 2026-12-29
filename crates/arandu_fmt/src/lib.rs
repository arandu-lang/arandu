//! Arandu source formatter — pretty-print from CST structure when possible.
//!
//! Pure (no Salsa/LSP). On unparseable input, falls back to whitespace hygiene.

use arandu_parser::{lower_syntax_to_program, parse_syntax, SyntaxTree};

/// Maximum source size that the formatter parses and rewrites.
///
/// Larger files are left unchanged so a single formatting request cannot
/// monopolize an IDE worker or allocate multiple file-sized buffers.
pub const MAX_FORMAT_SOURCE_BYTES: usize = 16 * 1024 * 1024;

/// UTF-8 byte range edit (for LSP full-document replace helpers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: u32,
    pub end: u32,
    pub new_text: String,
}

/// Format source with real structure when the CST parses cleanly.
///
/// Rules (v0.2):
/// - Prefer CST top-level items: blank line between items, reindent inside `{}`
/// - Indent 4 spaces per brace depth
/// - Normalize `\n`, strip trailing whitespace, single trailing newline
/// - Fallback: whitespace hygiene only
#[must_use]
pub fn format_source(source: &str) -> String {
    if source.len() > MAX_FORMAT_SOURCE_BYTES {
        return source.to_owned();
    }
    let tree = parse_syntax(source);
    let has_sensitive_string = has_sensitive_string_token(&tree, 0, u32::MAX);
    if tree.lex_diagnostics().is_empty() {
        if let Ok(_prog) = lower_syntax_to_program(&tree, 0) {
            let pretty = format_from_tree(&tree);
            if parses_clean(&pretty) {
                return pretty;
            }
        }
    }
    if has_sensitive_string {
        return source.to_owned();
    }
    normalize_whitespace(source)
}

/// Minimal, non-overlapping edits that transform `source` into canonical form.
///
/// When line structure is unchanged, each changed line gets its own smallest
/// UTF-8-boundary edit. If formatting inserts/removes lines, one smallest
/// contiguous hunk is returned. This keeps editor cursors outside the changed
/// region stable instead of replacing the entire document.
#[must_use]
pub fn format_edits(source: &str) -> Vec<TextEdit> {
    if source.len() > MAX_FORMAT_SOURCE_BYTES {
        return Vec::new();
    }
    let formatted = format_source(source);
    if formatted == source {
        return Vec::new();
    }
    edits_between(source, &formatted)
}

/// Format only the top-level items whose text range intersects
/// `[start, end]` (byte offsets), returning line-local edits that never leave
/// those items.
#[must_use]
pub fn format_edits_in_range(source: &str, start: u32, end: u32) -> Vec<TextEdit> {
    if source.len() > MAX_FORMAT_SOURCE_BYTES {
        return Vec::new();
    }
    let tree = parse_syntax(source);
    if !tree.lex_diagnostics().is_empty() {
        return Vec::new();
    }
    let end = end.min(source.len() as u32);
    if start >= end {
        return Vec::new();
    }
    let mut edits = Vec::new();
    for item in tree.items() {
        let r = item.text_range();
        let item_start = u32::from(r.start());
        let item_end = u32::from(r.end());
        if item_start >= end || start >= item_end {
            continue;
        }
        let e = (item_end as usize).min(source.len());
        let s = (item_start as usize).min(e);
        // CST items may start with leading trivia (the newline ending the
        // previous item). Formatting strips leading blank lines, so keep the
        // trivia out of the edited text or items would be joined together.
        let s = e - source[s..e].trim_start_matches(is_arandu_ws).len();
        let item_start = s as u32;
        let item_src = &source[s..e];
        if has_sensitive_string_token(&tree, item_start, item_end) {
            continue;
        }
        let mut formatted = format_item_snippet(item_src);
        if !item_src.ends_with('\n') {
            formatted = formatted
                .strip_suffix('\n')
                .map(str::to_owned)
                .unwrap_or(formatted);
        }
        if formatted.is_empty() || formatted == item_src {
            continue;
        }
        edits.extend(
            edits_between(item_src, &formatted)
                .into_iter()
                .map(|mut edit| {
                    edit.start += item_start;
                    edit.end += item_start;
                    edit
                }),
        );
    }
    edits
}

fn edits_between(source: &str, formatted: &str) -> Vec<TextEdit> {
    let source_lines = source.split_inclusive('\n').collect::<Vec<_>>();
    let formatted_lines = formatted.split_inclusive('\n').collect::<Vec<_>>();
    if source_lines.len() != formatted_lines.len() {
        return minimal_edit(source, formatted, 0).into_iter().collect();
    }

    let mut edits = Vec::new();
    let mut base = 0usize;
    for (old_line, new_line) in source_lines.into_iter().zip(formatted_lines) {
        if let Some(edit) = minimal_edit(old_line, new_line, base) {
            edits.push(edit);
        }
        let Some(next) = base.checked_add(old_line.len()) else {
            return Vec::new();
        };
        base = next;
    }
    edits
}

fn minimal_edit(old: &str, new: &str, base: usize) -> Option<TextEdit> {
    if old == new {
        return None;
    }
    let mut prefix = 0usize;
    for (old_char, new_char) in old.chars().zip(new.chars()) {
        if old_char != new_char {
            break;
        }
        prefix += old_char.len_utf8();
    }

    let old_tail = &old[prefix..];
    let new_tail = &new[prefix..];
    let mut suffix = 0usize;
    for (old_char, new_char) in old_tail.chars().rev().zip(new_tail.chars().rev()) {
        if old_char != new_char {
            break;
        }
        suffix += old_char.len_utf8();
    }
    let old_end = old.len().saturating_sub(suffix);
    let new_end = new.len().saturating_sub(suffix);
    let start = u32::try_from(base.checked_add(prefix)?).ok()?;
    let end = u32::try_from(base.checked_add(old_end)?).ok()?;
    Some(TextEdit {
        start,
        end,
        new_text: new[prefix..new_end].to_string(),
    })
}

/// Reindent one top-level item from the tree already parsed for the range.
///
/// The full document was lexed once. This path keeps a parse of the formatted
/// snippet as the recovery check and does not parse the item again beforehand.
fn format_item_snippet(item_src: &str) -> String {
    let mut pretty = reindent_item(item_src);
    if !pretty.is_empty() && !pretty.ends_with('\n') {
        pretty.push('\n');
    }
    if parses_clean(&pretty) {
        pretty
    } else {
        normalize_whitespace(item_src)
    }
}

fn parses_clean(source: &str) -> bool {
    let tree = parse_syntax(source);
    lower_syntax_to_program(&tree, 0).is_ok() && tree.lex_diagnostics().is_empty()
}

/// The line formatter cannot safely rewrite literal contents: raw strings
/// preserve every byte, and multiline strings can span lines. Keep any item
/// containing one of these tokens verbatim until formatting is token-aware.
fn has_sensitive_string_token(tree: &SyntaxTree, start: u32, end: u32) -> bool {
    tree.tokens().iter().any(|token| {
        token.start >= start
            && token.start < end
            && matches!(
                token.kind,
                arandu_lexer::TokenKind::RawString
                    | arandu_lexer::TokenKind::MultilineStringStart
                    | arandu_lexer::TokenKind::MultilineStringEnd
            )
    })
}

/// Pretty-print from green top-level items.
fn format_from_tree(tree: &SyntaxTree) -> String {
    let source = tree.text();
    let items = tree.items();
    if items.is_empty() {
        return normalize_whitespace(source);
    }
    let mut out = String::with_capacity(source.len() + 32);
    let mut previous_end = 0;
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let r = item.text_range();
        let s = u32::from(r.start()) as usize;
        let e = (u32::from(r.end()) as usize).min(source.len()).max(s);
        // Top-level trivia belongs to the source, not necessarily to an item
        // node. Preserve it so documentation and standalone comments cannot
        // disappear when printing only the green item nodes.
        let trivia = source[previous_end..s].trim_matches(is_arandu_ws);
        if !trivia.is_empty() {
            out.push_str(&normalize_whitespace(trivia));
        }
        let item_src = &source[s..e];
        if has_sensitive_string_token(
            tree,
            u32::try_from(s).unwrap_or(u32::MAX),
            u32::try_from(e).unwrap_or(u32::MAX),
        ) {
            out.push_str(item_src);
        } else {
            out.push_str(&reindent_item(item_src));
        }
        // An explicit `;` terminating the item on the same line is not an
        // item node; keep it on the item's line instead of emitting it as a
        // standalone trivia line (which inserts an extra empty statement).
        let mut e = e;
        let rest = &source[e..];
        let after_ws = rest.trim_start_matches([' ', '\t']);
        if after_ws.starts_with(';') {
            out.push(';');
            e += rest.len() - after_ws.len() + 1;
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        previous_end = e;
    }
    let trailing = source[previous_end..].trim_matches(is_arandu_ws);
    if !trailing.is_empty() {
        out.push_str(&normalize_whitespace(trailing));
    }
    // Preserve leading module-less files; strip excess leading blanks.
    if out.starts_with('\n') && out.len() > 1 {
        let non_nl = out
            .find(|c| c != '\n')
            .unwrap_or_else(|| out.len().saturating_sub(1));
        out.drain(..non_nl);
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Reindent a top-level item: 4 spaces per `{}` depth; trim line ends.
fn reindent_item(item_src: &str) -> String {
    let mut out = String::with_capacity(item_src.len() + 16);
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut block_comment = false;

    let mut lines_iter = item_src.lines().peekable();
    let mut emitted_any = false;
    let mut expect_contract_clause = false;
    while let Some(line) = lines_iter.next() {
        let trimmed = line.trim_matches(is_arandu_ws);
        if trimmed.is_empty() {
            if emitted_any && lines_iter.peek().is_some() {
                out.push('\n');
            }
            continue;
        }
        emitted_any = true;
        let formatted = format_colons(trimmed, &mut block_comment);

        // Decrease depth for lines that start with `}` before indenting.
        let mut leading_closes = 0;
        if !in_string && !in_char {
            for c in formatted.chars() {
                if c == '}' {
                    leading_closes += 1;
                } else if is_arandu_ws(c) {
                    continue;
                } else {
                    break;
                }
            }
        }

        let is_contract_clause = expect_contract_clause && starts_contract_clause(&formatted);
        let hanging = usize::from(is_contract_clause);
        let indent_depth = (depth - leading_closes).max(0) as usize + hanging;
        for _ in 0..indent_depth {
            out.push_str("    ");
        }
        out.push_str(&formatted);
        out.push('\n');

        let old_depth = depth;
        // Update depth from full line braces, ignoring strings, characters, and comments.
        let mut chars = formatted.chars().peekable();
        while let Some(ch) = chars.next() {
            if escaped {
                escaped = false;
                continue;
            }
            if !in_string && !in_char && ch == '/' && chars.peek() == Some(&'/') {
                break;
            }
            match ch {
                '\\' => {
                    if in_string || in_char {
                        escaped = true;
                    }
                }
                '"' => {
                    if !in_char {
                        in_string = !in_string;
                    }
                }
                '\'' if !in_string && !in_char && starts_label(chars.clone()) => {
                    skip_label(&mut chars);
                }
                '\'' => {
                    if !in_string {
                        in_char = !in_char;
                    }
                }
                '{' if !in_string && !in_char => {
                    depth += 1;
                }
                '}' if !in_string && !in_char => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        // Track whether the next non-empty line can be a hanging contract clause
        // between a function/loop header (or prior contract clause) and `{`.
        if in_string || in_char || block_comment || depth > old_depth {
            expect_contract_clause = false;
        } else {
            expect_contract_clause =
                is_contract_clause || header_allows_contract_clause(&formatted);
        }
    }
    // Trim final newline for join logic of caller (caller adds one).
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

fn starts_contract_clause(line: &str) -> bool {
    ["requires ", "ensures ", "invariant ", "decreases "]
        .iter()
        .any(|kw| line.starts_with(kw))
}

fn header_allows_contract_clause(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or(line).trim_end();
    if code.ends_with('{') || code.ends_with(';') || code.ends_with('}') {
        return false;
    }
    let trimmed = code.trim_start();
    trimmed.starts_with("func ")
        || trimmed.starts_with("public func ")
        || trimmed.starts_with("private func ")
        || trimmed.starts_with("async func ")
        || trimmed.starts_with("public async func ")
        || trimmed.starts_with("private async func ")
        || trimmed.starts_with("while ")
        || trimmed.starts_with("for ")
        || (trimmed.starts_with('\'') && (trimmed.contains(" while ") || trimmed.contains(" for ")))
}

/// Normalize spacing around `:` (type annotations, struct literal keys, variant
/// payloads, generic constraints): no space before, exactly one space after.
/// Skips string/char literals, line comments and `/* */` block comments.
/// `block_comment` carries across lines so `:` inside a multiline block comment
/// is preserved verbatim.
fn format_colons(line: &str, block_comment: &mut bool) -> String {
    let mut out = String::with_capacity(line.len() + 4);
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut in_block = *block_comment;
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_block {
            out.push(ch);
            if ch == '*' && chars.peek() == Some(&'/') {
                out.push('/');
                chars.next();
                in_block = false;
            }
            continue;
        }
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if in_string || in_char {
            match ch {
                '\\' => {
                    out.push(ch);
                    escaped = true;
                }
                '"' if !in_char => {
                    in_string = !in_string;
                    out.push(ch);
                }
                '\'' if !in_string => {
                    in_char = !in_char;
                    out.push(ch);
                }
                _ => out.push(ch),
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push(ch);
            }
            '\'' if starts_label(chars.clone()) => {
                out.push(ch);
                while let Some(&next) = chars.peek() {
                    if !(next.is_ascii_alphanumeric() || next == '_') {
                        break;
                    }
                    out.push(next);
                    chars.next();
                }
            }
            '\'' => {
                in_char = true;
                out.push(ch);
            }
            '/' if chars.peek() == Some(&'/') => {
                out.push_str("//");
                chars.next();
                out.extend(chars);
                break;
            }
            '/' if chars.peek() == Some(&'*') => {
                out.push_str("/*");
                chars.next();
                in_block = true;
            }
            ':' => {
                trim_trailing_horizontal_ws(&mut out);
                out.push(':');
                while matches!(chars.peek(), Some(' ') | Some('\t')) {
                    chars.next();
                }
                let needs_space = !matches!(
                    chars.peek(),
                    None | Some(&')')
                        | Some(&']')
                        | Some(&'}')
                        | Some(&',')
                        | Some(&';')
                        | Some(&':')
                );
                if needs_space {
                    out.push(' ');
                }
            }
            _ => out.push(ch),
        }
    }

    *block_comment = in_block;
    out
}

/// After a `'`: a loop label (`'outer`) rather than a char literal, by the
/// lexer's rule: an identifier start not followed by the closing `'`.
fn starts_label(mut rest: impl Iterator<Item = char>) -> bool {
    match (rest.next(), rest.next()) {
        (Some(first), second) => {
            (first.is_ascii_alphabetic() || first == '_') && second != Some('\'')
        }
        (None, _) => false,
    }
}

fn skip_label(chars: &mut std::iter::Peekable<impl Iterator<Item = char>>) {
    while chars
        .peek()
        .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_')
    {
        chars.next();
    }
}

fn trim_trailing_horizontal_ws(out: &mut String) {
    let bytes = out.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    out.truncate(end);
}

/// Whitespace exactly as the lexer defines it. `str::trim` and
/// `char::is_whitespace` follow Unicode (form feed, NBSP, …), which would let
/// the formatter delete characters the lexer rejects and lose idempotence.
fn is_arandu_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn normalize_whitespace(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + 1);
    let mut blank_run = 0u32;
    for line in source.lines() {
        let trimmed = line.trim_end_matches(is_arandu_ws);
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    if out.is_empty() {
        out.push('\n');
    }
    if out.starts_with('\n') && out.len() > 1 {
        let non_nl = out
            .find(|c| c != '\n')
            .unwrap_or_else(|| out.len().saturating_sub(1));
        out.drain(..non_nl);
    }
    out
}

/// Quick-fix style actions from diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeAction {
    pub title: &'static str,
    pub edits: Vec<TextEdit>,
}

/// Constructs a structured single-character insertion code action at `offset`.
#[must_use]
pub fn actions_for_missing_char(insert_at: u32, ch: char) -> Option<CodeAction> {
    let (title, new_text) = match ch {
        ';' => ("Insert `;`", ";"),
        '{' => ("Insert `{`", " {"),
        '}' => ("Insert `}`", "}"),
        ')' => ("Insert `)`", ")"),
        ']' => ("Insert `]`", "]"),
        _ => return None,
    };
    Some(CodeAction {
        title,
        edits: vec![TextEdit {
            start: insert_at,
            end: insert_at,
            new_text: new_text.into(),
        }],
    })
}

/// Collect applicable quick-fixes for a single diagnostic.
///
/// Prefer [`actions_for_missing_char`] or structured replacements from compiler diagnostics
/// when AST/CST error details are available.
#[must_use]
pub fn actions_for_diagnostic(start: u32, end: u32, message: &str) -> Vec<CodeAction> {
    let mut out = Vec::new();
    let msg = message.to_ascii_lowercase();
    let insert_at = start.min(end);

    if msg.contains("semicolon") || msg.contains("statement terminator") || msg.contains("semi") {
        if let Some(act) = actions_for_missing_char(insert_at, ';') {
            out.push(act);
        }
    }
    if msg.contains("expected '{'")
        || msg.contains("expected lbrace")
        || msg.contains("expected \"{\"")
    {
        if let Some(act) = actions_for_missing_char(insert_at, '{') {
            out.push(act);
        }
    }
    if msg.contains("expected '}'")
        || msg.contains("expected rbrace")
        || msg.contains("expected \"}\"")
    {
        if let Some(act) = actions_for_missing_char(insert_at, '}') {
            out.push(act);
        }
    }
    if msg.contains("expected ')'") || msg.contains("expected rparen") {
        if let Some(act) = actions_for_missing_char(insert_at, ')') {
            out.push(act);
        }
    }
    out
}

#[deprecated(since = "0.1.0", note = "use actions_for_diagnostic instead")]
#[must_use]
pub fn actions_for_expected_semicolon(start: u32, end: u32, message: &str) -> Option<CodeAction> {
    actions_for_diagnostic(start, end, message)
        .into_iter()
        .find(|a| a.title.contains(';'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_the_lexer_rejects_are_kept_so_formatting_is_idempotent() {
        // fuzz_fmt minimized input: Unicode-aware trim deleted the form feed on
        // the first pass, so the second pass formatted different text.
        for source in [
            "func m(){\x0c\nn}",
            "func m(){\x0b\nn}",
            "func m(){\u{a0}\nn}",
        ] {
            let once = format_source(source);
            assert_eq!(format_source(&once), once, "{source:?}");
            let control = source
                .chars()
                .find(|c| !c.is_ascii_graphic() && !is_arandu_ws(*c));
            assert!(
                control.is_some_and(|c| once.contains(c)),
                "{source:?} -> {once:?}"
            );
        }
    }

    #[test]
    fn array_repetition_preserves_semicolons_and_formats_idempotently() {
        let source = "func flags<comptime N:uint>():[N]bool{return [false;N]}\nfunc main():void{let table=comptime [false;256];let other=[0;comptime(2+2)]}\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
        let parsed = arandu_parser::parse(&formatted).expect("formatted source");
        assert_eq!(
            parsed
                .pool
                .exprs
                .iter()
                .filter(|kind| matches!(kind, arandu_parser::ExprKind::ArrayRepeat { .. }))
                .count(),
            3
        );
    }

    #[test]
    fn typed_holes_keep_their_reason_and_format_idempotently() {
        let source = "func area(w:int):int{let unknown=todo\nreturn todo(\"multiply ✓\")+todo()}\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
        for hole in ["unknown", "todo(\"multiply ✓\")", "todo()"] {
            assert!(formatted.contains(hole), "{hole} in {formatted}");
        }
    }

    #[test]
    fn computed_generic_arguments_format_without_changing_the_ast() {
        let source = "func count<comptime N:uint>():uint{return N}\nfunc main():uint{return count<comptime(20+22)>()}\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
        assert!(format_edits(&formatted).is_empty());
        assert!(
            formatted.contains("count<comptime(20+22)>()"),
            "{formatted}"
        );
    }

    #[test]
    fn comptime_value_parameters_and_dependent_arrays_format_idempotently() {
        for marker in ["const", "comptime"] {
            let source = format!(
                "func total<{marker} N: uint>(values: [N]int): int {{\nreturn (N as int) + values[0]\n}}\nfunc main(): int {{ return total<3>([39, 0, 0]) }}\n"
            );
            let formatted = format_source(&source);
            assert!(parses_clean(&formatted), "{formatted}");
            assert!(
                formatted.contains(&format!("{marker} N: uint")),
                "{formatted}"
            );
            assert!(formatted.contains("[N]int"), "{formatted}");
            assert!(formatted.contains("    return (N as int)"), "{formatted}");
            assert_eq!(format_source(&formatted), formatted);
            assert!(format_edits(&formatted).is_empty());
        }
    }

    #[test]
    fn comptime_blocks_and_expressions_format_idempotently_without_changing_scope() {
        let source = "func main(): int {\nlet x = comptime {\nlet y = 20\nreturn y + 22\n}\nreturn comptime (x + 1)\n}\nfunc other(): int { return comptime 42 }\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert!(formatted.contains("        return y + 22"), "{formatted}");
        assert!(formatted.contains("comptime (x + 1)"), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
        assert!(format_edits(&formatted).is_empty());
    }

    #[test]
    fn static_if_formats_both_branches_idempotently() {
        let source = "func main():int{\ncomptime if true&&false{\nreturn absent\n}else comptime if true{\nreturn 42\n}else{\nreturn missing\n}\n}\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert!(formatted.contains("    comptime if true"), "{formatted}");
        assert!(formatted.contains("        return absent"), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
        assert!(format_edits(&formatted).is_empty());
    }

    #[test]
    fn oversized_sources_are_not_parsed_or_rewritten() {
        let source = " ".repeat(MAX_FORMAT_SOURCE_BYTES + 1);
        assert_eq!(format_source(&source), source);
        assert!(format_edits(&source).is_empty());
        assert!(format_edits_in_range(&source, 0, 1).is_empty());
    }

    #[test]
    fn labeled_loops_keep_their_block_depth() {
        let source = "func main(): int {\n'outer: while true {\nlet c = 'x'\nif c == 'y' {\ncontinue 'outer\n}\nbreak 'outer\n}\nreturn 0\n}\n";
        let out = format_source(source);
        assert_eq!(
            out,
            "func main(): int {\n    'outer: while true {\n        let c = 'x'\n        if c == 'y' {\n            continue 'outer\n        }\n        break 'outer\n    }\n    return 0\n}\n"
        );
        assert_eq!(format_source(&out), out);
    }

    #[test]
    fn pretty_indents_func_body() {
        let src = "func main(): int {\nreturn 1\n}\n";
        let out = format_source(src);
        assert!(
            out.contains("    return 1"),
            "expected indented return, got:\n{out}"
        );
        assert!(parses_clean(&out), "formatted must parse");
    }

    #[test]
    fn blank_line_between_items() {
        let src = "func a(): int { return 1 }\nfunc b(): int { return 2 }\n";
        let out = format_source(src);
        assert!(out.contains("func a") && out.contains("func b"));
        // At least one blank line between the two items.
        let a = out.find("func a").unwrap();
        let b = out.find("func b").unwrap();
        assert!(b > a);
        assert!(
            out[a..b].contains("\n\n"),
            "expected blank line between funcs:\n{out}"
        );
    }

    #[test]
    fn excess_blank_lines_between_items_collapse_to_one_idempotently() {
        let src = "func a(): int {\nreturn 1\n}\n\n\n\n\nfunc b(): int {\nreturn 2\n}\n";
        let out = format_source(src);
        let once = format_source(&out);
        assert_eq!(out, once, "formatting must be idempotent:\n{out}");
        let lines: Vec<&str> = out.split('\n').collect();
        let brace_i = lines.iter().position(|l| l.ends_with('}')).unwrap();
        let func_b_i = lines.iter().position(|l| l.starts_with("func b")).unwrap();
        assert_eq!(
            func_b_i - brace_i,
            2,
            "exactly one blank line must separate items:\n{out}"
        );
    }

    #[test]
    fn format_edits_empty_when_stable() {
        let src = "func main(): int {\n    return 1\n}\n";
        assert!(format_edits(src).is_empty());
    }

    #[test]
    fn formatting_is_idempotent_with_unicode_crlf_and_braces_in_strings() {
        let src = "func main(): str {\r\nlet greeting = \"olá 😀 {literal}\"   \r\nreturn greeting\r\n}\r\n";
        let once = format_source(src);
        let twice = format_source(&once);

        assert_eq!(once, twice);
        assert!(once.contains("olá 😀 {literal}"));
        assert!(!once.contains('\r'));
        assert!(parses_clean(&once));
    }

    #[test]
    fn fallback_formatting_is_idempotent_for_invalid_input() {
        let src = "func broken( {\r\n  let x = \"😀\"   \r\n\r\n\r\n";
        let once = format_source(src);
        assert_eq!(once, format_source(&once));
        assert!(!once.contains('\r'));
    }

    #[test]
    fn formatting_returns_line_local_edits_instead_of_full_document_replace() {
        let src = "func main(): int {\nreturn 1   \n}\n";
        let edits = format_edits(src);
        assert_eq!(edits.len(), 1);
        let return_start = u32::try_from(src.find("return").unwrap()).unwrap();
        assert!(edits[0].start <= return_start);
        assert!(edits[0].start > 0, "must preserve the unchanged header");
        assert!(edits[0].end < u32::try_from(src.len()).unwrap());
        assert_eq!(apply_edits(src, &edits), format_source(src));
    }

    #[test]
    fn formatting_edits_are_utf8_safe_and_idempotent_after_application() {
        let src = "func main(): str {\nlet greeting = \"olá 😀\"\nreturn greeting\n}\n";
        let edits = format_edits(src);
        assert!(edits.len() >= 2, "distant indentation should remain local");
        for edit in &edits {
            assert!(src.is_char_boundary(edit.start as usize));
            assert!(src.is_char_boundary(edit.end as usize));
        }
        let applied = apply_edits(src, &edits);
        assert_eq!(applied, format_source(src));
        assert!(format_edits(&applied).is_empty());
    }

    #[test]
    fn explicit_item_semicolon_is_kept_on_the_item_line() {
        // Fuzz finding (fuzz_fmt): `import a;` became `import a\n;\n`.
        for (src, expected) in [
            ("from;", "from;\n"),
            (
                "import std.io as io;\nfunc main(): int { return 0 }\n",
                "import std.io as io;\n\nfunc main(): int { return 0 }\n",
            ),
        ] {
            let formatted = format_source(src);
            assert_eq!(formatted, expected);
            assert_eq!(format_source(&formatted), formatted);
        }
    }

    #[test]
    fn format_edits_in_range_preserves_line_breaks_between_items() {
        // Fuzz finding (fuzz_fmt): range formatting a later item removed the
        // newline separating it from the previous one, which drops the
        // automatic semicolon inserted after `}`.
        let src = "struct P { x: int, y: int }\nfunc main(): int { let p = P { x: 1, y: 2 }\n return p.x }\n";
        let edits = format_edits_in_range(src, 0, src.len() as u32);
        let mut applied = src.to_string();
        for edit in edits.iter().rev() {
            applied.replace_range(edit.start as usize..edit.end as usize, &edit.new_text);
        }
        assert!(
            applied.starts_with("struct P { x: int, y: int }\nfunc main"),
            "{edits:?}\n{applied}"
        );
        assert!(parses_clean(&applied), "{applied}");
    }

    #[test]
    fn format_edits_in_range_never_escapes_the_covered_items() {
        let src = concat!(
            "struct Pair {\n",
            "left:int\n",
            "right:int\n",
            "}\n",
            "func main(): int {\n",
            "return 1   \n",
            "}\n",
        );
        let struct_end = src.find("func main").unwrap() as u32;
        let edits = format_edits_in_range(src, 0, struct_end - 1);
        assert!(!edits.is_empty(), "the struct must be reformatted");
        for edit in &edits {
            assert!(
                edit.end <= struct_end,
                "edit crossed the covered item boundary: {edit:?}"
            );
        }
        let mut applied = src.to_string();
        for edit in edits.iter().rev() {
            applied.replace_range(edit.start as usize..edit.end as usize, &edit.new_text);
        }
        assert!(
            applied.contains("func main(): int {\nreturn 1   \n}"),
            "range formatting must not touch the untouched item:\n{applied}"
        );
        assert!(
            applied.contains("struct Pair {\n    left: int\n    right: int\n}"),
            "struct must be reindented:\n{applied}"
        );
    }

    #[test]
    fn formatting_preserves_annotation_spelling() {
        let canonical = "@NoFallback\nfunc main() {}\n";
        let legacy = "@no_fallback\nfunc main() {}\n";
        assert!(format_source(canonical).contains("@NoFallback"));
        assert!(format_source(legacy).contains("@no_fallback"));
    }

    #[test]
    fn layout_expression_formatting_preserves_types_and_attributes() {
        let source = "@test\nfunc size():usize{\nlet n=comptime (@sizeOf([3]u16))\nlet a=@alignOf([3]u16)\n}\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert!(formatted.contains("@sizeOf([3]u16)"), "{formatted}");
        assert!(formatted.contains("@alignOf([3]u16)"), "{formatted}");
        assert!(formatted.starts_with("@test\n"), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
    }

    #[test]
    fn static_and_runtime_loops_format_without_changing_phase_or_scope() {
        let source = "func main():int{\nlet mut sum=0\ncomptime for i in 0..4{\nif i==1{continue}\nsum+=i\n}\nfor j in 0..2{\nsum+=j\n}\nreturn sum\n}\n";
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        assert!(
            formatted.contains("    comptime for i in 0..4"),
            "{formatted}"
        );
        assert!(formatted.contains("    for j in 0..2"), "{formatted}");
        assert_eq!(format_source(&formatted), formatted);
    }

    #[test]
    fn top_level_documentation_and_comment_trivia_survive_formatting() {
        let source = concat!(
            "//! Module documentation: keep the overview.\n",
            "module example\n\n",
            "// Import explanation.\n",
            "import std.core.ascii as ascii\n\n",
            "/// Set documentation.\n",
            "struct Set {\n    word: u64\n}\n\n",
            "/* Between declarations: keep { these } braces. */\n",
            "/// Function documentation.\n",
            "func main(): int {\n    return 0\n}\n",
            "// End of file explanation.\n",
        );
        let formatted = format_source(source);
        assert!(parses_clean(&formatted), "{formatted}");
        for comment in [
            "//! Module documentation: keep the overview.",
            "// Import explanation.",
            "/// Set documentation.",
            "/* Between declarations: keep { these } braces. */",
            "/// Function documentation.",
            "// End of file explanation.",
        ] {
            assert_eq!(formatted.matches(comment).count(), 1, "{formatted}");
        }
        assert!(formatted.contains("/// Set documentation.\nstruct Set"));
        assert!(formatted.contains("/// Function documentation.\nfunc main"));
        assert_eq!(format_source(&formatted), formatted);
    }

    #[test]
    fn colon_spacing_is_normalized_outside_literals_and_comments() {
        let src = concat!(
            "struct Pair{\n",
            "left    :int\n",
            "right:    int\n",
            "}\n",
            "func main(): str {\n",
            "/* keep  q:w\n",
            "   r:t */\n",
            "let s = \"a:b\"\n",
            "let c = ':'\n",
            "let t = \"c:\" // x:y\n",
            "return s\n",
            "}\n",
        );
        let out = format_source(src);
        assert!(parses_clean(&out), "formatted must parse:\n{out}");
        assert!(
            out.contains("struct Pair{\n    left: int\n    right: int\n}"),
            "{out}"
        );
        assert!(out.contains("func main(): str {"), "{out}");
        assert!(
            out.contains("let s = \"a:b\""),
            "colon in string must be kept:\n{out}"
        );
        assert!(
            out.contains("let c = ':'"),
            "colon in char must be kept:\n{out}"
        );
        assert!(
            out.contains("let t = \"c:\" // x:y"),
            "comment must be kept:\n{out}"
        );
        assert!(
            out.contains("keep  q:w"),
            "block comment must be kept:\n{out}"
        );
        assert!(
            out.contains("   r:t */"),
            "block comment must be kept:\n{out}"
        );
        let once = format_source(src);
        assert_eq!(once, format_source(&once), "must be idempotent");
    }

    #[test]
    fn colon_spacing_keeps_tight_colon_after_closers() {
        let out = format_source("func f() : int{\nreturn 1\n}\n");
        assert!(out.contains("func f(): int{"), "{out}");
    }

    #[test]
    fn contracts_type_ranges_and_ghost_format_idempotently() {
        let src = "\
type Percent = u8 in 0..=100

func clamp(x: int): int
requires x >= 0
ensures result <= 100
{
    ghost let snapshot = x
    ghost {
        let _ = snapshot
    }
    let mut i = x
    while i > 100
invariant i >= 0
decreases i
    {
        i = i - 1
    }
    for j in 0..10
invariant j >= 0
    {
        let _ = j
    }
    return i
}
";
        let once = format_source(src);
        assert!(parses_clean(&once), "formatted source must parse:\n{once}");
        assert!(
            once.contains("type Percent = u8 in 0..=100\n"),
            "type range must be preserved:\n{once}"
        );
        assert!(
            once.contains("\n    requires x >= 0\n    ensures result <= 100\n{"),
            "function contracts must have +1 hanging indent:\n{once}"
        );
        assert!(
            once.contains(
                "    while i > 100\n        invariant i >= 0\n        decreases i\n    {"
            ),
            "while contracts must have +1 hanging indent:\n{once}"
        );
        assert!(
            once.contains("    for j in 0..10\n        invariant j >= 0\n    {"),
            "for contracts must have +1 hanging indent:\n{once}"
        );
        assert!(
            once.contains(
                "    ghost let snapshot = x\n    ghost {\n        let _ = snapshot\n    }"
            ),
            "ghost syntax must format cleanly:\n{once}"
        );
        assert_eq!(once, format_source(&once), "formatting must be idempotent");
    }

    #[test]
    fn formatting_preserves_raw_and_multiline_string_items_verbatim() {
        for source in [
            "func raw(): str {\nlet value = r\"a:  b\"\nreturn value\n}\n",
            "func multi(): str {\nlet value = \"\"\"\n  first\n    second:  value\n\"\"\"\nreturn value\n}\n",
            "func broken(){ let value = r\"a:  b\" let tail = }\n",
        ] {
            assert_eq!(format_source(source), source);
            assert!(format_edits_in_range(source, 0, source.len() as u32).is_empty());
        }
    }

    fn apply_edits(source: &str, edits: &[TextEdit]) -> String {
        let mut out = source.to_string();
        for edit in edits.iter().rev() {
            out.replace_range(edit.start as usize..edit.end as usize, &edit.new_text);
        }
        out
    }

    #[test]
    fn multiple_actions() {
        let a = actions_for_diagnostic(0, 0, "expected '}'");
        assert!(a.iter().any(|x| x.title.contains('}')));
    }

    #[test]
    #[allow(deprecated)]
    fn semicolon_action() {
        let a = actions_for_expected_semicolon(10, 11, "expected SEMICOLON").unwrap();
        assert_eq!(a.edits[0].new_text, ";");
    }

    #[test]
    fn onda_b_type_forms_round_trip_cleanly() {
        let src = concat!(
            "func keep(f: func(int) -> int, g: own (int) -> int + Send, h: own once (int) -> int + Send): func(int) -> int {\n",
            "    return f\n",
            "}\n",
            "func nullableTypes(a: []int?, b: [4]int?, c: ref int?, d: ([]int)?, e: (ref int)?, p: ptr[u8]?): void {\n",
            "    let _ = a\n",
            "}\n",
        );
        let out = format_source(src);
        assert!(parses_clean(&out), "{out}");
        assert_eq!(format_source(&out), out);
        assert!(out.contains("func(int) -> int"));
        assert!(out.contains("own once (int) -> int + Send"));
        assert!(out.contains("([]int)?"));
        assert!(out.contains("(ref int)?"));
    }
}
