//! Pratt/recursive-descent expression parser (`contracts/chsql-ast.md` §3).
//!
//! Precedence, tightest first: unary → multiplicative → additive → predicate
//! (comparison/`BETWEEN`/`IN`) → `NOT` → `AND` → `OR`. Every operator or
//! function outside this W1 subset is refused by name: `46` for a function,
//! `48` for an operator or construct.

use crate::ast::{BinaryOp, Expr, Literal, UnaryOp};
use crate::refusal::{ClickHouseError, NOT_IMPLEMENTED, UNKNOWN_FUNCTION};
use crate::token::{Keyword, TokenKind};

use super::{parse_literal, parse_qualified_name, Parser};

pub(crate) fn parse_expr(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    parse_or(parser)
}

fn parse_or(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let mut left = parse_and(parser)?;
    while parser.eat_kw(Keyword::Or) {
        let right = parse_and(parser)?;
        let span = left.span().join(right.span());
        left = Expr::Binary {
            op: BinaryOp::Or,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_and(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let mut left = parse_not(parser)?;
    while parser.eat_kw(Keyword::And) {
        let right = parse_not(parser)?;
        let span = left.span().join(right.span());
        left = Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_not(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    if parser.at_kw(Keyword::Not) {
        let start = parser.bump().span;
        let expr = parse_predicate(parser)?;
        let span = start.join(expr.span());
        return Ok(Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(expr),
            span,
        });
    }
    parse_predicate(parser)
}

fn parse_predicate(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let left = parse_additive(parser)?;

    if let Some(op) = comparison_op(&parser.peek().kind) {
        parser.bump();
        let right = parse_additive(parser)?;
        let span = left.span().join(right.span());
        return Ok(Expr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            span,
        });
    }

    if parser.at_word("IS") {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "the IS NULL operator is not implemented",
            parser.peek().span,
        ));
    }
    if let Some(op) = string_operator(parser.peek().text.as_str()) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!("the {op} operator is not implemented"),
            parser.peek().span,
        ));
    }

    let negated = if parser.at_kw(Keyword::Not)
        && (parser.peek_n(1).text.eq_ignore_ascii_case("BETWEEN")
            || parser.peek_n(1).text.eq_ignore_ascii_case("IN"))
    {
        parser.bump();
        true
    } else {
        false
    };

    if parser.at_kw(Keyword::Between) || parser.at_word("BETWEEN") {
        let between = parser.bump().span;
        let low = parse_additive(parser)?;
        parser.expect_kw(Keyword::And)?;
        let high = parse_additive(parser)?;
        let span = left.span().join(high.span()).join(between);
        return Ok(Expr::Between {
            expr: Box::new(left),
            low: Box::new(low),
            high: Box::new(high),
            negated,
            span,
        });
    }

    if parser.at_kw(Keyword::In) || parser.at_word("IN") {
        let in_span = parser.bump().span;
        let open = parser.expect_kind(TokenKind::LParen, "'(' after IN")?;
        if parser.at_kw(Keyword::Select) {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a subquery is not implemented",
                parser.peek().span,
            ));
        }
        let mut list = Vec::new();
        if parser.peek().kind != TokenKind::RParen {
            loop {
                list.push(parse_additive(parser)?);
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
        }
        let close = parser.expect_kind(TokenKind::RParen, "')' after the IN list")?;
        let span = left
            .span()
            .join(close.span)
            .join(open.span)
            .join(in_span);
        return Ok(Expr::InList {
            expr: Box::new(left),
            list,
            negated,
            span,
        });
    }

    if negated {
        // `NOT` was consumed but the word after it was not BETWEEN/IN.
        return Err(ClickHouseError::syntax(
            "expected BETWEEN or IN after NOT",
            parser.peek().span,
        ));
    }
    Ok(left)
}

fn parse_additive(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let mut left = parse_multiplicative(parser)?;
    loop {
        let op = match parser.peek().kind {
            TokenKind::Plus => BinaryOp::Add,
            TokenKind::Minus => BinaryOp::Sub,
            _ => break,
        };
        parser.bump();
        let right = parse_multiplicative(parser)?;
        let span = left.span().join(right.span());
        left = Expr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_multiplicative(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let mut left = parse_unary(parser)?;
    loop {
        let op = match parser.peek().kind {
            TokenKind::Star => BinaryOp::Mul,
            TokenKind::Slash => BinaryOp::Div,
            TokenKind::Percent => BinaryOp::Mod,
            _ => break,
        };
        parser.bump();
        let right = parse_unary(parser)?;
        let span = left.span().join(right.span());
        left = Expr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_unary(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    if parser.peek().kind == TokenKind::Minus {
        let start = parser.bump().span;
        let expr = parse_primary(parser)?;
        let span = start.join(expr.span());
        return Ok(Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(expr),
            span,
        });
    }
    parse_primary(parser)
}

fn parse_primary(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let token = parser.peek().clone();
    match token.kind {
        TokenKind::Integer | TokenKind::Float | TokenKind::String | TokenKind::Minus => {
            let literal = parse_literal(parser)?;
            Ok(Expr::Literal(literal, token.span))
        }
        TokenKind::LParen => {
            let open = parser.bump().span;
            if parser.at_kw(Keyword::Select) {
                return Err(ClickHouseError::at(
                    NOT_IMPLEMENTED,
                    "a subquery is not implemented",
                    parser.peek().span,
                ));
            }
            let inner = parse_expr(parser)?;
            let close = parser.expect_kind(TokenKind::RParen, "')'")?;
            // The parenthesised expression keeps the inner value; the wider span
            // is only used for diagnostics, so attach it to a transparent unary
            // node only when the inner node already has a span of its own.
            let _ = open.join(close.span);
            Ok(inner)
        }
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_) => {
            if token.text.eq_ignore_ascii_case("NULL") {
                parser.bump();
                return Ok(Expr::Literal(Literal::Null, token.span));
            }
            let name = parse_qualified_name(parser)?;
            if parser.peek().kind == TokenKind::LParen {
                return Err(ClickHouseError::at(
                    UNKNOWN_FUNCTION,
                    format!("unknown function {}", name.table()),
                    name.span,
                ));
            }
            Ok(Expr::Column(name))
        }
        _ => Err(parser.expected("an expression")),
    }
}

fn comparison_op(kind: &TokenKind) -> Option<BinaryOp> {
    match kind {
        TokenKind::Eq => Some(BinaryOp::Eq),
        TokenKind::NotEq => Some(BinaryOp::NotEq),
        TokenKind::Lt => Some(BinaryOp::Lt),
        TokenKind::LtEq => Some(BinaryOp::LtEq),
        TokenKind::Gt => Some(BinaryOp::Gt),
        TokenKind::GtEq => Some(BinaryOp::GtEq),
        _ => None,
    }
}

fn string_operator(word: &str) -> Option<&'static str> {
    match word.to_ascii_uppercase().as_str() {
        "LIKE" => Some("LIKE"),
        "ILIKE" => Some("ILIKE"),
        "REGEXP" => Some("REGEXP"),
        _ => None,
    }
}
