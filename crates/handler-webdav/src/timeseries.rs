//! Generic time-series `TypeOp` emission for the WebDAV dialect (`021` T180;
//! FR-072/FR-073/FR-074).
//!
//! WebDAV has no native time-series route: a client reaches the engine through a
//! `REPORT` `spacestorage:op`. This module lowers the op through `protocol-core`
//! and dispatches it through the **one** wired handle — the result is the
//! canonical `$type` payload (`FR-116`; the 022 `vector.rs` pattern).

use spacestorage_protocol_core::{
    DialectElementRefusal, TimeseriesTypeOp, lower_timeseries_typeop,
};
use spacestorage_query::{ExecError, QueryResult, SharedTimeseriesOps};

use crate::dispatch::WebDavReply;

/// Dialect name used in `DialectUnsupported { dialect: "webdav", element }`.
pub const DIALECT: &str = "webdav";

/// Render a dialect element refusal as the `FR-074` reply (`501 not_supported`).
pub fn refusal_reply(op: &str, refusal: DialectElementRefusal) -> WebDavReply {
    crate::report::not_supported_reply(op, &refusal.taxonomy_message())
}

/// The `014` admin-right refusal: names the operation and the missing right.
pub fn admin_refusal(operation: &str) -> WebDavReply {
    WebDavReply::text(
        403,
        "admin_right_missing",
        format!("admin_right_missing: operation={operation} right=container_admin"),
    )
}

fn engine_reply(op: &str, error: ExecError) -> WebDavReply {
    crate::report::exec_error_reply(op, &error)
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
) -> Result<QueryResult, WebDavReply> {
    let lowered = lower_timeseries_typeop(DIALECT, op, args).map_err(|r| refusal_reply(op, r))?;
    let typed = TimeseriesTypeOp::from_op(&lowered.engine_op)
        .ok_or_else(|| refusal_reply(op, DialectElementRefusal::new(DIALECT, op)))?;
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
    result.map_err(|e| engine_reply(op, e))
}

/// Emit a generic time-series `TypeOp` through the WebDAV dialect (`021` T178);
/// the result is the canonical `$type` payload. Admin ops require
/// `admin_granted`.
pub async fn emit_timeseries_type_op(
    ops: &SharedTimeseriesOps,
    namespace: &str,
    container: &str,
    op: &str,
    args: &str,
    admin_granted: bool,
) -> Result<QueryResult, WebDavReply> {
    run_op(ops, namespace, container, op, args, admin_granted).await
}
