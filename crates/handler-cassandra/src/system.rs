//! Virtual system tables.
//!
//! These are computed from live engine state instead of being stored, which is
//! what real Cassandra does for `system.local`, `system.peers*`,
//! `system_schema.*` and `system.size_estimates`.
//!
//! Drivers depend on the shape of `system.local` / `system.peers` during the
//! handshake, so the column set here follows Cassandra 4.x.

use spacestorage_types::{CqlType, CqlValue};

use crate::ast::{CompareOp, Relation, SelectItem, SelectStatement};
use crate::engine::{CassandraEngine, EngineSession};
use crate::error::Result;
use crate::exec::{ColumnSpec, RowSet};
use crate::frame::CQL_VERSION;
use crate::schema::{ColumnKind, Schema};

/// Same value the `SUPPORTED` reply advertises; Cassandra keeps one constant
/// for both, so a driver is never told two different CQL versions.
const RELEASE_VERSION: &str = "4.1.0";
/// Highest served version, matching Java `ProtocolVersion.CURRENT.asInt()`.
const NATIVE_PROTOCOL_VERSION: &str = "5";
const THRIFT_VERSION: &str = "20.1.0";
const PARTITIONER: &str = "org.apache.cassandra.dht.Murmur3Partitioner";

/// A typed row builder.
struct TableRows {
    keyspace: String,
    table: String,
    columns: Vec<ColumnSpec>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
}

impl TableRows {
    fn new(keyspace: &str, table: &str, columns: &[(&str, CqlType)]) -> Self {
        Self {
            keyspace: keyspace.to_string(),
            table: table.to_string(),
            columns: columns
                .iter()
                .map(|(name, ty)| ColumnSpec::new(keyspace, table, name, ty.clone()))
                .collect(),
            rows: Vec::new(),
        }
    }

    fn push(&mut self, values: Vec<Option<CqlValue>>) {
        let encoded = values
            .into_iter()
            .zip(&self.columns)
            .map(|(value, spec)| value.and_then(|v| v.encode(&spec.ty).ok()))
            .collect();
        self.rows.push(encoded);
    }

    fn finish(self) -> RowSet {
        let _ = (&self.keyspace, &self.table);
        RowSet {
            columns: self.columns,
            rows: self.rows,
            paging_state: None,
        }
    }
}

fn text(s: impl Into<String>) -> Option<CqlValue> {
    Some(CqlValue::Text(s.into()))
}

fn inet(ip: std::net::IpAddr) -> Option<CqlValue> {
    Some(CqlValue::Inet(ip))
}

fn uuid(v: uuid::Uuid) -> Option<CqlValue> {
    Some(CqlValue::Uuid(v.as_u128()))
}

fn tokens(values: &[i64]) -> Option<CqlValue> {
    Some(CqlValue::Set(
        values
            .iter()
            .map(|t| CqlValue::Text(t.to_string()))
            .collect(),
    ))
}

fn text_map(map: &std::collections::BTreeMap<String, String>) -> Option<CqlValue> {
    Some(CqlValue::Map(
        map.iter()
            .map(|(k, v)| (CqlValue::Text(k.clone()), CqlValue::Text(v.clone())))
            .collect(),
    ))
}

