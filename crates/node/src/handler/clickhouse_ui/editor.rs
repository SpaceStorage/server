//! SQL editor (`FR-CH-223`).
//!
//! Execution is the handler's own entry point, [`execute_sql_async`], on the
//! same [`SessionState`](spacestorage_handler_clickhouse::SessionState) a
//! ClickHouse HTTP client gets: the statement is routed, authorized
//! (`authorize_columnar` before any descriptor lookup), admitted, executed and
//! recorded in `system.query_log` exactly once. Completion is read from
//! `system.databases` / `system.tables` / `system.columns` / `system.functions`
//! on that same session, so an offered name is a name the engine really has.

use serde_json::Value;

use spacestorage_handler_clickhouse::{ClickHouseReply, execute_sql_async};

use super::{
    CH_UI_MAX_COMPLETIONS, ChUiError, ChUiScope, ChUiService, Completion, CompletionRequest,
    EditorReply, elapsed_ms, now_marker, quote_string,
};
use spacestorage_admin_ui::UiPrincipal;

/// The language vocabulary the highlighter and completion share. These are
/// ClickHouse keywords, not engine data: every engine object a candidate names
/// is read from a `system.*` table.
pub(crate) const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "SETTINGS",
    "FORMAT",
    "INSERT INTO",
    "VALUES",
    "CREATE TABLE",
    "CREATE DATABASE",
    "CREATE VIEW",
    "CREATE MATERIALIZED VIEW",
    "CREATE DICTIONARY",
    "CREATE INDEX",
    "ALTER TABLE",
    "DETACH PARTITION",
    "ATTACH PARTITION",
    "DROP PARTITION",
    "DROP TABLE",
    "TRUNCATE TABLE",
    "RENAME TABLE",
    "EXCHANGE TABLES",
    "SHOW DATABASES",
    "SHOW TABLES",
    "SHOW CREATE TABLE",
    "SHOW COLUMNS",
    "SHOW SETTINGS",
    "DESCRIBE TABLE",
    "EXISTS TABLE",
    "EXISTS DATABASE",
    "EXPLAIN",
    "EXPLAIN AST",
    "EXPLAIN SYNTAX",
    "EXPLAIN PLAN",
    "EXPLAIN PIPELINE",
    "EXPLAIN ESTIMATE",
    "UNION ALL",
    "INNER JOIN",
    "LEFT JOIN",
    "ASOF JOIN",
    "ARRAY JOIN",
    "PREWHERE",
    "FINAL",
    "SAMPLE",
    "ENGINE",
    "MergeTree",
    "ReplacingMergeTree",
    "Distributed",
    "ON CLUSTER",
    "PARTITION BY",
    "PRIMARY KEY",
    "TTL",
];

/// Execute one statement (or a semicolon script) through the handler.
pub(crate) async fn execute(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    sql: &str,
) -> Result<EditorReply, ChUiError> {
    let sql = sql.trim();
    if sql.is_empty() {
        return Err(ChUiError::Invalid(
            "the editor statement is empty; nothing was executed".into(),
        ));
    }
    let mut session = service.session(principal, scope)?;
    let started = now_marker();
    let reply = execute_sql_async(&mut session, sql).await;
    let elapsed = elapsed_ms(started);
    to_editor_reply(service, reply, elapsed)
}

fn to_editor_reply(
    service: &ChUiService,
    reply: ClickHouseReply,
    elapsed: u64,
) -> Result<EditorReply, ChUiError> {
    match reply {
        ClickHouseReply::Ok => Ok(EditorReply::Ok {
            elapsed_ms: elapsed,
        }),
        // `FR-CH-023`: a script keeps its per-statement framing. The engine
        // stops at the first failure and its reply is the last element, so a
        // failing element is returned as the panel error with its own code.
        ClickHouseReply::Batch(replies) => {
            let mut statements = Vec::with_capacity(replies.len());
            for reply in replies {
                statements.push(to_editor_reply(service, reply, elapsed)?);
            }
            Ok(EditorReply::Batch { statements })
        }
        other => {
            let rows = service.decode(other)?;
            Ok(EditorReply::Rows {
                rows_count: rows.len() as u64,
                columns: rows.columns,
                rows: rows.rows,
                elapsed_ms: elapsed,
            })
        }
    }
}

