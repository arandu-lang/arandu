use super::cursor::{Cursor, HandCtx, tokens_in_range};
use super::decl::{
    parse_attributes, parse_generic_params, parse_visibility, parse_where_clause,
    skip_leading_doc_comments,
};
use super::stmt::try_hand_lower_block;
use super::ty::{parse_result_type, parse_type};
use crate::ast::ast_pool::AstPool;
use crate::syntax::kind::{SyntaxKind, SyntaxNode};
use crate::{
    ContractClause, ContractKind, FuncDecl, FuncName, FuncSignature, Ownership, Param, TypeName,
};
use arandu_lexer::{Span, Token, TokenKind};
use smallvec::smallvec;
use smol_str::SmolStr;

/// Free/method `func`, with `public`/`async`/attrs/generics/where when present.
#[must_use]
pub fn try_hand_lower_func_item(
    pool: &mut AstPool,
    source: &str,
    tokens: &[Token],
    func: &SyntaxNode,
    file_id: u32,
) -> Option<FuncDecl> {
    let block_node = func.children().find(|n| n.kind() == SyntaxKind::BLOCK)?;
    let body = try_hand_lower_block(pool, source, tokens, &block_node, file_id)?;

    let fr = func.text_range();
    let fs = u32::from(fr.start());
    let bs = u32::from(block_node.text_range().start());
    let sig_toks = tokens_in_range(tokens, fs, bs);
    if sig_toks.is_empty() {
        return None;
    }

    let mut ctx = HandCtx::new(pool, source, file_id);
    let mut cur = Cursor::new(&sig_toks);
    skip_leading_doc_comments(&mut cur);
    let attrs = parse_attributes(&mut ctx, &mut cur)?;
    let visibility = parse_visibility(&mut cur);
    let is_async = cur.eat(TokenKind::KwAsync);
    cur.expect(TokenKind::KwFunc)?;
    let name = parse_func_name(&mut ctx, &mut cur)?;
    let generic_params = parse_generic_params(&mut ctx, &mut cur)?;
    cur.expect(TokenKind::LParen)?;
    let recv = match &name {
        FuncName::Method { receiver, .. } => Some(receiver.clone()),
        FuncName::Free { .. } => None,
    };
    let params = parse_params(&mut ctx, &mut cur, recv.as_ref())?;
    cur.expect(TokenKind::RParen)?;
    let result = if cur.eat(TokenKind::Colon) {
        Some(parse_result_type(&mut ctx, &mut cur)?)
    } else {
        None
    };
    let where_clause = parse_where_clause(&mut ctx, &mut cur)?;
    let contracts = parse_func_contracts(&mut ctx, &mut cur)?;
    while cur
        .peek()
        .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
    {
        cur.bump();
    }
    if !cur.at_end() {
        return None;
    }

    // Span: RD marks at `async`/`func` after attrs+visibility are consumed.
    let sig_start = sig_toks
        .iter()
        .find(|t| matches!(t.kind, TokenKind::KwAsync | TokenKind::KwFunc))
        .map(|t| t.start)
        .or_else(|| sig_toks.first().map(|t| t.start))
        .unwrap_or(fs);
    let body_end = {
        let br = block_node.text_range();
        let bs = u32::from(br.start());
        let be = u32::from(br.end());
        tokens
            .iter()
            .rev()
            .find(|t| {
                matches!(t.kind, TokenKind::RBrace)
                    && !t.inserted
                    && t.start >= bs
                    && t.start < be.max(bs + 1)
            })
            .map(|t| t.end())
            .unwrap_or(body.span.end)
    };
    Some(FuncDecl {
        span: Span::new(file_id, sig_start, body_end),
        attrs: attrs.into(),
        visibility,
        is_async,
        name,
        generic_params,
        params,
        result,
        where_clause,
        contracts,
        body,
    })
}

