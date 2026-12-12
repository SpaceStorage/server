//! Admin JSON surface for the Cassandra engine (`/v1/cassandra/*`).
//!
//! Every route requires an authenticated console session; the Cassandra
//! section is cluster state, so [`require_ui_session`] already refuses a
//! namespace-scoped principal. Mutating routes additionally require
//! `cluster_admin`.

use crate::Node;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use spacestorage_handler_cassandra::engine::{CassandraEngine, EngineSession};
use spacestorage_handler_cassandra::exec::{ExecResult, SelectOptions, value_to_serde_json};
use spacestorage_handler_cassandra::schema::{Keyspace, Table};
use spacestorage_types::cql::CqlValue;

use super::admin_http::{require_ui_session, with_ui_json, with_ui_json_for_grant};
use super::effective_grant::ui_session_grant;
use spacestorage_admin_ui::refusal::isolation_forbidden_section;

const SECTION_PATH: &str = "/ui/cassandra";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn error_body(code: &str, message: impl Into<String>) -> Value {
    json!({ "code": code, "message": message.into() })
}

fn bad_request(code: &str, message: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(error_body(code, message))).into_response()
}

fn not_found(message: impl Into<String>) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(error_body("not_found", message)),
    )
        .into_response()
}

fn unavailable(message: impl Into<String>) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(error_body("cassandra_unavailable", message)),
    )
        .into_response()
}

fn forbidden(message: impl Into<String>) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(error_body("forbidden", message)),
    )
        .into_response()
}

async fn open_engine(node: &Node) -> Result<Arc<CassandraEngine>, Response> {
    node.cassandra
        .read()
        .await
        .clone()
        .ok_or_else(|| unavailable("the Cassandra engine is not open on this node"))
}

fn table_json(table: &Table) -> Value {
    json!({
        "keyspace": table.keyspace,
        "name": table.name,
        "id": table.id.to_string(),
        "schema_version": table.schema_version.to_string(),
        "partition_key": table.partition_key,
        "clustering_key": table.clustering_key,
        "columns": table
            .columns
            .iter()
            .map(|column| json!({
                "name": column.name,
                "type": column.ty.cql_name(),
                "kind": column.kind.as_str(),
                "position": column.position,
            }))
            .collect::<Vec<_>>(),
        "indexes": table
            .indexes
            .values()
            .map(|index| json!({
                "name": index.name,
                "column": index.column,
                "kind": index.kind,
            }))
            .collect::<Vec<_>>(),
        "views": table
            .views
            .values()
            .map(|view| json!({
                "name": view.name,
                "base_table": view.base_table,
                "partition_key": view.partition_key,
                "clustering_key": view.clustering_key,
                "columns": view.columns,
                "where": view.where_clause,
            }))
            .collect::<Vec<_>>(),
        "options": table.options.to_options(),
        "cql": table.describe(),
    })
}

