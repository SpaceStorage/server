//! Catalog-backed auto-commit SQL / row helpers used by PlannerEngine.

use crate::error::ExecError;
use crate::options::{IsolationLevel, QueryOptions, Sourced};
use crate::request::CopyFormat;
#[cfg(feature = "query-distributed")]
use crate::request::{AggFn, JoinKind};
use serde_json::{Map, Value};
use spacestorage_commit::{
    CommitRequest, CommitService, Committed, Mutation, QuorumLevel, ReadRequest, ReadResult,
};
use spacestorage_types::{
    ContainerCatalog, ContainerDefinition, ContainerDefinitionRecord, ContainerSchema, Field,
    L3Model, StorageModeChoice, TypeDescriptor, ValueDomain, container_id_for,
};
use std::sync::{Arc, RwLock};

pub type SharedCatalog = Arc<RwLock<ContainerCatalog>>;

/// Counted acknowledgements from the commit path (`030` FR-015).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuorumAck {
    pub durable_acks: u32,
    pub non_durable_acks: u32,
    pub required: u32,
    pub applied_level: QuorumLevel,
    pub crash_durable: bool,
    pub interim: spacestorage_commit::Interim,
}

impl From<&Committed> for QuorumAck {
    fn from(c: &Committed) -> Self {
        Self {
            durable_acks: c.durable_acks,
            non_durable_acks: c.non_durable_acks,
            required: c.required,
            applied_level: c.applied_level,
            crash_durable: c.crash_durable,
            interim: c.interim,
        }
    }
}

