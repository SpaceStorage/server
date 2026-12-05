//! Recursive-descent entry point, multi-statement split and shared helpers
//! (`contracts/chsql-ast.md` §2.1 rule 8, §3).

pub(crate) mod expr;
pub(crate) mod stmt;
pub(crate) mod types;

use crate::ast::*;
use crate::lexer::lex;
use crate::refusal::{ClickHouseError, NOT_IMPLEMENTED};
use crate::token::{Keyword, Token, TokenKind};

/// Parse exactly one W1 statement. A second non-empty statement is refused
/// `48` naming "multi-statement batches" (W2 owns batches).
pub fn parse(sql: &str) -> Result<Statement<StatementKind>, ClickHouseError> {
    let tokens = lex(sql)?;
    let mut segments: Vec<Vec<Token>> = split_segments(tokens)
        .into_iter()
        .filter(|segment| {
            segment
                .iter()
                .any(|t| !matches!(t.kind, TokenKind::Comment | TokenKind::Eof))
        })
        .collect();
    if segments.is_empty() {
        return Err(ClickHouseError::syntax(
            "empty statement",
            crate::span::Span::new(0, sql.len()),
        ));
    }
    if segments.len() > 1 {
        let span = segments[1][0].span;
        return Err(ClickHouseError::not_implemented(
            "multi-statement batches",
            span,
        ));
    }
    let mut parser = Parser::new(segments.remove(0));
    let statement = parser.parse_statement()?;
    parser.expect_eof()?;
    Ok(statement)
}

/// Split on top-level `;`. Parentheses protect a `;` inside a nested statement
/// (there is none in W1, but the split must stay correct when W2 adds one).
fn split_segments(tokens: Vec<Token>) -> Vec<Vec<Token>> {
    let mut out = Vec::new();
    let mut current: Vec<Token> = Vec::new();
    let mut depth = 0i32;
    for token in tokens {
        match token.kind {
            TokenKind::Semicolon if depth == 0 => {
                let end = token.span;
                current.push(Token::new(TokenKind::Eof, end, ""));
                out.push(std::mem::take(&mut current));
            }
            TokenKind::LParen => {
                depth += 1;
                current.push(token);
            }
            TokenKind::RParen => {
                depth -= 1;
                current.push(token);
            }
            _ => current.push(token),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// A cursor over one statement's tokens.
pub(crate) struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    pub(crate) fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    pub(crate) fn peek_n(&self, n: usize) -> &Token {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)]
    }

    pub(crate) fn bump(&mut self) -> Token {
        let token = self.peek().clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        token
    }

    pub(crate) fn at_kw(&self, keyword: Keyword) -> bool {
        matches!(self.peek().kind, TokenKind::Keyword(k) if k == keyword)
    }

    /// Case-insensitive match against a word token (identifier or keyword).
    pub(crate) fn at_word(&self, word: &str) -> bool {
        matches!(
            self.peek().kind,
            TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
        ) && self.peek().text.eq_ignore_ascii_case(word)
    }

    pub(crate) fn eat_kw(&mut self, keyword: Keyword) -> bool {
        if self.at_kw(keyword) {
            self.bump();
            true
        } else {
            false
        }
    }

    pub(crate) fn expect_kw(&mut self, keyword: Keyword) -> Result<Token, ClickHouseError> {
        if self.at_kw(keyword) {
            Ok(self.bump())
        } else {
            Err(self.expected(keyword.as_str()))
        }
    }

    pub(crate) fn expect_kind(
        &mut self,
        kind: TokenKind,
        what: &str,
    ) -> Result<Token, ClickHouseError> {
        if self.peek().kind == kind {
            Ok(self.bump())
        } else {
            Err(self.expected(what))
        }
    }

    pub(crate) fn expect_eof(&self) -> Result<(), ClickHouseError> {
        if self.peek().kind == TokenKind::Eof {
            Ok(())
        } else {
            Err(ClickHouseError::syntax(
                format!("unexpected trailing token '{}'", self.peek().text),
                self.peek().span,
            ))
        }
    }

    pub(crate) fn expected(&self, what: &str) -> ClickHouseError {
        ClickHouseError::syntax(
            format!("expected {what}, found '{}'", self.peek().text),
            self.peek().span,
        )
    }

    pub(crate) fn not_implemented(&self, construct: impl std::fmt::Display) -> ClickHouseError {
        ClickHouseError::not_implemented(construct, self.peek().span)
    }

    /// Consume an identifier. A non-reserved keyword is accepted as a name
    /// (ClickHouse keeps most words non-reserved), but its spelling is kept.
    pub(crate) fn expect_ident(&mut self, what: &str) -> Result<Ident, ClickHouseError> {
        let token = self.peek().clone();
        let quoted = match token.kind {
            TokenKind::Ident => false,
            TokenKind::QuotedIdent => true,
            TokenKind::Keyword(_) => false,
            _ => return Err(self.expected(what)),
        };
        self.bump();
        Ok(Ident {
            name: token.text,
            quoted,
            span: token.span,
        })
    }

    pub(crate) fn parse_statement(&mut self) -> Result<Statement<StatementKind>, ClickHouseError> {
        let first = self.peek().clone();
        if matches!(first.kind, TokenKind::Keyword(Keyword::Explain)) {
            let start = self.bump().span;
            let inner = self.parse_statement()?;
            let span = start.join(inner.span);
            return Ok(Statement {
                node: StatementKind::Explain(Box::new(inner)),
                span,
            });
        }
        match first.kind {
            TokenKind::Keyword(Keyword::Create) => stmt::create_table(self),
            TokenKind::Keyword(Keyword::Drop) => stmt::drop_table(self),
            TokenKind::Keyword(Keyword::Insert) => stmt::insert(self),
            TokenKind::Keyword(Keyword::Select) => {
                let select = stmt::select(self)?;
                Ok(Statement {
                    span: select.span,
                    node: StatementKind::Select(select),
                })
            }
            TokenKind::Eof => Err(ClickHouseError::syntax("empty statement", first.span)),
            _ => Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("statement {} is not implemented", first.word_upper()),
                first.span,
            )),
        }
    }
}