fn keyspace_json(keyspace: &Keyspace) -> Value {
    json!({
        "name": keyspace.name,
        "replication": keyspace.replication.describe(),
        "durable_writes": keyspace.durable_writes,
        "schema_version": keyspace.schema_version.to_string(),
        "types": keyspace
            .types
            .values()
            .map(|udt| json!({
                "name": udt.name,
                "frozen": udt.frozen,
                "fields": udt
                    .fields
                    .iter()
                    .map(|(name, ty)| json!({ "name": name, "type": ty.cql_name() }))
                    .collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
        "tables": keyspace
            .tables
            .values()
            .map(table_json)
            .collect::<Vec<_>>(),
    })
}

fn rows_json(rows: spacestorage_handler_cassandra::exec::RowSet) -> Value {
    let columns = rows
        .columns
        .iter()
        .map(|column| {
            json!({
                "keyspace": column.keyspace,
                "table": column.table,
                "name": column.name,
                "type": column.ty.cql_name(),
            })
        })
        .collect::<Vec<_>>();
    let mut decoded = Vec::with_capacity(rows.rows.len());
    for row in &rows.rows {
        let mut object = serde_json::Map::new();
        for (index, cell) in row.iter().enumerate() {
            let Some(column) = rows.columns.get(index) else {
                continue;
            };
            let value = match CqlValue::decode(&column.ty, cell.as_deref()) {
                Ok(Some(value)) => value_to_serde_json(&value),
                Ok(None) => Value::Null,
                Err(error) => Value::String(format!("<undecodable: {error}>")),
            };
            object.insert(column.name.clone(), value);
        }
        decoded.push(Value::Object(object));
    }
    json!({
        "kind": "rows",
        "columns": columns,
        "rows": decoded,
        "row_count": decoded.len(),
        "paging_state": rows.paging_state.map(hex_encode),
    })
}

fn hex_encode(bytes: Vec<u8>) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let hi = (bytes[index] as char).to_digit(16)?;
        let lo = (bytes[index + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        index += 2;
    }
    Some(out)
}

fn result_json(result: ExecResult) -> Value {
    match result {
        ExecResult::Void => json!({ "kind": "void" }),
        ExecResult::Rows(rows) => rows_json(rows),
        ExecResult::SetKeyspace(keyspace) => {
            json!({ "kind": "set_keyspace", "keyspace": keyspace })
        }
        ExecResult::SchemaChange(changes) => json!({
            "kind": "schema_change",
            "changes": changes
                .iter()
                .map(|change| json!({
                    "change": format!("{:?}", change.change).to_ascii_lowercase(),
                    "target": format!("{:?}", change.target).to_ascii_lowercase(),
                    "keyspace": change.keyspace,
                    "object": change.object,
                }))
                .collect::<Vec<_>>(),
        }),
    }
}

/// Authenticate, then require a cluster-scoped session for a mutation.
async fn session_for(
    node: &Arc<Node>,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<spacestorage_admin_ui::UiPrincipal, Response> {
    let principal = require_ui_session(node, headers, SECTION_PATH).await?;
    if !principal.cluster_admin {
        let refusal = (StatusCode::FORBIDDEN, Json(isolation_forbidden_section())).into_response();
        if let Some((_, grant)) = ui_session_grant(node, headers).await {
            return Err(with_ui_json_for_grant(node, Some(&grant), refusal));
        }
        return Err(with_ui_json(node, refusal));
    }
    let _ = mutation;
    Ok(principal)
}

#[derive(Debug, Deserialize, Default)]
pub struct QueryBody {
    #[serde(default)]
    pub keyspace: Option<String>,
    pub query: String,
    /// CQL literal per bind marker, in marker order (`null` = unset).
    #[serde(default)]
    pub values: Vec<Option<String>>,
    #[serde(default)]
    pub page_size: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub consistency: Option<String>,
    #[serde(default)]
    pub paging_state: Option<String>,
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

/// `GET /v1/cassandra/status`
pub async fn status(State(node): State<Arc<Node>>, headers: HeaderMap) -> Response {
    if let Err(response) = session_for(&node, &headers, false).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    with_ui_json(&node, Json(engine.cluster_status()).into_response())
}

/// `GET /v1/cassandra/schema` — every keyspace with tables, columns, UDTs.
pub async fn schema(State(node): State<Arc<Node>>, headers: HeaderMap) -> Response {
    if let Err(response) = session_for(&node, &headers, false).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let schema = engine.schema();
    let payload = json!({
        "cluster_name": schema.cluster_name,
        "schema_version": schema.schema_version.to_string(),
        "partitioner": "org.apache.cassandra.dht.Murmur3Partitioner",
        "keyspaces": schema
            .keyspaces
            .values()
            .map(keyspace_json)
            .collect::<Vec<_>>(),
    });
    with_ui_json(&node, Json(payload).into_response())
}

/// `GET /v1/cassandra/keyspaces/{keyspace}`
pub async fn keyspace_detail(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path(keyspace): Path<String>,
) -> Response {
    if let Err(response) = session_for(&node, &headers, false).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let schema = engine.schema();
    match schema.keyspace(&keyspace) {
        Some(found) => with_ui_json(&node, Json(keyspace_json(found)).into_response()),
        None => with_ui_json(&node, not_found(format!("keyspace {keyspace} not found"))),
    }
}

/// `GET /v1/cassandra/keyspaces/{keyspace}/tables/{table}` — schema + storage stats.
pub async fn table_detail(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path((keyspace, table)): Path<(String, String)>,
) -> Response {
    if let Err(response) = session_for(&node, &headers, false).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let schema = engine.schema();
    let Some(found) = schema.table(&keyspace, &table) else {
        return with_ui_json(
            &node,
            not_found(format!("table {keyspace}.{table} not found")),
        );
    };
    let stats = engine.table_stats(&keyspace, &table);
    let cql = found.describe();
    let mut payload = table_json(found);
    payload["cql"] = Value::String(cql);
    payload["stats"] = match stats {
        Some(stats) => json!({
            "partitions": stats.partition_count,
            "sstables": stats.sstable_count,
            "memtable_bytes": stats.memtable_bytes,
            "disk_bytes": stats.disk_bytes,
            "reads": stats.read_count,
            "writes": stats.write_count,
            "flushes": stats.flush_count,
            "compactions": stats.compaction_count,
        }),
        None => Value::Null,
    };
    with_ui_json(&node, Json(payload).into_response())
}

/// `GET /v1/cassandra/diagnostics` — process-local engine state.
pub async fn diagnostics(State(node): State<Arc<Node>>, headers: HeaderMap) -> Response {
    if let Err(response) = session_for(&node, &headers, false).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let config = engine.config();
    let ring = engine.ring();
    let payload = json!({
        "data_dir": engine.data_dir().to_string_lossy(),
        "host_id": config.node.host_id.to_string(),
        "address": config.node.address.to_string(),
        "datacenter": config.node.datacenter,
        "rack": config.node.rack,
        "tokens": config.node.tokens,
        "uptime_ms": engine.uptime_ms(),
        "schema_version": engine.schema_version().to_string(),
        "prepared_statements": engine.prepared_count(),
        "read_repairs": engine.read_repair_count(),
        "pending_hints": engine.pending_hints(),
        "hint_backlog": engine.hint_backlog(),
        "write_consistency": "per-mutation, coordinator gate serialises LWT",
        "ring": ring
            .assignments()
            .into_iter()
            .map(|(token, ring_node)| json!({
                "token": token,
                "host_id": ring_node.host_id,
                "address": ring_node.address.to_string(),
                "datacenter": ring_node.datacenter,
                "rack": ring_node.rack,
                "up": ring_node.up,
            }))
            .collect::<Vec<_>>(),
    });
    with_ui_json(&node, Json(payload).into_response())
}

/// `GET /v1/cassandra/hints`
pub async fn hints(State(node): State<Arc<Node>>, headers: HeaderMap) -> Response {
    if let Err(response) = session_for(&node, &headers, false).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let payload = json!({
        "pending": engine.pending_hints(),
        "backlog": engine.hint_backlog(),
    });
    with_ui_json(&node, Json(payload).into_response())
}

/// `POST /v1/cassandra/hints/replay`
pub async fn replay_hints(State(node): State<Arc<Node>>, headers: HeaderMap) -> Response {
    if let Err(response) = session_for(&node, &headers, true).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let replayed = engine.replay_all_hints().await;
    with_ui_json(
        &node,
        Json(json!({
            "replayed": replayed,
            "pending": engine.pending_hints(),
            "backlog": engine.hint_backlog(),
        }))
        .into_response(),
    )
}

/// `POST /v1/cassandra/query` — the workbench and data-explorer entry point.
pub async fn query(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(response) = session_for(&node, &headers, true).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let body: QueryBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(error) => {
            return with_ui_json(
                &node,
                bad_request("invalid_body", format!("invalid request body: {error}")),
            );
        }
    };
    if body.query.trim().is_empty() {
        return with_ui_json(&node, bad_request("empty_query", "query must not be empty"));
    }
    let keyspace = body.keyspace.clone().unwrap_or_default();
    let prepared = match engine.prepare(&keyspace, &body.query) {
        Ok(prepared) => prepared,
        Err(error) => return with_ui_json(&node, bad_request("cql_syntax", format!("{error}"))),
    };
    if body.values.len() > prepared.bind_columns.len() {
        return with_ui_json(
            &node,
            bad_request(
                "bind_count",
                format!(
                    "the statement takes {} bind value(s) but {} were supplied",
                    prepared.bind_columns.len(),
                    body.values.len()
                ),
            ),
        );
    }
    let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(prepared.bind_columns.len());
    for (index, column) in prepared.bind_columns.iter().enumerate() {
        match body.values.get(index) {
            None | Some(None) => encoded.push(None),
            Some(Some(literal)) => {
                match CqlValue::parse_literal(&column.ty, literal)
                    .and_then(|value| value.encode(&column.ty))
                {
                    Ok(bytes) => encoded.push(Some(bytes)),
                    Err(error) => {
                        return with_ui_json(
                            &node,
                            bad_request(
                                "bind_value",
                                format!(
                                    "bind marker {} ({}) does not accept `{literal}`: {error}",
                                    index + 1,
                                    column.ty.cql_name()
                                ),
                            ),
                        );
                    }
                }
            }
        }
    }
    let paging_state = match body.paging_state.as_deref().filter(|s| !s.is_empty()) {
        Some(text) => match hex_decode(text) {
            Some(bytes) => Some(bytes),
            None => {
                return with_ui_json(
                    &node,
                    bad_request("paging_state", "paging_state must be hexadecimal"),
                );
            }
        },
        None => None,
    };
    let mut session = EngineSession::new(keyspace.clone());
    if let Some(text) = body.consistency.as_deref().filter(|s| !s.is_empty()) {
        match spacestorage_handler_cassandra::engine::Consistency::parse(text) {
            Some(consistency) => session.consistency = consistency,
            None => {
                return with_ui_json(
                    &node,
                    bad_request("consistency", format!("unknown consistency level `{text}`")),
                );
            }
        }
    }
    let options = SelectOptions {
        page_size: body.page_size,
        page_size_bytes: None,
        paging_state,
        limit: body.limit,
    };
    match engine
        .execute(&mut session, &prepared.statement, &encoded, &options)
        .await
    {
        Ok(result) => {
            let mut payload = result_json(result);
            payload["keyspace"] = Value::String(session.keyspace.clone());
            payload["consistency"] = Value::String(session.consistency.as_str().to_string());
            with_ui_json(&node, Json(payload).into_response())
        }
        Err(error) => {
            // Cassandra protocol codes: INVALID 0x2200, ALREADY_EXISTS 0x2400.
            // Everything else keeps its message but maps to 422 so the
            // workbench can tell a schema conflict from a syntax error.
            let status = match error.code() {
                0x2200 => StatusCode::BAD_REQUEST,
                0x2400 => StatusCode::CONFLICT,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            with_ui_json(
                &node,
                (status, Json(error_body("cql_error", format!("{error}")))).into_response(),
            )
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TableBody {
    pub keyspace: String,
    pub table: String,
}

/// `POST /v1/cassandra/flush` — force a memtable flush to an SSTable.
pub async fn flush(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    table_operation(node, headers, body, |engine, keyspace, table| {
        engine.flush_table(keyspace, table).map(|path| {
            json!({
                "flushed": path.is_some(),
                "path": path.map(|p| p.to_string_lossy().to_string()),
            })
        })
    })
    .await
}

/// `POST /v1/cassandra/compact`
pub async fn compact(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    table_operation(node, headers, body, |engine, keyspace, table| {
        engine.compact_table(keyspace, table).map(|path| {
            json!({
                "compacted": path.is_some(),
                "path": path.map(|p| p.to_string_lossy().to_string()),
            })
        })
    })
    .await
}

/// `POST /v1/cassandra/truncate`
pub async fn truncate(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    table_operation(node, headers, body, |engine, keyspace, table| {
        engine
            .truncate_table(keyspace, table)
            .map(|()| json!({ "truncated": true }))
    })
    .await
}

async fn table_operation<F>(
    node: Arc<Node>,
    headers: HeaderMap,
    body: axum::body::Bytes,
    operation: F,
) -> Response
where
    F: FnOnce(
        &CassandraEngine,
        &str,
        &str,
    ) -> spacestorage_handler_cassandra::CassandraResult<Value>,
{
    if let Err(response) = session_for(&node, &headers, true).await {
        return response;
    }
    let engine = match open_engine(&node).await {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let body: TableBody = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(error) => {
            return with_ui_json(
                &node,
                bad_request("invalid_body", format!("invalid request body: {error}")),
            );
        }
    };
    match operation(&engine, &body.keyspace, &body.table) {
        Ok(payload) => with_ui_json(&node, Json(payload).into_response()),
        Err(error) => with_ui_json(&node, bad_request("cassandra_error", format!("{error}"))),
    }
}
