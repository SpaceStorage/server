//! ClickHouse SQL → engine lowering and generic time-series `TypeOp` emission
//! (`021` T176/T178/T179; FR-072/FR-073/FR-074).
//!
//! The parsed [`ChStatement`](crate::sql::ChStatement) becomes the canonical
//! `timeseries/*` payload from `protocol-core` and is executed by the **one**
//! wired engine handle — the same one Prometheus, CQL and a generic `TypeOp`
//! address (`FR-116`). Writes go through the engine's own append choke point and
//! deletes through the admin tombstone path, never a dialect-local filter.
//!
//! Both `ProtocolId::ClickHouse` and `ProtocolId::ClickHouseHttp` share this
//! adapter (`contracts/clickhouse-mapping.md` §4).

use spacestorage_protocol_core::{
    DialectElementRefusal, TimeseriesAppendArgs, TimeseriesAppendRow, TimeseriesQueryArgs,
    TimeseriesTypeOp, lower_timeseries_typeop, matchers_from_labels,
};
use spacestorage_query::{ExecError, QueryResult, SharedTimeseriesOps};

use crate::dispatch::{ClickHouseReply, SessionState};
use crate::sql::{ChStatement, DIALECT};

/// Render a dialect element refusal as the `FR-074` reply.
pub fn refusal_reply(refusal: DialectElementRefusal) -> ClickHouseReply {
    ClickHouseReply::Error {
        code: refusal.taxonomy_name().into(),
        message: refusal.taxonomy_message(),
    }
}

/// The `014` admin-right refusal: names the operation and the missing right.
pub fn admin_refusal(operation: &str) -> ClickHouseReply {
    ClickHouseReply::Error {
        code: "admin_right_missing".into(),
        message: format!("admin_right_missing: operation={operation} right=container_admin"),
    }
}

fn engine_reply(error: ExecError) -> ClickHouseReply {
    let code = match &error {
        ExecError::NotSupportedByType { .. } => "not_supported_by_type",
        other => other.code(),
    };
    ClickHouseReply::Error {
        code: code.into(),
        message: error.to_string(),
    }
}

/// Dispatch one typed time-series op through the wired engine handle.
pub async fn run_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, ClickHouseReply> {
    let lowered = lower_timeseries_typeop(DIALECT, op, args).map_err(refusal_reply)?;
    let typed = TimeseriesTypeOp::from_op(&lowered.engine_op)
        .ok_or_else(|| refusal_reply(DialectElementRefusal::new(DIALECT, op)))?;
    let result = match typed {
        TimeseriesTypeOp::Append => {
            ops.append(namespace, container, &lowered.canonical_args)
                .await
        }
        TimeseriesTypeOp::Downsample => {
            ops.downsample(namespace, container, &lowered.canonical_args)
                .await
        }
        TimeseriesTypeOp::RetentionApply => {
            ops.retention_apply(namespace, container, &lowered.canonical_args)
                .await
        }
        TimeseriesTypeOp::DeleteSeries => {
            ops.delete_series(namespace, container, &lowered.canonical_args)
                .await
        }
        TimeseriesTypeOp::CleanTombstones => {
            ops.clean_tombstones(namespace, container, &lowered.canonical_args)
                .await
        }
        TimeseriesTypeOp::Snapshot => {
            ops.snapshot(namespace, container, &lowered.canonical_args)
                .await
        }
        TimeseriesTypeOp::Range | TimeseriesTypeOp::AggregateWindow | TimeseriesTypeOp::Last => ops
            .dispatch(
                namespace,
                container,
                "timeseries",
                typed.as_str(),
                &lowered.canonical_args,
            ),
    };
    result.map_err(engine_reply)
}

/// The canonical read args a ClickHouse `SELECT` carries.
pub fn read_args(statement: &ChStatement) -> Option<TimeseriesQueryArgs> {
    let ChStatement::Select {
        labels,
        from,
        to,
        aggregate,
        window_ms,
        group_by,
        limit,
        ..
    } = statement
    else {
        return None;
    };
    let labels = labels.clone().unwrap_or_default();
    let mut args = TimeseriesQueryArgs::new(matchers_from_labels(&labels), *from, *to);
    if let Some(limit) = limit {
        args = args.with_limit(*limit);
    }
    if let Some(aggregate) = aggregate {
        args = args.with_function(aggregate.as_str());
        args = args.with_window(window_ms.unwrap_or_else(|| (*to - *from).max(1)));
        if let crate::sql::ChAggregate::Quantile(q) = aggregate {
            args = args.with_parameter(None, Some(*q), None);
        }
    }
    if !group_by.is_empty() {
        args = args.with_group_by(group_by.iter().cloned());
    }
    Some(args)
}

