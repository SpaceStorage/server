//! Generic time-series `TypeOp` emission for the S3 dialect (`021` T180;
//! FR-072/FR-073/FR-074).
//!
//! S3 has no native time-series route: a client reaches the engine by emitting a
//! time-series `TypeOp`. This module lowers the op through `protocol-core` into
//! the typed engine op and dispatches it through the **one** wired handle — the
//! result is the canonical `$type` payload, never a dialect-private encoding
//! (`FR-116`; the 020 `vector.rs` pattern).

use spacestorage_protocol_core::{
    DialectElementRefusal, TimeseriesTypeOp, lower_timeseries_typeop,
};
use spacestorage_query::{ExecError, QueryResult, SharedTimeseriesOps};

use crate::dispatch::S3Reply;

/// Dialect name used in `DialectUnsupported { dialect: "s3", element }`.
pub const DIALECT: &str = "s3";

/// Render a dialect element refusal as the `FR-074` reply.
pub fn refusal_reply(refusal: DialectElementRefusal) -> S3Reply {
    S3Reply::Error {
        code: "InvalidArgument".into(),
        message: refusal.taxonomy_message(),
    }
}

/// The `014` admin-right refusal: names the operation and the missing right.
pub fn admin_refusal(operation: &str) -> S3Reply {
    S3Reply::Error {
        code: "AccessDenied".into(),
        message: format!("admin_right_missing: operation={operation} right=container_admin"),
    }
}

fn engine_reply(error: ExecError) -> S3Reply {
    match &error {
        ExecError::NotSupported(_)
        | ExecError::NotSupportedByType { .. }
        | ExecError::UnsupportedByType { .. } => S3Reply::Error {
            code: "NotImplemented".into(),
            message: error.to_string(),
        },
        ExecError::Timeout => S3Reply::Error {
            code: "RequestTimeout".into(),
            message: error.to_string(),
        },
        other => S3Reply::Error {
            code: "InternalError".into(),
            message: other.to_string(),
        },
    }
}

/// Dispatch one typed time-series op through the wired engine handle. Admin ops
/// are gated by `admin_granted` before the engine is touched (`014`).
pub async fn run_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
    admin_granted: bool,
) -> Result<QueryResult, S3Reply> {
    let lowered = lower_timeseries_typeop(DIALECT, op, args).map_err(refusal_reply)?;
    let typed = TimeseriesTypeOp::from_op(&lowered.engine_op)
        .ok_or_else(|| refusal_reply(DialectElementRefusal::new(DIALECT, op)))?;
    if typed.is_admin() && !admin_granted {
        return Err(admin_refusal(typed.as_str()));
    }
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

/// Emit a generic time-series `TypeOp` through the S3 dialect (`021` T178); the
/// result is the canonical `$type` payload. Admin ops require `admin_granted`.
pub async fn emit_timeseries_type_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
    admin_granted: bool,
) -> Result<QueryResult, S3Reply> {
    run_op(ops, namespace, container, op, args, admin_granted).await
}
