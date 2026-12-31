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

const DDL_SETTINGS: &[&str] = &[
    "INDEX_GRANULARITY",
    "SPACESTORAGE_READ_CONSISTENCY",
    "SPACESTORAGE_ENCRYPTED",
    "TTL_TIMEZONE",
];

/// `ON CLUSTER <name>` (`FR-CH-020/135`), accepted at the ClickHouse position
/// for every supported DDL. The clause is an execution directive, so it lives
/// outside the stored table definition; the caller routes it through the
/// control plane instead of executing it locally.
fn parse_on_cluster(parser: &mut Parser) -> Result<Option<Ident>, ClickHouseError> {
    if !parser.at_word("ON") {
        return Ok(None);
    }
    parser.bump();
    if !parser.eat_word("CLUSTER") {
        return Err(parser.expected("CLUSTER after ON"));
    }
    Ok(Some(parser.expect_ident("a cluster name")?))
}
const SELECT_SETTINGS: &[&str] = &[
    "INDEX_GRANULARITY",
    "SPACESTORAGE_READ_CONSISTENCY",
    "SPACESTORAGE_READ_CONSISTENCY_TIMEOUT_MS",
    "SELECT_SEQUENTIAL_CONSISTENCY",
    "SPACESTORAGE_MAX_RESULT_ROWS",
    "SPACESTORAGE_OPTIMIZE_JOIN_ORDER",
    "SPACESTORAGE_MAX_CONCURRENT_QUERIES",
    "SPACESTORAGE_MAX_CONCURRENT_QUERIES_PER_NAMESPACE",
    "SPACESTORAGE_MAX_MEMORY_BYTES",
    "SPACESTORAGE_INSERT_QUORUM",
    "SPACESTORAGE_SKIP_UNAVAILABLE_SHARDS",
    "SPACESTORAGE_MAX_UNAVAILABLE_SHARDS",
    "SPACESTORAGE_DISTRIBUTED_SHARD_TIMEOUT_MS",
    "SPACESTORAGE_DISTRIBUTED_READ_RETRIES",
    "SPACESTORAGE_DISTRIBUTED_MAX_IN_FLIGHT_SHARDS",
];
const SESSION_SETTINGS: &[&str] = &[
    "INDEX_GRANULARITY",
    "SPACESTORAGE_READ_CONSISTENCY",
    "SPACESTORAGE_READ_CONSISTENCY_TIMEOUT_MS",
    "SELECT_SEQUENTIAL_CONSISTENCY",
    "SPACESTORAGE_MAX_RESULT_ROWS",
    "SPACESTORAGE_OPTIMIZE_JOIN_ORDER",
    "SPACESTORAGE_MAX_CONCURRENT_QUERIES",
    "SPACESTORAGE_MAX_CONCURRENT_QUERIES_PER_NAMESPACE",
    "SPACESTORAGE_MAX_MEMORY_BYTES",
    "SPACESTORAGE_INSERT_QUORUM",
    "SPACESTORAGE_SKIP_UNAVAILABLE_SHARDS",
    "SPACESTORAGE_MAX_UNAVAILABLE_SHARDS",
    "SPACESTORAGE_DISTRIBUTED_SHARD_TIMEOUT_MS",
    "SPACESTORAGE_DISTRIBUTED_READ_RETRIES",
    "SPACESTORAGE_DISTRIBUTED_MAX_IN_FLIGHT_SHARDS",
];

/// `SHOW …` (`FR-CH-017`). Every documented form is explicit; an unknown form is
/// `48` naming what was asked for.
pub(crate) fn show(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("SHOW")?.span;
    if parser.at_word("TABLES") {
        parser.bump();
        let database = if parser.at_kw(Keyword::From) || parser.at_kw(Keyword::In) {
            parser.bump();
            Some(parser.expect_ident("a database name")?)
        } else {
            None
        };
        let span = start.join(database.as_ref().map(|db| db.span).unwrap_or(start));
        return Ok(Statement {
            node: StatementKind::ShowTables { database, span },
            span,
        });
    }
    if parser.at_word("DATABASES") {
        parser.bump();
        return Ok(Statement {
            span: start,
            node: StatementKind::ShowDatabases { span: start },
        });
    }
    if parser.at_word("SETTINGS") {
        parser.bump();
        return Ok(Statement {
            span: start,
            node: StatementKind::ShowSettings { span: start },
        });
    }
    if parser.at_word("PROCESSLIST") {
        parser.bump();
        // `T158`: `system.processes` is real now, so the statement is the same
        // scan ClickHouse performs. This keeps one binder, one lowering and one
        // executor path instead of a second process-list implementation.
        return crate::parse("SELECT * FROM system.processes");
    }
    if parser.at_word("CREATE") {
        parser.bump();
        if parser.at_kw(Keyword::Table) {
            parser.bump();
        } else if parser.at_word("VIEW") {
            parser.bump();
        }
        let name = parse_qualified_name(parser)?;
        let span = start.join(name.span);
        return Ok(Statement {
            node: StatementKind::ShowCreateTable { name, span },
            span,
        });
    }
    if parser.at_word("COLUMNS") {
        parser.bump();
        if !(parser.at_kw(Keyword::From) || parser.at_kw(Keyword::In)) {
            return Err(parser.expected("FROM after SHOW COLUMNS"));
        }
        parser.bump();
        let name = parse_qualified_name(parser)?;
        let span = start.join(name.span);
        return Ok(Statement {
            node: StatementKind::ShowColumns { name, span },
            span,
        });
    }
    Err(ClickHouseError::at(
        NOT_IMPLEMENTED,
        format!("SHOW {} is not implemented", parser.peek().word_upper()),
        parser.peek().span,
    ))
}

/// `DESCRIBE [TABLE] name` / `DESC [TABLE] name` (`FR-CH-017`).
pub(crate) fn describe_table(
    parser: &mut Parser,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.bump().span;
    if parser.at_kw(Keyword::Table) {
        parser.bump();
    }
    let name = parse_qualified_name(parser)?;
    let span = start.join(name.span);
    Ok(Statement {
        node: StatementKind::DescribeTable { name, span },
        span,
    })
}

/// `EXISTS [TABLE] name` / `EXISTS DATABASE db` (`FR-CH-017`).
pub(crate) fn exists(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Exists)?.span;
    if parser.at_word("DATABASE") {
        parser.bump();
        let database = parser.expect_ident("a database name")?;
        let span = start.join(database.span);
        return Ok(Statement {
            node: StatementKind::ExistsDatabase { database, span },
            span,
        });
    }
    if parser.at_kw(Keyword::Table) {
        parser.bump();
    }
    let name = parse_qualified_name(parser)?;
    let span = start.join(name.span);
    Ok(Statement {
        node: StatementKind::ExistsTable { name, span },
        span,
    })
}

/// `SET name = value [, …]` (`FR-CH-019`).
pub(crate) fn set(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("SET")?.span;
    let settings = parse_settings(parser, SESSION_SETTINGS)?;
    let span = start.join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::Set { settings, span },
        span,
    })
}

fn expect_word(parser: &mut Parser, word: &str) -> Result<crate::token::Token, ClickHouseError> {
    if parser.at_word(word) {
        Ok(parser.bump())
    } else {
        Err(parser.expected(word))
    }
}

pub(crate) fn create_view(
    parser: &mut Parser,
    start: Span,
    or_replace: bool,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    expect_word(parser, "VIEW")?;
    let if_not_exists = parse_if_not_exists(parser)?;
    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    if parser.peek().kind == TokenKind::LParen {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "a view column list is not implemented",
            parser.peek().span,
        ));
    }

    let mut declared: Option<ViewSecurity> = None;
    let mut sql_security: Option<bool> = None;
    loop {
        if parser.eat_word("DEFINER") {
            parser.expect_kind(TokenKind::Eq, "'=' after DEFINER")?;
            let principal = parser.expect_ident("a definer principal")?;
            declared = Some(ViewSecurity::Definer {
                principal: principal.name,
            });
            continue;
        }
        if parser.eat_word("SQL") {
            if !parser.eat_word("SECURITY") {
                return Err(parser.expected("SECURITY after SQL"));
            }
            if parser.eat_word("DEFINER") {
                sql_security = Some(true);
            } else if parser.eat_word("INVOKER") {
                sql_security = Some(false);
            } else {
                return Err(parser.expected("DEFINER or INVOKER after SQL SECURITY"));
            }
            continue;
        }
        break;
    }
    let security = match (declared, sql_security) {
        (Some(ViewSecurity::Definer { principal }), Some(false)) => {
            return Err(ClickHouseError::bad_arguments(
                format!("DEFINER = {principal} conflicts with SQL SECURITY INVOKER"),
                parser.peek().span,
            ))
        }
        (Some(security), _) => security,
        (None, Some(true)) => {
            return Err(ClickHouseError::bad_arguments(
                "SQL SECURITY DEFINER requires DEFINER = <principal>",
                parser.peek().span,
            ))
        }
        (None, Some(false)) | (None, None) => ViewSecurity::Invoker,
    };

    parser.expect_kw(Keyword::As)?;
    let query = select(parser)?;
    let span = start.join(name.span).join(query.span);
    Ok(Statement {
        span,
        node: StatementKind::CreateView(CreateView {
            if_not_exists,
            or_replace,
            alter: false,
            name,
            on_cluster,
            security,
            query,
            span,
        }),
    })
}