/// Answer a `SELECT` against a system table, or `None` if the target is not a
/// virtual table (the normal executor then handles it).
pub fn query(
    engine: &CassandraEngine,
    schema: &Schema,
    session: &EngineSession,
    select: &SelectStatement,
) -> Result<Option<RowSet>> {
    let keyspace = select
        .table
        .keyspace
        .clone()
        .unwrap_or_else(|| session.keyspace.clone())
        .to_ascii_lowercase();
    let table = select.table.name.to_ascii_lowercase();
    let rows = match (keyspace.as_str(), table.as_str()) {
        ("system", "local") => local(engine, schema),
        ("system", "peers") => peers(engine, schema),
        ("system", "peers_v2") => peers_v2(engine, schema),
        ("system", "size_estimates") => size_estimates(engine, schema),
        ("system", "views") => views(schema),
        ("system_schema", "keyspaces") => keyspaces(schema),
        ("system_schema", "tables") => tables(schema),
        ("system_schema", "columns") => columns(schema),
        ("system_schema", "types") => types(schema),
        ("system_schema", "indexes") => indexes(schema),
        ("system_schema", "views") => system_schema_views(schema),
        ("system_schema", "functions") => empty_schema_functions(),
        ("system_schema", "aggregates") => empty_schema_aggregates(),
        ("system_schema", "triggers") => empty_schema_triggers(),
        ("system_schema", "dropped_columns") => empty_dropped_columns(),
        ("system_auth", "roles") => auth_roles(engine),
        ("system_auth", "role_permissions") => auth_permissions(engine),
        ("system_traces", "sessions") => trace_sessions(engine),
        ("system_traces", "events") => trace_events(engine),
        ("system_distributed", _) | ("system_traces", _) | ("system_views", _) => {
            // These keyspaces exist for compatibility; unknown tables inside
            // them are reported as missing by the executor instead of silently
            // returning nothing.
            return Ok(None);
        }
        _ => return Ok(None),
    };
    Ok(Some(apply_select(rows, select)?))
}

/// Apply `WHERE`, `LIMIT` and projection to a virtual table.
fn apply_select(mut rows: RowSet, select: &SelectStatement) -> Result<RowSet> {
    // Filter first, on decoded values.
    if !select.where_clause.is_empty() {
        let mut filtered = Vec::new();
        for row in &rows.rows {
            if row_matches(row, &rows.columns, &select.where_clause) {
                filtered.push(row.clone());
            }
        }
        rows.rows = filtered;
    }
    if let Some(limit) = &select.limit {
        if let crate::ast::Expr::Bare(n) | crate::ast::Expr::Text(n) = limit {
            if let Ok(n) = n.parse::<usize>() {
                rows.rows.truncate(n);
            }
        }
    }
    // Projection: `*` keeps every column, otherwise keep the named ones.
    let all = matches!(select.items.as_slice(), [SelectItem::All]);
    if !all {
        let mut keep = Vec::new();
        for item in &select.items {
            if let SelectItem::Column(name) = item {
                if let Some(idx) = rows
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name))
                {
                    keep.push(idx);
                }
            }
        }
        rows.columns = keep.iter().map(|i| rows.columns[*i].clone()).collect();
        rows.rows = rows
            .rows
            .into_iter()
            .map(|row| keep.iter().map(|i| row[*i].clone()).collect())
            .collect();
    }
    Ok(rows)
}

fn row_matches(
    row: &[Option<Vec<u8>>],
    columns: &[ColumnSpec],
    relations: &[Relation],
) -> bool {
    for relation in relations {
        let Some(idx) = columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&relation.column))
        else {
            return false;
        };
        let ty = &columns[idx].ty;
        let Some(expected) = literal_value(&relation.value, ty) else {
            return false;
        };
        let Some(Some(bytes)) = row.get(idx) else {
            return false;
        };
        let Ok(Some(actual)) = CqlValue::decode(ty, Some(bytes)) else {
            return false;
        };
        let ok = match relation.op {
            CompareOp::Eq => actual.cmp_total(&expected) == std::cmp::Ordering::Equal,
            CompareOp::Ne => actual.cmp_total(&expected) != std::cmp::Ordering::Equal,
            CompareOp::In => relation
                .values
                .iter()
                .filter_map(|e| literal_value(e, ty))
                .any(|v| actual.cmp_total(&v) == std::cmp::Ordering::Equal),
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    true
}