impl From<&ReadResult> for QuorumAck {
    fn from(r: &ReadResult) -> Self {
        Self {
            durable_acks: r.durable_acks,
            non_durable_acks: r.non_durable_acks,
            required: r.required,
            applied_level: r.applied_level,
            crash_durable: r.crash_durable,
            interim: spacestorage_commit::Interim::None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub tag: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Raw bytes for a byte-safe point read (`KeyGet`). `None` = absent key.
    pub blob: Option<Vec<u8>>,
    /// Populated when the request went through `CommitService` (`030` phase 7).
    pub quorum_ack: Option<QuorumAck>,
}

pub fn execute_adhoc_sql(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let sql = sql.trim().trim_end_matches(';');
    if sql.is_empty() {
        return Ok(QueryResult {
            tag: "EMPTY".into(),
            ..Default::default()
        });
    }
    let verb = first_verb(sql);
    match verb.as_str() {
        "CREATE" => create_table(catalog, namespace, sql),
        "DROP" => drop_table(catalog, namespace, sql),
        "ALTER" => alter_table(catalog, namespace, sql),
        "INSERT" => insert_row(catalog, namespace, sql),
        "SELECT" => select_rows(catalog, namespace, sql),
        "UPDATE" => update_rows(catalog, namespace, sql),
        "DELETE" => delete_rows(catalog, namespace, sql),
        "SET" => {
            if let Some(_isolation) = parse_set_transaction_isolation(sql)? {
                return Err(ExecError::Msg("set_transaction_requires_active_txn".into()));
            }
            Ok(QueryResult {
                tag: verb,
                ..Default::default()
            })
        }
        "SHOW" | "DISCARD" | "RESET" | "PREPARE" | "EXECUTE" | "DEALLOCATE" => Ok(QueryResult {
            tag: verb,
            ..Default::default()
        }),
        other => Err(ExecError::NotSupported(other.into())),
    }
}

/// Effective non-local read level from `options.quorum_read`.
///
/// `ONE`/`LOCAL_ONE` are served from the local projection; every other level is
/// a level-bearing read that must go through the commit service (`030` T059).
pub fn nonlocal_read_level(options: &QueryOptions) -> Option<QuorumLevel> {
    let level = QuorumLevel::parse(options.quorum_read.value())?;
    match level {
        QuorumLevel::One | QuorumLevel::LocalOne => None,
        other => Some(other),
    }
}

fn commit_error(error: spacestorage_commit::CommitError) -> ExecError {
    ExecError::Msg(error.to_string())
}

/// Effective write level for `CommitService::commit`.
///
/// Built-in `QueryOptions` defaults are planner baselines, not an explicit
/// client `w`/consistency (`030`); `None` defers to [`ReplicaView::level_write`].
fn commit_write_level(options: &QueryOptions) -> Option<QuorumLevel> {
    match &options.quorum_write {
        Sourced::BuiltIn(_) => None,
        other => QuorumLevel::parse(other.value()),
    }
}

fn write_request(
    namespace: &str,
    container: &str,
    key: &str,
    mutation: Mutation,
    options: &QueryOptions,
) -> CommitRequest {
    CommitRequest {
        namespace: namespace.into(),
        container: container.into(),
        key: key.as_bytes().to_vec(),
        mutation,
        level: commit_write_level(options),
        idempotency: options.idempotency,
        expected: None,
        leadership: None,
    }
}

fn project_committed(
    catalog: &SharedCatalog,
    committed: &Committed,
    encoded: &[u8],
    tombstone: bool,
) -> Result<(), ExecError> {
    let mut cat = catalog.write().expect("catalog");
    cat.put_committed(
        committed.container_id,
        &committed.key,
        encoded,
        tombstone || committed.version.tombstone,
    )
    .map_err(|error| ExecError::Msg(error.to_string()))
}

async fn read_point_result(
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    container: &str,
    key: &str,
    level: QuorumLevel,
) -> Result<ReadResult, ExecError> {
    commit
        .read_point(ReadRequest {
            namespace: namespace.into(),
            container: container.into(),
            key: key.as_bytes().to_vec(),
            level: Some(level),
        })
        .await
        .map_err(commit_error)
}

async fn read_point_value(
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    container: &str,
    key: &str,
    level: QuorumLevel,
) -> Result<Option<Vec<u8>>, ExecError> {
    let result = read_point_result(commit, namespace, container, key, level).await?;
    if result.tombstone {
        Ok(None)
    } else {
        Ok(result.value)
    }
}

struct TableInfo {
    model: L3Model,
    columns: Vec<String>,
}

fn describe_table(
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
) -> Result<TableInfo, ExecError> {
    let cat = catalog.read().expect("catalog");
    let c = cat
        .describe(namespace, name)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    let columns = c
        .schema
        .as_ref()
        .map(|s| s.fields.iter().map(|f| f.name.clone()).collect())
        .unwrap_or_default();
    Ok(TableInfo {
        model: c.model,
        columns,
    })
}

fn is_blob_model(model: L3Model) -> bool {
    matches!(
        model,
        L3Model::DocumentStore | L3Model::KvStore | L3Model::ObjectCollection
    )
}

fn encode_insert_row(
    model: L3Model,
    columns: &[String],
    values: &[String],
) -> Result<(String, Vec<u8>), ExecError> {
    let key = values
        .first()
        .cloned()
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    if is_blob_model(model) {
        let value = values.get(1).cloned().unwrap_or_default();
        return Ok((key, value.into_bytes()));
    }
    let mut map = Map::new();
    for (i, v) in values.iter().enumerate() {
        if let Some(col) = columns.get(i) {
            map.insert(col.clone(), Value::String(v.clone()));
        }
    }
    let bytes =
        serde_json::to_vec(&Value::Object(map)).map_err(|e| ExecError::Msg(e.to_string()))?;
    Ok((key, bytes))
}

async fn create_table_async(
    catalog: &SharedCatalog,
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    use spacestorage_types::TypeError;
    let upper = sql.to_ascii_uppercase();
    if is_create_foreign_table(&upper) {
        return Err(ExecError::NotSupported("FDW".into()));
    }
    if !upper.contains("TABLE") {
        return Err(ExecError::NotSupported("CREATE without TABLE".into()));
    }
    let name = extract_table_name_after(&upper, sql, "TABLE")?;
    let if_not_exists = upper.contains("IF NOT EXISTS");
    let cols = parse_column_list(sql);
    let schema = ContainerSchema {
        fields: cols
            .iter()
            .map(|c| Field {
                name: c.clone(),
                domain: ValueDomain::Utf8,
                nullable: true,
            })
            .collect(),
    };
    if schema.fields.is_empty() {
        return Err(ExecError::Msg(
            "syntax error: CREATE TABLE requires columns".into(),
        ));
    }
    {
        let cat = catalog.read().expect("catalog");
        match cat.describe(namespace, &name) {
            Ok(_) if if_not_exists => {
                return Ok(QueryResult {
                    tag: "CREATE TABLE".into(),
                    ..Default::default()
                });
            }
            Ok(_) => {
                return Err(ExecError::Msg(TypeError::AlreadyExists.to_string()));
            }
            Err(TypeError::NotFound) => {}
            Err(e) => return Err(ExecError::Msg(e.to_string())),
        }
    }
    let definition = ContainerDefinition {
        type_name: L3Model::RelationalTable.machine_name().into(),
        mode: StorageModeChoice::Persistent,
        multi_active: false,
        schema: Some(schema),
        encryption: None,
    };
    let record = ContainerDefinitionRecord::new(
        namespace,
        &name,
        container_id_for(namespace, &name),
        definition,
        "default",
    );
    let committed_id = commit
        .create_container(record.clone())
        .await
        .map_err(commit_error)?;
    let mut cat = catalog.write().expect("catalog");
    match cat.describe(namespace, &name) {
        Ok(existing) => {
            if existing.id != committed_id {
                return Err(ExecError::Msg(format!(
                    "container_id_mismatch{{committed:{committed_id},local:{}}}",
                    existing.id
                )));
            }
        }
        Err(TypeError::NotFound) => {
            cat.install_committed(&record)
                .map_err(|e| ExecError::Msg(e.to_string()))?;
        }
        Err(e) => return Err(ExecError::Msg(e.to_string())),
    }
    Ok(QueryResult {
        tag: "CREATE TABLE".into(),
        ..Default::default()
    })
}

async fn drop_table_async(
    catalog: &SharedCatalog,
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    use spacestorage_types::TypeError;
    let upper = sql.to_ascii_uppercase();
    if is_drop_foreign_table(&upper) {
        return Err(ExecError::NotSupported("FDW".into()));
    }
    let name = extract_table_name_after(&upper, sql, "TABLE")?;
    let if_exists = upper.contains("IF EXISTS");
    {
        let cat = catalog.read().expect("catalog");
        match cat.describe(namespace, &name) {
            Ok(_) => {}
            Err(TypeError::NotFound) if if_exists => {
                return Ok(QueryResult {
                    tag: "DROP TABLE".into(),
                    ..Default::default()
                });
            }
            Err(e) => return Err(ExecError::Msg(e.to_string())),
        }
    }
    commit
        .drop_container(namespace, &name)
        .await
        .map_err(commit_error)?;
    let mut cat = catalog.write().expect("catalog");
    match cat.drop_container(namespace, &name) {
        Ok(()) | Err(TypeError::NotFound) => {}
        Err(e) => return Err(ExecError::Msg(e.to_string())),
    }
    Ok(QueryResult {
        tag: "DROP TABLE".into(),
        ..Default::default()
    })
}

async fn insert_rows_async(
    catalog: &SharedCatalog,
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    sql: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let name = extract_table_name_after(&upper, sql, "INTO")?;
    let rows = parse_values_rows(sql)?;
    let info = describe_table(catalog, namespace, &name)?;
    let mut committed_rows = 0usize;
    for values in &rows {
        let (key, encoded) = encode_insert_row(info.model, &info.columns, values)?;
        let request = write_request(
            namespace,
            &name,
            &key,
            Mutation::Put(encoded.clone()),
            options,
        );
        let committed = match commit.commit(request).await {
            Ok(committed) => committed,
            Err(error) => {
                return Err(ExecError::Msg(format!(
                    "{error}; partial_rows:{committed_rows}"
                )));
            }
        };
        project_committed(catalog, &committed, &encoded, false)?;
        committed_rows += 1;
    }
    Ok(QueryResult {
        tag: format!("INSERT 0 {committed_rows}"),
        ..Default::default()
    })
}

async fn select_rows_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    sql: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let level = nonlocal_read_level(options);
    let (Some(level), Some(commit)) = (level, commit) else {
        return select_rows(catalog, namespace, sql);
    };
    if upper.contains(" JOIN ") || detect_agg(&upper).is_some() || !upper.contains(" FROM ") {
        return select_rows(catalog, namespace, sql);
    }
    let where_eq = parse_simple_where(sql);
    let Some((wk, wv)) = where_eq else {
        return select_rows(catalog, namespace, sql);
    };
    if wk != "id" && wk != "key" {
        return select_rows(catalog, namespace, sql);
    }
    let name = extract_table_name_after(&upper, sql, "FROM")?;
    let info = describe_table(catalog, namespace, &name)?;
    let value = read_point_value(commit, namespace, &name, &wv, level).await?;
    if is_blob_model(info.model) {
        let columns = vec!["id".into(), "value".into()];
        let rows = match value {
            Some(raw) => vec![vec![
                Some(wv),
                Some(String::from_utf8_lossy(&raw).into_owned()),
            ]],
            None => Vec::new(),
        };
        return Ok(QueryResult {
            tag: format!("SELECT {}", rows.len()),
            columns,
            rows,
            ..Default::default()
        });
    }
    let columns = if info.columns.is_empty() {
        vec!["value".into()]
    } else {
        info.columns
    };
    let rows = match value {
        Some(raw) => {
            let obj: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            let mut row = Vec::new();
            for col in &columns {
                row.push(cell(&obj, col));
            }
            vec![row]
        }
        None => Vec::new(),
    };
    Ok(QueryResult {
        tag: format!("SELECT {}", rows.len()),
        columns,
        rows,
        ..Default::default()
    })
}

async fn update_rows_async(
    catalog: &SharedCatalog,
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    sql: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let name = extract_ident_after_verb(sql, "UPDATE")?;
    let set = parse_set_clause(sql)?;
    let where_eq = parse_simple_where(sql);
    let entries: Vec<(String, Vec<u8>)> = {
        let cat = catalog.read().expect("catalog");
        let c = cat
            .describe(namespace, &name)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        let id = c.id;
        let keys = cat.keys(id).map_err(|e| ExecError::Msg(e.to_string()))?;
        let mut out = Vec::new();
        for k in keys {
            if let Some(raw) = cat.get(id, &k).map_err(|e| ExecError::Msg(e.to_string()))? {
                out.push((k, raw.to_vec()));
            }
        }
        out
    };
    let mut n = 0i64;
    let mut committed_rows = 0usize;
    for (k, raw) in entries {
        let mut obj: Value = serde_json::from_slice(&raw).unwrap_or(Value::Object(Map::new()));
        if let Some((wk, wv)) = &where_eq {
            let ok = obj
                .get(wk)
                .and_then(|v| v.as_str())
                .map(|s| s == wv)
                .unwrap_or(false);
            if !ok {
                continue;
            }
        }
        if let Value::Object(map) = &mut obj {
            for (ck, cv) in &set {
                map.insert(ck.clone(), Value::String(cv.clone()));
            }
        }
        let bytes = serde_json::to_vec(&obj).map_err(|e| ExecError::Msg(e.to_string()))?;
        let request = write_request(namespace, &name, &k, Mutation::Put(bytes.clone()), options);
        let committed = match commit.commit(request).await {
            Ok(committed) => committed,
            Err(error) => {
                return Err(ExecError::Msg(format!(
                    "{error}; partial_rows:{committed_rows}"
                )));
            }
        };
        project_committed(catalog, &committed, &bytes, false)?;
        committed_rows += 1;
        n += 1;
    }
    Ok(QueryResult {
        tag: format!("UPDATE {n}"),
        ..Default::default()
    })
}

async fn delete_rows_async(
    catalog: &SharedCatalog,
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    sql: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let name = extract_table_name_after(&upper, sql, "FROM")?;
    let where_eq = parse_simple_where(sql);
    let keys: Vec<(String, Option<Vec<u8>>)> = {
        let cat = catalog.read().expect("catalog");
        let c = cat
            .describe(namespace, &name)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        let id = c.id;
        let keys = cat.keys(id).map_err(|e| ExecError::Msg(e.to_string()))?;
        let mut out = Vec::new();
        for k in keys {
            let raw = cat
                .get(id, &k)
                .map_err(|e| ExecError::Msg(e.to_string()))?
                .map(|v| v.to_vec());
            out.push((k, raw));
        }
        out
    };
    let mut n = 0i64;
    let mut committed_rows = 0usize;
    for (k, raw) in keys {
        if let Some((wk, wv)) = &where_eq {
            let Some(raw) = raw else { continue };
            let obj: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            let ok = obj
                .get(wk)
                .and_then(|v| v.as_str())
                .map(|s| s == wv)
                .unwrap_or(false);
            if !ok {
                continue;
            }
        }
        let request = write_request(namespace, &name, &k, Mutation::Delete, options);
        let committed = match commit.commit(request).await {
            Ok(committed) => committed,
            Err(error) => {
                return Err(ExecError::Msg(format!(
                    "{error}; partial_rows:{committed_rows}"
                )));
            }
        };
        project_committed(catalog, &committed, &[], true)?;
        committed_rows += 1;
        n += 1;
    }
    Ok(QueryResult {
        tag: format!("DELETE {n}"),
        ..Default::default()
    })
}

/// Async SQL sibling (`030` T058/T059/T061): every DML row write commits before
/// the local projection is updated; a level-bearing point read uses `read_point`.
pub async fn execute_adhoc_sql_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    sql: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let sql = sql.trim().trim_end_matches(';');
    if sql.is_empty() {
        return Ok(QueryResult {
            tag: "EMPTY".into(),
            ..Default::default()
        });
    }
    let Some(commit) = commit else {
        return execute_adhoc_sql(catalog, namespace, sql);
    };
    let verb = first_verb(sql);
    match verb.as_str() {
        "CREATE" => create_table_async(catalog, commit, namespace, sql).await,
        "DROP" => drop_table_async(catalog, commit, namespace, sql).await,
        "ALTER" => alter_table(catalog, namespace, sql),
        "INSERT" => insert_rows_async(catalog, commit, namespace, sql, options).await,
        "SELECT" => select_rows_async(catalog, Some(commit), namespace, sql, options).await,
        "UPDATE" => update_rows_async(catalog, commit, namespace, sql, options).await,
        "DELETE" => delete_rows_async(catalog, commit, namespace, sql, options).await,
        "SET" => {
            if let Some(_isolation) = parse_set_transaction_isolation(sql)? {
                return Err(ExecError::Msg("set_transaction_requires_active_txn".into()));
            }
            Ok(QueryResult {
                tag: verb,
                ..Default::default()
            })
        }
        "SHOW" | "DISCARD" | "RESET" | "PREPARE" | "EXECUTE" | "DEALLOCATE" => Ok(QueryResult {
            tag: verb,
            ..Default::default()
        }),
        other => Err(ExecError::NotSupported(other.into())),
    }
}