pub(super) fn parse_func_name(ctx: &mut HandCtx<'_>, cur: &mut Cursor<'_>) -> Option<FuncName> {
    let first = cur.peek()?;
    // Method: Type.method or path.Type.method — require IdentType/Value . IdentValue
    // without consuming multi-seg as free name.
    if matches!(first.kind, TokenKind::IdentType | TokenKind::IdentValue) {
        // Look ahead for `.` + method name and then `(`/`<`
        if cur
            .peek_at(1)
            .is_some_and(|t| matches!(t.kind, TokenKind::Dot))
            && cur
                .peek_at(2)
                .is_some_and(|t| t.kind.is_contextual_member_name())
            && cur
                .peek_at(3)
                .is_some_and(|t| matches!(t.kind, TokenKind::LParen | TokenKind::Lt))
        {
            let recv_tok = cur.bump()?;
            let recv_name = SmolStr::new(ctx.text(recv_tok)?);
            cur.expect(TokenKind::Dot)?;
            let method_tok = cur.peek().filter(|t| t.kind.is_contextual_member_name())?;
            cur.bump();
            let method = SmolStr::new(ctx.text(method_tok)?);
            return Some(FuncName::Method {
                span: ctx.span(recv_tok.start, method_tok.start + method_tok.len),
                receiver: TypeName {
                    span: ctx.token_span(recv_tok),
                    path: smallvec![recv_name],
                },
                name: method,
            });
        }
    }
    let name_tok = cur.expect(TokenKind::IdentValue)?;
    Some(FuncName::Free {
        span: ctx.token_span(name_tok),
        name: SmolStr::new(ctx.text(name_tok)?),
    })
}

pub(super) fn parse_params(
    ctx: &mut HandCtx<'_>,
    cur: &mut Cursor<'_>,
    method_receiver: Option<&TypeName>,
) -> Option<Vec<Param>> {
    let mut params = Vec::new();
    if cur.peek_kind() == Some(TokenKind::RParen) {
        return Some(params);
    }
    loop {
        let p_start_tok = cur.peek()?;
        let p_start = p_start_tok.start;
        // ownership keywords
        let ownership = match cur.peek_kind() {
            Some(TokenKind::KwOwn) => {
                cur.bump();
                Some(Ownership::Own)
            }
            Some(TokenKind::KwMut) => {
                cur.bump();
                Some(Ownership::Mut)
            }
            Some(TokenKind::KwShared) => {
                cur.bump();
                Some(Ownership::Shared)
            }
            _ => None,
        };
        let name_tok = cur.peek()?;
        let (name, is_receiver) = match name_tok.kind {
            TokenKind::KwSelf => {
                cur.bump();
                (SmolStr::new_static("self"), true)
            }
            TokenKind::IdentValue => {
                let n = SmolStr::new(ctx.text(name_tok)?);
                cur.bump();
                (n, false)
            }
            _ => return None,
        };
        let is_variadic = cur.eat(TokenKind::Ellipsis);
        let ty = if cur.eat(TokenKind::Colon) {
            parse_type(ctx, cur)?
        } else if is_receiver {
            if let Some(recv) = method_receiver {
                let args = ctx.pool.alloc_type_expr_list(&[]);
                ctx.pool.alloc_type_expr(crate::TypeExpr::Named {
                    span: recv.span,
                    name: recv.clone(),
                    args,
                })
            } else {
                let span = ctx.token_span(name_tok);
                let args = ctx.pool.alloc_type_expr_list(&[]);
                ctx.pool.alloc_type_expr(crate::TypeExpr::Named {
                    span,
                    name: TypeName {
                        span,
                        path: smallvec![SmolStr::new_static("Self")],
                    },
                    args,
                })
            }
        } else {
            return None;
        };
        let default = if !is_receiver && !is_variadic && cur.eat(TokenKind::Equal) {
            Some(super::expr::try_hand_lower_expr(ctx, cur, 0)?)
        } else {
            None
        };
        // When self has an explicit `: Type`, use type end; if type span was
        // synthesized from the method receiver name (elsewhere), clamp to `self`.
        let ty_span = ctx.pool.type_expr_span(ty);
        let mut p_end = if is_receiver && ty_span.start < p_start {
            name_tok.start + name_tok.len
        } else {
            ty_span.end.max(name_tok.start + name_tok.len)
        };
        if let Some(def) = default {
            p_end = p_end.max(ctx.pool.expr_span(def).end);
        }
        params.push(Param {
            span: ctx.span(p_start, p_end),
            attrs: smallvec![],
            ownership,
            name,
            ty,
            is_variadic,
            is_receiver,
            default,
        });
        if cur.eat(TokenKind::Comma) {
            continue;
        }
        break;
    }
    Some(params)
}

/// Synthetic `Self` type for bare `self` in interface / method signatures.
///
/// Must stay aligned with RD `parser/decl.rs::parse_interface_decl` (single
/// dual-path contract: hand and RD lower the same AST shape for `self`).
pub(super) fn synthetic_self_receiver(span: Span) -> TypeName {
    TypeName {
        span,
        path: smallvec![SmolStr::new_static("Self")],
    }
}

pub(super) fn parse_func_signature(
    ctx: &mut HandCtx<'_>,
    cur: &mut Cursor<'_>,
) -> Option<FuncSignature> {
    parse_func_signature_with_receiver(ctx, cur, None)
}

