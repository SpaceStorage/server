//! CQL → engine lowering and generic time-series `TypeOp` emission for the
//! Cassandra dialect (`021` T175/T178/T179; FR-071/FR-073/FR-074).
//!
//! A parsed [`TimeseriesStatement`](crate::cql::TimeseriesStatement) is turned
//! into the canonical `timeseries/*` payload built in `protocol-core` and handed
//! to the **one** wired engine handle. Two properties this module owns:
//!
//! * a write is the engine's own append/tombstone path — no dialect-local filter
//!   and no second write shape (`FR-118`/`FR-121`);
//! * an admin op is gated by the `014` `container_admin` right **before** the
//!   engine is touched, and refused naming the operation and the right.
//!
//! Every construct CQL cannot express is already refused while parsing
//! (`crate::cql::refuse_inexpressible`, `FR-074`); this module adds no silent
//! downgrades of its own.

use spacestorage_protocol_core::{
    DialectElementRefusal, TimeseriesAppendArgs, TimeseriesAppendRow, TimeseriesDeleteArgs,
    TimeseriesQueryArgs, TimeseriesTypeOp, lower_timeseries_typeop, matchers_from_labels,
};
use spacestorage_query::{ExecError, QueryResult, SharedTimeseriesOps};

use crate::cql::{CqlAggregate, TimeseriesStatement};
use crate::dispatch::CassandraReply;

/// The dialect name every refusal here carries.
pub const DIALECT: &str = "cassandra";

/// The number of live replicas this process answers from: one. The same
/// fail-closed rule the S3/`019` read path applies (`004` FR-009) — a declared
/// quorum that needs more acknowledgements than there are live replicas is
/// refused rather than answered from too few.
const CQL_SESSION_REPLICA_COUNT: u32 = 1;

/// Render a dialect element refusal as the `FR-074` reply.
pub fn refusal_reply(refusal: DialectElementRefusal) -> CassandraReply {
    CassandraReply::Error {
        code: refusal.taxonomy_name().into(),
        message: refusal.taxonomy_message(),
    }
}

/// Render an engine error, keeping the `FR-074` taxonomy when the engine itself
/// names a dialect element.
fn engine_reply(error: ExecError) -> CassandraReply {
    let code = match &error {
        ExecError::NotSupportedByType { .. } => "not_supported_by_type",
        other => other.code(),
    };
    CassandraReply::Error {
        code: code.into(),
        message: error.to_string(),
    }
}

/// The `014` admin-right refusal: names the operation and the missing right.
pub fn admin_refusal(operation: &str) -> CassandraReply {
    CassandraReply::Error {
        code: "admin_right_missing".into(),
        message: format!("admin_right_missing: operation={operation} right=container_admin"),
    }
}

/// What a session declared with `CONSISTENCY <level>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsistencyDeclaration {
    /// The `004`/`012` level the CQL level lowers to.
    pub level: &'static str,
    /// The replica acknowledgements the level needs.
    pub required_acks: u32,
}

/// Map a declared CQL consistency level onto `004`/`012` with no new semantics
/// (`contracts/cql-mapping.md` §3). `SERIAL` is refused naming the level because
/// `004` exposes no serial read.
pub fn consistency_declaration(
    level: spacestorage_protocol_core::CassandraConsistency,
) -> Result<ConsistencyDeclaration, CassandraReply> {
    let mapped = level.quorum_level().map_err(refusal_reply)?;
    let required_acks = level.required_acks(CQL_SESSION_REPLICA_COUNT);
    if required_acks > CQL_SESSION_REPLICA_COUNT {
        return Err(CassandraReply::Error {
            code: "quorum_unsatisfiable".into(),
            message: format!("quorum_unsatisfiable:{mapped}"),
        });
    }
    Ok(ConsistencyDeclaration {
        level: mapped,
        required_acks,
    })
}

