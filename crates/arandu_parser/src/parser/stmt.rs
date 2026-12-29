use super::{
    BindingItem, Block, Condition, DeferBody, Expr, ForBinding, ForClause, ParseError,
    ParseErrorCode, Parser, Place, PlaceSuffix, SetOp, SimpleStmt, Stmt, TokenKind,
};
use crate::ast::ExprKind;
use smol_str::SmolStr;

/// Blocks that may nest inside one another (`if`, loops, `match` arms...).
const MAX_BLOCK_NESTING: u32 = 64;

impl<'a> Parser<'a> {
    pub(super) fn parse_block(&mut self) -> Result<Block, ParseError> {
        use crate::syntax::SyntaxKind;
        // Every phase after parsing recurses through nested blocks, so this
        // bound keeps them all within the stack.
        if self.block_depth >= MAX_BLOCK_NESTING {
            return Err(ParseError::new(
                ParseErrorCode::ExpectedExpression,
                "block nesting exceeds the limit; move the inner code into a function",
                self.current(),
                self.file_id,
                self.source,
            ));
        }
        self.block_depth += 1;
        self.start_node(SyntaxKind::BLOCK);
        let result = self.with_block_calls_allowed(Self::parse_block_inner);
        self.finish_node();
        self.block_depth -= 1;
        result
    }

    fn parse_block_inner(&mut self) -> Result<Block, ParseError> {
        let start = self.mark();
        self.expect_name("LBRACE")?;
        self.parse_block_statements_until_rbrace(start)
    }

    pub(super) fn parse_block_statements_until_rbrace(
        &mut self,
        start: usize,
    ) -> Result<Block, ParseError> {
        let mut statements = Vec::new();
        while !self.at_kind_name("RBRACE") {
            self.skip_semicolons();
            self.discard_doc_comments();
            if self.at_kind_name("RBRACE") {
                break;
            }
            if self.at_kind_name("EOF") {
                self.diagnostics.push(ParseError::new(
                    ParseErrorCode::ExpectedToken,
                    "expected '}'",
                    self.current(),
                    self.file_id,
                    self.source,
                ));
                break;
            }
            if let Some(let_else) = self.try_parse_let_else_in_block()? {
                statements.push(let_else);
                break;
            }
            statements.push(self.parse_stmt()?);
        }
        if !self.at_kind_name("EOF") {
            self.expect_name("RBRACE")?;
        }
        let statements = self.pool.alloc_stmt_list(&statements);
        Ok(Block {
            span: self.span_from_mark(start),
            statements,
        })
    }