fn literal_value(expr: &crate::ast::Expr, ty: &CqlType) -> Option<CqlValue> {
    match expr {
        crate::ast::Expr::Text(s) => match ty.unfrozen() {
            CqlType::Text => Some(CqlValue::Text(s.clone())),
            CqlType::Ascii => Some(CqlValue::Ascii(s.clone())),
            other => CqlValue::parse_literal(other, &format!("'{s}'")).ok(),
        },
        crate::ast::Expr::Bare(s) => CqlValue::parse_literal(ty, s).ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// system
// ---------------------------------------------------------------------------

fn local(engine: &CassandraEngine, schema: &Schema) -> RowSet {
    let node = &engine.config().node;
    let mut rows = TableRows::new(
        "system",
        "local",
        &[
            ("key", CqlType::Text),
            ("bootstrapped", CqlType::Text),
            ("broadcast_address", CqlType::Inet),
            ("cluster_name", CqlType::Text),
            ("cql_version", CqlType::Text),
            ("data_center", CqlType::Text),
            ("gossip_generation", CqlType::Int),
            ("host_id", CqlType::Uuid),
            ("listen_address", CqlType::Inet),
            ("native_protocol_version", CqlType::Text),
            ("partitioner", CqlType::Text),
            ("rack", CqlType::Text),
            ("release_version", CqlType::Text),
            ("rpc_address", CqlType::Inet),
            ("schema_version", CqlType::Uuid),
            ("thrift_version", CqlType::Text),
            ("tokens", CqlType::Set(Box::new(CqlType::Text))),
            (
                "truncated_at",
                CqlType::Map(Box::new(CqlType::Uuid), Box::new(CqlType::Blob)),
            ),
        ],
    );
    rows.push(vec![
        text("local"),
        text("COMPLETED"),
        inet(node.address),
        text(&schema.cluster_name),
        text(CQL_VERSION),
        text(&node.datacenter),
        Some(CqlValue::Int(1)),
        uuid(node.host_id),
        inet(node.address),
        text(NATIVE_PROTOCOL_VERSION),
        text(PARTITIONER),
        text(&node.rack),
        text(RELEASE_VERSION),
        inet(node.address),
        uuid(schema.schema_version),
        text(THRIFT_VERSION),
        tokens(&node.tokens),
        Some(CqlValue::Map(Vec::new())),
    ]);
    rows.finish()
}

fn peers(engine: &CassandraEngine, schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system",
        "peers",
        &[
            ("peer", CqlType::Inet),
            ("data_center", CqlType::Text),
            ("host_id", CqlType::Uuid),
            ("preferred_ip", CqlType::Inet),
            ("rack", CqlType::Text),
            ("release_version", CqlType::Text),
            ("rpc_address", CqlType::Inet),
            ("schema_version", CqlType::Uuid),
            ("tokens", CqlType::Set(Box::new(CqlType::Text))),
        ],
    );
    for (peer, tokens_list) in all_peers(engine) {
        rows.push(vec![
            inet(peer.0),
            text(&peer.1),
            uuid(peer.2),
            None,
            text(&peer.3),
            text(RELEASE_VERSION),
            inet(peer.0),
            uuid(schema.schema_version),
            tokens(&tokens_list),
        ]);
    }
    rows.finish()
}

fn peers_v2(engine: &CassandraEngine, schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system",
        "peers_v2",
        &[
            ("peer", CqlType::Inet),
            ("peer_port", CqlType::Int),
            ("data_center", CqlType::Text),
            ("host_id", CqlType::Uuid),
            ("native_address", CqlType::Inet),
            ("native_port", CqlType::Int),
            ("preferred_ip", CqlType::Inet),
            ("preferred_port", CqlType::Int),
            ("rack", CqlType::Text),
            ("release_version", CqlType::Text),
            ("schema_version", CqlType::Uuid),
            ("tokens", CqlType::Set(Box::new(CqlType::Text))),
        ],
    );
    for (peer, tokens_list) in all_peers(engine) {
        rows.push(vec![
            inet(peer.0),
            Some(CqlValue::Int(7000)),
            text(&peer.1),
            uuid(peer.2),
            inet(peer.0),
            Some(CqlValue::Int(9042)),
            None,
            None,
            text(&peer.3),
            text(RELEASE_VERSION),
            uuid(schema.schema_version),
            tokens(&tokens_list),
        ]);
    }
    rows.finish()
}