/// Commit an object/blob put then project it (`030` T059).
pub async fn object_put_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    container: &str,
    key: &str,
    bytes: Vec<u8>,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let Some(commit) = commit else {
        return object_put(catalog, namespace, container, key, bytes);
    };
    let request = write_request(
        namespace,
        container,
        key,
        Mutation::Put(bytes.clone()),
        options,
    );
    let committed = commit.commit(request).await.map_err(commit_error)?;
    spacestorage_commit::failpoint::block_at_site(
        spacestorage_commit::failpoint::site::AFTER_DURABLE_COMMIT_BEFORE_CLIENT_REPLY,
    );
    let quorum_ack = QuorumAck::from(&committed);
    project_committed(catalog, &committed, &bytes, false)?;
    Ok(QueryResult {
        tag: "PUT 1".into(),
        quorum_ack: Some(quorum_ack),
        ..Default::default()
    })
}

/// Commit a delete then project the tombstone (`030` T059).
pub async fn object_delete_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    container: &str,
    key: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let Some(commit) = commit else {
        return object_delete(catalog, namespace, container, key);
    };
    let prior = {
        let cat = catalog.read().expect("catalog");
        let id = cat
            .describe(namespace, container)
            .map_err(|e| ExecError::Msg(e.to_string()))?
            .id;
        cat.exists(id, key)
            .map_err(|e| ExecError::Msg(e.to_string()))?
    };
    let request = write_request(namespace, container, key, Mutation::Delete, options);
    let committed = commit.commit(request).await.map_err(commit_error)?;
    let quorum_ack = QuorumAck::from(&committed);
    project_committed(catalog, &committed, &[], true)?;
    Ok(QueryResult {
        tag: format!("DELETE {}", usize::from(prior)),
        quorum_ack: Some(quorum_ack),
        ..Default::default()
    })
}

/// Byte-safe key get routed through `read_point` for non-local levels.
pub async fn key_get_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    container: &str,
    key: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let Some(level) = nonlocal_read_level(options) else {
        return key_get(catalog, namespace, container, key);
    };
    let Some(commit) = commit else {
        return key_get(catalog, namespace, container, key);
    };
    let result = read_point_result(commit, namespace, container, key, level).await?;
    let quorum_ack = QuorumAck::from(&result);
    match result.value {
        Some(value) if !result.tombstone => Ok(QueryResult {
            tag: "GET 1".into(),
            blob: Some(value),
            quorum_ack: Some(quorum_ack),
            ..Default::default()
        }),
        _ => Ok(QueryResult {
            tag: "GET 0".into(),
            quorum_ack: Some(quorum_ack),
            ..Default::default()
        }),
    }
}

/// Byte-safe key delete through the commit service.
pub async fn key_delete_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    container: &str,
    key: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let Some(commit) = commit else {
        return key_delete(catalog, namespace, container, key);
    };
    let prior = {
        let cat = catalog.read().expect("catalog");
        let id = cat
            .describe(namespace, container)
            .map_err(|e| ExecError::Msg(e.to_string()))?
            .id;
        cat.exists(id, key)
            .map_err(|e| ExecError::Msg(e.to_string()))?
    };
    let request = write_request(namespace, container, key, Mutation::Delete, options);
    let committed = commit.commit(request).await.map_err(commit_error)?;
    let quorum_ack = QuorumAck::from(&committed);
    project_committed(catalog, &committed, &[], true)?;
    Ok(QueryResult {
        tag: format!("DELETE {}", usize::from(prior)),
        quorum_ack: Some(quorum_ack),
        ..Default::default()
    })
}

/// Point get routed through `read_point` for non-local levels.
pub async fn object_get_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    container: &str,
    key: &str,
    options: &QueryOptions,
) -> Result<QueryResult, ExecError> {
    let Some(level) = nonlocal_read_level(options) else {
        return object_get(catalog, namespace, container, key);
    };
    let Some(commit) = commit else {
        return object_get(catalog, namespace, container, key);
    };
    let result = read_point_result(commit, namespace, container, key, level).await?;
    let quorum_ack = QuorumAck::from(&result);
    match result.value {
        Some(value) if !result.tombstone => Ok(QueryResult {
            tag: "GET 1".into(),
            columns: vec!["key".into(), "value".into()],
            rows: vec![vec![
                Some(key.into()),
                Some(String::from_utf8_lossy(&value).into_owned()),
            ]],
            quorum_ack: Some(quorum_ack),
            ..Default::default()
        }),
        _ => Ok(QueryResult {
            tag: "GET 0".into(),
            columns: vec!["key".into(), "value".into()],
            rows: Vec::new(),
            quorum_ack: Some(quorum_ack),
            ..Default::default()
        }),
    }
}

fn compat_isolation_to_query(level: spacestorage_compat::IsolationLevel) -> IsolationLevel {
    match level {
        spacestorage_compat::IsolationLevel::ReadCommitted => IsolationLevel::ReadCommitted,
        spacestorage_compat::IsolationLevel::Snapshot => IsolationLevel::Snapshot,
    }
}

fn map_isolation_refuse(err: spacestorage_compat::CompatError) -> ExecError {
    match err {
        spacestorage_compat::CompatError::SerializableNongoal => {
            ExecError::Isolation("serializable_nongoal; allowed: READ COMMITTED, SNAPSHOT".into())
        }
        other => ExecError::Isolation(other.to_string()),
    }
}

/// Parse `SET TRANSACTION ISOLATION LEVEL …` when present.
pub fn parse_set_transaction_isolation(sql: &str) -> Result<Option<IsolationLevel>, ExecError> {
    let upper = sql.trim().trim_end_matches(';').to_ascii_uppercase();
    if !upper.starts_with("SET") || !upper.contains("TRANSACTION") || !upper.contains("ISOLATION") {
        return Ok(None);
    }
    let level_marker = "ISOLATION LEVEL";
    let Some(pos) = upper.find(level_marker) else {
        return Ok(None);
    };
    let level_text = sql[pos + level_marker.len()..].trim().trim_end_matches(';');
    let mapped =
        spacestorage_compat::map_sql_isolation(level_text).map_err(map_isolation_refuse)?;
    Ok(Some(compat_isolation_to_query(mapped)))
}

