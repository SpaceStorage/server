//! Catalog-driven capability dispatch seam (020 T021; FR-010 / `003` FR-041).
//!
//! `crates/query` must dispatch a vector operation without depending on
//! `crates/vector` (which depends on `crates/query`). It therefore exposes the
//! [`VectorCapability`] trait and an optional hook on `PlannerEngine`
//! ([`crate::engine::PlannerEngine::with_vector_capability`]). A container whose
//! registered operation set is non-empty (e.g. `vector_collection`) dispatches
//! ops through the wired capability; an op not in the set — or a registered op
//! with no capability wired yet — is refused as
//! [`crate::error::ExecError::NotSupportedByType`] naming the type and op.

use crate::catalog_exec::QueryResult;
use crate::error::ExecError;
use std::sync::Arc;

/// A wired vector engine that answers the vector operations registered on a
/// container type. Implemented by `crates/vector` (Phase 3+); `crates/query`
/// only sees this trait.
pub trait VectorCapability: Send + Sync {
    /// Whether this capability can answer `op` for a container of `type_name`.
    fn supports(&self, type_name: &str, op: &str) -> bool;

    /// Dispatch a vector op. `args` is the canonical `vector_search/knn_args`
    /// payload (empty for the bare `TypeOp` form). The type/op are already known
    /// to be registered; an unimplemented path MUST still refuse explicitly.
    fn dispatch(
        &self,
        namespace: &str,
        container: &str,
        type_name: &str,
        op: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError>;
}

/// Shared handle to a wired vector capability.
pub type SharedVectorCapability = Arc<dyn VectorCapability>;

#[cfg(test)]
mod tests {
    use super::*;

    struct Recorder;

    impl VectorCapability for Recorder {
        fn supports(&self, type_name: &str, op: &str) -> bool {
            type_name == "vector_collection" && op.eq_ignore_ascii_case("nearest")
        }

        fn dispatch(
            &self,
            _namespace: &str,
            container: &str,
            _type_name: &str,
            op: &str,
            _args: &str,
        ) -> Result<QueryResult, ExecError> {
            Ok(QueryResult {
                tag: format!("{op}:{container}"),
                ..Default::default()
            })
        }
    }

    #[test]
    fn trait_reports_support_and_dispatches() {
        let cap: SharedVectorCapability = Arc::new(Recorder);
        assert!(cap.supports("vector_collection", "NEAREST"));
        assert!(!cap.supports("vector_collection", "listen"));
        let out = cap
            .dispatch("ns", "embeddings", "vector_collection", "nearest", "")
            .unwrap();
        assert_eq!(out.tag, "nearest:embeddings");
    }
}