    /// Parses `let <Pattern> = <Expr> else { <else_block> }` and folds the
    /// remaining statements in the enclosing block into the `then_block` of an
    /// equivalent `Stmt::If { condition: Condition::Is { expr, pattern }, then_block, else_block }`.
    fn try_parse_let_else_in_block(
        &mut self,
    ) -> Result<Option<crate::ast_pool::StmtId>, ParseError> {
        if self.at_soft_keyword("guard") {
            let start = self.mark();
            let checkpoint = self.checkpoint();
            self.advance(); // consume `guard`
            let cond_res = self.parse_condition();
            let Ok(condition) = cond_res else {
                checkpoint.rollback(self);
                return Ok(None);
            };
            if !self.eat_name("KW_ELSE") {
                checkpoint.rollback(self);
                return Ok(None);
            }
            let else_block = self.parse_block()?;
            self.skip_semicolons();

            // Parse the remaining statements of the enclosing block as `then_block`.
            let then_start = self.mark();
            let mut then_stmts = Vec::new();
            while !self.at_kind_name("RBRACE") && !self.at_kind_name("EOF") {
                self.skip_semicolons();
                self.discard_doc_comments();
                if self.at_kind_name("RBRACE") || self.at_kind_name("EOF") {
                    break;
                }
                if let Some(nested) = self.try_parse_let_else_in_block()? {
                    then_stmts.push(nested);
                    break;
                }
                then_stmts.push(self.parse_stmt()?);
            }
            let then_block = Block {
                span: self.span_from_mark(then_start),
                statements: self.pool.alloc_stmt_list(&then_stmts),
            };
            return Ok(Some(self.pool.alloc_stmt(Stmt::If {
                span: self.span_from_mark(start),
                is_comptime: false,
                condition,
                then_block,
                else_block: Some(else_block),
            })));
        }

        if !self.at_kind_name("KW_LET") {
            return Ok(None);
        }
        let start = self.mark();
        let checkpoint = self.checkpoint();
        self.advance(); // consume `let`

        // Check if this is a standard `let [mut] ident [: Type] [, ...] = expr` without `else`.
        let pat_res = self.parse_pattern();
        let Ok(pattern) = pat_res else {
            checkpoint.rollback(self);
            return Ok(None);
        };
        if !self.eat_name("EQUAL") {
            checkpoint.rollback(self);
            return Ok(None);
        }
        let Ok(expr) = self.parse_expr_without_block_calls(0) else {
            checkpoint.rollback(self);
            return Ok(None);
        };
        if !self.eat_name("KW_ELSE") {
            checkpoint.rollback(self);
            return Ok(None);
        }

        let cond_span = self.span_from_mark(start);
        let else_block = self.parse_block()?;
        self.skip_semicolons();

        // Parse the remaining statements of the enclosing block as `then_block`.
        let then_start = self.mark();
        let mut then_stmts = Vec::new();
        while !self.at_kind_name("RBRACE") && !self.at_kind_name("EOF") {
            self.skip_semicolons();
            self.discard_doc_comments();
            if self.at_kind_name("RBRACE") || self.at_kind_name("EOF") {
                break;
            }
            if let Some(nested_let_else) = self.try_parse_let_else_in_block()? {
                then_stmts.push(nested_let_else);
                break;
            }
            then_stmts.push(self.parse_stmt()?);
        }
        let then_block = Block {
            span: self.span_from_mark(then_start),
            statements: self.pool.alloc_stmt_list(&then_stmts),
        };
        Ok(Some(self.pool.alloc_stmt(Stmt::If {
            span: self.span_from_mark(start),
            is_comptime: false,
            condition: Condition::Is {
                span: cond_span,
                expr,
                pattern,
            },
            then_block,
            else_block: Some(else_block),
        })))
    }

    pub(super) fn parse_stmt(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        use crate::syntax::SyntaxKind;
        self.start_node(SyntaxKind::STMT);
        let start = self.mark();
        let result = match self.try_parse_stmt() {
            Ok(stmt) => Ok(stmt),
            Err(err) => {
                self.report_error(err);
                self.synchronize_stmt();
                Ok(self
                    .pool
                    .alloc_stmt(Stmt::Error(self.span_from_mark(start))))
            }
        };
        self.finish_node();
        result
    }

    #[inline(never)]
    fn parse_labeled_loop(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let label_start = self.mark();
        let raw_name = self.current().lexeme(self.source);
        let label_name = SmolStr::new(raw_name.trim_start_matches('\''));
        self.advance(); // consume label
        self.advance(); // consume colon ':'
        if self.at_kind_name("KW_WHILE") {
            return self.parse_while_with_label(label_start, Some(label_name));
        }
        if self.at_kind_name("KW_FOR") || self.at_kind_name("KW_COMPTIME") {
            return self.parse_for_with_label(label_start, Some(label_name));
        }
        Err(ParseError::expected(
            ParseErrorCode::ExpectedToken,
            "expected loop after label",
            self.current(),
            self.file_id,
            self.source,
            &["while", "for"],
        ))
    }