fn first_verb(sql: &str) -> String {
    sql.trim_start()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(';')
        .to_ascii_uppercase()
}

/// Quota admission for [`LogicalRequest::AdHocSql`] (PostgreSQL text path).
///
/// INSERT/UPDATE charge statement bytes and objects (one per VALUES row for INSERT).
/// Reads and DELETE do not consume bytes/objects quotas.
pub fn adhoc_sql_usage(sql: &str) -> (u64, u64) {
    let trimmed = sql.trim().trim_end_matches(';');
    match first_verb(trimmed).as_str() {
        "INSERT" => {
            let bytes = trimmed.as_bytes().len() as u64;
            (bytes, count_insert_value_rows(trimmed))
        }
        "UPDATE" => (trimmed.as_bytes().len() as u64, 1),
        _ => (0, 0),
    }
}

fn count_insert_value_rows(sql: &str) -> u64 {
    let upper = sql.to_ascii_uppercase();
    let Some(idx) = upper.find("VALUES") else {
        return 1;
    };
    let mut section = sql[idx + 6..].trim_start();
    for stop in [" ON CONFLICT", " RETURNING", " ;"] {
        if let Some(pos) = section.to_ascii_uppercase().find(stop.trim()) {
            section = &section[..pos];
        }
    }
    let mut rows = 0u64;
    let mut chars = section.chars();
    while let Some(c) = chars.next() {
        if c != '(' {
            continue;
        }
        rows += 1;
        let mut depth = 1i32;
        for c in chars.by_ref() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    rows.max(1)
}

fn create_table(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    if is_create_foreign_table(&upper) {
        return Err(ExecError::NotSupported("FDW".into()));
    }
    if !upper.contains("TABLE") {
        return Err(ExecError::NotSupported("CREATE without TABLE".into()));
    }
    let name = extract_table_name_after(&upper, sql, "TABLE")?;
    let if_not_exists = upper.contains("IF NOT EXISTS");
    let cols = parse_column_list(sql);
    let schema = ContainerSchema {
        fields: cols
            .iter()
            .map(|c| Field {
                name: c.clone(),
                domain: ValueDomain::Utf8,
                nullable: true,
            })
            .collect(),
    };
    if schema.fields.is_empty() {
        return Err(ExecError::Msg(
            "syntax error: CREATE TABLE requires columns".into(),
        ));
    }
    let mut cat = catalog.write().expect("catalog");
    match cat.create(
        namespace,
        &name,
        L3Model::RelationalTable,
        false,
        Some(schema),
        StorageModeChoice::Memory,
    ) {
        Ok(_) => Ok(QueryResult {
            tag: "CREATE TABLE".into(),
            ..Default::default()
        }),
        Err(spacestorage_types::TypeError::AlreadyExists) if if_not_exists => Ok(QueryResult {
            tag: "CREATE TABLE".into(),
            ..Default::default()
        }),
        Err(e) => Err(ExecError::Msg(e.to_string())),
    }
}

fn drop_table(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    if is_drop_foreign_table(&upper) {
        return Err(ExecError::NotSupported("FDW".into()));
    }
    let name = extract_table_name_after(&upper, sql, "TABLE")?;
    let if_exists = upper.contains("IF EXISTS");
    let mut cat = catalog.write().expect("catalog");
    match cat.drop_container(namespace, &name) {
        Ok(()) => Ok(QueryResult {
            tag: "DROP TABLE".into(),
            ..Default::default()
        }),
        Err(spacestorage_types::TypeError::NotFound) if if_exists => Ok(QueryResult {
            tag: "DROP TABLE".into(),
            ..Default::default()
        }),
        Err(e) => Err(ExecError::Msg(e.to_string())),
    }
}

fn is_create_foreign_table(upper: &str) -> bool {
    upper.starts_with("CREATE FOREIGN TABLE")
        || upper.starts_with("CREATE OR REPLACE FOREIGN TABLE")
}

fn is_drop_foreign_table(upper: &str) -> bool {
    upper.starts_with("DROP FOREIGN TABLE")
}

fn alter_table(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.trim().trim_end_matches(';').to_ascii_uppercase();
    if !upper.starts_with("ALTER TABLE") {
        return Err(ExecError::NotSupported("ALTER without TABLE".into()));
    }
    let name = extract_table_name_after(&upper, sql, "TABLE")?;
    let rest = rest_after_table_name(sql, "TABLE")?;
    let action_upper = rest.trim().to_ascii_uppercase();

    if action_upper.starts_with("RENAME TO") {
        let new_name = first_ident(rest["RENAME TO".len()..].trim_start())?;
        let mut cat = catalog.write().expect("catalog");
        cat.rename_container(namespace, &name, &new_name)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        return Ok(QueryResult {
            tag: "ALTER TABLE".into(),
            ..Default::default()
        });
    }

    if action_upper.starts_with("ADD COLUMN") || action_upper.starts_with("ADD ") {
        let col_start = if action_upper.starts_with("ADD COLUMN") {
            rest["ADD COLUMN".len()..].trim_start()
        } else {
            rest["ADD".len()..].trim_start()
        };
        let col = first_ident(col_start)?;
        let mut cat = catalog.write().expect("catalog");
        let c = cat
            .describe(namespace, &name)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        let prev = c
            .schema
            .clone()
            .ok_or_else(|| ExecError::Msg("ALTER TABLE ADD requires schema".into()))?;
        if prev.fields.iter().any(|f| f.name == col) {
            return Err(ExecError::Msg(format!(
                "column \"{col}\" of relation \"{name}\" already exists"
            )));
        }
        let mut fields = prev.fields.clone();
        fields.push(Field {
            name: col,
            domain: ValueDomain::Utf8,
            nullable: true,
        });
        cat.alter(
            namespace,
            &name,
            None,
            Some(ContainerSchema { fields }),
            None,
        )
        .map_err(|e| ExecError::Msg(e.to_string()))?;
        return Ok(QueryResult {
            tag: "ALTER TABLE".into(),
            ..Default::default()
        });
    }

    Err(ExecError::NotSupported(format!("ALTER TABLE {name}")))
}

fn rest_after_table_name<'a>(sql: &'a str, keyword: &str) -> Result<&'a str, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let pos = upper
        .find(keyword)
        .ok_or_else(|| ExecError::Msg(format!("syntax: missing {keyword}")))?;
    let mut rest = sql[pos + keyword.len()..].trim_start();
    let ru = rest.to_ascii_uppercase();
    if ru.starts_with("IF NOT EXISTS") {
        rest = rest["IF NOT EXISTS".len()..].trim_start();
    } else if ru.starts_with("IF EXISTS") {
        rest = rest["IF EXISTS".len()..].trim_start();
    }
    let name_len = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '"')
        .count();
    if name_len == 0 {
        return Err(ExecError::Msg("syntax: empty table name".into()));
    }
    Ok(rest[name_len..].trim_start())
}

fn first_ident(s: &str) -> Result<String, ExecError> {
    let name: String = s
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '"')
        .collect::<String>()
        .trim_matches('"')
        .to_string();
    if name.is_empty() {
        return Err(ExecError::Msg("syntax: empty identifier".into()));
    }
    Ok(name)
}

fn insert_row(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let name = extract_table_name_after(&upper, sql, "INTO")?;
    let values = parse_values(sql)?;
    let mut cat = catalog.write().expect("catalog");
    let c = cat
        .describe(namespace, &name)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    let id = c.id;
    // Document Store / K/V: canonical blob path (key, value) — same as Redis G11.
    if matches!(
        c.model,
        L3Model::DocumentStore | L3Model::KvStore | L3Model::ObjectCollection
    ) {
        let key = values
            .first()
            .cloned()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let val = values.get(1).cloned().unwrap_or_default();
        cat.put(id, &key, val.as_bytes().to_vec())
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        return Ok(QueryResult {
            tag: "INSERT 0 1".into(),
            ..Default::default()
        });
    }
    let cols: Vec<String> = c
        .schema
        .as_ref()
        .map(|s| s.fields.iter().map(|f| f.name.clone()).collect())
        .unwrap_or_default();
    let mut map = Map::new();
    for (i, v) in values.iter().enumerate() {
        if let Some(col) = cols.get(i) {
            map.insert(col.clone(), Value::String(v.clone()));
        }
    }
    let key = values
        .first()
        .cloned()
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    let bytes =
        serde_json::to_vec(&Value::Object(map)).map_err(|e| ExecError::Msg(e.to_string()))?;
    cat.put(id, &key, bytes)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    Ok(QueryResult {
        tag: "INSERT 0 1".into(),
        ..Default::default()
    })
}

