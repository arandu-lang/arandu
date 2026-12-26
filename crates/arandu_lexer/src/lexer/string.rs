use super::{Lexer, Mark};
use crate::ident::is_bidi_control;
use crate::ident::is_ident_start;
use crate::{LexError, LexErrorCode, Span, TokenKind};

#[derive(Clone, Copy)]
enum StringTerminator {
    Quote,
    TripleQuote,
}

impl<'a> Lexer<'a> {
    pub(super) fn lex_raw_string(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump_ascii(2);
        while !self.is_at_end() && self.peek() != Some('"') {
            if let Some(ch) = self.peek()
                && is_bidi_control(ch)
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::BidiTrojanSource,
                    "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                ));
            }
            self.bump();
        }
        if self.is_at_end() {
            return Err(self.error_from(
                start,
                LexErrorCode::UnterminatedRawString,
                "unterminated raw string literal",
            ));
        }
        self.bump();
        self.push_token(TokenKind::RawString, self.span_from(start), false);
        Ok(())
    }

    pub(super) fn lex_raw_multiline_string(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump_ascii(4);
        while !self.is_at_end() && !self.starts_with("\"\"\"") {
            if let Some(ch) = self.peek()
                && is_bidi_control(ch)
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::BidiTrojanSource,
                    "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                ));
            }
            self.bump();
        }
        if self.is_at_end() {
            return Err(self.error_from(
                start,
                LexErrorCode::UnterminatedRawString,
                "unterminated raw multiline string literal",
            ));
        }
        self.bump_ascii(3);
        self.push_token(TokenKind::RawString, self.span_from(start), false);
        Ok(())
    }

    pub(super) fn lex_string(&mut self, interpolation_mode: bool) -> Result<(), LexError> {
        let start = self.mark();
        self.bump();
        self.push_token(TokenKind::StringStart, self.span_from(start), false);
        self.lex_string_body(
            StringTerminator::Quote,
            interpolation_mode,
            LexErrorCode::UnterminatedString,
        )?;
        let end = self.mark();
        self.bump();
        self.push_token(TokenKind::StringEnd, self.span_from(end), false);
        Ok(())
    }

    pub(super) fn lex_multiline_string(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump_ascii(3);
        self.push_token(
            TokenKind::MultilineStringStart,
            self.span_from(start),
            false,
        );
        self.lex_string_body(
            StringTerminator::TripleQuote,
            true,
            LexErrorCode::UnterminatedMultilineString,
        )?;
        let end = self.mark();
        self.bump_ascii(3);
        self.push_token(TokenKind::MultilineStringEnd, self.span_from(end), false);
        Ok(())
    }

    fn lex_string_body(
        &mut self,
        terminator: StringTerminator,
        allow_newline: bool,
        unterminated_code: LexErrorCode,
    ) -> Result<(), LexError> {
        let mut text_start = self.mark();
        while !self.is_at_end() && !self.at_string_terminator(terminator) {
            if !allow_newline && matches!(self.peek(), Some('\n' | '\r')) {
                return Err(self.error_from(
                    text_start,
                    unterminated_code,
                    "unterminated string literal",
                ));
            }
            if let Some(ch) = self.peek()
                && is_bidi_control(ch)
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::BidiTrojanSource,
                    "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                ));
            }
            if self.starts_with("${") {
                self.flush_text(text_start, self.pos);
                let start = self.mark();
                self.bump_ascii(2);
                self.push_token(TokenKind::InterpStart, self.span_from(start), false);
                self.lex_interpolation()?;
                text_start = self.mark();
                continue;
            }
            if self.peek() == Some('$')
                && self.source[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(is_ident_start)
            {
                self.flush_text(text_start, self.pos);
                // Emit a synthetic InterpStart at the `$` position.
                let dollar_start = self.mark();
                self.bump_ascii(1); // consume `$`
                let interp_start_span = self.span_from(dollar_start);
                self.push_token(TokenKind::InterpStart, interp_start_span, false);
                // Lex the identifier that follows.
                self.lex_ident_or_keyword();
                // Emit a synthetic InterpEnd immediately after.
                let end_span = self.span_from(self.mark());
                self.push_token(TokenKind::InterpEnd, end_span, false);
                text_start = self.mark();
                continue;
            }
            if self.peek() == Some('\\') {
                self.flush_text(text_start, self.pos);
                self.lex_escape()?;
                text_start = self.mark();
                continue;
            }
            self.bump();
        }
        if self.is_at_end() {
            return Err(self.error_from(
                text_start,
                unterminated_code,
                "unterminated string literal",
            ));
        }
        self.flush_text(text_start, self.pos);
        Ok(())
    }

    fn at_string_terminator(&self, terminator: StringTerminator) -> bool {
        match terminator {
            StringTerminator::Quote => self.peek() == Some('"'),
            StringTerminator::TripleQuote => self.starts_with("\"\"\""),
        }
    }

    fn lex_interpolation(&mut self) -> Result<(), LexError> {
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;
        while !self.is_at_end() {
            if self.peek() == Some('}') {
                if brace_depth == 0 {
                    break;
                }
                brace_depth -= 1;
                self.lex_operator_or_punctuation()?;
                continue;
            }
            if brace_depth == 0
                && paren_depth == 0
                && bracket_depth == 0
                && self.peek() == Some(':')
                && !self.starts_with("::")
            {
                let colon_start = self.mark();
                self.bump_ascii(1);
                self.push_token(TokenKind::Colon, self.span_from(colon_start), false);
                let spec_start = self.mark();
                while !self.is_at_end() && self.peek() != Some('}') {
                    self.bump();
                }
                if self.pos > spec_start.pos {
                    self.push_token(TokenKind::StringText, self.span_from(spec_start), false);
                }
                break;
            }
            let prev_pos = self.pos;
            self.skip_whitespace(brace_depth == 0);
            if self.pos > prev_pos {
                continue;
            }
            if self.starts_with("//") {
                self.skip_line_comment()?;
            } else if self.starts_with("/*") {
                self.skip_block_comment()?;
            } else if self.peek() == Some('"') && !self.starts_with("\"\"\"") {
                self.lex_string(true)?;
            } else {
                match self.peek() {
                    Some('{') => brace_depth += 1,
                    Some('(') => paren_depth += 1,
                    Some(')') => paren_depth = paren_depth.saturating_sub(1),
                    Some('[') => bracket_depth += 1,
                    Some(']') => bracket_depth = bracket_depth.saturating_sub(1),
                    _ => {}
                }
                self.lex_next_token()?;
            }
        }
        if self.is_at_end() {
            return Err(LexError::new(
                LexErrorCode::UnclosedInterpolation,
                "expected `}` to close string interpolation",
                self.current_span(),
            ));
        }
        let end = self.mark();
        self.bump();
        self.push_token(TokenKind::InterpEnd, self.span_from(end), false);
        Ok(())
    }

    fn lex_escape(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.consume_escape_sequence(start)?;
        self.push_token(TokenKind::StringEscape, self.span_from(start), false);
        Ok(())
    }

    fn consume_escape_sequence(&mut self, start: Mark) -> Result<(), LexError> {
        self.bump();
        match self.peek() {
            Some('n' | 't' | 'r' | '0' | '\\' | '"' | '\'' | '$') => {
                self.bump();
            }
            Some('u') => {
                self.bump();
                if self.peek() != Some('{') {
                    return Err(self.error_from(
                        start,
                        LexErrorCode::InvalidUnicodeEscape,
                        "invalid unicode escape",
                    ));
                }
                self.bump();
                let mut digits = 0;
                while self.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
                    digits += 1;
                    self.bump();
                }
                if digits == 0 || self.peek() != Some('}') {
                    return Err(self.error_from(
                        start,
                        LexErrorCode::InvalidUnicodeEscape,
                        "invalid unicode escape",
                    ));
                }
                self.bump(); // }
                let code_str = self.slice_from(start.pos);
                let hex = &code_str[3..code_str.len() - 1];
                let value = u32::from_str_radix(hex, 16).unwrap_or(u32::MAX);
                if char::from_u32(value).is_none() {
                    return Err(self.error_from(
                        start,
                        LexErrorCode::InvalidUnicodeEscape,
                        "unicode escape must be a valid Unicode scalar value",
                    ));
                }
            }
            _ => {
                return Err(self.error_from(
                    start,
                    LexErrorCode::InvalidEscape,
                    "invalid escape sequence",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn lex_char(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump();
        if self.peek() == Some('\'') {
            return Err(self.error_from(start, LexErrorCode::EmptyChar, "empty char literal"));
        }
        if let Some(ch) = self.peek()
            && (ch.is_ascii_alphabetic() || ch == '_')
        {
            let next_pos = self.pos + ch.len_utf8();
            let is_char_lit = self.source.as_bytes().get(next_pos) == Some(&b'\'');
            if !is_char_lit {
                // It is a labeled loop token: `'ident`
                self.bump();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        self.bump();
                    } else {
                        break;
                    }
                }
                self.push_token(TokenKind::Label, self.span_from(start), false);
                return Ok(());
            }
        }
        let mut count = 0;
        if self.peek() == Some('\\') {
            let escape_start = self.mark();
            self.consume_escape_sequence(escape_start)?;
            count = 1;
        } else {
            while !self.is_at_end() && self.peek() != Some('\'') {
                if matches!(self.peek(), Some('\n' | '\r')) {
                    return Err(self.error_from(
                        start,
                        LexErrorCode::UnterminatedChar,
                        "unterminated char literal",
                    ));
                }
                if self.peek() == Some('\t') {
                    return Err(self.error_from(
                        self.mark(),
                        LexErrorCode::InvalidChar,
                        "unescaped tab in char literal; use '\\t'",
                    ));
                }
                if let Some(ch) = self.peek()
                    && is_bidi_control(ch)
                {
                    let err_start = self.mark();
                    self.bump();
                    return Err(self.error_from(
                        err_start,
                        LexErrorCode::BidiTrojanSource,
                        "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                    ));
                }
                count += 1;
                self.bump();
            }
        }
        if self.is_at_end() || self.peek() != Some('\'') {
            return Err(self.error_from(
                start,
                LexErrorCode::UnterminatedChar,
                "unterminated char literal",
            ));
        }
        if count > 1 {
            return Err(self.error_from(
                start,
                LexErrorCode::CharTooLong,
                "char literal contains more than one codepoint",
            ));
        }
        self.bump();
        self.push_token(TokenKind::Char, self.span_from(start), false);
        Ok(())
    }

    pub(super) fn lex_byte_char(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump(); // 'b'
        self.bump(); // '\''
        if self.peek() == Some('\'') {
            return Err(self.error_from(start, LexErrorCode::EmptyChar, "empty byte literal"));
        }
        let mut count = 0;
        if self.peek() == Some('\\') {
            let escape_start = self.mark();
            self.consume_byte_escape_sequence(escape_start)?;
            count = 1;
        } else {
            while !self.is_at_end() && self.peek() != Some('\'') {
                if matches!(self.peek(), Some('\n' | '\r')) {
                    return Err(self.error_from(
                        start,
                        LexErrorCode::UnterminatedChar,
                        "unterminated byte literal",
                    ));
                }
                if self.peek() == Some('\t') {
                    return Err(self.error_from(
                        self.mark(),
                        LexErrorCode::InvalidChar,
                        "unescaped tab in byte literal; use '\\t'",
                    ));
                }
                if let Some(ch) = self.peek()
                    && is_bidi_control(ch)
                {
                    let err_start = self.mark();
                    self.bump();
                    return Err(self.error_from(
                        err_start,
                        LexErrorCode::BidiTrojanSource,
                        "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                    ));
                }
                if let Some(ch) = self.peek()
                    && !ch.is_ascii()
                {
                    let err_start = self.mark();
                    self.bump();
                    return Err(self.error_from(
                        err_start,
                        LexErrorCode::InvalidChar,
                        "byte literal must be ASCII",
                    ));
                }
                count += 1;
                self.bump();
            }
        }
        if self.is_at_end() || self.peek() != Some('\'') {
            return Err(self.error_from(
                start,
                LexErrorCode::UnterminatedChar,
                "unterminated byte literal",
            ));
        }
        if count > 1 {
            return Err(self.error_from(
                start,
                LexErrorCode::CharTooLong,
                "byte literal contains more than one byte",
            ));
        }
        self.bump();
        self.push_token(TokenKind::ByteChar, self.span_from(start), false);
        Ok(())
    }

    pub(super) fn lex_byte_string(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump(); // 'b'
        self.bump(); // '"'
        while !self.is_at_end() && self.peek() != Some('"') {
            if matches!(self.peek(), Some('\n' | '\r')) {
                return Err(self.error_from(
                    start,
                    LexErrorCode::UnterminatedString,
                    "unterminated byte string literal",
                ));
            }
            if let Some(ch) = self.peek()
                && is_bidi_control(ch)
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::BidiTrojanSource,
                    "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                ));
            }
            if self.peek() == Some('\\') {
                let escape_start = self.mark();
                self.consume_byte_escape_sequence(escape_start)?;
                continue;
            }
            if let Some(ch) = self.peek()
                && !ch.is_ascii()
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::InvalidChar,
                    "byte string literal must be ASCII",
                ));
            }
            self.bump();
        }
        if self.is_at_end() || self.peek() != Some('"') {
            return Err(self.error_from(
                start,
                LexErrorCode::UnterminatedString,
                "unterminated byte string literal",
            ));
        }
        self.bump();
        self.push_token(TokenKind::ByteString, self.span_from(start), false);
        Ok(())
    }

    pub(super) fn lex_c_string(&mut self) -> Result<(), LexError> {
        let start = self.mark();
        self.bump(); // 'c'
        self.bump(); // '"'
        while !self.is_at_end() && self.peek() != Some('"') {
            if matches!(self.peek(), Some('\n' | '\r')) {
                return Err(self.error_from(
                    start,
                    LexErrorCode::UnterminatedString,
                    "unterminated C string literal",
                ));
            }
            if let Some(ch) = self.peek()
                && is_bidi_control(ch)
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::BidiTrojanSource,
                    "unescaped bidirectional Unicode control character (Trojan Source, CWE-1307)",
                ));
            }
            if self.peek() == Some('\\') {
                let escape_start = self.mark();
                self.consume_byte_escape_sequence(escape_start)?;
                continue;
            }
            if let Some(ch) = self.peek()
                && !ch.is_ascii()
            {
                let err_start = self.mark();
                self.bump();
                return Err(self.error_from(
                    err_start,
                    LexErrorCode::InvalidChar,
                    "C string literal must be ASCII",
                ));
            }
            self.bump();
        }
        if self.is_at_end() || self.peek() != Some('"') {
            return Err(self.error_from(
                start,
                LexErrorCode::UnterminatedString,
                "unterminated C string literal",
            ));
        }
        self.bump();
        self.push_token(TokenKind::CString, self.span_from(start), false);
        Ok(())
    }

    fn consume_byte_escape_sequence(&mut self, start: Mark) -> Result<(), LexError> {
        self.bump();
        match self.peek() {
            Some('n' | 't' | 'r' | '0' | '\\' | '"' | '\'') => {
                self.bump();
            }
            Some('x') => {
                self.bump();
                let mut digits = 0;
                while digits < 2 && self.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
                    digits += 1;
                    self.bump();
                }
                if digits != 2 {
                    return Err(self.error_from(
                        start,
                        LexErrorCode::InvalidEscape,
                        "hex escape in byte literal must have exactly 2 hex digits",
                    ));
                }
            }
            _ => {
                return Err(self.error_from(
                    start,
                    LexErrorCode::InvalidEscape,
                    "invalid escape sequence in byte literal",
                ));
            }
        }
        Ok(())
    }

    fn flush_text(&mut self, start: Mark, end_pos: usize) {
        if end_pos <= start.pos {
            return;
        }
        let span = Span::new(0, start.pos as u32, end_pos as u32);
        self.push_token(TokenKind::StringText, span, false);
    }
}
