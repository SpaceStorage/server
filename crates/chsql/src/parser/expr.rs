//! Pratt/recursive-descent expression parser (`contracts/chsql-ast.md` §3).
//!
//! Precedence, tightest first: unary → multiplicative → additive → predicate
//! (comparison/`BETWEEN`/`IN`) → `NOT` → `AND` → `OR`. Every operator or
//! function outside this W1 subset is refused by name: `46` for a function,
//! `48` for an operator or construct.

use crate::ast::{BinaryOp, Expr, Ident, Literal, UnaryOp};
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

    // `ALTER … UPDATE … IN PARTITION p` places the partition clause right
    // after the assignment list. It is not an `IN (...)` membership test, so
    // the assignment expression ends before it.
    if (parser.at_kw(Keyword::In) || parser.at_word("IN"))
        && parser.peek_n(1).text.eq_ignore_ascii_case("PARTITION")
    {
        return Ok(left);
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
            let query = super::stmt::select(parser)?;
            let close = parser.expect_kind(TokenKind::RParen, "')' after the IN subquery")?;
            let span = left
                .span()
                .join(close.span)
                .join(open.span)
                .join(in_span);
            return Ok(Expr::InSubquery {
                expr: Box::new(left),
                subquery: Box::new(query),
                negated,
                span,
            });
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
        let expr = parse_unary(parser)?;
        let span = start.join(expr.span());
        return Ok(Expr::Unary {
            op: UnaryOp::Neg,
            expr: Box::new(expr),
            span,
        });
    }
    let mut expr = parse_primary(parser)?;
    // Postfix `x::T` binds tighter than every binary operator and than unary
    // minus. Chaining (`x::Int32::Nullable(Int32)`) is allowed.
    while parser.peek().kind == TokenKind::DoubleColon {
        let separator = parser.bump().span;
        let ty = super::types::parse_type(parser)?;
        let span = expr.span().join(separator);
        expr = Expr::Cast {
            expr: Box::new(expr),
            ty,
            mode: spacestorage_query::relational::CastMode::Cast,
            span,
        };
    }
    Ok(expr)
}