/// Execute one parsed ClickHouse time-series statement.
pub async fn execute_statement(session: &SessionState, statement: &ChStatement) -> ClickHouseReply {
    match statement {
        ChStatement::CreateTable {
            table,
            partition_by,
            ttl_days,
        } => {
            if let Err(reply) = create_container(session, table) {
                return reply;
            }
            ClickHouseReply::Payload(
                serde_json::json!({
                    "$type": "clickhouse/create_table_result",
                    "$v": 1,
                    "$d": {
                        "container": table,
                        "layout": "mergetree",
                        "engine": "MergeTree()",
                        "partition_by": partition_by,
                        "order_by": ["series", "ts"],
                        "ttl_days": ttl_days,
                        // The DDL declares retention; the engine's retention_apply
                        // (T143) enforces it — the DDL never hides data on its own.
                        "retention_applied_by": "retention_apply",
                    },
                })
                .to_string(),
            )
        }
        ChStatement::Insert { table, rows } => {
            let Some(timeseries) = session.timeseries.clone() else {
                return missing_engine();
            };
            let append_rows = rows.iter().map(|(labels, ts, value)| {
                TimeseriesAppendRow::new(labels.clone(), vec![(*ts, *value)])
            });
            let append = TimeseriesAppendArgs::new(append_rows);
            match run_op(
                &timeseries,
                &session.namespace,
                table,
                "append",
                &append.to_canonical_string(),
            )
            .await
            {
                Ok(result) => ClickHouseReply::Payload(payload_of(result)),
                Err(reply) => reply,
            }
        }
        ChStatement::Select {
            table, aggregate, ..
        } => {
            let Some(timeseries) = session.timeseries.clone() else {
                return missing_engine();
            };
            let Some(args) = read_args(statement) else {
                return ClickHouseReply::Error {
                    code: "62".into(),
                    message: "SELECT without a parsed range".into(),
                };
            };
            let (op, payload) = match aggregate {
                Some(_) => ("aggregate_window", args.aggregate_args().to_string()),
                None => ("range", args.read_args(TimeseriesTypeOp::Range).to_string()),
            };
            match run_op(&timeseries, &session.namespace, table, op, &payload).await {
                Ok(result) => ClickHouseReply::Payload(payload_of(result)),
                Err(reply) => reply,
            }
        }
    }
}

fn missing_engine() -> ClickHouseReply {
    ClickHouseReply::Error {
        code: "241".into(),
        message: "timeseries engine not wired: 021 T180 shared handle missing".into(),
    }
}

/// `CREATE TABLE … MergeTree()` creates (or addresses) the one `timeseries`
/// container all four surfaces share (`FR-116`).
fn create_container(session: &SessionState, table: &str) -> Result<(), ClickHouseReply> {
    use spacestorage_types::{
        ContainerSchema, Field, L3Model, StorageModeChoice, TypeError, ValueDomain,
    };
    let schema = ContainerSchema {
        fields: vec![
            Field {
                name: "ts".into(),
                domain: ValueDomain::Timestamp,
                nullable: false,
            },
            Field {
                name: "value".into(),
                domain: ValueDomain::Float64,
                nullable: false,
            },
        ],
    };
    let mut catalog = session.catalog.write().expect("catalog");
    match catalog.create(
        &session.namespace,
        table,
        L3Model::TimeSeries,
        false,
        Some(schema),
        StorageModeChoice::Persistent,
    ) {
        Ok(_) | Err(TypeError::AlreadyExists) => Ok(()),
        Err(error) => Err(ClickHouseReply::Error {
            code: "241".into(),
            message: error.to_string(),
        }),
    }
}

/// The canonical payload of a result.
pub fn payload_of(result: QueryResult) -> String {
    if let Some(bytes) = result.blob {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    result
        .rows
        .first()
        .and_then(|row| row.first().cloned().flatten())
        .unwrap_or_default()
}

/// Emit a generic time-series `TypeOp` through the ClickHouse dialect (`021`
/// T178); the result is the canonical `$type` payload.
pub async fn emit_timeseries_type_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, ClickHouseReply> {
    run_op(ops, namespace, container, op, args).await
}
