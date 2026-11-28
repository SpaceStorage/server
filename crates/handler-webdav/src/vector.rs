//! Generic vector `TypeOp` emission for the WebDAV dialect (020 T106; FR-130;
//! `contracts/typeop-generic.md`).
//!
//! WebDAV has no native vector route: a client reaches the engine by emitting a
//! vector `TypeOp`. This module lowers the op through `protocol-core` into the
//! typed engine op and dispatches it through the wired capability — the result
//! is the canonical `$type` payload (FR-133 / `003` FR-017a).

use std::sync::{Arc, RwLock};

use spacestorage_protocol_core::lower_vector_typeop;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::{CancelToken, LogicalRequest, PlannerEngine, QueryOptions, QueryResult};
use spacestorage_types::ContainerCatalog;

use crate::dispatch::WebDavReply;

/// Emit a vector `TypeOp` through the WebDAV session and return the canonical
/// result. An unknown op is refused (FR-010/FR-132).
pub fn emit_vector_type_op(
    catalog: &Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
    vector: &SharedVectorCapability,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, WebDavReply> {
    let lowered = lower_vector_typeop("webdav", op, args).map_err(|r| WebDavReply::Error {
        code: "server_error".into(),
        message: r.message(),
    })?;
    let engine =
        PlannerEngine::new(Arc::clone(catalog)).with_vector_capability(Arc::clone(vector));
    engine
        .execute_blocking(
            namespace,
            "dav",
            "webdav",
            LogicalRequest::VectorQuery {
                container: container.into(),
                op: lowered.engine_op,
                args: lowered.canonical_args,
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .map_err(|e| WebDavReply::Error {
            code: "server_error".into(),
            message: e.to_string(),
        })
}
