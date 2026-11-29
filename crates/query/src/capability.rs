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

/// A wired time-series engine that answers the operations registered on a
/// time-series container type (`021` T086; FR-006/FR-064).
///
/// The direction is the same as [`VectorCapability`]: `crates/query` must not
/// depend on `crates/timeseries` (which depends on `crates/query`), so the
/// engine implements this trait and the planner dispatches through it. A
/// registered op with no capability wired is refused as
/// [`crate::error::ExecError::NotSupportedByType`], and a type with no
/// registered operation set keeps the historical
/// [`crate::error::ExecError::NotSupported`] fallback.
pub trait TimeseriesCapability: Send + Sync {
    /// Whether this capability can answer `op` for a container of `type_name`.
    fn supports(&self, type_name: &str, op: &str) -> bool;

    /// Dispatch one time-series op. `args` is the canonical
    /// `timeseries/*` / `timeseries/query_args` payload (empty for the bare
    /// `TypeOp` form). An unsupported path MUST refuse explicitly, never
    /// return a success-shaped partial result.
    fn dispatch(
        &self,
        namespace: &str,
        container: &str,
        type_name: &str,
        op: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError>;
}

/// Shared handle to a wired time-series capability.
pub type SharedTimeseriesCapability = Arc<dyn TimeseriesCapability>;

/// The dialect-facing time-series operation surface (`021` T175/T176/T180).
///
/// The sync [`TimeseriesCapability`] answers the catalog-registered **read** ops
/// (`range`, `last`, `aggregate_window`, the lowered `eval`) from a handler that
/// already has a [`crate::PlannerEngine`]. A dialect statement also has to write
/// (`INSERT`), delete through the shared tombstone path, and run the admin ops —
/// all of which are `async` on the engine because fsync/flush/merge/snapshot run
/// on the bounded blocking pool. This trait is that seam.
///
/// It is a supertrait of [`TimeseriesCapability`], so **one** handle answers both
/// the reads and the writes: every dialect adapter holds a
/// [`SharedTimeseriesOps`] and the node injects the very same `Arc` into every
/// protocol session, which is what makes cross-protocol identity structural
/// (`FR-116`).
///
/// Every method has a default that refuses by name, so a capability that does
/// not implement writes (a read-only engine in a test) still compiles and still
/// answers an explicit refusal rather than a success-shaped empty result.
#[async_trait::async_trait]
pub trait TimeseriesOps: TimeseriesCapability {
    /// `append` one or more series with the canonical `timeseries/append_args`
    /// payload. The write-bounds gate, the reserved-label gate, dedup and the
    /// out-of-order policy all run inside the engine's single append choke point.
    async fn append(
        &self,
        _namespace: &str,
        _container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        Err(ExecError::NotSupported("timeseries_op:append".into()))
    }

    /// `downsample` — materialize one rollup window.
    async fn downsample(
        &self,
        _namespace: &str,
        _container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        Err(ExecError::NotSupported("timeseries_op:downsample".into()))
    }

    /// `retention_apply` — drop whole partitions and/or expire per-series TTL.
    async fn retention_apply(
        &self,
        _namespace: &str,
        _container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        Err(ExecError::NotSupported(
            "timeseries_op:retention_apply".into(),
        ))
    }

    /// `delete_series` — the shared tombstone path every dialect `DELETE` lowers
    /// to (`021` T161/T168). One tombstone per resolved series, identical to the
    /// admin endpoint's records.
    async fn delete_series(
        &self,
        _namespace: &str,
        _container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        Err(ExecError::NotSupported(
            "timeseries_op:delete_series".into(),
        ))
    }

    /// `clean_tombstones` — reclaim every hidden row.
    async fn clean_tombstones(
        &self,
        _namespace: &str,
        _container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        Err(ExecError::NotSupported(
            "timeseries_op:clean_tombstones".into(),
        ))
    }

    /// `snapshot` — capture a consistent container artifact (never a Prometheus
    /// TSDB directory and never a shippable remote block).
    async fn snapshot(
        &self,
        _namespace: &str,
        _container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        Err(ExecError::NotSupported("timeseries_op:snapshot".into()))
    }
}

/// Shared handle to the dialect-facing time-series operation surface.
pub type SharedTimeseriesOps = Arc<dyn TimeseriesOps>;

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

    /// T069: the time-series seam is the same shape as the vector one — the
    /// capability answers its registered read ops for both time-series type
    /// names, refuses the others, and receives the typed-IR `args` verbatim.
    struct TsRecorder;

    impl TimeseriesCapability for TsRecorder {
        fn supports(&self, type_name: &str, op: &str) -> bool {
            matches!(type_name, "timeseries" | "timeseries_segment")
                && ["range", "last", "aggregate_window", "eval"]
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(op))
        }

        fn dispatch(
            &self,
            _namespace: &str,
            container: &str,
            type_name: &str,
            op: &str,
            args: &str,
        ) -> Result<QueryResult, ExecError> {
            Ok(QueryResult {
                tag: format!("{type_name}:{op}:{container}:{args}"),
                ..Default::default()
            })
        }
    }

    #[test]
    fn t069_timeseries_capability_reports_support_and_dispatches() {
        let cap: SharedTimeseriesCapability = Arc::new(TsRecorder);
        assert!(cap.supports("timeseries", "RANGE"));
        assert!(cap.supports("timeseries_segment", "eval"));
        assert!(!cap.supports("timeseries", "append"));
        assert!(!cap.supports("vector_collection", "range"));
        let out = cap
            .dispatch("ns", "metrics", "timeseries", "eval", "{\"plan\":\"last\"}")
            .unwrap();
        assert_eq!(out.tag, "timeseries:eval:metrics:{\"plan\":\"last\"}");
    }
}