pub(crate) fn create_materialized_view(
    parser: &mut Parser,
    start: Span,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    expect_word(parser, "MATERIALIZED")?;
    expect_word(parser, "VIEW")?;
    let if_not_exists = parse_if_not_exists(parser)?;
    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    let refresh_every_seconds = parse_refresh_every(parser)?;
    if parser.at_word("ENGINE") {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "MATERIALIZED VIEW ENGINE is not implemented: only the TO target form is supported",
            parser.peek().span,
        ));
    }
    if !parser.at_word("TO") {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "MATERIALIZED VIEW without a TO target is not implemented",
            parser.peek().span,
        ));
    }
    parser.bump();
    let to = parse_qualified_name(parser)?;
    parser.expect_kw(Keyword::As)?;
    let query = select(parser)?;
    let span = start.join(name.span).join(query.span);
    Ok(Statement {
        span,
        node: StatementKind::CreateMaterializedView(CreateMaterializedView {
            if_not_exists,
            or_replace: false,
            name,
            on_cluster,
            to,
            query,
            refresh_every_seconds,
            span,
        }),
    })
}

/// `REFRESH EVERY n {SECOND|MINUTE|HOUR|DAY}` (`FR-CH-157`). A refresh
/// modifier the build does not implement is refused by name rather than
/// silently dropped or treated as `EVERY`.
fn parse_refresh_every(parser: &mut Parser) -> Result<Option<u64>, ClickHouseError> {
    if !parser.at_word("REFRESH") {
        return Ok(None);
    }
    let start = parser.peek().span;
    parser.bump();
    if !parser.eat_word("EVERY") {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "only MATERIALIZED VIEW REFRESH EVERY is implemented",
            start,
        ));
    }
    let token = parser.peek().clone();
    let amount = match parse_literal(parser)? {
        Literal::Integer(value) if value > 0 && value <= i128::from(u64::MAX) => value as u64,
        _ => {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "REFRESH EVERY needs a positive integer interval",
                token.span,
            ))
        }
    };
    let unit = parser.expect_ident("a refresh interval unit")?;
    let multiplier: u64 = match unit.name.to_ascii_uppercase().as_str() {
        "SECOND" | "SECONDS" => 1,
        "MINUTE" | "MINUTES" => 60,
        "HOUR" | "HOURS" => 3_600,
        "DAY" | "DAYS" => 86_400,
        other => {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("REFRESH EVERY unit {other} is not implemented"),
                unit.span,
            ))
        }
    };
    let seconds = amount.checked_mul(multiplier).ok_or_else(|| {
        ClickHouseError::at(
            BAD_ARGUMENTS,
            "REFRESH EVERY interval overflows seconds",
            token.span,
        )
    })?;
    // Every further refresh modifier is named, never ignored.
    for modifier in ["OFFSET", "RANDOMIZE", "DEPENDS", "SETTINGS", "APPEND"] {
        if parser.at_word(modifier) {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("MATERIALIZED VIEW REFRESH {modifier} is not implemented"),
                parser.peek().span,
            ));
        }
    }
    Ok(Some(seconds))
}

/// `CREATE DICTIONARY [IF NOT EXISTS] name (…columns…) PRIMARY KEY key
/// SOURCE(name(…)) LAYOUT(name(…)) LIFETIME(…)` (`FR-CH-159`).
///
/// The parser keeps the source and layout names exactly as written; the binder
/// refuses an unimplemented one by name before a descriptor exists.
fn create_dictionary(
    parser: &mut Parser,
    start: Span,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    expect_word(parser, "DICTIONARY")?;
    let if_not_exists = parse_if_not_exists(parser)?;
    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    parser.expect_kind(TokenKind::LParen, "'(' after the dictionary name")?;
    let mut columns = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            columns.push(parse_dictionary_column(parser)?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    parser.expect_kind(TokenKind::RParen, "')' after the dictionary columns")?;
    if !parser.eat_word("PRIMARY") {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "DICTIONARY requires PRIMARY KEY <column>",
            parser.peek().span,
        ));
    }
    if !parser.eat_word("KEY") {
        return Err(parser.expected("KEY after PRIMARY"));
    }
    let primary_key = parser.expect_ident("the dictionary primary key column")?;

    if !parser.eat_word("SOURCE") {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "DICTIONARY requires a SOURCE(...) clause",
            parser.peek().span,
        ));
    }
    let source = parse_dictionary_source(parser)?;

    if !parser.eat_word("LAYOUT") {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "DICTIONARY requires a LAYOUT(...) clause",
            parser.peek().span,
        ));
    }
    let layout = parse_dictionary_layout(parser)?;

    if !parser.eat_word("LIFETIME") {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "DICTIONARY requires a LIFETIME(...) clause",
            parser.peek().span,
        ));
    }
    let lifetime = parse_dictionary_lifetime(parser)?;
    if let Some(error) = refuse_clause(parser, &parser.peek().text) {
        return Err(error);
    }
    let span = start.join(name.span).join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::CreateDictionary(CreateDictionary {
            if_not_exists,
            name,
            on_cluster,
            columns,
            primary_key,
            source,
            layout,
            lifetime,
            span,
        }),
        span,
    })
}

fn parse_dictionary_column(
    parser: &mut Parser,
) -> Result<DictionaryColumn, ClickHouseError> {
    let name = parser.expect_ident("a dictionary column name")?;
    let span = name.span;
    let ty = parse_type(parser)?;
    let mut default = None;
    let mut hierarchical = false;
    let mut injective = false;
    let mut comment = None;
    loop {
        if parser.eat_kw(Keyword::Default) {
            if default.is_some() {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    "a dictionary column declares DEFAULT twice",
                    parser.peek().span,
                ));
            }
            default = Some(parse_literal(parser)?);
            continue;
        }
        if parser.eat_word("HIERARCHICAL") {
            hierarchical = true;
            continue;
        }
        if parser.eat_word("INJECTIVE") {
            injective = true;
            continue;
        }
        if parser.eat_kw(Keyword::Comment) {
            comment = Some(string_literal(parser, "a dictionary column comment")?);
            continue;
        }
        break;
    }
    let _ = comment;
    Ok(DictionaryColumn {
        name,
        ty,
        default,
        hierarchical,
        injective,
        span,
    })
}

fn parse_dictionary_source(
    parser: &mut Parser,
) -> Result<DictionarySourceClause, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after SOURCE")?;
    let word = parser.expect_ident("a dictionary source name")?;
    let span = open.span.join(word.span);
    parser.expect_kind(TokenKind::LParen, "'(' after the dictionary source name")?;
    let mut table = None;
    let mut database = None;
    if word.name.eq_ignore_ascii_case("CLICKHOUSE") {
        // `CLICKHOUSE(TABLE 'db.t' [, …])` or `CLICKHOUSE(DB 'db' TABLE 't')`.
        loop {
            if parser.peek().kind == TokenKind::RParen {
                break;
            }
            if parser.at_word("DB") || parser.at_word("DATABASE") {
                parser.bump();
                database = Some(string_literal(parser, "a database name string")?);
            } else if parser.at_word("TABLE") {
                parser.bump();
                table = Some(string_literal(parser, "a table name string")?);
            } else if parser.at_word("HOST") || parser.at_word("PORT") || parser.at_word("USER")
                || parser.at_word("PASSWORD") || parser.at_word("QUERY")
            {
                // A remote ClickHouse source needs a host; this build only reads
                // a product table, so the clause stays refused by name at bind.
                let option = parser.peek().text.clone();
                return Err(ClickHouseError::at(
                    NOT_IMPLEMENTED,
                    format!("Dictionary source option {option} is not implemented"),
                    parser.peek().span,
                ));
            } else {
                return Err(parser.expected("TABLE, DB or ')' in a CLICKHOUSE source"));
            }
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
            }
        }
        parser.expect_kind(TokenKind::RParen, "')' after the CLICKHOUSE options")?;
    } else {
        // An unimplemented source is kept as written; skip its balanced
        // argument list so the binder refuses it by name.
        skip_balanced(parser)?;
    }
    parser.expect_kind(TokenKind::RParen, "')' after SOURCE(...)")?;
    Ok(DictionarySourceClause {
        source: word.name,
        table,
        database,
        span,
    })
}

fn parse_dictionary_layout(
    parser: &mut Parser,
) -> Result<DictionaryLayoutClause, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after LAYOUT")?;
    let word = parser.expect_ident("a dictionary layout name")?;
    let span = open.span.join(word.span);
    parser.expect_kind(TokenKind::LParen, "'(' after the dictionary layout name")?;
    if parser.peek().kind != TokenKind::RParen {
        skip_balanced(parser)?;
    }
    parser.expect_kind(TokenKind::RParen, "')' after the dictionary layout")?;
    parser.expect_kind(TokenKind::RParen, "')' after LAYOUT(...)")?;
    Ok(DictionaryLayoutClause {
        layout: word.name,
        span,
    })
}