/// Dispatch one typed time-series op through the wired engine handle.
///
/// Reads (`range`/`aggregate_window`/`last`) go through the sync capability the
/// planner also uses; writes and admin ops go through the async engine surface.
/// One handle answers both, which is what makes a CQL read and a Prometheus
/// read of the same container identical (`FR-116`).
pub async fn run_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, CassandraReply> {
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

/// The canonical read args a CQL `SELECT` carries: one matcher per label of the
/// series identity (sorted, `__name__` explicit) plus the `ts` range.
pub fn read_args(
    labels: &std::collections::BTreeMap<String, String>,
    from: i64,
    to: i64,
    aggregate: Option<&CqlAggregate>,
    window_ms: Option<i64>,
    limit: Option<u32>,
) -> TimeseriesQueryArgs {
    let mut args = TimeseriesQueryArgs::new(matchers_from_labels(labels), from, to);
    if let Some(limit) = limit {
        args = args.with_limit(limit);
    }
    if let Some(aggregate) = aggregate {
        args = args.with_function(aggregate.as_str());
        let window = window_ms.unwrap_or_else(|| (to - from).max(1));
        args = args.with_window(window);
        if let CqlAggregate::Quantile(q) = aggregate {
            args = args.with_parameter(None, Some(*q), None);
        }
    }
    args
}

/// Execute one parsed CQL time-series statement against the engine.
///
/// `CreateTable` and `Consistency` are session/catalog concerns and are handled by
/// the dispatch layer; everything else is a typed engine op.
pub async fn execute_statement(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    statement: &TimeseriesStatement,
    admin_granted: bool,
) -> CassandraReply {
    match statement {
        TimeseriesStatement::Insert {
            table,
            labels,
            ts,
            value,
            ttl_seconds,
        } => {
            let row = TimeseriesAppendRow::new(labels.clone(), vec![(*ts, *value)]);
            let mut append = TimeseriesAppendArgs::new([row]);
            if let Some(ttl) = ttl_seconds {
                append = append.with_ttl(*ttl);
            }
            match run_op(
                ops,
                namespace,
                table,
                "append",
                &append.to_canonical_string(),
            )
            .await
            {
                Ok(result) => CassandraReply::Payload(payload_of(result)),
                Err(reply) => reply,
            }
        }
        TimeseriesStatement::Select {
            table,
            labels,
            from,
            to,
            aggregate,
            window_ms,
            limit,
        } => {
            let Some(labels) = labels else {
                return CassandraReply::Error {
                    code: "invalid".into(),
                    message: "select_without_partition_key: a series identity is required".into(),
                };
            };
            let args = read_args(labels, *from, *to, aggregate.as_ref(), *window_ms, *limit);
            let (op, payload) = match aggregate {
                Some(_) => ("aggregate_window", args.aggregate_args().to_string()),
                None => ("range", args.read_args(TimeseriesTypeOp::Range).to_string()),
            };
            match run_op(ops, namespace, table, op, &payload).await {
                Ok(result) => CassandraReply::Payload(payload_of(result)),
                Err(reply) => reply,
            }
        }
        TimeseriesStatement::Delete {
            table,
            labels,
            through,
        } => {
            let delete = TimeseriesDeleteArgs::new(matchers_from_labels(labels)).through(*through);
            if !admin_granted {
                // A row/partition delete is the admin tombstone path, so it is
                // the admin right — not a data-plane write — that gates it.
                return admin_refusal("delete_series");
            }
            match run_op(
                ops,
                namespace,
                table,
                "delete_series",
                &delete.to_canonical_string(),
            )
            .await
            {
                Ok(result) => CassandraReply::Payload(payload_of(result)),
                Err(reply) => reply,
            }
        }
        TimeseriesStatement::TypeOperation {
            container,
            op,
            args,
        } => {
            let lowered = match lower_timeseries_typeop(DIALECT, op, args) {
                Ok(lowered) => lowered,
                Err(refusal) => return refusal_reply(refusal),
            };
            if let Some(typed) = TimeseriesTypeOp::from_op(&lowered.engine_op) {
                if typed.is_admin() && !admin_granted {
                    return admin_refusal(typed.as_str());
                }
            }
            match run_op(ops, namespace, container, op, args).await {
                Ok(result) => CassandraReply::Payload(payload_of(result)),
                Err(reply) => reply,
            }
        }
        TimeseriesStatement::CreateTable { table, .. } => CassandraReply::Error {
            code: "server_error".into(),
            message: format!("create_table_requires_catalog: {table}"),
        },
        TimeseriesStatement::Consistency(_) => {
            // A session declaration, applied by the dispatch layer before any
            // statement is executed (`contracts/cql-mapping.md` §3).
            CassandraReply::Ok
        }
    }
}

/// The canonical `payload` row of a result (`Range`/`Payload` shapes both carry
/// the payload as the only column).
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

/// Emit a generic time-series `TypeOp` through the Cassandra dialect (`021`
/// T178). The op is typed in `protocol-core` and dispatched to the one wired
/// engine handle, so the result is the canonical `$type` payload.
pub async fn emit_timeseries_type_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, CassandraReply> {
    run_op(ops, namespace, container, op, args).await
}