fn parse_primary(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let token = parser.peek().clone();
    match token.kind {
        TokenKind::Integer | TokenKind::Float | TokenKind::String | TokenKind::Minus => {
            let literal = parse_literal(parser)?;
            Ok(Expr::Literal(literal, token.span))
        }
        TokenKind::LBracket => parse_array_literal(parser),
        TokenKind::LParen => {
            let open = parser.bump().span;
            if parser.at_kw(Keyword::Select) {
                let query = super::stmt::select(parser)?;
                let close = parser.expect_kind(TokenKind::RParen, "')' after the subquery")?;
                return Ok(Expr::Subquery(
                    Box::new(query),
                    open.join(close.span),
                ));
            }
            let first = parse_expr(parser)?;
            if parser.peek().kind == TokenKind::Comma {
                // `(a, b, …)`: a tuple literal. Every element must be a constant
                // so the value can be stored as one `LiteralValue` (`T166`).
                let mut items = vec![constant_literal(first)?];
                while parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    items.push(constant_literal(parse_expr(parser)?)?);
                }
                let close = parser.expect_kind(TokenKind::RParen, "')' after the tuple")?;
                return Ok(Expr::Literal(Literal::Tuple(items), open.join(close.span)));
            }
            let close = parser.expect_kind(TokenKind::RParen, "')'")?;
            // The parenthesised expression keeps the inner value; the wider span
            // is only used for diagnostics, so attach it to a transparent unary
            // node only when the inner node already has a span of its own.
            let _ = open.join(close.span);
            Ok(first)
        }
        TokenKind::LBrace => {
            let open = parser.bump().span;
            let name = parser.expect_ident("a parameter name")?;
            parser.expect_kind(TokenKind::Colon, "':' after the parameter name")?;
            let ty = super::types::parse_type(parser)?;
            let close = parser.expect_kind(TokenKind::RBrace, "'}' after the parameter type")?;
            Ok(Expr::Parameter {
                name,
                ty,
                span: open.join(close.span),
            })
        }
        TokenKind::Keyword(Keyword::Exists) if parser.peek_n(1).kind == TokenKind::LParen => {            let start = parser.bump().span;
            parser.expect_kind(TokenKind::LParen, "'(' after EXISTS")?;
            if !parser.at_kw(Keyword::Select) {
                return Err(parser.expected("SELECT after EXISTS"));
            }
            let query = super::stmt::select(parser)?;
            let close = parser.expect_kind(TokenKind::RParen, "')' after EXISTS")?;
            Ok(Expr::Exists {
                subquery: Box::new(query),
                negated: false,
                span: start.join(close.span),
            })
        }
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_) => {
            if token.text.eq_ignore_ascii_case("NULL") {
                parser.bump();
                return Ok(Expr::Literal(Literal::Null, token.span));
            }
            let name = parse_qualified_name(parser)?;
            if parser.peek().kind == TokenKind::LParen {
                if name.database().is_some() {
                    return Err(ClickHouseError::at(
                        UNKNOWN_FUNCTION,
                        format!("unknown function {}", name.table()),
                        name.span,
                    ));
                }
                // `CAST(expr AS Type)` / `CAST(expr, 'Type')` has a dedicated
                // grammar: the second argument is a type name, not an
                // expression (`025` FR-CH-057).
                if name.table().eq_ignore_ascii_case("CAST") {
                    parser.bump(); // '('
                    let inner = parse_expr(parser)?;
                    let ty = if parser.eat_kw(Keyword::As) {
                        super::types::parse_type(parser)?
                    } else if parser.peek().kind == TokenKind::Comma {
                        parser.bump();
                        let literal_span = parser.peek().span;
                        let literal = parse_literal(parser)?;
                        let text = match literal {
                            Literal::String(text) => text,
                            _ => {
                                return Err(ClickHouseError::at(
                                    crate::refusal::BAD_ARGUMENTS,
                                    "CAST type argument must be a string literal",
                                    literal_span,
                                ))
                            }
                        };
                        super::types::parse_type_text(&text, literal_span)?
                    } else {
                        return Err(parser.expected("AS <type> or ', ''<type>''' in CAST"));
                    };
                    let close =
                        parser.expect_kind(TokenKind::RParen, "')' after CAST")?;
                    return Ok(Expr::Cast {
                        expr: Box::new(inner),
                        ty,
                        mode: spacestorage_query::relational::CastMode::Cast,
                        span: name.span.join(close.span),
                    });
                }
                let open = parser.bump().span;
                let mut params = Vec::new();
                let (mut args, mut distinct, mut star) =
                    parse_call_arguments(parser, name.table().eq_ignore_ascii_case("count"))?;
                let mut close =
                    parser.expect_kind(TokenKind::RParen, "')' after the function arguments")?;
                // A second parenthesis list is the ClickHouse aggregate
                // parameter form, e.g. `groupArray(N)(x)` (`T143`). The first
                // list is then the parameter list and the second the arguments.
                if parser.peek().kind == TokenKind::LParen {
                    if star || distinct {
                        return Err(ClickHouseError::at(
                            UNKNOWN_FUNCTION,
                            format!(
                                "function {}(*) cannot also take aggregate parameters",
                                name.table()
                            ),
                            name.span,
                        ));
                    }
                    params = std::mem::take(&mut args);
                    parser.bump();
                    (args, distinct, star) =
                        parse_call_arguments(parser, name.table().eq_ignore_ascii_case("count"))?;
                    close = parser.expect_kind(
                        TokenKind::RParen,
                        "')' after the function arguments",
                    )?;
                }
                if star && !name.table().eq_ignore_ascii_case("count") {
                    return Err(ClickHouseError::at(
                        UNKNOWN_FUNCTION,
                        format!("unknown function {}(*)", name.table()),
                        name.span,
                    ));
                }
                let span = name.span.join(close.span).join(open);
                let over = if parser.at_word("OVER") {
                    Some(parse_window_spec(parser)?)
                } else {
                    None
                };
                return Ok(Expr::Function {
                    name: Ident {
                        name: name.table().to_string(),
                        quoted: false,
                        span: name.span,
                    },
                    params,
                    args,
                    distinct,
                    over,
                    span,
                });
            }
            Ok(Expr::Column(name))
        }
        _ => Err(parser.expected("an expression")),
    }
}