fn parse_dictionary_lifetime(
    parser: &mut Parser,
) -> Result<DictionaryLifetimeClause, ClickHouseError> {
    let start = parser
        .expect_kind(TokenKind::LParen, "'(' after LIFETIME")?
        .span;
    let number = |parser: &mut Parser| -> Result<u64, ClickHouseError> {
        let token = parser.peek().clone();
        match parse_literal(parser)? {
            Literal::Integer(value) if value >= 0 && value <= i128::from(u64::MAX) => {
                Ok(value as u64)
            }
            _ => Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "LIFETIME needs a non-negative integer number of seconds",
                token.span,
            )),
        }
    };
    let (min_seconds, max_seconds) = if parser.eat_word("MIN") {
        let min = number(parser)?;
        if !parser.eat_word("MAX") {
            return Err(parser.expected("MAX after LIFETIME MIN"));
        }
        (min, number(parser)?)
    } else {
        let value = number(parser)?;
        (value, value)
    };
    let close = parser.expect_kind(TokenKind::RParen, "')' after LIFETIME")?;
    if min_seconds > max_seconds {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "LIFETIME MIN must not exceed MAX",
            start.join(close.span),
        ));
    }
    Ok(DictionaryLifetimeClause {
        min_seconds,
        max_seconds,
        span: start.join(close.span),
    })
}

/// Skip a balanced parenthesised token group that this build does not
/// interpret. The group's opening `(` is consumed by the caller; the matching
/// `)` is consumed here.
fn skip_balanced(parser: &mut Parser) -> Result<(), ClickHouseError> {
    let mut depth = 1usize;
    while depth > 0 {
        let token = parser.bump();
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Eof => {
                return Err(parser.expected("')' closing the skipped clause"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// `SYSTEM RELOAD DICTIONARY db.name` (`FR-CH-159/163`). Any other `SYSTEM`
/// command is refused by name.
pub(crate) fn system_statement(
    parser: &mut Parser,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("SYSTEM")?.span;
    if parser.eat_word("RELOAD") {
        if parser.eat_word("DICTIONARY") {
            let name = parse_qualified_name(parser)?;
            let span = start.join(name.span);
            return Ok(Statement {
                node: StatementKind::ReloadDictionary(ReloadDictionary { name, span }),
                span,
            });
        }
        return Err(parser.not_implemented("SYSTEM RELOAD without DICTIONARY"));
    }
    let command = parser.peek().text.to_ascii_uppercase();
    Err(ClickHouseError::at(
        NOT_IMPLEMENTED,
        format!("SYSTEM {command} is not implemented"),
        parser.peek().span,
    ))
}

fn parse_if_not_exists(parser: &mut Parser) -> Result<bool, ClickHouseError> {
    if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Not)?;
        parser.expect_kw(Keyword::Exists)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(crate) fn create(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Create)?.span;
    let or_replace = if parser.eat_word("OR") {
        if !parser.eat_word("REPLACE") {
            return Err(parser.expected("REPLACE after OR"));
        }
        true
    } else {
        false
    };
    if parser.at_word("MATERIALIZED") {
        if or_replace {
            return Err(parser.not_implemented("CREATE OR REPLACE MATERIALIZED VIEW"));
        }
        return create_materialized_view(parser, start);
    }
    if parser.at_word("INDEX") {
        if or_replace {
            return Err(ClickHouseError::at(
                SYNTAX_ERROR,
                "OR REPLACE is not supported for INDEX",
                start,
            ));
        }
        return create_index(parser, start);
    }
    if parser.at_word("DICTIONARY") {
        if or_replace {
            return Err(ClickHouseError::at(
                SYNTAX_ERROR,
                "OR REPLACE is not supported for DICTIONARY",
                start,
            ));
        }
        return create_dictionary(parser, start);
    }
    if parser.at_word("VIEW") {
        return create_view(parser, start, or_replace);
    }
    if or_replace {
        return Err(ClickHouseError::syntax(
            "OR REPLACE is only supported for VIEW",
            start,
        ));
    }
    create_table(parser, start)
}

/// `CREATE INDEX [IF NOT EXISTS] name ON [TABLE] t (column) TYPE <type>
/// GRANULARITY n` (`025` W5 `FR-CH-083`).
pub(crate) fn create_index(
    parser: &mut Parser,
    start: Span,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    expect_word(parser, "INDEX")?;
    let if_not_exists = parse_if_not_exists(parser)?;
    let name = parser.expect_ident("an index name")?;
    expect_word(parser, "ON")?;
    if parser.at_kw(Keyword::Table) {
        parser.bump();
    }
    let table = parse_qualified_name(parser)?;
    parser.expect_kind(TokenKind::LParen, "'(' before the indexed column")?;
    let column = parser.expect_ident("the indexed column")?;
    parser.expect_kind(TokenKind::RParen, "')' after the indexed column")?;
    expect_word(parser, "TYPE")?;
    let head = parser.expect_ident("an index type")?;
    let mut index_type = head.name.clone();
    if parser.peek().kind == TokenKind::LParen {
        // Capture the declared argument list verbatim so the executor can
        // refuse a type whose parameters it does not understand.
        index_type.push('(');
        parser.bump();
        let mut depth = 1usize;
        loop {
            let token = parser.peek().clone();
            match token.kind {
                TokenKind::Eof => {
                    return Err(ClickHouseError::at(
                        SYNTAX_ERROR,
                        "unterminated index type argument list",
                        token.span,
                    ))
                }
                TokenKind::LParen => {
                    depth += 1;
                    index_type.push('(');
                }
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        parser.bump();
                        break;
                    }
                    index_type.push(')');
                }
                TokenKind::Comma => index_type.push(','),
                _ => index_type.push_str(&token.text),
            }
            parser.bump();
        }
        index_type.push(')');
    }
    expect_word(parser, "GRANULARITY")?;
    let token = parser.peek().clone();
    let granularity = match parse_literal(parser)? {
        Literal::Integer(value) if value > 0 && value <= i128::from(u32::MAX) => value as u32,
        _ => {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "GRANULARITY needs a positive integer",
                token.span,
            ))
        }
    };
    let on_cluster = parse_on_cluster(parser)?;
    let span = start.join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::CreateIndex(CreateIndex {
            if_not_exists,
            name,
            table,
            column,
            index_type,
            granularity,
            on_cluster,
            span,
        }),
        span,
    })
}

pub(crate) fn create_table(
    parser: &mut Parser,
    start: Span,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    parser.expect_kw(Keyword::Table)?;

    let if_not_exists = if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Not)?;
        parser.expect_kw(Keyword::Exists)?;
        true
    } else {
        false
    };

    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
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
    if !ENGINES
        .iter()
        .any(|name| engine_token.text.eq_ignore_ascii_case(name))
    {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!("engine {} is not implemented", engine_token.text),
            engine_token.span,
        ));
    }
    // ClickHouse lets a no-argument engine omit the parentheses
    // (`ENGINE = Null`, `ENGINE = Log`); the argument list is then empty.
    let (engine_args, engine_close) = if parser.peek().kind == TokenKind::LParen {
        parser.bump();
        let args = parse_engine_args(parser)?;
        let close = parser.expect_kind(TokenKind::RParen, "')' after the engine")?;
        (args, close)
    } else {
        (Vec::new(), engine_token.clone())
    };

    let partition_by = if parser.eat_kw(Keyword::Partition) {
        parser.expect_kw(Keyword::By)?;
        Some(parse_partition_expr(parser)?)
    } else {
        None
    };

    // Non-MergeTree engines have no sorting key; the parser accepts either
    // shape and `sema` refuses an `ORDER BY` that the engine does not own.
    let order_by = if parser.eat_kw(Keyword::Order) {
        parser.expect_kw(Keyword::By)?;
        parse_order_expr(parser)?
    } else {
        Vec::new()
    };

    let primary_key = if parser.eat_kw(Keyword::Primary) {
        parser.expect_kw(Keyword::Key)?;
        Some(parse_order_expr(parser)?)
    } else {
        None
    };

    let sample_by = if parser.at_word("SAMPLE") && parser.peek_n(1).text.eq_ignore_ascii_case("BY") {
        parser.bump();
        parser.bump();
        Some(parser.expect_ident("a SAMPLE BY column")?)
    } else {
        None
    };

    let ttl = if parser.at_word("TTL") {
        parser.bump();
        parse_ttl_clauses(parser)?
    } else {
        Vec::new()
    };

    // `025` W5 `T200`: one or more inline projections, each with its own
    // `SELECT …` body. A body is validated by `sema` against the table columns;
    // the parser only fixes the shape.
    let mut projections = Vec::new();
    while parser.at_word("PROJECTION") {
        parser.bump();
        projections.push(parse_projection_clause(parser)?);
    }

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
            on_cluster,
            columns,
            engine: EngineClause {
                name: engine_token.text,
                args: engine_args,
                span: engine_token.span,
            },
            partition_by,
            order_by,
            primary_key,
            sample_by,
            ttl,
            projections,
            settings,
            span,
        }),
        span,
    })
}