fn select_rows(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    // JOIN / aggregate require query-distributed (slice 8)
    if upper.contains(" JOIN ") {
        #[cfg(feature = "query-distributed")]
        {
            return join_select(catalog, namespace, sql);
        }
        #[cfg(not(feature = "query-distributed"))]
        {
            return Err(ExecError::NotSupported(
                "join requires query-distributed".into(),
            ));
        }
    }
    if let Some(agg) = detect_agg(&upper) {
        #[cfg(feature = "query-distributed")]
        {
            return aggregate_select(catalog, namespace, sql, agg);
        }
        #[cfg(not(feature = "query-distributed"))]
        {
            let _ = agg;
            return Err(ExecError::NotSupported(
                "aggregate requires query-distributed".into(),
            ));
        }
    }
    if upper.contains(" FROM ") {
        let name = extract_table_name_after(&upper, sql, "FROM")?;
        let cat = catalog.read().expect("catalog");
        let c = cat
            .describe(namespace, &name)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        let id = c.id;
        if matches!(
            c.model,
            L3Model::DocumentStore | L3Model::KvStore | L3Model::ObjectCollection
        ) {
            let where_eq = parse_simple_where(sql);
            let keys = cat.keys(id).map_err(|e| ExecError::Msg(e.to_string()))?;
            let mut rows = Vec::new();
            for k in keys {
                if let Some((wk, wv)) = &where_eq {
                    // Blob path: WHERE id = 'k' or WHERE key = 'k'
                    if (wk == "id" || wk == "key") && k != *wv {
                        continue;
                    }
                }
                let raw = cat.get(id, &k).map_err(|e| ExecError::Msg(e.to_string()))?;
                let Some(raw) = raw else { continue };
                rows.push(vec![
                    Some(k),
                    Some(String::from_utf8_lossy(raw).into_owned()),
                ]);
            }
            return Ok(QueryResult {
                tag: format!("SELECT {}", rows.len()),
                columns: vec!["id".into(), "value".into()],
                rows,
                ..Default::default()
            });
        }
        let cols: Vec<String> = c
            .schema
            .as_ref()
            .map(|s| s.fields.iter().map(|f| f.name.clone()).collect())
            .unwrap_or_else(|| vec!["value".into()]);
        let keys = cat.keys(id).map_err(|e| ExecError::Msg(e.to_string()))?;
        let where_eq = parse_simple_where(sql);
        let mut rows = Vec::new();
        for k in keys {
            let raw = cat.get(id, &k).map_err(|e| ExecError::Msg(e.to_string()))?;
            let Some(raw) = raw else { continue };
            let obj: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
            if let Some((wk, wv)) = &where_eq {
                let ok = obj
                    .get(wk)
                    .and_then(|v| v.as_str())
                    .map(|s| s == wv)
                    .unwrap_or(false);
                if !ok {
                    continue;
                }
            }
            let mut row = Vec::new();
            for col in &cols {
                row.push(cell(&obj, col));
            }
            rows.push(row);
        }
        Ok(QueryResult {
            tag: format!("SELECT {}", rows.len()),
            columns: cols,
            rows,
            ..Default::default()
        })
    } else {
        Ok(QueryResult {
            tag: "SELECT 1".into(),
            columns: vec!["?column?".into()],
            rows: vec![vec![Some("1".into())]],
            ..Default::default()
        })
    }
}

fn detect_agg(upper: &str) -> Option<&'static str> {
    if upper.contains("COUNT(") {
        Some("count")
    } else if upper.contains("SUM(") {
        Some("sum")
    } else if upper.contains("MIN(") {
        Some("min")
    } else if upper.contains("MAX(") {
        Some("max")
    } else if upper.contains("AVG(") {
        Some("avg")
    } else {
        None
    }
}

#[cfg(feature = "query-distributed")]
fn aggregate_select(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
    func_name: &str,
) -> Result<QueryResult, ExecError> {
    let func = match func_name {
        "count" => AggFn::Count,
        "sum" => AggFn::Sum,
        "min" => AggFn::Min,
        "max" => AggFn::Max,
        "avg" => AggFn::Avg,
        _ => return Err(ExecError::NotSupported(func_name.into())),
    };
    let upper = sql.to_ascii_uppercase();
    let name = extract_table_name_after(&upper, sql, "FROM")?;
    let group_by = if upper.contains(" GROUP BY ") {
        Some(
            sql[upper.find(" GROUP BY ").unwrap() + " GROUP BY ".len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| c == ',' || c == ';')
                .to_string(),
        )
    } else {
        None
    };
    crate::engines::aggregate::run(catalog, namespace, &name, func, group_by.as_deref(), None)
}

#[cfg(feature = "query-distributed")]
fn join_select(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let kind = if upper.contains(" LEFT JOIN ") {
        JoinKind::Left
    } else {
        JoinKind::Inner
    };
    let from_pos = upper
        .find(" FROM ")
        .ok_or_else(|| ExecError::Msg("join: missing FROM".into()))?;
    let after = &sql[from_pos + 6..];
    let left = after
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| c == ',' || c == ';')
        .to_string();
    let join_kw = if kind == JoinKind::Left {
        " LEFT JOIN "
    } else {
        " JOIN "
    };
    let jpos = upper
        .find(join_kw)
        .ok_or_else(|| ExecError::Msg("join: missing JOIN".into()))?;
    let after_j = &sql[jpos + join_kw.len()..];
    let right = after_j.split_whitespace().next().unwrap_or("").to_string();
    let on_pos = upper
        .find(" ON ")
        .ok_or_else(|| ExecError::Msg("join: missing ON".into()))?;
    let on_clause = &sql[on_pos + 4..];
    let parts: Vec<&str> = on_clause.split('=').collect();
    if parts.len() != 2 {
        return Err(ExecError::Msg("join: expected equality ON".into()));
    }
    let left_key = parts[0]
        .trim()
        .rsplit('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let right_key = parts[1]
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .trim_matches(';')
        .to_string();
    crate::engines::join::run(
        catalog, namespace, &left, &right, kind, &left_key, &right_key,
    )
}

fn update_rows(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let name = extract_ident_after_verb(sql, "UPDATE")?;
    let set = parse_set_clause(sql)?;
    let where_eq = parse_simple_where(sql);
    let mut cat = catalog.write().expect("catalog");
    let c = cat
        .describe(namespace, &name)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    let id = c.id;
    let keys = cat.keys(id).map_err(|e| ExecError::Msg(e.to_string()))?;
    let mut n = 0i64;
    for k in keys {
        let raw = match cat.get(id, &k).ok().flatten() {
            Some(r) => r.to_vec(),
            None => continue,
        };
        let mut obj: Value = serde_json::from_slice(&raw).unwrap_or(Value::Object(Map::new()));
        if let Some((wk, wv)) = &where_eq {
            let ok = obj
                .get(wk)
                .and_then(|v| v.as_str())
                .map(|s| s == wv)
                .unwrap_or(false);
            if !ok {
                continue;
            }
        }
        if let Value::Object(map) = &mut obj {
            for (ck, cv) in &set {
                map.insert(ck.clone(), Value::String(cv.clone()));
            }
        }
        let bytes = serde_json::to_vec(&obj).map_err(|e| ExecError::Msg(e.to_string()))?;
        cat.put(id, &k, bytes)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        n += 1;
    }
    Ok(QueryResult {
        tag: format!("UPDATE {n}"),
        ..Default::default()
    })
}