fn parse_call_arguments(
    parser: &mut Parser,
    allow_star: bool,
) -> Result<(Vec<Expr>, bool, bool), ClickHouseError> {
    let distinct = parser.eat_kw(Keyword::Distinct);
    let mut args = Vec::new();
    let mut star = false;
    if parser.peek().kind == TokenKind::Star {
        if !allow_star {
            return Err(ClickHouseError::at(
                UNKNOWN_FUNCTION,
                "only count(*) accepts *",
                parser.peek().span,
            ));
        }
        parser.bump();
        star = true;
    } else if parser.peek().kind != TokenKind::RParen {
        loop {
            args.push(parse_expr(parser)?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    Ok((args, distinct, star))
}

fn parse_array_literal(parser: &mut Parser) -> Result<Expr, ClickHouseError> {
    let open = parser.bump().span;
    let mut items = Vec::new();
    if parser.peek().kind != TokenKind::RBracket {
        loop {
            items.push(constant_literal(parse_expr(parser)?)?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    let close = parser.expect_kind(TokenKind::RBracket, "']' after the array literal")?;
    Ok(Expr::Literal(Literal::Array(items), open.join(close.span)))
}

fn constant_literal(expr: Expr) -> Result<Literal, ClickHouseError> {
    match expr {
        Expr::Literal(literal, _) => Ok(literal),
        other => Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "a composite literal element must be a constant",
            other.span(),
        )),
    }
}

/// `OVER (PARTITION BY … ORDER BY … [ROWS|RANGE …])` (`FR-CH-011`). A named
/// window (`OVER w`) is refused by name because no `WINDOW` clause exists yet.
fn parse_window_spec(parser: &mut Parser) -> Result<crate::ast::WindowSpec, ClickHouseError> {
    let over = parser.bump().span;
    if parser.peek().kind != TokenKind::LParen {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "a named window is not implemented; use OVER (...)",
            over,
        ));
    }
    parser.bump();
    let mut partition_by = Vec::new();
    if parser.at_kw(Keyword::Partition) && parser.peek_n(1).text.eq_ignore_ascii_case("BY") {
        parser.bump();
        parser.bump();
        loop {
            partition_by.push(parse_expr(parser)?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    let order_by = if parser.at_kw(Keyword::Order) && parser.peek_n(1).text.eq_ignore_ascii_case("BY")
    {
        parser.bump();
        parser.bump();
        super::stmt::parse_order_items(parser)?
    } else {
        Vec::new()
    };
    let frame = if parser.at_word("ROWS") || parser.at_word("RANGE") {
        Some(parse_window_frame(parser)?)
    } else {
        None
    };
    parser.expect_kind(TokenKind::RParen, "')' after the window specification")?;
    Ok(crate::ast::WindowSpec {
        partition_by,
        order_by,
        frame,
    })
}

fn parse_window_frame(parser: &mut Parser) -> Result<crate::ast::WindowFrame, ClickHouseError> {
    use crate::ast::{WindowFrame, WindowFrameBound, WindowFrameKind};
    let kind = if parser.at_word("ROWS") {
        parser.bump();
        WindowFrameKind::Rows
    } else {
        parser.bump();
        WindowFrameKind::Range
    };
    let between = parser.at_word("BETWEEN");
    if between {
        parser.bump();
    }
    let start = parse_frame_bound(parser, kind)?;
    let end = if between {
        if !parser.at_word("AND") {
            return Err(parser.expected("AND in a window frame"));
        }
        parser.bump();
        parse_frame_bound(parser, kind)?
    } else {
        WindowFrameBound::CurrentRow
    };
    Ok(WindowFrame { kind, start, end })
}

fn parse_frame_bound(
    parser: &mut Parser,
    kind: crate::ast::WindowFrameKind,
) -> Result<crate::ast::WindowFrameBound, ClickHouseError> {
    use crate::ast::{WindowFrameBound, WindowFrameKind};
    if parser.at_word("UNBOUNDED") {
        parser.bump();
        if parser.at_word("PRECEDING") {
            parser.bump();
            return Ok(WindowFrameBound::UnboundedPreceding);
        }
        if parser.at_word("FOLLOWING") {
            parser.bump();
            return Ok(WindowFrameBound::UnboundedFollowing);
        }
        return Err(parser.expected("PRECEDING or FOLLOWING after UNBOUNDED"));
    }
    if parser.at_word("CURRENT") {
        parser.bump();
        if !parser.at_word("ROW") {
            return Err(parser.expected("ROW after CURRENT"));
        }
        parser.bump();
        return Ok(WindowFrameBound::CurrentRow);
    }
    let token = parser.peek().clone();
    if token.kind == TokenKind::Integer {
        if kind == WindowFrameKind::Range {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a numeric RANGE frame offset is not implemented; use ROWS",
                token.span,
            ));
        }
        parser.bump();
        let value = crate::lexer::parse_integer(&token.text)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or_else(|| {
                ClickHouseError::at(
                    crate::refusal::BAD_ARGUMENTS,
                    "window frame offset is out of range",
                    token.span,
                )
            })?;
        if parser.at_word("PRECEDING") {
            parser.bump();
            return Ok(WindowFrameBound::Preceding(value));
        }
        if parser.at_word("FOLLOWING") {
            parser.bump();
            return Ok(WindowFrameBound::Following(value));
        }
        return Err(parser.expected("PRECEDING or FOLLOWING after the frame offset"));
    }
    Err(parser.expected("a window frame bound"))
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