/// `PROJECTION <name> ( SELECT … )` inline on a table (`025` W5 `T200`).
fn parse_projection_clause(parser: &mut Parser) -> Result<ProjectionClause, ClickHouseError> {
    let name = parser.expect_ident("a projection name")?;
    let open = parser.expect_kind(TokenKind::LParen, "'(' after the projection name")?;
    let query = parse_projection_select(parser)?;
    let close = parser.expect_kind(TokenKind::RParen, "')' after the projection query")?;
    Ok(ProjectionClause {
        span: open.span.join(close.span),
        name,
        query: Box::new(query),
    })
}

/// A projection body is `SELECT <items> [ORDER BY <items>]` over the table it is
/// declared on. ClickHouse projection bodies have no `FROM`; the binder validates
/// every column against the table instead. `sema` refuses anything richer, so the
/// parser only fixes this narrow shape.
fn parse_projection_select(parser: &mut Parser) -> Result<Select, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Select)?.span;
    let distinct = parser.eat_kw(Keyword::Distinct);
    let mut projection = Vec::new();
    loop {
        projection.push(parse_projection(parser)?);
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    let order_by = if parser.eat_kw(Keyword::Order) {
        parser.expect_kw(Keyword::By)?;
        parse_order_items(parser)?
    } else {
        Vec::new()
    };
    let span = start.join(parser.peek().span);
    Ok(Select {
        projection,
        distinct,
        ctes: Vec::new(),
        from: FromSource::None,
        joins: Vec::new(),
        array_join: None,
        set_ops: Vec::new(),
        prewhere: None,
        filter: None,
        group_by: Vec::new(),
        group_all: false,
        group_sets: GroupSet::None,
        with_totals: false,
        having: None,
        order_by,
        limit: None,
        offset: None,
        with_ties: false,
        settings: Vec::new(),
        format: None,
        span,
    })
}

/// The engines `025` W2 builds. A name outside this list is `48` before any
/// argument is read, so an unknown engine is refused by name.
const ENGINES: [&str; 23] = [
    "MergeTree",
    "ReplacingMergeTree",
    "SummingMergeTree",
    "AggregatingMergeTree",
    "CollapsingMergeTree",
    "VersionedCollapsingMergeTree",
    "GraphiteMergeTree",
    "ReplicatedMergeTree",
    "ReplicatedReplacingMergeTree",
    "ReplicatedSummingMergeTree",
    "ReplicatedAggregatingMergeTree",
    "ReplicatedCollapsingMergeTree",
    "ReplicatedVersionedCollapsingMergeTree",
    "ReplicatedGraphiteMergeTree",
    "Log",
    "TinyLog",
    "StripeLog",
    "Memory",
    "Null",
    "Set",
    "Join",
    "Distributed",
    "Buffer",
];

fn parse_engine_args(parser: &mut Parser) -> Result<Vec<EngineArg>, ClickHouseError> {
    let mut args = Vec::new();
    if parser.peek().kind == TokenKind::RParen {
        return Ok(args);
    }
    loop {
        let token = parser.peek().clone();
        let argument = match token.kind {
            TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_) => {
                parser.bump();
                EngineArg::Ident(token.text)
            }
            TokenKind::String => {
                parser.bump();
                EngineArg::String(token.text)
            }
            TokenKind::Integer => {
                parser.bump();
                let value = crate::lexer::parse_integer(&token.text).ok_or_else(|| {
                    ClickHouseError::bad_arguments("integer literal out of range", token.span)
                })?;
                let value = i64::try_from(value).map_err(|_| {
                    ClickHouseError::bad_arguments("integer literal out of range", token.span)
                })?;
                EngineArg::Integer(value)
            }
            TokenKind::Minus => {
                parser.bump();
                let next = parser.peek().clone();
                if next.kind != TokenKind::Integer {
                    return Err(parser.expected("an integer after '-'"));
                }
                parser.bump();
                let value = crate::lexer::parse_integer(&next.text).ok_or_else(|| {
                    ClickHouseError::bad_arguments("integer literal out of range", next.span)
                })?;
                let value = i64::try_from(value).map_err(|_| {
                    ClickHouseError::bad_arguments("integer literal out of range", next.span)
                })?;
                EngineArg::Integer(-value)
            }
            _ => return Err(parser.expected("an engine argument")),
        };
        args.push(argument);
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    Ok(args)
}

/// `TTL <column> + INTERVAL n <unit> [DELETE | TO VOLUME 'v' | TO DISK 'd' |
/// RECOMPRESS CODEC('c')] [, …]` (`FR-CH-082`).
fn parse_ttl_clauses(parser: &mut Parser) -> Result<Vec<TtlClause>, ClickHouseError> {
    let mut clauses = Vec::new();
    loop {
        let column = parser.expect_ident("a TTL time column")?;
        let start = column.span;
        if parser.peek().kind != TokenKind::Plus {
            return Err(parser.expected("'+' in the TTL expression"));
        }
        parser.bump();
        if !parser.at_word("INTERVAL") {
            return Err(parser.expected("INTERVAL in the TTL expression"));
        }
        parser.bump();
        let number = parser.peek().clone();
        if number.kind != TokenKind::Integer {
            return Err(parser.expected("a positive TTL interval"));
        }
        parser.bump();
        let value = crate::lexer::parse_integer(&number.text).ok_or_else(|| {
            ClickHouseError::bad_arguments("TTL interval out of range", number.span)
        })?;
        let value = i64::try_from(value).map_err(|_| {
            ClickHouseError::bad_arguments("TTL interval out of range", number.span)
        })?;
        if value <= 0 {
            return Err(ClickHouseError::bad_arguments(
                "TTL interval must be positive",
                number.span,
            ));
        }
        let unit_token = parser.peek().clone();
        let unit = match unit_token.word_upper().as_str() {
            "SECOND" | "SECONDS" => IntervalUnit::Second,
            "MINUTE" | "MINUTES" => IntervalUnit::Minute,
            "HOUR" | "HOURS" => IntervalUnit::Hour,
            "DAY" | "DAYS" => IntervalUnit::Day,
            "WEEK" | "WEEKS" => IntervalUnit::Week,
            "MONTH" | "MONTHS" => IntervalUnit::Month,
            "YEAR" | "YEARS" => IntervalUnit::Year,
            _ => {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!("TTL interval unit {} is not supported", unit_token.text),
                    unit_token.span,
                ))
            }
        };
        parser.bump();

        let action = if parser.eat_word("DELETE") {
            TtlAction::Delete
        } else if parser.eat_word("TO") {
            if parser.eat_word("VOLUME") {
                TtlAction::MoveToVolume(parse_ttl_destination(parser, "a volume name")?)
            } else if parser.eat_word("DISK") {
                TtlAction::MoveToDisk(parse_ttl_destination(parser, "a disk name")?)
            } else {
                return Err(parser.expected("VOLUME or DISK after TO"));
            }
        } else if parser.eat_word("RECOMPRESS") {
            if !parser.eat_word("CODEC") {
                return Err(parser.expected("CODEC after RECOMPRESS"));
            }
            parser.expect_kind(TokenKind::LParen, "'(' after CODEC")?;
            let name = parser.peek().clone();
            if name.kind != TokenKind::String {
                return Err(parser.expected("a codec name string"));
            }
            parser.bump();
            parser.expect_kind(TokenKind::RParen, "')' after the codec name")?;
            TtlAction::Recompress(name.text)
        } else {
            return Err(parser.expected(
                "an explicit TTL action (DELETE, TO VOLUME/DISK or RECOMPRESS)",
            ));
        };
        let span = start.join(parser.peek().span);
        clauses.push(TtlClause {
            column,
            interval: Interval { value, unit },
            action,
            span,
        });
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    Ok(clauses)
}

fn parse_ttl_destination(
    parser: &mut Parser,
    what: &str,
) -> Result<String, ClickHouseError> {
    let token = parser.peek().clone();
    if token.kind != TokenKind::String {
        return Err(parser.expected(what));
    }
    parser.bump();
    Ok(token.text)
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

    let codec = if parser.at_word("CODEC") {
        Some(parse_codec_spec(parser)?)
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
        codec,
        span,
    })
}