#[allow(clippy::type_complexity)]
fn all_peers(
    engine: &CassandraEngine,
) -> Vec<((std::net::IpAddr, String, uuid::Uuid, String), Vec<i64>)> {
    let local_id = engine.config().node.host_id;
    engine
        .config()
        .peers
        .iter()
        .filter(|p| p.host_id != local_id)
        .map(|p| {
            (
                (
                    p.address,
                    p.datacenter.clone(),
                    p.host_id,
                    p.rack.clone(),
                ),
                p.tokens.clone(),
            )
        })
        .collect()
}

fn size_estimates(engine: &CassandraEngine, schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system",
        "size_estimates",
        &[
            ("keyspace_name", CqlType::Text),
            ("table_name", CqlType::Text),
            ("range_start", CqlType::Bigint),
            ("range_end", CqlType::Bigint),
            ("mean_partition_size", CqlType::Bigint),
            ("partitions_count", CqlType::Bigint),
        ],
    );
    for (keyspace, table) in schema.all_tables() {
        if keyspace.name.starts_with("system") {
            continue;
        }
        let stats = engine.table_stats(&table.keyspace, &table.name);
        let (partitions, bytes) = match stats {
            Some(stats) => (stats.partition_count as i64, stats.disk_bytes as i64),
            None => (0, 0),
        };
        let mean = if partitions > 0 { bytes / partitions } else { 0 };
        rows.push(vec![
            text(&table.keyspace),
            text(&table.name),
            Some(CqlValue::Bigint(i64::MIN)),
            Some(CqlValue::Bigint(i64::MAX)),
            Some(CqlValue::Bigint(mean)),
            Some(CqlValue::Bigint(partitions)),
        ]);
    }
    rows.finish()
}

fn views(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system",
        "views",
        &[
            ("keyspace_name", CqlType::Text),
            ("view_name", CqlType::Text),
            ("base_table_id", CqlType::Uuid),
            ("base_table_name", CqlType::Text),
            ("include_all_columns", CqlType::Boolean),
            ("where_clause", CqlType::Text),
        ],
    );
    for (_, table) in schema.all_tables() {
        for view in table.views.values() {
            rows.push(vec![
                text(&table.keyspace),
                text(&view.name),
                uuid(table.id),
                text(&table.name),
                Some(CqlValue::Boolean(true)),
                text(&view.where_clause),
            ]);
        }
    }
    rows.finish()
}

// ---------------------------------------------------------------------------
// system_schema
// ---------------------------------------------------------------------------

fn keyspaces(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system_schema",
        "keyspaces",
        &[
            ("keyspace_name", CqlType::Text),
            ("durable_writes", CqlType::Boolean),
            (
                "replication",
                CqlType::Frozen(Box::new(CqlType::Map(
                    Box::new(CqlType::Text),
                    Box::new(CqlType::Text),
                ))),
            ),
        ],
    );
    for keyspace in schema.keyspaces.values() {
        rows.push(vec![
            text(&keyspace.name),
            Some(CqlValue::Boolean(keyspace.durable_writes)),
            text_map(&keyspace.replication.to_options()),
        ]);
    }
    rows.finish()
}