fn delete_rows(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<QueryResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let name = extract_table_name_after(&upper, sql, "FROM")?;
    let where_eq = parse_simple_where(sql);
    let mut cat = catalog.write().expect("catalog");
    let c = cat
        .describe(namespace, &name)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    let id = c.id;
    let keys = cat.keys(id).map_err(|e| ExecError::Msg(e.to_string()))?;
    let mut n = 0i64;
    for k in keys {
        if let Some((wk, wv)) = &where_eq {
            let raw = cat.get(id, &k).ok().flatten();
            let Some(raw) = raw else { continue };
            let obj: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
            let ok = obj
                .get(wk)
                .and_then(|v| v.as_str())
                .map(|s| s == wv)
                .unwrap_or(false);
            if !ok {
                continue;
            }
        }
        if cat.delete_row(id, &k).unwrap_or(false) {
            n += 1;
        }
    }
    Ok(QueryResult {
        tag: format!("DELETE {n}"),
        ..Default::default()
    })
}

/// Ensure a container exists for protocol IR (T084–T086). `model` is
/// `kv` | `doc` | `table` (default relational with id/v columns).
///
/// `030` T041: this is the async create-or-describe path. With a commit service
/// wired, the definition is committed through [`CommitService::create_container`]
/// and projected only after `Ok`; the catalog guard is dropped before the await
/// (CC-001). Without a commit service (first-binary profile), the synchronous
/// local path remains.
pub async fn ensure_container(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    name: &str,
    model: &str,
) -> Result<QueryResult, ExecError> {
    ensure_container_with_mode(
        catalog,
        commit,
        namespace,
        name,
        model,
        StorageModeChoice::Persistent,
    )
    .await
}

/// Ensure a container exists with an explicit storage mode (console create).
pub async fn ensure_container_with_mode(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    namespace: &str,
    name: &str,
    model: &str,
    mode: StorageModeChoice,
) -> Result<QueryResult, ExecError> {
    use spacestorage_types::TypeError;
    if commit.is_none() {
        return ensure_container_local_with_mode(catalog, namespace, name, model, mode);
    }
    {
        let cat = catalog.read().expect("catalog");
        match cat.describe(namespace, name) {
            Ok(_) => {
                return Ok(QueryResult {
                    tag: "ENSURE".into(),
                    ..Default::default()
                });
            }
            Err(TypeError::NotFound) => {}
            Err(e) => return Err(ExecError::Msg(e.to_string())),
        }
    }
    let (l3, schema) = container_model_spec(model)?;
    let definition = ContainerDefinition {
        type_name: l3.machine_name().into(),
        mode,
        multi_active: false,
        schema,
        encryption: None,
    };
    let record = ContainerDefinitionRecord::new(
        namespace,
        name,
        container_id_for(namespace, name),
        definition,
        "default",
    );
    // The catalog guard is not held across this await (CC-001).
    let committed_id = commit
        .expect("commit checked above")
        .create_container(record.clone())
        .await
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    // Re-acquire the guard only to install the local projection if the commit
    // service did not already project it.
    let mut cat = catalog.write().expect("catalog");
    if let Ok(existing) = cat.describe(namespace, name) {
        if existing.id != committed_id {
            return Err(ExecError::Msg(format!(
                "container_id_mismatch{{committed:{committed_id},local:{}}}",
                existing.id
            )));
        }
        return Ok(QueryResult {
            tag: "ENSURE".into(),
            ..Default::default()
        });
    }
    if l3 == L3Model::ObjectCollection && cat.types.resolve("object_collection").is_none() {
        let mut descriptor =
            TypeDescriptor::l3_model("object_collection", "Object Collection", false);
        descriptor.introduced_in = cat.product_version();
        cat.types.register_descriptor(descriptor);
    }
    cat.install_committed(&record)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    Ok(QueryResult {
        tag: "ENSURE".into(),
        ..Default::default()
    })
}

fn container_model_spec(model: &str) -> Result<(L3Model, Option<ContainerSchema>), ExecError> {
    match model {
        "kv" | "kv_store" | "kv_collection" | "KvStore" => Ok((L3Model::KvStore, None)),
        "doc" | "document" | "DocumentStore" | "document_store" | "log_stream" => {
            Ok((L3Model::DocumentStore, None))
        }
        "object_collection" | "object" | "ObjectCollection" => {
            Ok((L3Model::ObjectCollection, None))
        }
        "relational_table" | "table" => Ok((
            L3Model::RelationalTable,
            Some(ContainerSchema {
                fields: vec![
                    Field {
                        name: "id".into(),
                        domain: ValueDomain::Utf8,
                        nullable: false,
                    },
                    Field {
                        name: "v".into(),
                        domain: ValueDomain::Utf8,
                        nullable: true,
                    },
                ],
            }),
        )),
        other => Err(ExecError::Msg(format!("unknown_type:{other}"))),
    }
}

/// First-binary synchronous create path. Never reached from an async request
/// when a commit service is wired (`030` T041).
pub fn ensure_container_local(
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
    model: &str,
) -> Result<QueryResult, ExecError> {
    ensure_container_local_with_mode(
        catalog,
        namespace,
        name,
        model,
        StorageModeChoice::Persistent,
    )
}

fn ensure_container_local_with_mode(
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
    model: &str,
    mode: StorageModeChoice,
) -> Result<QueryResult, ExecError> {
    use spacestorage_types::TypeError;
    let mut cat = catalog.write().expect("catalog");
    match cat.describe(namespace, name) {
        Ok(_) => {
            return Ok(QueryResult {
                tag: "ENSURE".into(),
                ..Default::default()
            });
        }
        Err(TypeError::NotFound) => {}
        Err(e) => return Err(ExecError::Msg(e.to_string())),
    }
    let (l3, schema) = container_model_spec(model)?;
    if l3 == L3Model::ObjectCollection && cat.types.resolve("object_collection").is_none() {
        let mut descriptor =
            TypeDescriptor::l3_model("object_collection", "Object Collection", false);
        descriptor.introduced_in = cat.product_version();
        cat.types.register_descriptor(descriptor);
    }
    cat.create(namespace, name, l3, false, schema, mode)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    Ok(QueryResult {
        tag: "ENSURE".into(),
        ..Default::default()
    })
}

/// Put raw object/blob bytes (S3/WebDAV/Redis/ES INDEX / CQL cell).
pub fn object_put(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    key: &str,
    bytes: Vec<u8>,
) -> Result<QueryResult, ExecError> {
    let mut cat = catalog.write().expect("catalog");
    let id = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?
        .id;
    cat.put(id, key, bytes)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    Ok(QueryResult {
        tag: "PUT 1".into(),
        ..Default::default()
    })
}

/// Point get returning raw value as `key`/`value` columns (non-SQL protocols).
pub fn object_get(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    key: &str,
) -> Result<QueryResult, ExecError> {
    let cat = catalog.read().expect("catalog");
    let c = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    match cat
        .get(c.id, key)
        .map_err(|e| ExecError::Msg(e.to_string()))?
    {
        Some(v) => Ok(QueryResult {
            tag: "GET 1".into(),
            columns: vec!["key".into(), "value".into()],
            rows: vec![vec![
                Some(key.into()),
                Some(String::from_utf8_lossy(v).into_owned()),
            ]],
            ..Default::default()
        }),
        None => Ok(QueryResult {
            tag: "GET 0".into(),
            columns: vec!["key".into(), "value".into()],
            rows: vec![],
            ..Default::default()
        }),
    }
}

/// Delete one key from a container (IR mutate delete).
pub fn object_delete(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    key: &str,
) -> Result<QueryResult, ExecError> {
    let mut cat = catalog.write().expect("catalog");
    let id = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?
        .id;
    let n = if cat.delete_row(id, key).unwrap_or(false) {
        1
    } else {
        0
    };
    Ok(QueryResult {
        tag: format!("DELETE {n}"),
        ..Default::default()
    })
}

/// Scan keys (optional substring filter) returning key/value rows.
pub fn object_scan(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    filter: Option<&str>,
) -> Result<QueryResult, ExecError> {
    let cat = catalog.read().expect("catalog");
    let c = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    let keys = cat.keys(c.id).map_err(|e| ExecError::Msg(e.to_string()))?;
    let mut rows = Vec::new();
    for k in keys {
        if let Some(f) = filter {
            if f.is_empty() {
                // keep
            } else if !(k.contains(f) || k == f) {
                // also match value substring below
                let raw = cat.get(c.id, &k).ok().flatten();
                let text = raw
                    .map(|v| String::from_utf8_lossy(v).into_owned())
                    .unwrap_or_default();
                if !text.contains(f) {
                    continue;
                }
            }
        }
        let val = cat
            .get(c.id, &k)
            .ok()
            .flatten()
            .map(|v| String::from_utf8_lossy(v).into_owned());
        rows.push(vec![Some(k), val]);
    }
    Ok(QueryResult {
        tag: format!("SCAN {}", rows.len()),
        columns: vec!["key".into(), "value".into()],
        rows,
        ..Default::default()
    })
}