/// `CODEC(Delta, ZSTD(3))` (`FR-CH-088`). The parser records names and integer
/// parameters; `sema` maps them to the one codec chain and refuses an unknown
/// name or a bad level with the wire code.
pub(crate) fn parse_codec_spec(
    parser: &mut Parser,
) -> Result<crate::ast::CodecSpec, ClickHouseError> {
    let start = parser.peek().span;
    if !parser.eat_word("CODEC") {
        return Err(parser.expected("CODEC"));
    }
    parser.expect_kind(TokenKind::LParen, "'(' after CODEC")?;
    let mut elements = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            let token = parser.peek().clone();
            if !matches!(
                token.kind,
                TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
            ) {
                return Err(parser.expected("a codec name"));
            }
            parser.bump();
            let element_start = token.span;
            let mut params = Vec::new();
            if parser.peek().kind == TokenKind::LParen {
                parser.bump();
                if parser.peek().kind != TokenKind::RParen {
                    loop {
                        let param = parser.peek().clone();
                        let negative = if param.kind == TokenKind::Minus {
                            parser.bump();
                            true
                        } else {
                            false
                        };
                        let value = parser.peek().clone();
                        if value.kind != TokenKind::Integer {
                            return Err(parser.expected("an integer codec parameter"));
                        }
                        parser.bump();
                        let parsed = crate::lexer::parse_integer(&value.text).ok_or_else(|| {
                            ClickHouseError::bad_arguments(
                                "codec parameter out of range",
                                value.span,
                            )
                        })?;
                        let parsed = i32::try_from(parsed).map_err(|_| {
                            ClickHouseError::bad_arguments(
                                "codec parameter out of range",
                                value.span,
                            )
                        })?;
                        params.push(if negative { -parsed } else { parsed });
                        if parser.peek().kind == TokenKind::Comma {
                            parser.bump();
                            continue;
                        }
                        break;
                    }
                }
                parser.expect_kind(TokenKind::RParen, "')' after codec parameters")?;
            }
            elements.push(crate::ast::CodecElement {
                name: token.text,
                params,
                span: element_start.join(parser.peek().span),
            });
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    parser.expect_kind(TokenKind::RParen, "')' after CODEC")?;
    Ok(crate::ast::CodecSpec {
        elements,
        span: start.join(parser.peek().span),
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
        || parser.at_word("SAMPLE")
        || parser.at_word("TTL")
        // A trailing `PROJECTION` is refused by name after the boundary, never
        // read as part of the key expression (`025` W5 `T200`).
        || parser.at_word("PROJECTION")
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

/// `ALTER TABLE [db.]t UPDATE …|DELETE …|MATERIALIZE TTL` (`FR-CH-080/081`).
pub(crate) fn alter_table(
    parser: &mut Parser,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("ALTER")?.span;
    if parser.eat_word("DICTIONARY") {
        // `025` W5 `T201`: a dictionary is reloaded (`SYSTEM RELOAD DICTIONARY`)
        // and replaced through `CREATE`; `ALTER DICTIONARY` has no product form
        // here, so refuse it by name instead of a syntax error.
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "ALTER DICTIONARY is not implemented; use CREATE DICTIONARY or SYSTEM RELOAD DICTIONARY",
            start,
        ));
    }
    parser.expect_kw(Keyword::Table)?;
    let if_exists = if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Exists)?;
        true
    } else {
        false
    };
    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    let mut commands = Vec::new();
    loop {
        let command_start = parser.peek().span;
        // `… PROJECTION` (`025` W5 `T200`): ADD/DROP/MATERIALIZE/CLEAR are real
        // catalog/part commands parsed below. `MODIFY`/`REMOVE PROJECTION` have
        // no product form here and stay refused by name.
        if matches!(
            parser.peek().text.to_ascii_uppercase().as_str(),
            "MODIFY" | "REMOVE"
        ) && parser.peek_n(1).text.eq_ignore_ascii_case("PROJECTION")
        {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "PROJECTION is not implemented for MODIFY/REMOVE",
                command_start,
            ));
        }
        let command = if parser.eat_word("ADD") {
            if !parser.eat_word("PROJECTION") {
                return Err(parser.expected("PROJECTION after ADD"));
            }
            let projection = parse_projection_clause(parser)?;
            AlterCommand::Projection {
                action: ProjectionAction::Add,
                name: projection.name,
                query: Some(projection.query),
                span: command_start.join(parser.peek().span),
            }
        } else if parser.eat_word("CLEAR") {
            if !parser.eat_word("PROJECTION") {
                return Err(parser.expected("PROJECTION after CLEAR"));
            }
            let name = parser.expect_ident("a projection name")?;
            let span = command_start.join(parser.peek().span);
            AlterCommand::Projection {
                action: ProjectionAction::Clear,
                name,
                query: None,
                span,
            }
        } else if parser.eat_word("UPDATE") {
            let mut assignments = Vec::new();
            loop {
                let column = parser.expect_ident("an assignment column")?;
                if parser.peek().kind != TokenKind::Eq {
                    return Err(parser.expected("'=' after the assignment column"));
                }
                parser.bump();
                let expr = parse_expr(parser)?;
                let span = column.span.join(parser.peek().span);
                assignments.push(Assignment { column, expr, span });
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
            let partition = if parser.at_kw(Keyword::In) {
                parser.bump();
                parser.expect_kw(Keyword::Partition)?;
                Some(parse_literal(parser)?)
            } else {
                None
            };
            let predicate = if parser.eat_kw(Keyword::Where) {
                Some(parse_expr(parser)?)
            } else {
                None
            };
            let span = command_start.join(parser.peek().span);
            AlterCommand::Update {
                assignments,
                partition,
                predicate,
                span,
            }
        } else if parser.eat_word("DELETE") {
            let partition = if parser.at_kw(Keyword::In) {
                parser.bump();
                parser.expect_kw(Keyword::Partition)?;
                Some(parse_literal(parser)?)
            } else {
                None
            };
            if !parser.eat_kw(Keyword::Where) {
                return Err(parser.expected("WHERE in ALTER TABLE … DELETE"));
            }
            let predicate = parse_expr(parser)?;
            let span = command_start.join(parser.peek().span);
            AlterCommand::Delete {
                partition,
                predicate,
                span,
            }
        } else if parser.eat_word("MATERIALIZE") {
            if parser.eat_word("PROJECTION") {
                let name = parser.expect_ident("a projection name")?;
                let span = command_start.join(parser.peek().span);
                AlterCommand::Projection {
                    action: ProjectionAction::Materialize,
                    name,
                    query: None,
                    span,
                }
            } else {
                if !parser.eat_word("TTL") {
                    return Err(parser.expected("TTL or PROJECTION after MATERIALIZE"));
                }
                let span = command_start.join(parser.peek().span);
                AlterCommand::MaterializeTtl { span }
            }
        } else if parser.eat_word("MOVE") {
            if !parser.eat_word("PARTITION") {
                return Err(parser.expected("PARTITION after MOVE"));
            }
            let partition = parse_partition_selector(parser)?;
            if !parser.eat_word("TO") {
                return Err(parser.expected("TO after MOVE PARTITION"));
            }
            let destination = if parser.eat_kw(Keyword::Table) {
                PartitionDestination::Table(parse_qualified_name(parser)?)
            } else if parser.eat_word("DISK") {
                PartitionDestination::Disk(string_literal(parser, "a disk name")?)
            } else if parser.eat_word("VOLUME") {
                PartitionDestination::Volume(string_literal(parser, "a volume name")?)
            } else {
                return Err(parser.expected("TABLE, DISK or VOLUME after TO"));
            };
            let span = command_start.join(parser.peek().span);
            AlterCommand::MovePartition {
                partition,
                destination,
                span,
            }
        } else if parser.eat_word("DROP") {
            if parser.eat_word("PROJECTION") {
                let name = parser.expect_ident("a projection name")?;
                let span = command_start.join(parser.peek().span);
                AlterCommand::Projection {
                    action: ProjectionAction::Drop,
                    name,
                    query: None,
                    span,
                }
            } else {
                if !parser.eat_word("PARTITION") {
                    return Err(parser.expected("PARTITION or PROJECTION after DROP"));
                }
                let partition = parse_partition_selector(parser)?;
                let span = command_start.join(parser.peek().span);
                AlterCommand::DropPartition { partition, span }
            }
        } else if parser.eat_word("DETACH") {
            if !parser.eat_word("PARTITION") {
                return Err(parser.expected("PARTITION after DETACH"));
            }
            let partition = parse_partition_selector(parser)?;
            let span = command_start.join(parser.peek().span);
            AlterCommand::DetachPartition { partition, span }
        } else if parser.eat_word("ATTACH") {
            if !parser.eat_word("PARTITION") {
                return Err(parser.expected("PARTITION after ATTACH"));
            }
            let partition = parse_partition_selector(parser)?;
            let span = command_start.join(parser.peek().span);
            AlterCommand::AttachPartition { partition, span }
        } else if parser.eat_word("REPLACE") {
            if !parser.eat_word("PARTITION") {
                return Err(parser.expected("PARTITION after REPLACE"));
            }
            let partition = parse_partition_selector(parser)?;
            if !parser.eat_kw(Keyword::From) {
                return Err(parser.expected("FROM after REPLACE PARTITION"));
            }
            let source = parse_qualified_name(parser)?;
            let span = command_start.join(parser.peek().span);
            AlterCommand::ReplacePartition {
                partition,
                source,
                span,
            }
        } else if parser.eat_word("FETCH") {
            if !parser.eat_word("PARTITION") {
                return Err(parser.expected("PARTITION after FETCH"));
            }
            let partition = parse_partition_selector(parser)?;
            if !parser.eat_kw(Keyword::From) {
                return Err(parser.expected("FROM after FETCH PARTITION"));
            }
            // ClickHouse fetches from a replication path. Reading an internal
            // filesystem path is refused by name (`FR-CH-245`); the product form
            // names a live source table instead.
            if matches!(parser.peek().kind, TokenKind::String) {
                return Err(ClickHouseError::at(
                    NOT_IMPLEMENTED,
                    "FETCH PARTITION from an external path is not implemented",
                    parser.peek().span,
                ));
            }
            let source = parse_qualified_name(parser)?;
            let span = command_start.join(parser.peek().span);
            AlterCommand::FetchPartition {
                partition,
                source,
                span,
            }
        } else if parser.eat_word("MODIFY") {
            // `ALTER TABLE view MODIFY QUERY <select>` (`025` W5 `T201`): the
            // same durable replacement as `CREATE OR REPLACE VIEW`, with the
            // live view's security model preserved at bind. It is one catalog
            // write, not a new object.
            if parser.eat_word("QUERY") {
                let query = select(parser)?;
                let span = start.join(query.span);
                return Ok(Statement {
                    span,
                    node: StatementKind::CreateView(CreateView {
                        if_not_exists: false,
                        or_replace: true,
                        alter: true,
                        name,
                        on_cluster,
                        security: ViewSecurity::Invoker,
                        query,
                        span,
                    }),
                });
            }
            // `MODIFY [COLUMN] <name> <type>` (`FR-CH-062`). The optional
            // `COLUMN` keyword is the only modifier form this wave accepts; a
            // trailing `DEFAULT`, `AFTER`, `FIRST` or `REMOVE` is refused by
            // name instead of being silently ignored.
            if parser.eat_word("COLUMN") {
                // optional keyword
            }
            let column = parser.expect_ident("a column name")?;
            let ty = parse_type(parser)?;
            let codec = if parser.at_word("CODEC") {
                Some(parse_codec_spec(parser)?)
            } else {
                None
            };
            let span = command_start.join(parser.peek().span);
            AlterCommand::ModifyColumn {
                column,
                ty,
                codec,
                span,
            }
        } else {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!(
                    "ALTER TABLE command {} is not implemented",
                    parser.peek().text.to_ascii_uppercase()
                ),
                parser.peek().span,
            ));
        };
        commands.push(command);
        if parser.peek().kind == TokenKind::Comma {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "multiple ALTER TABLE commands in one statement are not implemented",
                parser.peek().span,
            ));
        }
        break;
    }
    let span = start.join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::AlterTable(AlterTable {
            if_exists,
            name,
            on_cluster,
            commands,
            span,
        }),
        span,
    })
}

