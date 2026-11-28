//! Generic vector `TypeOp` emission for the S3 dialect (020 T106; FR-130;
//! `contracts/typeop-generic.md`).
//!
//! S3 has no native vector route: a client reaches the engine by emitting a
//! vector `TypeOp` (`knn`/`filtered_knn`/`nearest`, or a lifecycle op). This
//! module lowers the op through `protocol-core` into the typed engine op and
//! dispatches it through the wired capability — the result is the canonical
//! `$type` payload, never a dialect-private encoding (FR-133 / `003` FR-017a).

use std::sync::{Arc, RwLock};

use spacestorage_protocol_core::lower_vector_typeop;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::{CancelToken, LogicalRequest, PlannerEngine, QueryOptions, QueryResult};
use spacestorage_types::ContainerCatalog;

use crate::dispatch::S3Reply;

/// Emit a vector `TypeOp` through the S3 session and return the canonical result.
///
/// `op` is typed via `protocol-core`; an unknown op is refused (never silently
/// executed as a different op — FR-010/FR-132).
pub fn emit_vector_type_op(
    catalog: &Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
    vector: &SharedVectorCapability,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, S3Reply> {
    let lowered = lower_vector_typeop("s3", op, args).map_err(|r| S3Reply::Error {
        code: "InvalidArgument".into(),
        message: r.message(),
    })?;
    let engine =
        PlannerEngine::new(Arc::clone(catalog)).with_vector_capability(Arc::clone(vector));
    engine
        .execute_blocking(
            namespace,
            "s3",
            "s3",
            LogicalRequest::VectorQuery {
                container: container.into(),
                op: lowered.engine_op,
                args: lowered.canonical_args,
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .map_err(|e| S3Reply::Error {
            code: "InternalError".into(),
            message: e.to_string(),
        })
}