/// Byte-safe point read of one key-space entry (`KeyGet`, `002` FR-035).
///
/// Unlike [`object_get`] this never coerces the stored value to UTF-8: the raw
/// bytes are returned in [`QueryResult::blob`] (`None` = absent key).
pub fn key_get(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    key: &str,
) -> Result<QueryResult, ExecError> {
    let cat = catalog.read().expect("catalog");
    let id = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?
        .id;
    match cat
        .get(id, key)
        .map_err(|e| ExecError::Msg(e.to_string()))?
    {
        Some(v) => Ok(QueryResult {
            tag: "GET 1".into(),
            blob: Some(v.to_vec()),
            ..Default::default()
        }),
        None => Ok(QueryResult {
            tag: "GET 0".into(),
            ..Default::default()
        }),
    }
}

/// Byte-safe delete of one key-space entry (`KeyDelete`). `tag` is
/// `DELETE {n}` with `n = 1` when a row was removed, else `0`.
pub fn key_delete(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    key: &str,
) -> Result<QueryResult, ExecError> {
    let mut cat = catalog.write().expect("catalog");
    let id = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?
        .id;
    let n = if cat.delete_row(id, key).unwrap_or(false) {
        1
    } else {
        0
    };
    Ok(QueryResult {
        tag: format!("DELETE {n}"),
        ..Default::default()
    })
}

/// Byte-safe key scan (`KeyScan`). `tag` is the next cursor; `rows` carries the
/// keys as a single `key` column (never read as values).
pub fn key_scan(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    cursor: u64,
    count: usize,
    pattern: Option<&str>,
) -> Result<QueryResult, ExecError> {
    let cat = catalog.read().expect("catalog");
    let id = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?
        .id;
    let (next, keys) = cat
        .scan(id, cursor, count, pattern)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    Ok(QueryResult {
        tag: next.to_string(),
        columns: vec!["key".into()],
        rows: keys.into_iter().map(|k| vec![Some(k)]).collect(),
        ..Default::default()
    })
}

pub fn copy_in(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    format: CopyFormat,
    rows: &[Vec<Option<String>>],
) -> Result<QueryResult, ExecError> {
    let _ = format;
    let mut cat = catalog.write().expect("catalog");
    let c = cat
        .describe(namespace, container)
        .map_err(|e| ExecError::Msg(e.to_string()))?;
    let id = c.id;
    let cols: Vec<String> = c
        .schema
        .as_ref()
        .map(|s| s.fields.iter().map(|f| f.name.clone()).collect())
        .unwrap_or_default();
    if cols.is_empty() {
        return Err(ExecError::UnsupportedByType {
            container: container.into(),
            ty: "unknown".into(),
            op: "copy".into(),
        });
    }
    let mut n = 0i64;
    for row in rows {
        let mut map = Map::new();
        for (i, col) in cols.iter().enumerate() {
            if let Some(Some(v)) = row.get(i) {
                map.insert(col.clone(), Value::String(v.clone()));
            }
        }
        let key = row
            .first()
            .and_then(|c| c.clone())
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let bytes =
            serde_json::to_vec(&Value::Object(map)).map_err(|e| ExecError::Msg(e.to_string()))?;
        cat.put(id, &key, bytes)
            .map_err(|e| ExecError::Msg(e.to_string()))?;
        n += 1;
    }
    Ok(QueryResult {
        tag: format!("COPY {n}"),
        ..Default::default()
    })
}

pub fn copy_out(
    catalog: &SharedCatalog,
    namespace: &str,
    container: &str,
    format: CopyFormat,
) -> Result<QueryResult, ExecError> {
    let _ = format;
    let scan = select_rows(catalog, namespace, &format!("SELECT * FROM {container}"))?;
    Ok(QueryResult {
        tag: format!("COPY {}", scan.rows.len()),
        columns: scan.columns,
        rows: scan.rows,
        ..Default::default()
    })
}

fn cell(obj: &Value, col: &str) -> Option<String> {
    obj.get(col).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    })
}

/// One SQL identifier (quoted or unquoted) and how many bytes it consumed.
fn parse_sql_ident(rest: &str) -> Result<(String, usize), ExecError> {
    let rest = rest.trim_start();
    if rest.is_empty() {
        return Err(ExecError::Msg("syntax: empty table name".into()));
    }
    if rest.starts_with('"') {
        let mut out = String::new();
        let mut escape = false;
        for (idx, ch) in rest.char_indices().skip(1) {
            if escape {
                out.push(ch);
                escape = false;
                continue;
            }
            if ch == '"' {
                return Ok((out, idx + 1));
            }
            if ch == '\\' {
                escape = true;
                continue;
            }
            out.push(ch);
        }
        return Err(ExecError::Msg("syntax: unterminated quoted identifier".into()));
    }
    let len = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .count();
    if len == 0 {
        return Err(ExecError::Msg("syntax: empty table name".into()));
    }
    Ok((rest[..len].to_string(), len))
}

/// Parse the relation name at the start of `rest` (`t`, `demo.t`, `"schema"."tbl"`).
fn parse_relation_name(rest: &str) -> Result<String, ExecError> {
    let (first, consumed) = parse_sql_ident(rest)?;
    let mut tail = rest[consumed..].trim_start();
    if tail.starts_with('.') {
        tail = tail[1..].trim_start();
        let (table, _) = parse_sql_ident(tail)?;
        if table.is_empty() {
            return Err(ExecError::Msg("syntax: empty table name".into()));
        }
        return Ok(table);
    }
    if first.is_empty() {
        return Err(ExecError::Msg("syntax: empty table name".into()));
    }
    Ok(first)
}

pub(crate) fn extract_table_name_after(
    upper: &str,
    original: &str,
    keyword: &str,
) -> Result<String, ExecError> {
    let kw = keyword.to_ascii_uppercase();
    let pos = upper
        .find(&kw)
        .ok_or_else(|| ExecError::Msg(format!("syntax: missing {keyword}")))?;
    let mut rest = original[pos + keyword.len()..].trim_start();
    let ru = rest.to_ascii_uppercase();
    if ru.starts_with("IF NOT EXISTS") {
        rest = rest["IF NOT EXISTS".len()..].trim_start();
    } else if ru.starts_with("IF EXISTS") {
        rest = rest["IF EXISTS".len()..].trim_start();
    }
    parse_relation_name(rest)
}

fn extract_ident_after_verb(sql: &str, verb: &str) -> Result<String, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let v = verb.to_ascii_uppercase();
    if !upper.starts_with(&v) {
        return Err(ExecError::Msg(format!("expected {verb}")));
    }
    let rest = sql[verb.len()..].trim_start();
    Ok(rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect())
}

fn parse_column_list(sql: &str) -> Vec<String> {
    let start = match sql.find('(') {
        Some(i) => i + 1,
        None => return vec![],
    };
    let end = sql[start..]
        .find(')')
        .map(|i| start + i)
        .unwrap_or(sql.len());
    sql[start..end]
        .split(',')
        .filter_map(|p| {
            let name = p.split_whitespace().next()?.trim_matches('"');
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        })
        .collect()
}

fn parse_values_rows(sql: &str) -> Result<Vec<Vec<String>>, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let pos = upper
        .find("VALUES")
        .ok_or_else(|| ExecError::Msg("missing VALUES".into()))?;
    let after = &sql[pos + 6..];
    let bytes = after.as_bytes();
    let mut rows = Vec::new();
    let mut idx = 0usize;
    loop {
        while idx < bytes.len() && (bytes[idx].is_ascii_whitespace() || bytes[idx] == b',') {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'(' {
            break;
        }
        let start = idx + 1;
        let mut depth = 1i32;
        let mut i = start;
        let mut in_quote = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\'' => {
                    if in_quote && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    in_quote = !in_quote;
                }
                b'(' if !in_quote => depth += 1,
                b')' if !in_quote => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if depth != 0 || i >= bytes.len() {
            return Err(ExecError::Msg("VALUES need )".into()));
        }
        let body = &after[start..i];
        let values = body
            .split(',')
            .map(|s| s.trim().trim_matches('\'').to_string())
            .collect();
        rows.push(values);
        idx = i + 1;
    }
    if rows.is_empty() {
        return Err(ExecError::Msg("VALUES need (".into()));
    }
    Ok(rows)
}

