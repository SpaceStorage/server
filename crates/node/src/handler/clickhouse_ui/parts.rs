//! Parts, partitions and skipping indexes (`FR-CH-227`).
//!
//! `system.parts` and `system.data_skipping_indices` are the engine's live view
//! of the table's on-disk state. The partition list is a grouping of those real
//! part rows, not a second source. `DETACH`, `ATTACH` and `DROP PARTITION` are
//! `ALTER TABLE … PARTITION ID '<id>'` statements executed through the same
//! handler entry point, so they pass the same authorization and admission as a
//! client's `ALTER`. The engine has no index DDL, so an index is inspect-only
//! and an index action is refused by name instead of being offered.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use spacestorage_handler_clickhouse::{ClickHouseReply, execute_sql_async};

use super::{
    ChUiError, ChUiScope, ChUiService, PartActionRequest, elapsed_ms, now_marker, quote_ident,
    quote_string,
};
use spacestorage_admin_ui::UiPrincipal;

/// The actions this build can run, in the order the panel offers them.
const PART_ACTIONS: [&str; 3] = ["detach", "attach", "drop"];

fn split_names(database: &str, table: &str) -> Result<(String, String), ChUiError> {
    let database = database.trim().to_string();
    let table = table.trim().to_string();
    if database.is_empty() || table.is_empty() {
        return Err(ChUiError::Invalid(
            "a database and a table name are required".into(),
        ));
    }
    Ok((database, table))
}

/// Parts, grouped partitions and skipping indexes for one table.
pub(crate) async fn parts(
    service: &ChUiService,
    principal: &UiPrincipal,
    scope: &ChUiScope,
    database: &str,
    table: &str,
) -> Result<Value, ChUiError> {
    let (database, table) = split_names(database, table)?;
    let scope = ChUiScope {
        database: Some(database.clone()),
        ..scope.clone()
    };
    let mut session = service.session(principal, &scope)?;
    // `system.columns` is non-empty exactly when the table exists in this
    // tenant; an absent table is named rather than reported as "no parts".
    let columns = service
        .rows(
            &mut session,
            &format!(
                "SELECT name FROM system.columns WHERE database = {} AND table = {}",
                quote_string(&database),
                quote_string(&table)
            ),
        )
        .await?;
    if columns.rows.is_empty() {
        return Err(ChUiError::UnknownObject(format!(
            "table {database}.{table} does not exist in this tenant"
        )));
    }
    let parts = service
        .rows(
            &mut session,
            &format!(
                "SELECT database, table, part_name, partition_id, level, rows, bytes_on_disk, \
                 active, modification_time, checksum, min_key, max_key FROM system.parts \
                 WHERE database = {} AND table = {} ORDER BY part_name",
                quote_string(&database),
                quote_string(&table)
            ),
        )
        .await?;
    let indexes = service
        .rows(
            &mut session,
            &format!(
                "SELECT database, table, name, type, column, granularity, parts, bytes \
                 FROM system.data_skipping_indices WHERE database = {} AND table = {} \
                 ORDER BY name",
                quote_string(&database),
                quote_string(&table)
            ),
        )
        .await?;

    // Group the live part rows by the stored `partition_id`. Only real rows are
    // summed; a table with no parts has no partitions.
    let mut grouped: BTreeMap<String, (u64, u64, u64, u64)> = BTreeMap::new();
    for row in &parts.rows {
        let Some(id) = row.get("partition_id").and_then(Value::as_str) else {
            continue;
        };
        let rows = row.get("rows").and_then(Value::as_u64).unwrap_or(0);
        let bytes = row
            .get("bytes_on_disk")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let active = row.get("active").and_then(Value::as_u64).unwrap_or(0);
        let entry = grouped.entry(id.to_string()).or_insert((0, 0, 0, 0));
        entry.0 += rows;
        entry.1 += bytes;
        entry.2 += 1;
        entry.3 += u64::from(active > 0);
    }
    let partitions: Vec<Value> = grouped
        .into_iter()
        .map(|(partition_id, (rows, bytes, parts, active_parts))| {
            json!({
                "partition_id": partition_id,
                "rows": rows,
                "bytes_on_disk": bytes,
                "parts": parts,
                "active_parts": active_parts,
            })
        })
        .collect();

    Ok(json!({
        "database": database,
        "table": table,
        "parts": parts.rows,
        "partitions": partitions,
        "indexes": indexes.rows,
        "actions": PART_ACTIONS,
        "index_actions": [],
        "index_note": "the engine exposes no index DDL; skipping indexes are inspect-only",
    }))
}

/// `DETACH` / `ATTACH` / `DROP PARTITION` through the SQL gate.
pub(crate) async fn action(
    service: &ChUiService,
    principal: &UiPrincipal,
    request: &PartActionRequest,
) -> Result<Value, ChUiError> {
    let (database, table) = split_names(&request.database, &request.table)?;
    let keyword = match request.action.trim().to_ascii_lowercase().as_str() {
        "detach" => "DETACH",
        "attach" => "ATTACH",
        "drop" => "DROP",
        other => {
            return Err(ChUiError::Invalid(format!(
                "partition action {other} is not supported; use detach, attach or drop"
            )));
        }
    };
    let partition_id = request.partition_id.trim();
    if partition_id.is_empty() {
        return Err(ChUiError::Invalid(
            "a stored partition id from system.parts is required".into(),
        ));
    }
    let sql = format!(
        "ALTER TABLE {}.{} {keyword} PARTITION ID {}",
        quote_ident(&database),
        quote_ident(&table),
        quote_string(partition_id)
    );
    let scope = ChUiScope {
        database: Some(database.clone()),
    };
    let mut session = service.session(principal, &scope)?;
    let started = now_marker();
    match execute_sql_async(&mut session, &sql).await {
        ClickHouseReply::Ok => Ok(json!({
            "database": database,
            "table": table,
            "action": keyword.to_ascii_lowercase(),
            "partition_id": partition_id,
            "sql": sql,
            "elapsed_ms": elapsed_ms(started),
        })),
        other => Err(service.decode(other).err().unwrap_or_else(|| {
            ChUiError::Invalid("the engine accepted the partition action with no result".into())
        })),
    }
}
