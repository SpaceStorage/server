//! `CREATE TABLE` / `DROP TABLE` / `INSERT` / `SELECT` (`contracts/chsql-ast.md` §3).
//!
//! Every clause the W1 subset excludes is refused by name at the point the
//! parser sees it (`48`), and every `SETTINGS` key outside the documented
//! allowlist is `36 BAD_ARGUMENTS` naming the key (M10).

use crate::ast::*;
use crate::refusal::{ClickHouseError, BAD_ARGUMENTS, NOT_IMPLEMENTED, SYNTAX_ERROR};
use crate::token::{Keyword, TokenKind};

use super::expr::parse_expr;
use super::types::parse_type;
use super::{parse_literal, parse_qualified_name, refuse_clause, Parser};

const DDL_SETTINGS: &[&str] = &["INDEX_GRANULARITY", "SPACESTORAGE_READ_CONSISTENCY"];
const SELECT_SETTINGS: &[&str] = &[
    "INDEX_GRANULARITY",
    "SPACESTORAGE_READ_CONSISTENCY",
    "SELECT_SEQUENTIAL_CONSISTENCY",
];

pub(crate) fn create_table(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Create)?.span;
    parser.expect_kw(Keyword::Table)?;

    let if_not_exists = if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Not)?;
        parser.expect_kw(Keyword::Exists)?;
        true
    } else {
        false
    };

    let name = parse_qualified_name(parser)?;
    parser.expect_kind(TokenKind::LParen, "'(' after the table name")?;

    let mut columns = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            columns.push(parse_column_def(parser)?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    parser.expect_kind(TokenKind::RParen, "')' after the column list")?;

    parser.expect_kw(Keyword::Engine)?;
    parser.expect_kind(TokenKind::Eq, "'=' after ENGINE")?;
    let engine_token = parser.peek().clone();
    if !matches!(
        engine_token.kind,
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
    ) {
        return Err(parser.expected("an engine name"));
    }
    parser.bump();
    if !engine_token.text.eq_ignore_ascii_case("MergeTree") {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!("engine {} is not implemented", engine_token.text),
            engine_token.span,
        ));
    }
    parser.expect_kind(TokenKind::LParen, "'(' after the engine name")?;
    if parser.peek().kind != TokenKind::RParen {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "MergeTree engine arguments are not implemented",
            parser.peek().span,
        ));
    }
    let engine_close = parser.expect_kind(TokenKind::RParen, "')' after the engine")?;

    let partition_by = if parser.eat_kw(Keyword::Partition) {
        parser.expect_kw(Keyword::By)?;
        Some(parse_partition_expr(parser)?)
    } else {
        None
    };

    parser.expect_kw(Keyword::Order)?;
    parser.expect_kw(Keyword::By)?;
    let order_by = parse_order_expr(parser)?;

    let primary_key = if parser.eat_kw(Keyword::Primary) {
        parser.expect_kw(Keyword::Key)?;
        Some(parse_order_expr(parser)?)
    } else {
        None
    };

    let settings = if parser.eat_kw(Keyword::Settings) {
        parse_settings(parser, DDL_SETTINGS)?
    } else {
        Vec::new()
    };

    if let Some(error) = refuse_clause(parser, &parser.peek().text) {
        return Err(error);
    }

    let span = start
        .join(name.span)
        .join(engine_close.span)
        .join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::CreateTable(CreateTable {
            if_not_exists,
            name,
            columns,
            engine: EngineClause {
                name: engine_token.text,
                span: engine_token.span,
            },
            partition_by,
            order_by,
            primary_key,
            settings,
            span,
        }),
        span,
    })
}