/// `RENAME {TABLE|VIEW|DICTIONARY} a TO b [, c TO d]` (`FR-CH-016/249`,
/// `025` W5 `T201`).
pub(crate) fn rename_table(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("RENAME")?.span;
    let object = if parser.eat_kw(Keyword::Table) {
        RenameObject::Table
    } else if parser.eat_word("VIEW") {
        RenameObject::View
    } else if parser.eat_word("DICTIONARY") {
        RenameObject::Dictionary
    } else {
        return Err(parser.expected("TABLE, VIEW or DICTIONARY after RENAME"));
    };
    let mut pairs = Vec::new();
    loop {
        let from = parse_qualified_name(parser)?;
        if !parser.eat_word("TO") {
            return Err(parser.expected("TO after the source table"));
        }
        let to = parse_qualified_name(parser)?;
        let span = from.span.join(to.span);
        pairs.push(RenamePair { from, to, span });
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    let on_cluster = parse_on_cluster(parser)?;
    let span = start.join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::RenameTable {
            pairs,
            object,
            on_cluster,
            span,
        },
        span,
    })
}

/// `EXCHANGE TABLES a AND b` (`FR-CH-016/249`).
pub(crate) fn exchange_tables(
    parser: &mut Parser,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("EXCHANGE")?.span;
    if !parser.eat_word("TABLES") {
        return Err(parser.expected("TABLES after EXCHANGE"));
    }
    let first = parse_qualified_name(parser)?;
    if !parser.eat_word("AND") {
        return Err(parser.expected("AND between the exchanged tables"));
    }
    let second = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    let span = start.join(second.span);
    Ok(Statement {
        node: StatementKind::ExchangeTables {
            first,
            second,
            on_cluster,
            span,
        },
        span,
    })
}

/// `PARTITION <literal>` or `PARTITION ID '<id>'`. The literal is resolved
/// against the live manifest by the executor, never approximated here.
fn parse_partition_selector(parser: &mut Parser) -> Result<PartitionSelector, ClickHouseError> {
    if parser.eat_word("ID") {
        let id = string_literal(parser, "a partition id")?;
        return Ok(PartitionSelector::Id(id));
    }
    Ok(PartitionSelector::Key(parse_literal(parser)?))
}

fn string_literal(parser: &mut Parser, what: &str) -> Result<String, ClickHouseError> {
    match parse_literal(parser)? {
        Literal::String(value) => Ok(value),
        _ => Err(parser.expected(what)),
    }
}

/// `TRUNCATE TABLE [IF EXISTS] t` (`FR-CH-016`). ClickHouse also accepts
/// `TRUNCATE t`; that spelling is accepted because `TABLE` is optional.
pub(crate) fn truncate_table(
    parser: &mut Parser,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_ident("TRUNCATE")?.span;
    parser.eat_kw(Keyword::Table);
    let if_exists = if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Exists)?;
        true
    } else {
        false
    };
    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    let span = start.join(name.span).join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::TruncateTable(TruncateTable {
            if_exists,
            name,
            on_cluster,
            span,
        }),
        span,
    })
}

pub(crate) fn drop_object(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Drop)?.span;
    let object = if parser.eat_word("VIEW") {
        DropObject::View
    } else if parser.eat_word("DICTIONARY") {
        DropObject::Dictionary
    } else {
        parser.expect_kw(Keyword::Table)?;
        DropObject::Table
    };
    drop_body(parser, start, object)
}

pub(crate) fn drop_table(parser: &mut Parser) -> Result<Statement<StatementKind>, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Drop)?.span;
    parser.expect_kw(Keyword::Table)?;
    drop_body(parser, start, DropObject::Table)
}