fn parse_values(sql: &str) -> Result<Vec<String>, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let pos = upper
        .find("VALUES")
        .ok_or_else(|| ExecError::Msg("missing VALUES".into()))?;
    let after = &sql[pos + 6..];
    let start = after
        .find('(')
        .ok_or_else(|| ExecError::Msg("VALUES need (".into()))?
        + 1;
    let end = after[start..]
        .find(')')
        .ok_or_else(|| ExecError::Msg("VALUES need )".into()))?
        + start;
    Ok(after[start..end]
        .split(',')
        .map(|s| s.trim().trim_matches('\'').to_string())
        .collect())
}

#[cfg(test)]
mod adhoc_usage_tests {
    use super::adhoc_sql_usage;

    #[test]
    fn insert_counts_statement_bytes_and_rows() {
        let sql = "INSERT INTO t VALUES ('a'), ('b')";
        let (bytes, objects) = adhoc_sql_usage(sql);
        assert_eq!(bytes, sql.as_bytes().len() as u64);
        assert_eq!(objects, 2);
    }

    #[test]
    fn select_and_delete_are_non_consuming() {
        assert_eq!(adhoc_sql_usage("SELECT 1"), (0, 0));
        assert_eq!(adhoc_sql_usage("DELETE FROM t"), (0, 0));
    }

    #[test]
    fn update_charges_one_object() {
        let sql = "UPDATE t SET v = 'x' WHERE id = '1'";
        let (bytes, objects) = adhoc_sql_usage(sql);
        assert_eq!(bytes, sql.as_bytes().len() as u64);
        assert_eq!(objects, 1);
    }
}

#[cfg(test)]
mod relation_name_tests {
    use super::{extract_table_name_after, parse_relation_name};

    #[test]
    fn qualified_schema_table_uses_table_segment() {
        assert_eq!(parse_relation_name("demo.t (id text)").unwrap(), "t");
        assert_eq!(
            extract_table_name_after(
                "CREATE TABLE IF NOT EXISTS DEMO.T (ID TEXT)",
                "CREATE TABLE IF NOT EXISTS demo.t (id text)",
                "TABLE",
            )
            .unwrap(),
            "t"
        );
        assert_eq!(
            extract_table_name_after(
                "INSERT INTO DEMO.T (ID, V) VALUES ('1', 'x')",
                "INSERT INTO demo.t (id, v) VALUES ('1', 'x')",
                "INTO",
            )
            .unwrap(),
            "t"
        );
        assert_eq!(
            extract_table_name_after(
                "SELECT V FROM DEMO.T WHERE ID = '1'",
                "SELECT v FROM demo.t WHERE id = '1'",
                "FROM",
            )
            .unwrap(),
            "t"
        );
    }

    #[test]
    fn unqualified_table_name_unchanged() {
        assert_eq!(parse_relation_name("t (id text)").unwrap(), "t");
    }
}

#[cfg(test)]
mod ddl_exec_tests {
    use super::{SharedCatalog, execute_adhoc_sql};
    use crate::error::ExecError;
    use spacestorage_types::ContainerCatalog;
    use std::sync::{Arc, RwLock};

    fn catalog_with_table() -> SharedCatalog {
        let cat: SharedCatalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        execute_adhoc_sql(&cat, "ns", "CREATE TABLE t (id text, v text)").unwrap();
        cat
    }

    #[test]
    fn alter_table_add_column_updates_catalog() {
        let cat = catalog_with_table();
        execute_adhoc_sql(&cat, "ns", "ALTER TABLE t ADD COLUMN note text").unwrap();
        let guard = cat.read().unwrap();
        let c = guard.describe("ns", "t").unwrap();
        assert_eq!(c.schema.as_ref().unwrap().fields.len(), 3);
        assert!(
            c.schema
                .as_ref()
                .unwrap()
                .fields
                .iter()
                .any(|f| f.name == "note")
        );
    }

    #[test]
    fn alter_table_rename_container() {
        let cat = catalog_with_table();
        execute_adhoc_sql(&cat, "ns", "ALTER TABLE t RENAME TO t2").unwrap();
        assert!(cat.read().unwrap().describe("ns", "t").is_err());
        assert!(cat.read().unwrap().describe("ns", "t2").is_ok());
    }

    #[test]
    fn alter_system_not_supported() {
        let cat: SharedCatalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let err = execute_adhoc_sql(&cat, "ns", "ALTER SYSTEM SET foo = bar").unwrap_err();
        assert!(matches!(err, ExecError::NotSupported(_)));
        assert_eq!(err.code(), "not_supported");
    }

    #[test]
    fn create_foreign_table_not_supported() {
        let cat: SharedCatalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let err = execute_adhoc_sql(
            &cat,
            "ns",
            "CREATE FOREIGN TABLE ft () SERVER s OPTIONS (schema_name 'public')",
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::NotSupported(ref m) if m == "FDW"));
    }

    #[test]
    fn drop_foreign_table_not_supported() {
        let cat: SharedCatalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let err = execute_adhoc_sql(&cat, "ns", "DROP FOREIGN TABLE ft").unwrap_err();
        assert!(matches!(err, ExecError::NotSupported(ref m) if m == "FDW"));
    }

    #[test]
    fn plain_create_drop_table_still_work() {
        let cat: SharedCatalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        execute_adhoc_sql(&cat, "ns", "CREATE TABLE t (id text)").unwrap();
        execute_adhoc_sql(&cat, "ns", "DROP TABLE t").unwrap();
        assert!(cat.read().unwrap().describe("ns", "t").is_err());
    }
}

#[cfg(test)]
mod isolation_exec_tests {
    use super::{SharedCatalog, execute_adhoc_sql, parse_set_transaction_isolation};
    use crate::options::IsolationLevel;
    use spacestorage_types::ContainerCatalog;
    use std::sync::{Arc, RwLock};

    #[test]
    fn parse_repeatable_read_and_serializable() {
        let iso =
            parse_set_transaction_isolation("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .unwrap()
                .unwrap();
        assert_eq!(iso, IsolationLevel::Snapshot);
        assert!(
            parse_set_transaction_isolation("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
                .unwrap_err()
                .code()
                .contains("isolation")
        );
        assert!(
            parse_set_transaction_isolation("SET search_path = public")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn adhoc_set_transaction_not_silent_success() {
        let catalog: SharedCatalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let err = execute_adhoc_sql(
            &catalog,
            "ns",
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("set_transaction_requires_active_txn")
        );
    }
}

fn parse_simple_where(sql: &str) -> Option<(String, String)> {
    let upper = sql.to_ascii_uppercase();
    let pos = upper.find(" WHERE ")?;
    let clause = sql[pos + 7..].trim();
    let mut parts = clause.splitn(2, '=');
    let k = parts.next()?.trim().to_string();
    let v = parts
        .next()?
        .trim()
        .trim_matches('\'')
        .split_whitespace()
        .next()?
        .trim_matches(';')
        .to_string();
    Some((k, v))
}

fn parse_set_clause(sql: &str) -> Result<Vec<(String, String)>, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let pos = upper
        .find(" SET ")
        .ok_or_else(|| ExecError::Msg("missing SET".into()))?;
    let after = &sql[pos + 5..];
    let end = upper[pos + 5..]
        .find(" WHERE ")
        .map(|i| i)
        .unwrap_or(after.len());
    let body = &after[..end.min(after.len())];
    let mut out = Vec::new();
    for part in body.split(',') {
        let mut kv = part.splitn(2, '=');
        let k = kv
            .next()
            .ok_or_else(|| ExecError::Msg("bad SET".into()))?
            .trim()
            .to_string();
        let v = kv
            .next()
            .ok_or_else(|| ExecError::Msg("bad SET".into()))?
            .trim()
            .trim_matches('\'')
            .to_string();
        out.push((k, v));
    }
    Ok(out)
}