/// Schema-aware completion from real engine state. The bound is declared:
/// more matches than [`CH_UI_MAX_COMPLETIONS`] is refused by name instead of
/// silently truncated.
pub(crate) async fn complete(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    request: &CompletionRequest,
) -> Result<Vec<Completion>, ChUiError> {
    let prefix = request.prefix.trim().to_ascii_lowercase();
    if prefix.is_empty() {
        return Err(ChUiError::Invalid(
            "completion requires at least one character of prefix".into(),
        ));
    }
    let scope = ChUiScope {
        database: request
            .database
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| scope.database.clone()),
    };
    let mut session = service.session(principal, &scope)?;
    let mut out: Vec<Completion> = Vec::new();

    for keyword in KEYWORDS {
        if keyword.to_ascii_lowercase().starts_with(&prefix) {
            out.push(Completion {
                text: (*keyword).to_string(),
                kind: "keyword",
                detail: None,
            });
        }
    }

    let databases = service
        .rows(
            &mut session,
            "SELECT name FROM system.databases ORDER BY name",
        )
        .await?;
    for row in &databases.rows {
        if let Some(name) = row.get("name").and_then(Value::as_str) {
            if name.to_ascii_lowercase().starts_with(&prefix) {
                out.push(Completion {
                    text: name.to_string(),
                    kind: "database",
                    detail: None,
                });
            }
        }
    }

    let tables = service
        .rows(
            &mut session,
            "SELECT database, name FROM system.tables ORDER BY name",
        )
        .await?;
    for row in &tables.rows {
        if let Some(name) = row.get("name").and_then(Value::as_str) {
            if name.to_ascii_lowercase().starts_with(&prefix) {
                out.push(Completion {
                    text: name.to_string(),
                    kind: "table",
                    detail: row
                        .get("database")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
        }
    }

    let functions = service
        .rows(
            &mut session,
            "SELECT name, is_aggregate FROM system.functions ORDER BY name",
        )
        .await?;
    for row in &functions.rows {
        if let Some(name) = row.get("name").and_then(Value::as_str) {
            if name.to_ascii_lowercase().starts_with(&prefix) {
                out.push(Completion {
                    text: name.to_string(),
                    kind: "function",
                    detail: None,
                });
            }
        }
    }

    let table = request
        .table
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(table) = table {
        let mut sql = String::from("SELECT name, type FROM system.columns WHERE table = ");
        sql.push_str(&quote_string(table));
        if let Some(database) = request
            .database
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            sql.push_str(" AND database = ");
            sql.push_str(&quote_string(database));
        }
        sql.push_str(" ORDER BY position");
        let columns = service.rows(&mut session, &sql).await?;
        for row in &columns.rows {
            if let Some(name) = row.get("name").and_then(Value::as_str) {
                if name.to_ascii_lowercase().starts_with(&prefix) {
                    out.push(Completion {
                        text: name.to_string(),
                        kind: "column",
                        detail: row.get("type").and_then(Value::as_str).map(str::to_string),
                    });
                }
            }
        }
    }

    // Stable order: keywords, then databases, tables, columns, functions; each
    // alphabetically. A duplicate name from two sources keeps the first.
    out.sort_by(|a, b| (a.kind, &a.text).cmp(&(b.kind, &b.text)));
    out.dedup_by(|a, b| a.kind == b.kind && a.text == b.text);
    if out.len() > CH_UI_MAX_COMPLETIONS {
        return Err(ChUiError::Bound {
            what: "completion candidates",
            requested: out.len() as u64,
            max: CH_UI_MAX_COMPLETIONS as u64,
        });
    }
    Ok(out)
}