fn tables(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system_schema",
        "tables",
        &[
            ("keyspace_name", CqlType::Text),
            ("table_name", CqlType::Text),
            ("bloom_filter_fp_chance", CqlType::Double),
            (
                "caching",
                CqlType::Frozen(Box::new(CqlType::Map(
                    Box::new(CqlType::Text),
                    Box::new(CqlType::Text),
                ))),
            ),
            ("comment", CqlType::Text),
            (
                "compaction",
                CqlType::Frozen(Box::new(CqlType::Map(
                    Box::new(CqlType::Text),
                    Box::new(CqlType::Text),
                ))),
            ),
            (
                "compression",
                CqlType::Frozen(Box::new(CqlType::Map(
                    Box::new(CqlType::Text),
                    Box::new(CqlType::Text),
                ))),
            ),
            ("crc_check_chance", CqlType::Double),
            ("dclocal_read_repair_chance", CqlType::Double),
            ("default_time_to_live", CqlType::Int),
            ("flags", CqlType::Frozen(Box::new(CqlType::Set(Box::new(CqlType::Text))))),
            ("gc_grace_seconds", CqlType::Int),
            ("id", CqlType::Uuid),
            ("max_index_interval", CqlType::Int),
            ("memtable_flush_period_in_ms", CqlType::Int),
            ("min_index_interval", CqlType::Int),
            ("read_repair_chance", CqlType::Double),
            ("speculative_retry", CqlType::Text),
        ],
    );
    for (_, table) in schema.all_tables() {
        let mut compaction = crate::exec::parse_inline_options_public(
            &match &table.options.compaction {
                crate::schema::CompactionStrategy::SizeTiered => "{'class': 'SizeTieredCompactionStrategy'}".to_string(),
                crate::schema::CompactionStrategy::Leveled => "{'class': 'LeveledCompactionStrategy'}".to_string(),
                crate::schema::CompactionStrategy::TimeWindow => "{'class': 'TimeWindowCompactionStrategy'}".to_string(),
                crate::schema::CompactionStrategy::Map(map) => {
                    crate::parser::format_inline_options(map)
                }
            },
        );
        compaction.insert(
            "class".into(),
            table.options.compaction.class_name().to_string(),
        );
        let mut compression = crate::exec::parse_inline_options_public(&table.options.compression);
        if !compression.contains_key("class") {
            compression.insert(
                "class".into(),
                "org.apache.cassandra.io.compress.LZ4Compressor".into(),
            );
        }
        let flags = if table.compact_storage {
            CqlValue::Set(vec![CqlValue::Text("compound".into())])
        } else {
            CqlValue::Set(vec![CqlValue::Text("compound".into())])
        };
        rows.push(vec![
            text(&table.keyspace),
            text(&table.name),
            Some(CqlValue::Double(table.options.bloom_filter_fp_chance)),
            text_map(&table.options.caching),
            text(&table.options.comment),
            text_map(&compaction),
            text_map(&compression),
            Some(CqlValue::Double(1.0)),
            Some(CqlValue::Double(table.options.dclocal_read_repair_chance)),
            Some(CqlValue::Int(table.options.default_ttl as i32)),
            Some(flags),
            Some(CqlValue::Int(table.options.gc_grace_seconds as i32)),
            uuid(table.id),
            Some(CqlValue::Int(2048)),
            Some(CqlValue::Int(0)),
            Some(CqlValue::Int(128)),
            Some(CqlValue::Double(table.options.read_repair_chance)),
            text(&table.options.speculative_retry),
        ]);
    }
    rows.finish()
}

fn columns(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system_schema",
        "columns",
        &[
            ("keyspace_name", CqlType::Text),
            ("table_name", CqlType::Text),
            ("column_name", CqlType::Text),
            ("clustering_order", CqlType::Text),
            ("column_name_bytes", CqlType::Blob),
            ("kind", CqlType::Text),
            ("position", CqlType::Int),
            ("type", CqlType::Text),
        ],
    );
    for (_, table) in schema.all_tables() {
        for column in &table.columns {
            let kind = match column.kind {
                ColumnKind::PartitionKey => "partition_key",
                ColumnKind::Clustering => "clustering",
                ColumnKind::Regular => "regular",
                ColumnKind::Static => "static",
            };
            let order = match column.kind {
                ColumnKind::Clustering => match table.clustering_order(&column.name) {
                    crate::schema::ClusteringOrder::Asc => "asc",
                    crate::schema::ClusteringOrder::Desc => "desc",
                },
                _ => "none",
            };
            let position = match column.kind {
                ColumnKind::PartitionKey | ColumnKind::Clustering => column.position,
                _ => -1,
            };
            rows.push(vec![
                text(&table.keyspace),
                text(&table.name),
                text(&column.name),
                text(order),
                Some(CqlValue::Blob(column.name.clone().into_bytes())),
                text(kind),
                Some(CqlValue::Int(position)),
                text(column.ty.cql_name()),
            ]);
        }
    }
    rows.finish()
}