fn parse_column_def(parser: &mut Parser) -> Result<ColumnDef, ClickHouseError> {
    let name = parser.expect_ident("a column name")?;
    let ty = parse_type(parser)?;

    let default = if parser.eat_kw(Keyword::Default) {
        if !matches!(
            parser.peek().kind,
            TokenKind::Integer
                | TokenKind::Float
                | TokenKind::String
                | TokenKind::Minus
        ) && !parser.peek().text.eq_ignore_ascii_case("NULL")
        {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a DEFAULT expression is not implemented",
                parser.peek().span,
            ));
        }
        let literal = parse_literal(parser)?;
        // A literal is the whole of W0 DEFAULT support. Anything past it is an
        // expression (`DEFAULT 1 + 1`) and stays a refusal, not a parse error.
        if !matches!(
            parser.peek().kind,
            TokenKind::Comma | TokenKind::RParen | TokenKind::Eof | TokenKind::Keyword(Keyword::Comment)
        ) {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a DEFAULT expression is not implemented",
                parser.peek().span,
            ));
        }
        Some(literal)
    } else if parser.at_word("MATERIALIZED") || parser.at_word("ALIAS") {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "the {} column modifier is not implemented",
                parser.peek().text
            ),
            parser.peek().span,
        ));
    } else {
        None
    };

    let comment = if parser.eat_kw(Keyword::Comment) {
        let token = parser.peek().clone();
        if token.kind != TokenKind::String {
            return Err(parser.expected("a column comment string"));
        }
        parser.bump();
        Some(token.text)
    } else {
        None
    };

    let span = name.span.join(parser.peek().span);
    Ok(ColumnDef {
        name,
        ty,
        default,
        comment,
        span,
    })
}

fn parse_partition_expr(parser: &mut Parser) -> Result<PartitionExpr, ClickHouseError> {
    let token = parser.peek().clone();
    let is_function_form = matches!(
        parser.peek_n(1).kind,
        TokenKind::LParen
    ) && (token.text.eq_ignore_ascii_case("toYYYYMM")
        || token.text.eq_ignore_ascii_case("toYYYYMMDD"));

    if is_function_form {
        parser.bump();
        parser.expect_kind(TokenKind::LParen, "'(' after the partition function")?;
        let column = parser.expect_ident("a partition column")?;
        parser.expect_kind(TokenKind::RParen, "')' after the partition column")?;
        return Ok(if token.text.eq_ignore_ascii_case("toYYYYMM") {
            PartitionExpr::ToYYYYMM(column)
        } else {
            PartitionExpr::ToYYYYMMDD(column)
        });
    }

    if matches!(
        token.kind,
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
    ) {
        let column = parser.expect_ident("a partition column")?;
        if !at_order_boundary(parser) {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a PARTITION BY expression is not implemented",
                parser.peek().span,
            ));
        }
        return Ok(PartitionExpr::Column(column));
    }

    Err(ClickHouseError::at(
        NOT_IMPLEMENTED,
        "a PARTITION BY expression is not implemented",
        token.span,
    ))
}

fn parse_order_expr(parser: &mut Parser) -> Result<Vec<Ident>, ClickHouseError> {
    if parser.peek().kind == TokenKind::LParen {
        parser.bump();
        let mut keys = Vec::new();
        if parser.peek().kind != TokenKind::RParen {
            loop {
                keys.push(parser.expect_ident("an ORDER BY column")?);
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
        }
        parser.expect_kind(TokenKind::RParen, "')' after the ORDER BY column list")?;
        return Ok(keys);
    }

    let column = parser.expect_ident("an ORDER BY column")?;
    if !at_order_boundary(parser) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "an ORDER BY expression is not implemented",
            parser.peek().span,
        ));
    }
    Ok(vec![column])
}

/// The words that may follow an `ORDER BY` / `PRIMARY KEY` column list.
fn at_order_boundary(parser: &Parser) -> bool {
    matches!(parser.peek().kind, TokenKind::Eof)
        || matches!(parser.peek().kind, TokenKind::Semicolon)
        || parser.at_kw(Keyword::Primary)
        || parser.at_kw(Keyword::Settings)
        || parser.at_kw(Keyword::Order)
        || parser.at_kw(Keyword::Partition)
        || parser.at_kw(Keyword::Engine)
        || parser.at_word("TTL")
}

fn parse_settings(
    parser: &mut Parser,
    allowlist: &[&str],
) -> Result<Vec<Setting>, ClickHouseError> {
    let mut settings: Vec<Setting> = Vec::new();
    loop {
        let name = parser.expect_ident("a setting name")?;
        let upper = name.name.to_ascii_uppercase();
        if !allowlist.contains(&upper.as_str()) {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!("setting {} is not supported", name.name),
                name.span,
            ));
        }
        if settings
            .iter()
            .any(|setting| setting.name.name.eq_ignore_ascii_case(&name.name))
        {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!("setting {} is specified twice", name.name),
                name.span,
            ));
        }
        parser.expect_kind(TokenKind::Eq, "'=' after the setting name")?;
        let value = parse_literal(parser)?;
        let span = name.span.join(parser.peek().span);
        settings.push(Setting { name, value, span });
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    Ok(settings)
}