/// `[ ident "." ] ident`; a third part is refused `48` (no three-part names in
/// W1 — the ClickHouse form would silently mean a different object).
pub(crate) fn parse_qualified_name(
    parser: &mut Parser,
) -> Result<QualifiedName, ClickHouseError> {
    let first = parser.expect_ident("a name")?;
    let mut span = first.span;
    let mut parts = vec![first];
    while parser.peek().kind == TokenKind::Dot {
        parser.bump();
        if parser.peek().kind == TokenKind::Star {
            return Err(parser.not_implemented("* with a qualifier"));
        }
        let next = parser.expect_ident("a name after '.'")?;
        span = span.join(next.span);
        parts.push(next);
    }
    if parts.len() > 2 {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "a qualified name with more than two parts is not implemented",
            span,
        ));
    }
    Ok(QualifiedName { parts, span })
}

/// Shared literal parse used by `DEFAULT`, `SETTINGS` and `VALUES`.
pub(crate) fn parse_literal(parser: &mut Parser) -> Result<Literal, ClickHouseError> {
    let token = parser.peek().clone();
    match token.kind {
        TokenKind::Integer => {
            parser.bump();
            match crate::lexer::parse_integer(&token.text) {
                Some(value) => Ok(Literal::Integer(value)),
                None => Err(ClickHouseError::bad_arguments(
                    "integer literal out of range",
                    token.span,
                )),
            }
        }
        TokenKind::Float => {
            parser.bump();
            token
                .text
                .parse::<f64>()
                .map(Literal::Float)
                .map_err(|_| ClickHouseError::syntax("malformed float literal", token.span))
        }
        TokenKind::String => {
            parser.bump();
            Ok(Literal::String(token.text))
        }
        TokenKind::Minus => {
            // `-1` is unary minus in the grammar; a negative DEFAULT/SETTINGS
            // literal is folded here because those positions are not expressions.
            parser.bump();
            let next = parser.peek().clone();
            match next.kind {
                TokenKind::Integer => {
                    parser.bump();
                    let value = crate::lexer::parse_integer(&next.text).ok_or_else(|| {
                        ClickHouseError::bad_arguments("integer literal out of range", next.span)
                    })?;
                    Ok(Literal::Integer(-value))
                }
                TokenKind::Float => {
                    parser.bump();
                    let value = next.text.parse::<f64>().map_err(|_| {
                        ClickHouseError::syntax("malformed float literal", next.span)
                    })?;
                    Ok(Literal::Float(-value))
                }
                _ => Err(ClickHouseError::syntax(
                    "expected a number after '-'",
                    next.span,
                )),
            }
        }
        _ if token.text.eq_ignore_ascii_case("NULL") => {
            parser.bump();
            Ok(Literal::Null)
        }
        // ClickHouse spells booleans as bare identifiers; `SETTINGS
        // select_sequential_consistency = true` must reach sema (`T234`).
        _ if token.text.eq_ignore_ascii_case("TRUE") => {
            parser.bump();
            Ok(Literal::Integer(1))
        }
        _ if token.text.eq_ignore_ascii_case("FALSE") => {
            parser.bump();
            Ok(Literal::Integer(0))
        }
        _ => Err(ClickHouseError::syntax("expected a literal", token.span)),
    }
}

/// `48` for a clause the W1 subset excludes, naming the clause. Used after a
/// projection/expression where the next word decides the statement's meaning.
pub(crate) fn refuse_clause(parser: &Parser, word: &str) -> Option<ClickHouseError> {
    const CLAUSES: &[&str] = &[
        "DISTINCT",
        "GROUP",
        "HAVING",
        "JOIN",
        "PREWHERE",
        "ARRAY",
        "FINAL",
        "SAMPLE",
        "WITH",
        "UNION",
        "OVER",
        "INTO",
        "QUALIFY",
        "WINDOW",
        "TTL",
        "AS",
        "ON",
        "ADD",
        "DROP",
        "PROJECTION",
    ];
    let upper = word.to_ascii_uppercase();
    if CLAUSES.iter().any(|clause| *clause == upper) {
        // `GROUP BY` is one clause to a reader; naming only `GROUP` reads as a
        // different keyword.
        let named = if upper == "GROUP" { "GROUP BY" } else { &upper };
        Some(ClickHouseError::not_implemented(
            format!("{named} clause"),
            parser.peek().span,
        ))
    } else {
        None
    }
}