fn types(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system_schema",
        "types",
        &[
            ("keyspace_name", CqlType::Text),
            ("type_name", CqlType::Text),
            (
                "field_names",
                CqlType::Frozen(Box::new(CqlType::List(Box::new(CqlType::Text)))),
            ),
            (
                "field_types",
                CqlType::Frozen(Box::new(CqlType::List(Box::new(CqlType::Text)))),
            ),
        ],
    );
    for keyspace in schema.keyspaces.values() {
        for udt in keyspace.types.values() {
            rows.push(vec![
                text(&keyspace.name),
                text(&udt.name),
                Some(CqlValue::List(
                    udt.fields
                        .iter()
                        .map(|(n, _)| CqlValue::Text(n.clone()))
                        .collect(),
                )),
                Some(CqlValue::List(
                    udt.fields
                        .iter()
                        .map(|(_, t)| CqlValue::Text(t.cql_name()))
                        .collect(),
                )),
            ]);
        }
    }
    rows.finish()
}

fn indexes(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system_schema",
        "indexes",
        &[
            ("keyspace_name", CqlType::Text),
            ("table_name", CqlType::Text),
            ("index_name", CqlType::Text),
            ("kind", CqlType::Text),
            (
                "options",
                CqlType::Frozen(Box::new(CqlType::Map(
                    Box::new(CqlType::Text),
                    Box::new(CqlType::Text),
                ))),
            ),
        ],
    );
    for (_, table) in schema.all_tables() {
        for index in table.indexes.values() {
            let mut options = index.options.clone();
            options.insert("target".into(), index.column.clone());
            rows.push(vec![
                text(&table.keyspace),
                text(&table.name),
                text(&index.name),
                text(&index.kind),
                text_map(&options),
            ]);
        }
    }
    rows.finish()
}

fn system_schema_views(schema: &Schema) -> RowSet {
    let mut rows = TableRows::new(
        "system_schema",
        "views",
        &[
            ("keyspace_name", CqlType::Text),
            ("view_name", CqlType::Text),
            ("base_table_id", CqlType::Uuid),
            ("base_table_name", CqlType::Text),
            ("include_all_columns", CqlType::Boolean),
            ("where_clause", CqlType::Text),
        ],
    );
    for (_, table) in schema.all_tables() {
        for view in table.views.values() {
            rows.push(vec![
                text(&table.keyspace),
                text(&view.name),
                uuid(table.id),
                text(&view.base_table),
                Some(CqlValue::Boolean(true)),
                text(&view.where_clause),
            ]);
        }
    }
    rows.finish()
}

fn empty_schema_functions() -> RowSet {
    TableRows::new(
        "system_schema",
        "functions",
        &[
            ("keyspace_name", CqlType::Text),
            ("function_name", CqlType::Text),
            ("argument_types", CqlType::Frozen(Box::new(CqlType::List(Box::new(CqlType::Text))))),
        ],
    )
    .finish()
}

fn empty_schema_aggregates() -> RowSet {
    TableRows::new(
        "system_schema",
        "aggregates",
        &[
            ("keyspace_name", CqlType::Text),
            ("aggregate_name", CqlType::Text),
            ("argument_types", CqlType::Frozen(Box::new(CqlType::List(Box::new(CqlType::Text))))),
        ],
    )
    .finish()
}

fn empty_schema_triggers() -> RowSet {
    TableRows::new(
        "system_schema",
        "triggers",
        &[
            ("keyspace_name", CqlType::Text),
            ("table_name", CqlType::Text),
            ("trigger_name", CqlType::Text),
        ],
    )
    .finish()
}

