//! Generic vector `TypeOp` emission for the Cassandra dialect (020 T106/T110;
//! FR-130/FR-132; `contracts/typeop-generic.md`).
//!
//! CQL has no native vector route: a client reaches the engine by emitting a
//! vector `TypeOp`. This module lowers the op through `protocol-core` into the
//! typed engine op and dispatches it through the wired capability; the result is
//! the canonical `$type` payload (FR-133 / `003` FR-017a).
//!
//! A requested element with no CQL wire form (e.g. a `script` filter) is refused
//! naming the dialect and the element (FR-132) — never a silent downgrade.

use std::sync::{Arc, RwLock};

use spacestorage_protocol_core::{DialectElementRefusal, lower_vector_typeop};
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::{CancelToken, LogicalRequest, PlannerEngine, QueryOptions, QueryResult};
use spacestorage_types::ContainerCatalog;

use crate::dispatch::CassandraReply;

/// Refuse a vector element naming the dialect (`cassandra`) and the element.
fn vector_refuse(element: impl Into<String>) -> CassandraReply {
    CassandraReply::Error {
        code: "invalid".into(),
        message: DialectElementRefusal::new("cassandra", element).message(),
    }
}

/// A vector element with no CQL wire form, named for the FR-132 refusal.
fn unsupported_element(args: &str) -> Option<&'static str> {
    let value: serde_json::Value = serde_json::from_str(args).ok()?;
    let body = value.get("$d").unwrap_or(&value);
    if body.get("filter").and_then(|f| f.get("script")).is_some() {
        return Some("filter.script");
    }
    if body.get("consistency").is_some() {
        return Some("consistency");
    }
    None
}

/// Emit a vector `TypeOp` through the Cassandra session and return the canonical
/// result. An unknown op or an element with no CQL wire form is refused.
pub fn emit_vector_type_op(
    catalog: &Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
    vector: &SharedVectorCapability,
    container: &str,
    op: &str,
    args: &str,
) -> Result<QueryResult, CassandraReply> {
    if let Some(element) = unsupported_element(args) {
        return Err(vector_refuse(element));
    }
    let lowered = lower_vector_typeop("cassandra", op, args).map_err(|r| vector_refuse(r.element))?;
    let engine =
        PlannerEngine::new(Arc::clone(catalog)).with_vector_capability(Arc::clone(vector));
    engine
        .execute_blocking(
            namespace,
            "cql",
            "cassandra",
            LogicalRequest::VectorQuery {
                container: container.into(),
                op: lowered.engine_op,
                args: lowered.canonical_args,
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .map_err(|e| CassandraReply::Error {
            code: "server_error".into(),
            message: e.to_string(),
        })
}