pub(crate) fn drop_table(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Drop)?.span;
    parser.expect_kw(Keyword::Table)?;
    let if_exists = if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Exists)?;
        true
    } else {
        false
    };
    let name = parse_qualified_name(parser)?;
    let sync = parser.eat_kw(Keyword::Sync);
    let span = start.join(name.span).join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::DropTable(DropTable {
            if_exists,
            name,
            sync,
            span,
        }),
        span,
    })
}

pub(crate) fn insert(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Insert)?.span;
    parser.expect_kw(Keyword::Into)?;
    let table = parse_qualified_name(parser)?;

    let columns = if parser.peek().kind == TokenKind::LParen {
        parser.bump();
        let mut columns = Vec::new();
        if parser.peek().kind != TokenKind::RParen {
            loop {
                columns.push(parser.expect_ident("a column name")?);
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
        }
        parser.expect_kind(TokenKind::RParen, "')' after the column list")?;
        Some(columns)
    } else {
        None
    };

    let source = if parser.eat_kw(Keyword::Values) {
        let mut rows = Vec::new();
        loop {
            parser.expect_kind(TokenKind::LParen, "'(' at the start of a VALUES row")?;
            let mut row = Vec::new();
            if parser.peek().kind != TokenKind::RParen {
                loop {
                    row.push(parse_expr(parser)?);
                    if parser.peek().kind == TokenKind::Comma {
                        parser.bump();
                        continue;
                    }
                    break;
                }
            }
            parser.expect_kind(TokenKind::RParen, "')' after a VALUES row")?;
            rows.push(row);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
        InsertSource::Values(rows)
    } else if parser.at_kw(Keyword::Select) {
        InsertSource::Select(Box::new(select(parser)?))
    } else if parser.at_kw(Keyword::Format) {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "INSERT ... FORMAT is not implemented",
            parser.peek().span,
        ));
    } else {
        return Err(parser.expected("VALUES or SELECT"));
    };

    let span = start.join(table.span).join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::Insert(Insert {
            table,
            columns,
            source,
            span,
        }),
        span,
    })
}

pub(crate) fn select(parser: &mut Parser) -> Result<Select, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Select)?.span;

    let mut projection = Vec::new();
    loop {
        if let Some(err) = refuse_clause(parser, &parser.peek().text) {
            return Err(err);
        }
        projection.push(parse_projection(parser)?);
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }

    if !parser.at_kw(Keyword::From) {
        if let Some(err) = refuse_clause(parser, &parser.peek().text) {
            return Err(err);
        }
        return Err(parser.expected("FROM"));
    }
    parser.expect_kw(Keyword::From)?;
    // A derived table is out of scope; name it rather than reporting a bare
    // "expected a name".
    if parser.peek().kind == TokenKind::LParen {
        return Err(ClickHouseError::at(
            SYNTAX_ERROR,
            "a FROM subquery is not implemented",
            parser.peek().span,
        ));
    }
    let from = parse_qualified_name(parser)?;
    // `FROM url(...)` is a table function: refused by name, never opened.
    if parser.peek().kind == TokenKind::LParen {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!("table function {} is not implemented", from.table()),
            parser.peek().span,
        ));
    }

    let filter = if parser.eat_kw(Keyword::Where) {
        Some(parse_expr(parser)?)
    } else {
        None
    };

    check_clause(parser, Keyword::Where)?;

    let order_by = if parser.eat_kw(Keyword::Order) {
        parser.expect_kw(Keyword::By)?;
        parse_order_items(parser)?
    } else {
        Vec::new()
    };

    let (limit, offset) = if parser.eat_kw(Keyword::Limit) {
        let limit = parse_u64_literal(parser, "LIMIT")?;
        let offset = if parser.eat_kw(Keyword::Offset) {
            Some(parse_u64_literal(parser, "OFFSET")?)
        } else {
            None
        };
        (Some(limit), offset)
    } else {
        // `OFFSET` without `LIMIT` is a semantic mistake, and the contract
        // reports it as `36` naming the clause rather than a syntax error.
        if parser.at_kw(Keyword::Offset) {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "OFFSET is not implemented without LIMIT",
                parser.peek().span,
            ));
        }
        (None, None)
    };

    let settings = if parser.eat_kw(Keyword::Settings) {
        parse_settings(parser, SELECT_SETTINGS)?
    } else {
        Vec::new()
    };

    let format = if parser.eat_kw(Keyword::Format) {
        let token = parser.peek().clone();
        if !matches!(
            token.kind,
            TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
        ) {
            return Err(parser.expected("a FORMAT name"));
        }
        parser.bump();
        match Format::parse(&token.text) {
            Some(format) => Some(format),
            None => {
                return Err(ClickHouseError::at(
                    NOT_IMPLEMENTED,
                    format!("format {} is not implemented", token.text),
                    token.span,
                ));
            }
        }
    } else {
        None
    };

    let span = start.join(from.span).join(parser.peek().span);
    Ok(Select {
        projection,
        from,
        filter,
        order_by,
        limit,
        offset,
        settings,
        format,
        span,
    })
}