/// Like [`parse_func_signature`], but `self` without `: Type` binds to `receiver`
/// when provided (interface methods → `Self`, same as RD).
pub(super) fn parse_func_signature_with_receiver(
    ctx: &mut HandCtx<'_>,
    cur: &mut Cursor<'_>,
    method_receiver: Option<&TypeName>,
) -> Option<FuncSignature> {
    let attrs = parse_attributes(ctx, cur)?;
    let start = cur.peek()?.start;
    cur.expect(TokenKind::KwFunc)?;
    let name_tok = cur.expect(TokenKind::IdentValue)?;
    let name = SmolStr::new(ctx.text(name_tok)?);
    let generic_params = parse_generic_params(ctx, cur)?;
    cur.expect(TokenKind::LParen)?;
    let params = parse_params(ctx, cur, method_receiver)?;
    cur.expect(TokenKind::RParen)?;
    let result = if cur.eat(TokenKind::Colon) {
        Some(parse_result_type(ctx, cur)?)
    } else {
        None
    };
    let where_clause = parse_where_clause(ctx, cur)?;
    let contracts = parse_func_contracts(ctx, cur)?;
    let end = contracts
        .last()
        .map(|c| c.span.end)
        .or_else(|| {
            result.as_ref().map(|r| match r {
                crate::ResultType::Single { span, .. } => span.end,
                crate::ResultType::Multi { span, .. } => span.end,
            })
        })
        .unwrap_or(name_tok.start + name_tok.len);
    Some(FuncSignature {
        span: ctx.span(start, end),
        attrs: attrs.into(),
        name,
        generic_params,
        params,
        result,
        where_clause,
        contracts,
    })
}

fn func_contract_kind(ctx: &HandCtx<'_>, tok: &Token) -> Option<ContractKind> {
    if tok.kind != TokenKind::IdentValue {
        return None;
    }
    match ctx.text(tok)? {
        "requires" => Some(ContractKind::Requires),
        "ensures" => Some(ContractKind::Ensures),
        _ => None,
    }
}

pub(super) fn parse_func_contracts(
    ctx: &mut HandCtx<'_>,
    cur: &mut Cursor<'_>,
) -> Option<Vec<ContractClause>> {
    let mut clauses = Vec::new();
    loop {
        let mut look = 0usize;
        while cur
            .peek_at(look)
            .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
        {
            look += 1;
        }
        let Some(kw_tok) = cur.peek_at(look) else {
            break;
        };
        let Some(kind) = func_contract_kind(ctx, kw_tok) else {
            break;
        };
        for _ in 0..look {
            cur.bump();
        }
        let start = cur.bump()?.start;
        // Slice until the next depth-0 `requires`/`ensures` (or end of header / `;`).
        let rem = cur.remaining();
        let mut depth = 0i32;
        let mut end_idx = rem.len();
        for (i, t) in rem.iter().enumerate() {
            match t.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Semicolon if depth == 0 && !t.inserted => {
                    end_idx = i;
                    break;
                }
                TokenKind::Semicolon if depth == 0 && t.inserted => {
                    let mut after = i + 1;
                    while rem
                        .get(after)
                        .is_some_and(|nt| nt.kind == TokenKind::Semicolon && nt.inserted)
                    {
                        after += 1;
                    }
                    if rem
                        .get(after)
                        .is_some_and(|nt| func_contract_kind(ctx, nt).is_some())
                    {
                        end_idx = i;
                        break;
                    }
                }
                TokenKind::IdentValue if depth == 0 && func_contract_kind(ctx, t).is_some() => {
                    end_idx = i;
                    break;
                }
                _ => {}
            }
        }
        let mut expr_toks = &rem[..end_idx];
        while expr_toks
            .last()
            .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
        {
            expr_toks = &expr_toks[..expr_toks.len() - 1];
        }
        let mut ecur = Cursor::new(expr_toks);
        let expr = super::expr::try_hand_lower_expr(ctx, &mut ecur, 0)?;
        if !ecur.at_end() {
            return None;
        }
        for _ in 0..end_idx {
            cur.bump();
        }
        let end = ctx.pool.expr_span(expr).end;
        clauses.push(ContractClause {
            span: ctx.span(start, end),
            kind,
            expr,
        });
    }
    if !clauses.is_empty() {
        while cur
            .peek()
            .is_some_and(|t| t.kind == TokenKind::Semicolon && t.inserted)
        {
            cur.bump();
        }
    }
    Some(clauses)
}
