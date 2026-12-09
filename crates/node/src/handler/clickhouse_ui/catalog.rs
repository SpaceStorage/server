//! Catalog inspection (`FR-CH-222`): databases, tables and columns read through
//! `system.databases` / `system.tables` / `system.columns` on the same session a
//! SQL statement runs on. Nothing here reads the catalog API directly, so the
//! panel cannot drift from what `SHOW`/`DESCRIBE` would answer.

use serde_json::{Value, json};

use super::{ChUiColumn, ChUiError, ChUiScope, ChUiService, quote_string};
use spacestorage_admin_ui::UiPrincipal;

/// `SELECT … FROM system.databases` for the session's namespace.
pub(crate) async fn databases(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
) -> Result<Vec<Value>, ChUiError> {
    let mut session = service.session(principal, scope)?;
    let rows = service
        .rows(
            &mut session,
            "SELECT name, engine, tables, bytes, data_path \
             FROM system.databases ORDER BY name",
        )
        .await?;
    Ok(rows.rows)
}

/// `SELECT … FROM system.tables WHERE database = …`.
pub(crate) async fn tables(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    database: &str,
) -> Result<Vec<Value>, ChUiError> {
    let database = database.trim();
    if database.is_empty() {
        return Err(ChUiError::Invalid("a database name is required".into()));
    }
    let mut session = service.session(principal, scope)?;
    let rows = service
        .rows(
            &mut session,
            &format!(
                "SELECT database, name, engine, total_rows, total_bytes, parts, active_parts, \
                 sorting_key, partition_key, primary_key, create_table_query \
                 FROM system.tables WHERE database = {} ORDER BY name",
                quote_string(database)
            ),
        )
        .await?;
    if rows.rows.is_empty() {
        // `system.databases` names the tenant's databases; an empty table list
        // for a database the tenant owns is real. Distinguish the two so a
        // mistyped database is not presented as an empty catalog.
        let known = service
            .rows(
                &mut session,
                &format!(
                    "SELECT name FROM system.databases WHERE name = {}",
                    quote_string(database)
                ),
            )
            .await?;
        if known.rows.is_empty() {
            return Err(ChUiError::UnknownObject(format!(
                "database {database} does not exist in this tenant"
            )));
        }
    }
    Ok(rows.rows)
}

/// `SELECT … FROM system.columns WHERE database = … AND table = …` plus the
/// table's own descriptor row, so the detail page shows real engine metadata.
pub(crate) async fn table(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    database: &str,
    table: &str,
) -> Result<Value, ChUiError> {
    let database = database.trim();
    let table = table.trim();
    if database.is_empty() || table.is_empty() {
        return Err(ChUiError::Invalid(
            "a database and a table name are required".into(),
        ));
    }
    let mut session = service.session(principal, scope)?;
    let columns = service
        .rows(
            &mut session,
            &format!(
                "SELECT database, table, name, type, position, default_kind, \
                 default_expression, compression_codec \
                 FROM system.columns WHERE database = {} AND table = {} ORDER BY position",
                quote_string(database),
                quote_string(table)
            ),
        )
        .await?;
    if columns.rows.is_empty() {
        return Err(ChUiError::UnknownObject(format!(
            "table {database}.{table} has no columns in this tenant"
        )));
    }
    let descriptor = service
        .rows(
            &mut session,
            &format!(
                "SELECT database, name, engine, total_rows, total_bytes, parts, active_parts, \
                 sorting_key, partition_key, primary_key, create_table_query \
                 FROM system.tables WHERE database = {} AND name = {}",
                quote_string(database),
                quote_string(table)
            ),
        )
        .await?;
    let typed: Vec<ChUiColumn> = columns
        .rows
        .iter()
        .map(|row| ChUiColumn {
            name: row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            type_name: row
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
        .collect();
    Ok(json!({
        "database": database,
        "table": table,
        "descriptor": descriptor.rows.first().cloned().unwrap_or(Value::Null),
        "columns": columns.rows,
        "types": typed,
    }))
}
