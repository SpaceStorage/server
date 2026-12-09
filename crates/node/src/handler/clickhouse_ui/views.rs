//! Views and dictionaries (`FR-CH-228`).
//!
//! Both panels read live engine state: `system.tables` filtered to the `View` /
//! `MaterializedView` engines, `system.view_refreshes` for the refreshable
//! schedule and outcome, and `system.dictionaries` for the dictionary
//! definition, layout, source, element count, timestamps and last failure. There
//! is no separate view or dictionary registry in this module.
//!
//! Management is DDL through the same handler entry point a client uses:
//! `DROP VIEW`, `DROP DICTIONARY` and `SYSTEM RELOAD DICTIONARY` are ordinary
//! statements, so tenant binding (`497`), RBAC and admission are the engine's,
//! not the panel's. Creation is the editor's job — `CREATE VIEW` /
//! `CREATE MATERIALIZED VIEW` / `CREATE DICTIONARY` are ordinary statements on
//! `/v1/ch/query`, and the panel links to it instead of growing a second SQL
//! writer.

use serde_json::{Value, json};

use spacestorage_handler_clickhouse::{ClickHouseReply, execute_sql_async};

use super::{
    ChUiError, ChUiScope, ChUiService, ObjectActionRequest, elapsed_ms, now_marker, quote_ident,
};
use spacestorage_admin_ui::UiPrincipal;

/// The actions `/v1/ch/objects/action` accepts for a view. A view owns no part
/// and has no refresh schedule of its own that the engine can force, so `drop`
/// is the whole set (`SYSTEM REFRESH VIEW` is not a statement this build has).
pub(crate) const VIEW_ACTIONS: [&str; 1] = ["drop"];
/// The actions `/v1/ch/objects/action` accepts for a dictionary.
pub(crate) const DICTIONARY_ACTIONS: [&str; 2] = ["reload", "drop"];

/// Views and materialized views the tenant owns, plus the refreshable schedule
/// rows for the materialized views that declare one.
pub(crate) async fn views(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
) -> Result<Value, ChUiError> {
    let mut session = service.session(principal, scope)?;
    // `system.tables` is already filtered to the session namespace by the
    // engine, so this lists every view of the tenant, not a guessed database.
    let views = service
        .rows(
            &mut session,
            "SELECT database, name, engine, create_table_query \
             FROM system.tables WHERE engine IN ('View', 'MaterializedView') \
             ORDER BY database, name",
        )
        .await?;
    let refreshes = service
        .rows(
            &mut session,
            "SELECT database, view, status, refresh_seconds, last_success_time, \
             last_attempt_time, rows_written, elapsed_ms, last_exception \
             FROM system.view_refreshes ORDER BY database, view",
        )
        .await?;
    Ok(json!({
        "views": views.rows,
        "refreshes": refreshes.rows,
        "actions": VIEW_ACTIONS,
        "create_note": "create a view by running CREATE [MATERIALIZED] VIEW in the SQL editor; \
                        it is the same statement a client sends",
    }))
}

/// Dictionaries the tenant owns, with the engine's own definition and status.
pub(crate) async fn dictionaries(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
) -> Result<Value, ChUiError> {
    let mut session = service.session(principal, scope)?;
    let rows = service
        .rows(
            &mut session,
            "SELECT database, name, status, origin, key_names, attribute_names, source, \
             layout, lifetime_min, lifetime_max, element_count, last_success_time, \
             last_attempt_time, last_exception \
             FROM system.dictionaries ORDER BY database, name",
        )
        .await?;
    Ok(json!({
        "dictionaries": rows.rows,
        "actions": DICTIONARY_ACTIONS,
        "create_note": "create a dictionary by running CREATE DICTIONARY in the SQL editor; \
                        reload is SYSTEM RELOAD DICTIONARY through the same gate",
    }))
}

/// `DROP VIEW` / `DROP DICTIONARY` / `SYSTEM RELOAD DICTIONARY` through the SQL
/// gate. The object is named by its own database (`system.tables.database`), not
/// by the console scope, so a view inside a secondary database is addressable.
pub(crate) async fn action(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    request: &ObjectActionRequest,
) -> Result<Value, ChUiError> {
    let database = request.database.trim();
    let name = request.name.trim();
    if database.is_empty() || name.is_empty() {
        return Err(ChUiError::Invalid(
            "a database and an object name are required".into(),
        ));
    }
    let (kind, action) = (
        request.kind.trim().to_ascii_lowercase(),
        request.action.trim().to_ascii_lowercase(),
    );
    let sql = match (kind.as_str(), action.as_str()) {
        ("view", "drop") => format!(
            "DROP VIEW {}.{}",
            quote_ident(database),
            quote_ident(name)
        ),
        ("dictionary", "drop") => format!(
            "DROP DICTIONARY {}.{}",
            quote_ident(database),
            quote_ident(name)
        ),
        ("dictionary", "reload") => format!(
            "SYSTEM RELOAD DICTIONARY {}.{}",
            quote_ident(database),
            quote_ident(name)
        ),
        ("view", other) => {
            return Err(ChUiError::Invalid(format!(
                "view action {other} is not supported; this build offers drop \
                 (a view has no engine-side refresh to force)"
            )))
        }
        ("dictionary", other) => {
            return Err(ChUiError::Invalid(format!(
                "dictionary action {other} is not supported; use reload or drop"
            )))
        }
        (other, _) => {
            return Err(ChUiError::Invalid(format!(
                "object kind {other} is not supported; use view or dictionary"
            )))
        }
    };
    // The console scope stays the tenant the caller addressed; the statement's
    // own qualified name resolves the object inside it.
    let mut session = service.session(principal, scope)?;
    let started = now_marker();
    match execute_sql_async(&mut session, &sql).await {
        ClickHouseReply::Ok => Ok(json!({
            "database": database,
            "name": name,
            "kind": kind,
            "action": action,
            "sql": sql,
            "elapsed_ms": elapsed_ms(started),
        })),
        other => Err(service.decode(other).err().unwrap_or_else(|| {
            ChUiError::Invalid("the engine accepted the object action with no result".into())
        })),
    }
}
