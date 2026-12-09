//! Query history, plan and profile (`FR-CH-224`).
//!
//! `system.query_log` is filled by the executor itself for every statement that
//! finished (or failed) under a principal, and the engine already strips rows
//! whose tenant is not the session's namespace. The console filters that live
//! set down to the caller's own login, so a panel never shows another login's
//! statement, and `EXPLAIN` runs through the same handler entry point a query
//! does — the plan is the plan the engine would execute, not a re-derivation.

use serde_json::{Value, json};

use super::{
    CH_UI_DEFAULT_HISTORY_ROWS, CH_UI_MAX_HISTORY_ROWS, ChUiError, ChUiScope, ChUiService,
    QueryRows, quote_string,
};
use spacestorage_admin_ui::UiPrincipal;

/// The recorded columns a history row exposes. They are the engine's own
/// `system.query_log` fields (`crates/columnar/src/system.rs`), so a profile is
/// the counters and the duration the executor recorded.
const HISTORY_SELECT: &str = "SELECT type, event_date, event_time, query_start_time, \
     query_duration_ms, query_id, query, user, tenant, is_initial_query, read_rows, \
     read_bytes, written_rows, result_rows, memory_usage, exception_code, exception, \
     settings, cancelled FROM system.query_log";

fn page_limit(limit: Option<usize>) -> Result<usize, ChUiError> {
    let limit = limit.unwrap_or(CH_UI_DEFAULT_HISTORY_ROWS);
    if limit == 0 || limit > CH_UI_MAX_HISTORY_ROWS {
        return Err(ChUiError::Bound {
            what: "query history rows",
            requested: limit as u64,
            max: CH_UI_MAX_HISTORY_ROWS as u64,
        });
    }
    Ok(limit)
}

/// The console principal's own finished statements, newest first.
pub(crate) async fn history(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    limit: Option<usize>,
) -> Result<Vec<Value>, ChUiError> {
    let limit = page_limit(limit)?;
    let login = service.login_for(principal)?;
    let mut session = service.session(principal, scope)?;
    let sql = format!(
        "{HISTORY_SELECT} WHERE user = {} ORDER BY event_time DESC LIMIT {limit}",
        quote_string(&login)
    );
    let rows = service.rows(&mut session, &sql).await?;
    Ok(rows.rows)
}

/// One recorded statement with its counters, duration and exception, addressed
/// by `query_id` and still scoped to the caller's login.
pub(crate) async fn entry(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    query_id: &str,
) -> Result<Value, ChUiError> {
    let query_id = query_id.trim();
    if query_id.is_empty() {
        return Err(ChUiError::Invalid("a query id is required".into()));
    }
    let login = service.login_for(principal)?;
    let mut session = service.session(principal, scope)?;
    let sql = format!(
        "{HISTORY_SELECT} WHERE query_id = {} AND user = {} LIMIT 1",
        quote_string(query_id),
        quote_string(&login)
    );
    let rows = service.rows(&mut session, &sql).await?;
    let Some(row) = rows.rows.into_iter().next() else {
        return Err(ChUiError::UnknownObject(format!(
            "query {query_id} is not in this login's recorded history"
        )));
    };
    Ok(json!({
        "query_id": query_id,
        "entry": row,
    }))
}

/// The real plan for a statement: `EXPLAIN` runs through the handler, so the
/// text is the engine's own plan rendering for this session and this catalog.
pub(crate) async fn explain(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    sql: &str,
) -> Result<QueryRows, ChUiError> {
    let sql = sql.trim();
    if sql.is_empty() {
        return Err(ChUiError::Invalid(
            "the plan view needs a statement to explain".into(),
        ));
    }
    let statement = if sql.to_ascii_uppercase().starts_with("EXPLAIN") {
        sql.to_string()
    } else {
        format!("EXPLAIN {sql}")
    };
    let mut session = service.session(principal, scope)?;
    service.rows(&mut session, &statement).await
}