fn parse_projection(parser: &mut Parser) -> Result<SelectItem, ClickHouseError> {
    if parser.peek().kind == TokenKind::Star {
        parser.bump();
        return Ok(SelectItem::Wildcard);
    }
    let name = parser.expect_ident("a column name or *")?;
    if parser.peek().kind == TokenKind::LParen {
        return Err(ClickHouseError::at(
            crate::refusal::UNKNOWN_FUNCTION,
            format!("unknown function {}", name.name),
            name.span,
        ));
    }
    if parser.peek().kind == TokenKind::Dot {
        parser.bump();
        if parser.peek().kind == TokenKind::Star {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a qualified wildcard t.* is not implemented",
                parser.peek().span,
            ));
        }
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "a qualified projection column is not implemented",
            parser.peek().span,
        ));
    }
    let alias = if parser.eat_kw(Keyword::As) {
        Some(parser.expect_ident("an alias")?)
    } else {
        None
    };
    Ok(SelectItem::Column { name, alias })
}

fn parse_order_items(parser: &mut Parser) -> Result<Vec<OrderItem>, ClickHouseError> {
    let mut items = Vec::new();
    loop {
        let token = parser.peek().clone();
        if token.kind == TokenKind::Integer {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "ORDER BY an ordinal is not implemented",
                token.span,
            ));
        }
        let column = parser.expect_ident("an ORDER BY column")?;
        let direction = if parser.eat_kw(Keyword::Asc) {
            Direction::Asc
        } else if parser.eat_kw(Keyword::Desc) {
            Direction::Desc
        } else {
            Direction::Asc
        };
        let nulls = if parser.eat_kw(Keyword::Nulls) {
            if parser.eat_kw(Keyword::First) {
                NullsOrder::First
            } else if parser.eat_kw(Keyword::Last) {
                NullsOrder::Last
            } else {
                return Err(parser.expected("FIRST or LAST after NULLS"));
            }
        } else {
            NullsOrder::Default
        };
        let span = column.span.join(parser.peek().span);
        items.push(OrderItem {
            column,
            direction,
            nulls,
            span,
        });
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    Ok(items)
}

fn parse_u64_literal(parser: &mut Parser, clause: &str) -> Result<u64, ClickHouseError> {
    let token = parser.peek().clone();
    if token.kind == TokenKind::Minus {
        parser.bump();
        return Err(ClickHouseError::syntax(
            format!("{clause} must not be negative"),
            token.span,
        ));
    }
    if token.kind != TokenKind::Integer {
        return Err(parser.expected("an integer"));
    }
    parser.bump();
    let value = crate::lexer::parse_integer(&token.text).ok_or_else(|| {
        ClickHouseError::at(BAD_ARGUMENTS, format!("{clause} is out of range"), token.span)
    })?;
    u64::try_from(value).map_err(|_| {
        ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("{clause} {} is out of range", token.text),
            token.span,
        )
    })
}

/// Refuse one of the W1-excluded clauses by name when it appears where an
/// optional clause could start.
fn check_clause(parser: &Parser, stop: Keyword) -> Result<(), ClickHouseError> {
    if parser.at_kw(stop) {
        return Ok(());
    }
    match refuse_clause(parser, &parser.peek().text) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Reserved for symmetry with `refuse_clause`; `IS`/`LIKE` are handled in the
/// expression parser where they can be named as operators.
#[allow(dead_code)]
fn is_syntax(message: &str, parser: &Parser) -> ClickHouseError {
    ClickHouseError::at(SYNTAX_ERROR, message, parser.peek().span)
}