fn drop_body(
    parser: &mut Parser,
    start: Span,
    object: DropObject,
) -> Result<Statement<StatementKind>, ClickHouseError> {
    let if_exists = if parser.eat_kw(Keyword::If) {
        parser.expect_kw(Keyword::Exists)?;
        true
    } else {
        false
    };
    let name = parse_qualified_name(parser)?;
    let on_cluster = parse_on_cluster(parser)?;
    let sync = parser.eat_kw(Keyword::Sync);
    let span = start.join(name.span).join(parser.peek().span);
    Ok(Statement {
        node: StatementKind::DropTable(DropTable {
            if_exists,
            name,
            object,
            on_cluster,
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
    } else if parser.eat_kw(Keyword::Format) {
        let token = parser.peek().clone();
        if !matches!(
            token.kind,
            TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
        ) {
            return Err(parser.expected("a FORMAT name"));
        }
        parser.bump();
        match Format::parse(&token.text) {
            Some(format) => InsertSource::Format { format },
            None => {
                return Err(ClickHouseError::at(
                    NOT_IMPLEMENTED,
                    format!("format {} is not implemented", token.text),
                    token.span,
                ));
            }
        }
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
    let ctes = if parser.eat_kw(Keyword::With) {
        if parser.at_kw(Keyword::Recursive) || parser.at_word("RECURSIVE") {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                "a recursive CTE is not implemented",
                parser.peek().span,
            ));
        }
        parse_ctes(parser)?
    } else {
        Vec::new()
    };
    let mut select = select_body(parser)?;
    select.ctes = ctes;
    Ok(select)
}

fn parse_ctes(parser: &mut Parser) -> Result<Vec<Cte>, ClickHouseError> {
    let mut ctes = Vec::new();
    loop {
        let name = parser.expect_ident("a CTE name")?;
        parser.expect_kw(Keyword::As)?;
        parser.expect_kind(TokenKind::LParen, "'(' after AS in a CTE")?;
        if !parser.at_kw(Keyword::Select) {
            return Err(parser.expected("SELECT in a CTE"));
        }
        let query = select(parser)?;
        let close = parser.expect_kind(TokenKind::RParen, "')' after the CTE query")?;
        let span = name.span.join(close.span);
        ctes.push(Cte {
            name,
            query: Box::new(query),
            span,
        });
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    Ok(ctes)
}

fn select_body(parser: &mut Parser) -> Result<Select, ClickHouseError> {
    let start = parser.expect_kw(Keyword::Select)?.span;
    let distinct = parser.eat_kw(Keyword::Distinct);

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
        if parser.at_kw(Keyword::Where)
            || parser.at_kw(Keyword::Prewhere)
            || parser.at_kw(Keyword::Group)
            || parser.at_kw(Keyword::Having)
            || parser.at_kw(Keyword::Union)
        {
            return Err(parser.expected("FROM"));
        }
        let order_by = if parser.eat_kw(Keyword::Order) {
            parser.expect_kw(Keyword::By)?;
            parse_order_items(parser)?
        } else {
            Vec::new()
        };

        let (limit, offset, with_ties) = if parser.eat_kw(Keyword::Limit) {
            let limit = parse_u64_literal(parser, "LIMIT")?;
            let offset = if parser.eat_kw(Keyword::Offset) {
                Some(parse_u64_literal(parser, "OFFSET")?)
            } else {
                None
            };
            let ties = if parser.eat_kw(Keyword::With) {
                if parser.eat_kw(Keyword::Ties) {
                    true
                } else {
                    return Err(parser.expected("TIES after WITH"));
                }
            } else {
                false
            };
            (Some(limit), offset, ties)
        } else {
            if parser.at_kw(Keyword::Offset) {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    "OFFSET is not implemented without LIMIT",
                    parser.peek().span,
                ));
            }
            (None, None, false)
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

        let span = start.join(parser.peek().span);
        return Ok(Select {
            projection,
            distinct,
            ctes: Vec::new(),
            from: FromSource::None,
            joins: Vec::new(),
            array_join: None,
            set_ops: Vec::new(),
            prewhere: None,
            filter: None,
            group_by: Vec::new(),
            group_all: false,
            group_sets: GroupSet::None,
            with_totals: false,
            having: None,
            order_by,
            limit,
            offset,
            with_ties,
            settings,
            format,
            span,
        });
    }
    parser.expect_kw(Keyword::From)?;
    let from = parse_from_source(parser)?;
    let joins = parse_joins(parser)?;
    let array_join = parse_array_join(parser)?;

    let prewhere = if parser.eat_kw(Keyword::Prewhere) {
        Some(parse_expr(parser)?)
    } else {
        None
    };

    let filter = if parser.eat_kw(Keyword::Where) {
        Some(parse_expr(parser)?)
    } else {
        None
    };

    check_clause(parser, Keyword::Where)?;

    let mut group_by = Vec::new();
    let mut group_all = false;
    let mut group_sets = GroupSet::None;
    let mut with_totals = false;
    if parser.eat_kw(Keyword::Group) {
        parser.expect_kw(Keyword::By)?;
        if parser.at_word("ALL") {
            parser.bump();
            group_all = true;
        } else if parser.at_word("ROLLUP") && parser.peek_n(1).kind == TokenKind::LParen {
            parser.bump();
            group_by = parse_expr_list(parser)?;
            group_sets = GroupSet::Rollup;
        } else if parser.at_word("CUBE") && parser.peek_n(1).kind == TokenKind::LParen {
            parser.bump();
            group_by = parse_expr_list(parser)?;
            group_sets = GroupSet::Cube;
        } else {
            loop {
                group_by.push(parse_expr(parser)?);
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
        }
        if parser.eat_kw(Keyword::With) {
            if parser.eat_kw(Keyword::Rollup) {
                group_sets = GroupSet::Rollup;
            } else if parser.at_word("CUBE") {
                parser.bump();
                group_sets = GroupSet::Cube;
            } else if parser.eat_kw(Keyword::Totals) {
                with_totals = true;
            } else {
                return Err(parser.expected("ROLLUP, CUBE or TOTALS after WITH"));
            }
            if parser.eat_kw(Keyword::With) && parser.eat_kw(Keyword::Totals) {
                with_totals = true;
            }
        }
    }

    let having = if parser.eat_kw(Keyword::Having) {
        Some(parse_expr(parser)?)
    } else {
        None
    };

    let mut set_ops = Vec::new();
    while parser.at_kw(Keyword::Union) {
        let union_span = parser.bump().span;
        let all = parser.eat_kw(Keyword::All);
        if !all {
            // `UNION DISTINCT` is the explicit spelling of plain `UNION`.
            let _ = parser.eat_kw(Keyword::Distinct);
        }
        if !parser.at_kw(Keyword::Select) {
            return Err(parser.expected("SELECT after UNION"));
        }
        let arm = select_body(parser)?;
        set_ops.push(SetOpArm {
            kind: if all {
                SetOpKind::UnionAll
            } else {
                SetOpKind::Union
            },
            select: Box::new(arm),
            span: union_span,
        });
    }

    let order_by = if parser.eat_kw(Keyword::Order) {
        parser.expect_kw(Keyword::By)?;
        parse_order_items(parser)?
    } else {
        Vec::new()
    };

    let (limit, offset, with_ties) = if parser.eat_kw(Keyword::Limit) {
        let limit = parse_u64_literal(parser, "LIMIT")?;
        let offset = if parser.eat_kw(Keyword::Offset) {
            Some(parse_u64_literal(parser, "OFFSET")?)
        } else {
            None
        };
        let ties = if parser.eat_kw(Keyword::With) {
            if parser.eat_kw(Keyword::Ties) {
                true
            } else {
                return Err(parser.expected("TIES after WITH"));
            }
        } else {
            false
        };
        (Some(limit), offset, ties)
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
        (None, None, false)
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

    let span = start.join(from.span()).join(parser.peek().span);
    Ok(Select {
        projection,
        distinct,
        ctes: Vec::new(),
        from,
        joins,
        array_join,
        set_ops,
        prewhere,
        filter,
        group_by,
        group_all,
        group_sets,
        with_totals,
        having,
        order_by,
        limit,
        offset,
        with_ties,
        settings,
        format,
        span,
    })
}

/// `FROM` source: a table or a derived table. `FINAL` and table functions stay
/// named refusals.
fn parse_from_source(parser: &mut Parser) -> Result<FromSource, ClickHouseError> {
    if parser.peek().kind == TokenKind::LParen {
        parser.bump();
        if !parser.at_kw(Keyword::Select) {
            return Err(parser.expected("SELECT in a derived table"));
        }
        let query = select(parser)?;
        parser.expect_kind(TokenKind::RParen, "')' after the derived table")?;
        let alias = parse_optional_alias(parser)?;
        return Ok(FromSource::Subquery {
            query: Box::new(query),
            alias,
        });
    }
    let name = parse_qualified_name(parser)?;
    if parser.peek().kind == TokenKind::LParen {
        // A safe table function (`T172`, `FR-CH-180`). Whether the name is a
        // product-native reader or an external escape hatch is decided by the
        // registry in sema, where it can be refused by name before any row.
        let args = parse_expr_list(parser)?;
        let alias = parse_optional_alias(parser)?;
        return Ok(FromSource::TableFunction { name, args, alias });
    }
    let final_state = if parser.at_word("FINAL") {
        parser.bump();
        true
    } else {
        false
    };
    let sample = if parser.at_word("SAMPLE") {
        Some(parse_sample(parser)?)
    } else {
        None
    };
    let alias = parse_optional_alias(parser)?;
    Ok(FromSource::Table {
        name,
        alias,
        final_state,
        sample,
    })
}

/// `SAMPLE <fraction>` where the fraction is `0.1`, `1/10` or an integer `1`.
/// An integer greater than one is a row count, which needs the table's size;
/// that form stays a named `48`.
fn parse_sample(parser: &mut Parser) -> Result<SampleClause, ClickHouseError> {
    let start = parser.bump().span;
    let token = parser.peek().clone();
    let fraction = match token.kind {
        TokenKind::Float => {
            parser.bump();
            token.text.parse::<f64>().ok()
        }
        TokenKind::Integer => {
            parser.bump();
            let numerator = crate::lexer::parse_integer(&token.text).ok_or_else(|| {
                ClickHouseError::at(BAD_ARGUMENTS, "SAMPLE value is out of range", token.span)
            })?;
            if parser.peek().kind == TokenKind::Slash {
                parser.bump();
                let denominator_token = parser.peek().clone();
                if denominator_token.kind != TokenKind::Integer {
                    return Err(parser.expected("an integer after SAMPLE n/"));
                }
                parser.bump();
                let denominator =
                    crate::lexer::parse_integer(&denominator_token.text).ok_or_else(|| {
                        ClickHouseError::at(
                            BAD_ARGUMENTS,
                            "SAMPLE denominator is out of range",
                            denominator_token.span,
                        )
                    })?;
                if denominator == 0 {
                    return Err(ClickHouseError::at(
                        BAD_ARGUMENTS,
                        "SAMPLE denominator must not be zero",
                        denominator_token.span,
                    ));
                }
                Some(numerator as f64 / denominator as f64)
            } else {
                Some(numerator as f64)
            }
        }
        _ => return Err(parser.expected("a SAMPLE fraction")),
    };
    let fraction = fraction.ok_or_else(|| {
        ClickHouseError::at(BAD_ARGUMENTS, "SAMPLE value is out of range", token.span)
    })?;
    if fraction > 1.0 {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            "SAMPLE by row count is not implemented; use a fraction between 0 and 1",
            token.span,
        ));
    }
    if !(fraction > 0.0) {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "SAMPLE fraction must be greater than zero",
            token.span,
        ));
    }
    Ok(SampleClause {
        fraction,
        span: start.join(token.span),
    })
}