    #[inline(never)]
    fn parse_break(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        self.advance();
        let label = if self.current().kind == TokenKind::Label {
            let name = self
                .current()
                .lexeme(self.source)
                .trim_start_matches('\'')
                .to_string();
            self.advance();
            Some(SmolStr::new(name))
        } else if self.current().kind == TokenKind::Colon
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| matches!(t.kind, TokenKind::IdentValue | TokenKind::IdentType))
        {
            self.advance(); // consume ':'
            Some(self.expect_name_like()?)
        } else if !self.at_kind_name("SEMICOLON")
            && !self.at_kind_name("RBRACE")
            && !self.at_kind_name("EOF")
            && self.at_name_like()
        {
            Some(self.expect_name_like()?)
        } else {
            None
        };
        self.expect_semicolon()?;
        Ok(self.pool.alloc_stmt(Stmt::Break {
            span: self.span_from_mark(start),
            label,
        }))
    }

    #[inline(never)]
    fn parse_continue(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        self.advance();
        let label = if self.current().kind == TokenKind::Label {
            let name = self
                .current()
                .lexeme(self.source)
                .trim_start_matches('\'')
                .to_string();
            self.advance();
            Some(SmolStr::new(name))
        } else if self.current().kind == TokenKind::Colon
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| matches!(t.kind, TokenKind::IdentValue | TokenKind::IdentType))
        {
            self.advance(); // consume ':'
            Some(self.expect_name_like()?)
        } else if !self.at_kind_name("SEMICOLON")
            && !self.at_kind_name("RBRACE")
            && !self.at_kind_name("EOF")
            && self.at_name_like()
        {
            Some(self.expect_name_like()?)
        } else {
            None
        };
        self.expect_semicolon()?;
        Ok(self.pool.alloc_stmt(Stmt::Continue {
            span: self.span_from_mark(start),
            label,
        }))
    }

    pub(super) fn try_parse_stmt(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        // Labeled loop: `'label: while` or `'label: for` or `label: while` or `label: for`
        if (self.current().kind == TokenKind::Label
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| t.kind == TokenKind::Colon))
            || (self.at_name_like()
                && self
                    .tokens
                    .get(self.pos + 1)
                    .is_some_and(|t| t.kind == TokenKind::Colon)
                && self.tokens.get(self.pos + 2).is_some_and(|t| {
                    matches!(
                        t.kind,
                        TokenKind::KwWhile | TokenKind::KwFor | TokenKind::KwComptime
                    )
                }))
        {
            return self.parse_labeled_loop();
        }
        if self.at_kind_name("KW_RETURN") {
            return self.parse_return();
        }
        if self.at_kind_name("KW_BREAK") {
            return self.parse_break();
        }
        if self.at_kind_name("KW_CONTINUE") {
            return self.parse_continue();
        }
        if self.at_kind_name("KW_IF")
            || (self.at_kind_name("KW_COMPTIME")
                && self
                    .tokens
                    .get(self.pos + 1)
                    .is_some_and(|t| t.kind == TokenKind::KwIf))
        {
            return self.parse_if();
        }
        if self.at_kind_name("KW_FOR")
            || (self.at_kind_name("KW_COMPTIME")
                && self
                    .tokens
                    .get(self.pos + 1)
                    .is_some_and(|t| t.kind == TokenKind::KwFor))
        {
            return self.parse_for();
        }
        if self.at_kind_name("KW_WHILE") {
            return self.parse_while();
        }
        if self.at_kind_name("KW_DEFER") {
            return self.parse_defer(false);
        }
        if self.at_kind_name("KW_ERRDEFER") {
            return self.parse_defer(true);
        }
        if self.at_kind_name("KW_UNSAFE") {
            let start = self.mark();
            self.advance();
            let block = self.parse_block()?;
            return Ok(self.pool.alloc_stmt(Stmt::Unsafe {
                span: self.span_from_mark(start),
                block,
            }));
        }
        if self.current().kind == TokenKind::IdentValue
            && self.token_text(self.current()) == "ghost"
        {
            let next_kind = self.tokens.get(self.pos + 1).map(|t| t.kind);
            if next_kind == Some(TokenKind::KwLet) {
                let start = self.mark();
                self.advance();
                self.expect_name("KW_LET")?;
                let (bindings, value) = self.parse_var_decl_parts()?;
                self.expect_semicolon()?;
                return Ok(self.pool.alloc_stmt(Stmt::VarDecl {
                    span: self.span_from_mark(start),
                    is_ghost: true,
                    bindings,
                    value,
                }));
            }
            if next_kind == Some(TokenKind::LBrace) {
                let start = self.mark();
                self.advance();
                let block = self.parse_block()?;
                return Ok(self.pool.alloc_stmt(Stmt::Ghost {
                    span: self.span_from_mark(start),
                    block,
                }));
            }
        }
        if self.at_kind_name("KW_LET") {
            return self.parse_var_decl();
        }
        if let Some(res) = self.try_parse_assignment() {
            return res;
        }
        let start = self.mark();
        let expr = self.parse_expr(0)?;
        let has_semi = self.current().kind == TokenKind::Semicolon && !self.current().inserted;
        self.expect_semicolon()?;
        let is_match = matches!(self.pool.expr(expr), ExprKind::Match { .. });
        Ok(self.pool.alloc_stmt(if is_match {
            Stmt::Match {
                span: self.span_from_mark(start),
                expr,
            }
        } else {
            Stmt::Expr {
                span: self.span_from_mark(start),
                expr,
                has_semi,
            }
        }))
    }

    pub(super) fn try_parse_assignment(
        &mut self,
    ) -> Option<Result<crate::ast_pool::StmtId, ParseError>> {
        let start = self.mark();
        let checkpoint = self.checkpoint();
        // Optional `set` keyword (EBNF mutation form). Both
        // `set x = 1` and `x = 1` lower to the same `Stmt::Set`.
        let explicit_set = self.eat_name("KW_SET");
        let mut places = Vec::new();
        match self.parse_place() {
            Ok(place) => {
                places.push(place);
                while self.eat_name("COMMA") {
                    match self.parse_place() {
                        Ok(p) => places.push(p),
                        Err(e) => {
                            if explicit_set {
                                return Some(Err(e));
                            }
                            checkpoint.rollback(self);
                            return None;
                        }
                    }
                }
                match self.parse_set_op() {
                    Ok(op) => {
                        let value = match self.parse_expr(0) {
                            Ok(val) => val,
                            Err(e) => {
                                return Some(Err(e));
                            }
                        };
                        if let Err(e) = self.expect_semicolon() {
                            return Some(Err(e));
                        }
                        Some(Ok(self.pool.alloc_stmt(Stmt::Set {
                            span: self.span_from_mark(start),
                            places,
                            op,
                            value,
                        })))
                    }
                    Err(e) => {
                        if explicit_set {
                            return Some(Err(e));
                        }
                        checkpoint.rollback(self);
                        None
                    }
                }
            }
            Err(e) => {
                if explicit_set {
                    return Some(Err(e));
                }
                checkpoint.rollback(self);
                None
            }
        }
    }

    pub(super) fn parse_var_decl(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        self.expect_name("KW_LET")?;
        let (bindings, value) = self.parse_var_decl_parts()?;
        self.expect_semicolon()?;
        Ok(self.pool.alloc_stmt(Stmt::VarDecl {
            span: self.span_from_mark(start),
            is_ghost: false,
            bindings,
            value,
        }))
    }

    pub(super) fn parse_var_decl_parts(&mut self) -> Result<(Vec<BindingItem>, Expr), ParseError> {
        let has_paren = self.eat_name("LPAREN");
        let mut bindings = vec![self.parse_binding_item()?];
        while self.eat_name("COMMA") {
            bindings.push(self.parse_binding_item()?);
        }
        if has_paren {
            self.expect_name("RPAREN")?;
        }
        self.expect_name("EQUAL")?;
        let value = self.parse_expr(0)?;
        Ok((bindings, value))
    }

    pub(super) fn parse_binding_item(&mut self) -> Result<BindingItem, ParseError> {
        let start = self.mark();
        let mutable = self.eat_name("KW_MUT");
        let name = self.expect_ident_value()?;
        let ty = if self.eat_name("COLON") {
            Some(self.parse_type()?)
        } else {
            None
        };
        Ok(BindingItem {
            span: self.span_from_mark(start),
            mutable,
            name,
            ty,
        })
    }

    pub(super) fn parse_place(&mut self) -> Result<Place, ParseError> {
        // `*place` writes through the reference the place holds; each `*`
        // applies after the place's own suffixes.
        let mut derefs = Vec::new();
        while self.current().kind == TokenKind::Star {
            derefs.push(self.current().span(self.file_id));
            self.advance();
        }
        let start = self.mark();
        let root = match &self.current().kind {
            TokenKind::KwSelf => {
                self.advance();
                SmolStr::new("self")
            }
            // An uppercase root names a module-level `static mut`, such as a
            // C global brought over by c2arandu; resolution rejects others.
            TokenKind::IdentValue | TokenKind::IdentType => {
                let name = SmolStr::new(self.current_text());
                self.advance();
                name
            }
            _ => {
                return Err(ParseError::new(
                    ParseErrorCode::ExpectedPlace,
                    "expected assignment target",
                    self.current(),
                    self.file_id,
                    self.source,
                ));
            }
        };
        let mut suffixes = Vec::new();
        loop {
            if self.eat_name("DOT") {
                let suffix_start = self.pos.saturating_sub(1);
                // `t.0 = v`, and `t.0.1 = v`, which the lexer reads as a float.
                if matches!(self.current().kind, TokenKind::IntDec | TokenKind::Float)
                    && self
                        .current_text()
                        .split('.')
                        .all(crate::ast::is_tuple_index)
                {
                    let text = SmolStr::new(self.current_text());
                    self.advance();
                    for index in text.split('.') {
                        suffixes.push(PlaceSuffix::Field {
                            span: self.span_from_mark(suffix_start),
                            name: SmolStr::new(index),
                        });
                    }
                    continue;
                }
                let name = self.expect_ident_value()?;
                suffixes.push(PlaceSuffix::Field {
                    span: self.span_from_mark(suffix_start),
                    name,
                });
            } else if self.eat_name("LBRACKET") {
                let suffix_start = self.pos.saturating_sub(1);
                let index = self.parse_expr(0)?;
                self.expect_name("RBRACKET")?;
                suffixes.push(PlaceSuffix::Index {
                    span: self.span_from_mark(suffix_start),
                    expr: index,
                });
            } else {
                break;
            }
        }
        suffixes.extend(derefs.into_iter().map(|span| PlaceSuffix::Deref { span }));
        Ok(Place {
            span: self.span_from_mark(start),
            root,
            suffixes,
        })
    }

    pub(super) fn parse_return(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        self.expect_name("KW_RETURN")?;
        if self.at_kind_name("SEMICOLON") {
            self.expect_semicolon()?;
            return Ok(self.pool.alloc_stmt(Stmt::Return {
                span: self.span_from_mark(start),
                values: Vec::new(),
            }));
        }
        let mut values = vec![self.parse_expr(0)?];
        while self.eat_name("COMMA") {
            values.push(self.parse_expr(0)?);
        }
        self.expect_semicolon()?;
        Ok(self.pool.alloc_stmt(Stmt::Return {
            span: self.span_from_mark(start),
            values,
        }))
    }

    pub(super) fn parse_if(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        let is_comptime = self.eat_name("KW_COMPTIME");
        self.expect_name("KW_IF")?;
        let condition = if is_comptime {
            let mark = self.mark();
            let expr = self.parse_expr_without_block_calls(0)?;
            Condition::Expr {
                span: self.span_from_mark(mark),
                expr,
            }
        } else {
            self.parse_condition()?
        };
        let then_block = self.parse_block()?;
        let else_block = if self.eat_name("KW_ELSE") {
            if self.at_kind_name("KW_IF")
                || (self.at_kind_name("KW_COMPTIME")
                    && self
                        .tokens
                        .get(self.pos + 1)
                        .is_some_and(|t| t.kind == TokenKind::KwIf))
            {
                let nested = self.parse_if()?;
                Some(Block {
                    span: self.pool.stmt_span(nested),
                    statements: self.pool.alloc_stmt_list(&[nested]),
                })
            } else {
                Some(self.parse_block()?)
            }
        } else {
            None
        };
        Ok(self.pool.alloc_stmt(Stmt::If {
            span: self.span_from_mark(start),
            is_comptime,
            condition,
            then_block,
            else_block,
        }))
    }

    pub(super) fn parse_condition(&mut self) -> Result<Condition, ParseError> {
        let start = self.mark();
        if self.eat_name("KW_LET") {
            let pattern = self.parse_pattern()?;
            self.expect_name("EQUAL")?;
            let expr = self.parse_expr_without_block_calls(0)?;
            let first = Condition::Is {
                span: self.span_from_mark(start),
                expr,
                pattern,
            };
            if self.eat_name("COMMA") || self.eat_name("LOGICAL_AND") {
                let mut conditions = vec![first];
                loop {
                    let clause_start = self.mark();
                    if self.eat_name("KW_LET") {
                        let pat = self.parse_pattern()?;
                        self.expect_name("EQUAL")?;
                        let val = self.parse_expr_without_block_calls(0)?;
                        conditions.push(Condition::Is {
                            span: self.span_from_mark(clause_start),
                            expr: val,
                            pattern: pat,
                        });
                    } else {
                        let e = self.parse_expr_without_block_calls(41)?;
                        if self.eat_name("KW_IS") {
                            let p = self.parse_pattern()?;
                            conditions.push(Condition::Is {
                                span: self.span_from_mark(clause_start),
                                expr: e,
                                pattern: p,
                            });
                        } else {
                            conditions.push(Condition::Expr {
                                span: self.span_from_mark(clause_start),
                                expr: e,
                            });
                        }
                    }
                    if !(self.eat_name("COMMA") || self.eat_name("LOGICAL_AND")) {
                        break;
                    }
                }
                Ok(Condition::And {
                    span: self.span_from_mark(start),
                    conditions: conditions.into_boxed_slice(),
                })
            } else {
                Ok(first)
            }
        } else if self.condition_has_top_level_is() {
            let mut conditions = Vec::new();
            loop {
                let clause_start = self.mark();
                // Logical AND has binding power 40. Parsing above it keeps the
                // conjunction as condition structure rather than burying it in
                // a boolean expression, which preserves pattern scopes.
                let expr = self.parse_expr_without_block_calls(41)?;
                let condition = if self.eat_name("KW_IS") {
                    let pattern = self.parse_pattern()?;
                    Condition::Is {
                        span: self.span_from_mark(clause_start),
                        expr,
                        pattern,
                    }
                } else {
                    Condition::Expr {
                        span: self.span_from_mark(clause_start),
                        expr,
                    }
                };
                conditions.push(condition);
                if !(self.eat_name("LOGICAL_AND") || self.eat_name("COMMA")) {
                    break;
                }
            }
            if conditions.len() == 1 {
                Ok(conditions.remove(0))
            } else {
                Ok(Condition::And {
                    span: self.span_from_mark(start),
                    conditions: conditions.into_boxed_slice(),
                })
            }
        } else {
            let expr = self.parse_expr_without_block_calls(0)?;
            if self.eat_name("KW_IS") {
                let pattern = self.parse_pattern()?;
                Ok(Condition::Is {
                    span: self.span_from_mark(start),
                    expr,
                    pattern,
                })
            } else {
                Ok(Condition::Expr {
                    span: self.span_from_mark(start),
                    expr,
                })
            }
        }
    }

    fn condition_has_top_level_is(&self) -> bool {
        let mut paren_depth = 0u32;
        let mut bracket_depth = 0u32;
        let mut idx = self.pos;
        while idx < self.tokens.len() {
            let token = &self.tokens[idx];
            match token.kind {
                TokenKind::LParen => paren_depth = paren_depth.saturating_add(1),
                TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
                TokenKind::LBracket => bracket_depth = bracket_depth.saturating_add(1),
                TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
                TokenKind::LBrace if paren_depth == 0 && bracket_depth == 0 => break,
                TokenKind::Semicolon
                    if paren_depth == 0 && bracket_depth == 0 && token.inserted =>
                {
                    let mut look = idx + 1;
                    while self
                        .tokens
                        .get(look)
                        .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
                    {
                        look += 1;
                    }
                    if self.is_loop_contract_kw_at(look) {
                        break;
                    }
                }
                TokenKind::IdentValue
                    if paren_depth == 0
                        && bracket_depth == 0
                        && idx > self.pos
                        && self.is_loop_contract_kw_at(idx) =>
                {
                    break;
                }
                TokenKind::KwIs if paren_depth == 0 && bracket_depth == 0 => return true,
                TokenKind::Eof => break,
                _ => {}
            }
            idx += 1;
        }
        false
    }

    fn is_loop_contract_kw_at(&self, idx: usize) -> bool {
        let Some(tok) = self.tokens.get(idx) else {
            return false;
        };
        if tok.kind != TokenKind::IdentValue
            || !matches!(tok.lexeme(self.source), "invariant" | "decreases")
        {
            return false;
        }
        // Check token after keyword isn't starting a continuation of a plain variable.
        if let Some(next) = self.tokens.get(idx + 1)
            && matches!(
                next.kind,
                TokenKind::LBrace
                    | TokenKind::Semicolon
                    | TokenKind::Equal
                    | TokenKind::EqualEqual
                    | TokenKind::BangEqual
                    | TokenKind::Lt
                    | TokenKind::Gt
                    | TokenKind::LtEqual
                    | TokenKind::GtEqual
                    | TokenKind::LogicalAnd
                    | TokenKind::LogicalOr
                    | TokenKind::Comma
                    | TokenKind::RParen
                    | TokenKind::RBracket
                    | TokenKind::Dot
            )
        {
            return false;
        }
        true
    }

    fn parse_loop_contracts(
        &mut self,
    ) -> Result<smallvec::SmallVec<[crate::ContractClause; 2]>, ParseError> {
        let mut clauses = smallvec::SmallVec::new();
        loop {
            let mut look = self.pos;
            while self
                .tokens
                .get(look)
                .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
            {
                look += 1;
            }
            if !self.is_loop_contract_kw_at(look) {
                break;
            }
            let kind = match self.tokens[look].lexeme(self.source) {
                "invariant" => crate::ContractKind::Invariant,
                "decreases" => crate::ContractKind::Decreases,
                _ => break,
            };
            self.pos = look;
            let start = self.mark();
            self.advance();
            let expr = self.parse_expr_without_block_calls(0)?;
            clauses.push(crate::ContractClause {
                span: self.span_from_mark(start),
                kind,
                expr,
            });
        }
        if !clauses.is_empty() {
            while self
                .tokens
                .get(self.pos)
                .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
            {
                self.pos += 1;
            }
        }
        Ok(clauses)
    }

    pub(super) fn parse_while(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        self.parse_while_with_label(start, None)
    }

    pub(super) fn parse_while_with_label(
        &mut self,
        start: usize,
        label: Option<SmolStr>,
    ) -> Result<crate::ast_pool::StmtId, ParseError> {
        self.expect_name("KW_WHILE")?;
        let condition = self.parse_condition()?;
        let contracts = self.parse_loop_contracts()?;
        let body = self.parse_block()?;
        Ok(self.pool.alloc_stmt(Stmt::While {
            span: self.span_from_mark(start),
            label,
            condition,
            contracts,
            body,
        }))
    }

    pub(super) fn parse_for(&mut self) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        self.parse_for_with_label(start, None)
    }

    pub(super) fn parse_for_with_label(
        &mut self,
        start: usize,
        label: Option<SmolStr>,
    ) -> Result<crate::ast_pool::StmtId, ParseError> {
        let is_comptime = self.eat_name("KW_COMPTIME");
        self.expect_name("KW_FOR")?;
        let clause = if self.looks_like_for_in_clause() {
            let clause_start = self.mark();
            // `for (i, x) in xs` is `for i, x in xs`.
            let has_paren = self.eat_name("LPAREN");
            let mut bindings = vec![self.parse_for_binding()?];
            while self.eat_name("COMMA") {
                bindings.push(self.parse_for_binding()?);
            }
            if has_paren {
                self.expect_name("RPAREN")?;
            }
            self.expect_name("KW_IN")?;
            let iterable = self.parse_expr_without_block_calls(0)?;
            ForClause::In {
                span: self.span_from_mark(clause_start),
                bindings,
                iterable,
            }
        } else {
            let clause_start = self.mark();
            let init = if self.at_kind_name("SEMICOLON") {
                None
            } else {
                Some(self.parse_simple_stmt()?)
            };
            self.expect_semicolon()?;
            let condition = if self.at_kind_name("SEMICOLON") {
                None
            } else {
                Some(self.parse_expr(0)?)
            };
            self.expect_semicolon()?;
            let step = if self.at_kind_name("LBRACE") {
                None
            } else {
                Some(self.parse_simple_stmt_without_block_calls()?)
            };
            ForClause::CStyle {
                span: self.span_from_mark(clause_start),
                init,
                condition,
                step,
            }
        };
        let contracts = self.parse_loop_contracts()?;
        let body = self.parse_block()?;
        Ok(self.pool.alloc_stmt(Stmt::For {
            span: self.span_from_mark(start),
            label,
            is_comptime,
            clause,
            contracts,
            body,
        }))
    }

    pub(super) fn parse_for_binding(&mut self) -> Result<ForBinding, ParseError> {
        let start = self.mark();
        let mutable = self.eat_name("KW_MUT");
        let name = self.expect_ident_value()?;
        Ok(ForBinding {
            span: self.span_from_mark(start),
            mutable,
            name,
        })
    }

    pub(super) fn try_parse_simple_assignment(&mut self) -> Option<Result<SimpleStmt, ParseError>> {
        let start = self.mark();
        let checkpoint = self.checkpoint();
        let _explicit_set = self.eat_name("KW_SET");
        let mut places = Vec::new();
        match self.parse_place() {
            Ok(place) => {
                places.push(place);
                while self.eat_name("COMMA") {
                    match self.parse_place() {
                        Ok(p) => places.push(p),
                        Err(_) => {
                            checkpoint.rollback(self);
                            return None;
                        }
                    }
                }
                match self.parse_set_op() {
                    Ok(op) => {
                        let value = match self.parse_expr(0) {
                            Ok(val) => val,
                            Err(e) => {
                                return Some(Err(e));
                            }
                        };
                        Some(Ok(SimpleStmt::Set {
                            span: self.span_from_mark(start),
                            places,
                            op,
                            value,
                        }))
                    }
                    Err(_) => {
                        checkpoint.rollback(self);
                        None
                    }
                }
            }
            Err(_) => {
                checkpoint.rollback(self);
                None
            }
        }
    }

    pub(super) fn parse_simple_stmt(&mut self) -> Result<SimpleStmt, ParseError> {
        let start = self.mark();
        if self.at_kind_name("KW_LET") {
            self.advance();
            let (bindings, value) = self.parse_var_decl_parts()?;
            return Ok(SimpleStmt::VarDecl {
                span: self.span_from_mark(start),
                bindings,
                value,
            });
        }
        if let Some(res) = self.try_parse_simple_assignment() {
            return res;
        }
        let expr = self.parse_expr(0)?;
        Ok(SimpleStmt::Expr {
            span: self.span_from_mark(start),
            expr,
        })
    }

    pub(super) fn parse_simple_stmt_without_block_calls(
        &mut self,
    ) -> Result<SimpleStmt, ParseError> {
        let previous = self.allow_block_calls;
        self.allow_block_calls = false;
        let result = self.parse_simple_stmt();
        self.allow_block_calls = previous;
        result
    }

    pub(super) fn parse_defer(
        &mut self,
        is_errdefer: bool,
    ) -> Result<crate::ast_pool::StmtId, ParseError> {
        let start = self.mark();
        if is_errdefer {
            self.expect_name("KW_ERRDEFER")?;
        } else {
            self.expect_name("KW_DEFER")?;
        }
        let body = if self.at_kind_name("LBRACE") {
            let block = self.parse_block()?;
            DeferBody::Block {
                span: block.span,
                block,
            }
        } else {
            let body_start = self.mark();
            let expr = self.parse_expr(0)?;
            self.expect_semicolon()?;
            DeferBody::Expr {
                span: self.span_from_mark(body_start),
                expr,
            }
        };
        Ok(self.pool.alloc_stmt(if is_errdefer {
            Stmt::ErrDefer {
                span: self.span_from_mark(start),
                body,
            }
        } else {
            Stmt::Defer {
                span: self.span_from_mark(start),
                body,
            }
        }))
    }

    pub(super) fn parse_set_op(&mut self) -> Result<SetOp, ParseError> {
        let op = match self.current().kind {
            TokenKind::Equal => SetOp::Assign,
            TokenKind::PlusEqual => SetOp::AddAssign,
            TokenKind::MinusEqual => SetOp::SubAssign,
            TokenKind::StarEqual => SetOp::MulAssign,
            TokenKind::SlashEqual => SetOp::DivAssign,
            TokenKind::PercentEqual => SetOp::ModAssign,
            TokenKind::AmpEqual => SetOp::BitAndAssign,
            TokenKind::PipeEqual => SetOp::BitOrAssign,
            TokenKind::CaretEqual => SetOp::BitXorAssign,
            TokenKind::ShiftLeftEqual => SetOp::ShiftLeftAssign,
            TokenKind::ShiftRightEqual => SetOp::ShiftRightAssign,
            _ => {
                return Err(ParseError::expected(
                    ParseErrorCode::ExpectedToken,
                    "expected assignment operator",
                    self.current(),
                    self.file_id,
                    self.source,
                    &[
                        "=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<=", ">>=",
                    ],
                ));
            }
        };
        self.advance();
        Ok(op)
    }

    pub(super) fn looks_like_for_in_clause(&self) -> bool {
        let mut index = self.pos;
        let kind = |index: usize| self.tokens.get(index).map(|token| &token.kind);
        let has_paren = matches!(kind(index), Some(TokenKind::LParen));
        if has_paren {
            index += 1;
        }
        loop {
            if self
                .tokens
                .get(index)
                .is_some_and(|token| matches!(token.kind, TokenKind::KwMut))
            {
                index += 1;
            }
            if !self
                .tokens
                .get(index)
                .is_some_and(|token| matches!(token.kind, TokenKind::IdentValue))
            {
                return false;
            }
            index += 1;
            match kind(index) {
                Some(TokenKind::KwIn) => return !has_paren,
                Some(TokenKind::RParen) if has_paren => {
                    return matches!(kind(index + 1), Some(TokenKind::KwIn));
                }
                Some(TokenKind::Comma) => index += 1,
                _ => return false,
            }
        }
    }
}