fn empty_dropped_columns() -> RowSet {
    TableRows::new(
        "system_schema",
        "dropped_columns",
        &[
            ("keyspace_name", CqlType::Text),
            ("table_name", CqlType::Text),
            ("column_name", CqlType::Text),
            ("kind", CqlType::Text),
            ("type", CqlType::Text),
        ],
    )
    .finish()
}

// ---------------------------------------------------------------------------
// system_auth
// ---------------------------------------------------------------------------

fn auth_roles(engine: &CassandraEngine) -> RowSet {
    let mut rows = TableRows::new(
        "system_auth",
        "roles",
        &[
            ("role", CqlType::Text),
            ("can_login", CqlType::Boolean),
            ("is_superuser", CqlType::Boolean),
            ("member_of", CqlType::Frozen(Box::new(CqlType::Set(Box::new(CqlType::Text))))),
            ("salted_hash", CqlType::Text),
        ],
    );
    for role in engine.auth.roles() {
        rows.push(vec![
            text(&role.name),
            Some(CqlValue::Boolean(role.login)),
            Some(CqlValue::Boolean(role.superuser)),
            Some(CqlValue::Set(
                role.member_of
                    .iter()
                    .map(|m| CqlValue::Text(m.clone()))
                    .collect(),
            )),
            role.salted_hash
                .as_ref()
                .map(|h| CqlValue::Text(h.clone())),
        ]);
    }
    rows.finish()
}

fn auth_permissions(engine: &CassandraEngine) -> RowSet {
    let mut rows = TableRows::new(
        "system_auth",
        "role_permissions",
        &[
            ("role", CqlType::Text),
            ("resource", CqlType::Text),
            ("permissions", CqlType::Frozen(Box::new(CqlType::Set(Box::new(CqlType::Text))))),
        ],
    );
    let mut grouped: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    for entry in engine.auth.permissions() {
        grouped
            .entry((entry.role, entry.resource))
            .or_default()
            .push(entry.permission);
    }
    for ((role, resource), mut permissions) in grouped {
        permissions.sort();
        rows.push(vec![
            text(role),
            text(resource),
            Some(CqlValue::Set(
                permissions.into_iter().map(CqlValue::Text).collect(),
            )),
        ]);
    }
    rows.finish()
}

// ---------------------------------------------------------------------------
// system_traces
// ---------------------------------------------------------------------------

fn trace_sessions(engine: &CassandraEngine) -> RowSet {
    let mut table = TableRows::new(
        "system_traces",
        "sessions",
        &[
            ("session_id", CqlType::Uuid),
            ("client", CqlType::Inet),
            ("command", CqlType::Text),
            ("coordinator", CqlType::Inet),
            ("duration", CqlType::Int),
            ("parameters", CqlType::Map(Box::new(CqlType::Text), Box::new(CqlType::Text))),
            ("request", CqlType::Text),
            ("started_at", CqlType::Timestamp),
        ],
    );
    for session in engine.traces.sessions() {
        table.push(vec![
            uuid(session.session_id),
            inet(session.client),
            text(session.command),
            inet(session.coordinator),
            Some(CqlValue::Int(session.duration_us)),
            text_map(&session.parameters),
            text(session.request),
            Some(CqlValue::Timestamp(session.started_at_ms)),
        ]);
    }
    table.finish()
}

fn trace_events(engine: &CassandraEngine) -> RowSet {
    let mut table = TableRows::new(
        "system_traces",
        "events",
        &[
            ("session_id", CqlType::Uuid),
            ("event_id", CqlType::Timeuuid),
            ("activity", CqlType::Text),
            ("source", CqlType::Inet),
            ("source_elapsed", CqlType::Int),
            ("thread", CqlType::Text),
        ],
    );
    for session in engine.traces.sessions() {
        for event in &session.events {
            table.push(vec![
                uuid(session.session_id),
                Some(CqlValue::Timeuuid(event.event_id.as_u128())),
                text(event.activity.clone()),
                inet(session.coordinator),
                Some(CqlValue::Int(event.source_elapsed_us)),
                text(event.thread.clone()),
            ]);
        }
    }
    table.finish()
}