fn parse_optional_alias(parser: &mut Parser) -> Result<Option<Ident>, ClickHouseError> {
    if parser.eat_kw(Keyword::As) {
        return Ok(Some(parser.expect_ident("an alias")?));
    }
    if !matches!(
        parser.peek().kind,
        TokenKind::Ident | TokenKind::QuotedIdent
    ) {
        return Ok(None);
    }
    if at_source_boundary(parser) {
        return Ok(None);
    }
    Ok(Some(parser.expect_ident("an alias")?))
}

fn at_source_boundary(parser: &Parser) -> bool {
    const WORDS: &[&str] = &[
        "ARRAY", "FINAL", "SAMPLE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "ASOF", "GLOBAL",
        "PREWHERE", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT", "SETTINGS", "FORMAT",
        "UNION", "ON", "SEMI", "ANTI", "OUTER", "USING", "INTERSECT", "EXCEPT",
    ];
    WORDS.iter().any(|word| parser.at_word(word))
}

fn parse_array_join(parser: &mut Parser) -> Result<Option<ArrayJoin>, ClickHouseError> {
    let left = parser.at_kw(Keyword::Left)
        && parser.peek_n(1).text.eq_ignore_ascii_case("ARRAY");
    if !left && !parser.at_word("ARRAY") {
        return Ok(None);
    }
    let start = if left {
        parser.bump();
        parser.bump()
    } else {
        parser.bump()
    }
    .span;
    if !parser.at_kw(Keyword::Join) {
        return Err(parser.expected("JOIN after ARRAY"));
    }
    parser.bump();
    let mut items = Vec::new();
    loop {
        let expr = parse_expr(parser)?;
        let span = expr.span();
        let alias = parse_optional_alias(parser)?;
        items.push(ArrayJoinItem { expr, alias, span });
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    let span = start.join(items.last().map(|item| item.span).unwrap_or(start));
    Ok(Some(ArrayJoin { left, items, span }))
}

fn parse_joins(parser: &mut Parser) -> Result<Vec<JoinClause>, ClickHouseError> {
    let mut joins = Vec::new();
    loop {
        // `[LEFT] ARRAY JOIN` is an array join, not a table join.
        if parser.at_word("ARRAY")
            || (parser.at_kw(Keyword::Left)
                && parser.peek_n(1).text.eq_ignore_ascii_case("ARRAY"))
        {
            break;
        }
        let mut global = false;
        if parser.eat_kw(Keyword::Global) {
            global = true;
        }
        let (kind, keyword_span) = if parser.eat_kw(Keyword::Asof) {
            (JoinType::Asof, parser.peek().span)
        } else if parser.eat_kw(Keyword::Inner) {
            (JoinType::Inner, parser.peek().span)
        } else if parser.eat_kw(Keyword::Left) {
            let kind = if parser.eat_kw(Keyword::Semi) {
                JoinType::LeftSemi
            } else if parser.eat_kw(Keyword::Anti) {
                JoinType::LeftAnti
            } else {
                JoinType::Left
            };
            (kind, parser.peek().span)
        } else if parser.eat_kw(Keyword::Right) {
            (JoinType::Right, parser.peek().span)
        } else if parser.eat_kw(Keyword::Full) {
            (JoinType::Full, parser.peek().span)
        } else if parser.eat_kw(Keyword::Cross) {
            (JoinType::Cross, parser.peek().span)
        } else if parser.at_kw(Keyword::Join) {
            (JoinType::Inner, parser.peek().span)
        } else if global {
            return Err(parser.expected("JOIN after GLOBAL"));
        } else {
            break;
        };
        // `LEFT JOIN`/`LEFT SEMI JOIN`/`LEFT ANTI JOIN`: the kind was consumed
        // and `JOIN` is still ahead. `LEFT` alone is a syntax error, not a
        // silent inner join.
        if parser.at_kw(Keyword::Join) {
            let span = keyword_span.join(parser.bump().span);
            let source = parse_from_source(parser)?;
            let on = if parser.eat_kw(Keyword::On) {
                Some(parse_expr(parser)?)
            } else if parser.at_word("USING") {
                return Err(ClickHouseError::at(
                    NOT_IMPLEMENTED,
                    "JOIN ... USING is not implemented",
                    parser.peek().span,
                ));
            } else if kind == JoinType::Cross {
                None
            } else {
                return Err(parser.expected("ON after JOIN"));
            };
            joins.push(JoinClause {
                kind,
                global,
                source,
                on,
                span,
            });
            continue;
        }
        if matches!(
            kind,
            JoinType::LeftSemi | JoinType::LeftAnti | JoinType::Asof
        ) || global
        {
            return Err(parser.expected("JOIN"));
        }
        // `ASOF JOIN` and the plain kinds all require the JOIN word.
        return Err(parser.expected("JOIN"));
    }
    Ok(joins)
}

/// A parenthesised expression list: `(a, b + 1, …)`.
fn parse_expr_list(parser: &mut Parser) -> Result<Vec<Expr>, ClickHouseError> {
    parser.expect_kind(TokenKind::LParen, "'('")?;
    let mut items = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            items.push(parse_expr(parser)?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    parser.expect_kind(TokenKind::RParen, "')'")?;
    Ok(items)
}

/// One projection item. `*`/`* EXCEPT`/`* REPLACE` keep their own shape; every
/// other item is a full expression with an optional alias.
fn parse_projection(parser: &mut Parser) -> Result<SelectItem, ClickHouseError> {
    if parser.at_word("COLUMNS") && parser.peek_n(1).kind == TokenKind::LParen {
        parser.bump();
        parser.expect_kind(TokenKind::LParen, "'(' after COLUMNS")?;
        let mut matchers = Vec::new();
        if parser.peek().kind != TokenKind::RParen {
            loop {
                let token = parser.peek().clone();
                match token.kind {
                    TokenKind::String => {
                        parser.bump();
                        matchers.push(ColumnMatcher::Regex(token.text));
                    }
                    TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_) => {
                        matchers.push(ColumnMatcher::Name(
                            parser.expect_ident("a column name in COLUMNS")?,
                        ));
                    }
                    _ => return Err(parser.expected("a COLUMNS regex or column name")),
                }
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
        }
        parser.expect_kind(TokenKind::RParen, "')' after COLUMNS")?;
        return Ok(SelectItem::Columns(matchers));
    }
    if parser.peek().kind == TokenKind::Star {
        parser.bump();
        if parser.eat_kw(Keyword::Except) {
            let names = parse_ident_list(parser)?;
            return Ok(SelectItem::WildcardExcept(names));
        }
        if parser.at_word("REPLACE") && parser.peek_n(1).kind == TokenKind::LParen {
            parser.bump();
            let mut items = Vec::new();
            parser.expect_kind(TokenKind::LParen, "'(' after REPLACE")?;
            loop {
                let expr = parse_expr(parser)?;
                parser.expect_kw(Keyword::As)?;
                let name = parser.expect_ident("a column name after AS")?;
                items.push((expr, name));
                if parser.peek().kind == TokenKind::Comma {
                    parser.bump();
                    continue;
                }
                break;
            }
            parser.expect_kind(TokenKind::RParen, "')' after the REPLACE list")?;
            return Ok(SelectItem::WildcardReplace(items));
        }
        return Ok(SelectItem::Wildcard);
    }
    let expr = parse_expr(parser)?;
    let alias = if parser.eat_kw(Keyword::As) {
        Some(parser.expect_ident("an alias")?)
    } else if matches!(
        parser.peek().kind,
        TokenKind::Ident | TokenKind::QuotedIdent
    ) {
        Some(parser.expect_ident("an alias")?)
    } else {
        None
    };
    match expr {
        Expr::Column(name) if name.parts.len() == 1 => Ok(SelectItem::Column {
            name: name.parts[0].clone(),
            alias,
        }),
        other => Ok(SelectItem::Expression { expr: other, alias }),
    }
}

fn parse_ident_list(parser: &mut Parser) -> Result<Vec<Ident>, ClickHouseError> {
    parser.expect_kind(TokenKind::LParen, "'(' after EXCEPT")?;
    let mut names = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            names.push(parser.expect_ident("a column name")?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    parser.expect_kind(TokenKind::RParen, "')' after the EXCEPT list")?;
    Ok(names)
}

pub(crate) fn parse_order_items(parser: &mut Parser) -> Result<Vec<OrderItem>, ClickHouseError> {
    let mut items = Vec::new();
    loop {
        let expr = parse_expr(parser)?;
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
        let span = expr.span().join(parser.peek().span);
        items.push(OrderItem {
            expr,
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
