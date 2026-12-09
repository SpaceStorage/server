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

use crate::admission::AdmissionController;
use crate::cancel::CancelToken;
use crate::catalog_exec::QueryResult;
use crate::columnar_ir::{ColumnarPrune, ColumnarTableInfo, OutputFormat};
use crate::error::ExecError;
use crate::options::QueryOptions;
use crate::relational::RelationalPlan;
use spacestorage_types::ValueDomain;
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

// ---------------------------------------------------------------------------
// Columnar capability (`025`; `contracts/ir-lowering.md` §1.6)
// ---------------------------------------------------------------------------

/// Descriptor lookup for the columnar front end. `crates/query` holds this
/// trait, not `crates/columnar`; the execution crate implements it.
pub trait ColumnarCatalog: Send + Sync {
    fn table_info(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<ColumnarTableInfo, ExecError>;

    fn list_tables(&self, namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError>;

    /// Resolve an INSERT target without exposing a live catalog lock.
    fn resolve_insert_target(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<ColumnarTableInfo, ExecError> {
        self.table_info(namespace, database, table)
    }

    /// Resolve a cluster name through the node's live topology source
    /// (`FR-CH-101/134`). The default refuses by name, so a node that was never
    /// wired to a control plane cannot silently accept a cluster.
    fn cluster_topology(
        &self,
        cluster: &str,
    ) -> Result<crate::distributed::ClusterTopology, ExecError> {
        Err(crate::distributed::unknown_cluster(cluster))
    }

    /// `025` W4 `FR-CH-104/154`: validate a `ReplicatedMergeTree(path, replica)`
    /// declaration against the live control-plane groups and membership. The
    /// default refuses by name.
    fn replication_plan(
        &self,
        _path: &str,
        _replica: &str,
        _database: &str,
        _table: &str,
    ) -> Result<crate::distributed::ReplicationTarget, ExecError> {
        Err(crate::distributed::replication_refusal(
            "replication_unavailable",
            "this node has no control-plane replication registry",
        ))
    }
}

/// Which statement shapes a columnar engine can answer.
pub trait ColumnarCapability: ColumnarCatalog {
    fn supports(&self, op: ColumnarOp) -> bool;
}

/// The async execution seam. Every write is durable before it returns; the
/// engine never blocks a Tokio worker (see the constitution).
#[async_trait::async_trait]
pub trait ColumnarOps: ColumnarCapability {
    async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError>;

    /// The one node-wide budget the merge scheduler and every statement share.
    fn admission(&self) -> &AdmissionController;

    /// Cancel one live statement by the `query_id` its own `system.processes`
    /// row advertises (`025` W6 `FR-CH-230`). Returns `false` when no live
    /// statement has that id, so a caller reports a named miss.
    ///
    /// Cancellation only flips that statement's [`CancelToken`]; the caller is
    /// responsible for deciding *whether* the request may address the id (the
    /// console resolves the live row inside the caller's own tenant and login
    /// through `system.processes` before asking). The default implementation
    /// has no live registry and refuses by returning `false`.
    fn cancel_process(&self, _query_id: &str) -> bool {
        false
    }
}

/// Shared handle to a wired columnar engine.
pub type SharedColumnarOps = Arc<dyn ColumnarOps>;

/// One statement handed to [`ColumnarOps::execute`]. Borrowed: the engine plans
/// once and passes the result through, not a clone per stage.
pub struct ColumnarExec<'a> {
    pub namespace: &'a str,
    pub session: &'a str,
    pub protocol: &'a str,
    pub plan: &'a RelationalPlan,
    pub prune: Option<&'a ColumnarPrune>,
    pub options: &'a QueryOptions,
    pub cancel: &'a CancelToken,
    pub protocol_format: Option<OutputFormat>,
}

/// Statement shape a columnar engine may support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColumnarOp {
    Scan,
    Insert,
    Ddl,
    System,
}

/// Read-path counters proving pruning actually happened (part-format §12.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ColumnarReadCounters {
    pub parts_read: u64,
    pub granules_read: u64,
    pub rows_read: u64,
    pub bytes_read: u64,
}

/// Typed hand-off to the handler's format encoders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnarResult {
    pub schema: Vec<ColumnMeta>,
    /// At most one batch per granule in W1.
    pub batches: Vec<ColumnBatch>,
    pub tag: String,
    pub rows: u64,
    /// What the scan actually read, not what the plan hoped.
    pub counters: ColumnarReadCounters,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub domain: ValueDomain,
    pub nullable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnBatch {
    pub rows: u32,
    pub columns: Vec<EncodedColumn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedColumn {
    pub ordinal: u16,
    pub domain: ValueDomain,
    pub plain: Vec<u8>,
    pub nulls: Option<Vec<u8>>,
}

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


    // -- `025` columnar seam ------------------------------------------------

    use crate::admission::{AdmissionController, AdmissionLimits};
    use crate::cancel::CancelToken;
    use crate::columnar_ir::{ColumnDef, ColumnarTableInfo, PartitionSpec, ReadConsistency};
    use crate::engine::PlannerEngine;
    use crate::options::QueryOptions;
    use crate::relational::{
        RelationalNode, RelationalPlan, ScanNode, TableTarget, ValuesNode,
    };
    use crate::request::LogicalRequest;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::RwLock;
    use uuid::Uuid;

    fn scan_plan() -> RelationalPlan {
        RelationalPlan {
            ir_version: crate::relational::IR_VERSION,
            namespace: "ns".into(),
            database: None,
            table: "t".into(),
            root: RelationalNode::Scan(ScanNode {
                source: crate::columnar_ir::TableSource::User {
                    database: "default".into(),
                    table: "t".into(),
                },
                projection: Vec::new(),
                alias: None,
                final_state: false,
                predicates: Vec::new(),
                sample: None,
            }),
            read_consistency: ReadConsistency::Local,
            settings: Default::default(),
        }
    }

    fn insert_plan() -> RelationalPlan {
        RelationalPlan {
            root: RelationalNode::Insert(crate::relational::InsertNode {
                target: TableTarget {
                    database: "default".into(),
                    table: "t".into(),
                },
                columns: Vec::new(),
                input: Box::new(RelationalNode::Values(ValuesNode {
                    rows: Vec::new(),
                    width: 0,
                })),
            }),
            ..scan_plan()
        }
    }

    fn empty_catalog() -> crate::catalog_exec::SharedCatalog {
        std::sync::Arc::new(RwLock::new(spacestorage_types::ContainerCatalog::new()))
    }

    struct FakeOps {
        admission: AdmissionController,
        calls: AtomicUsize,
    }

    impl FakeOps {
        fn new(admission: AdmissionController) -> Self {
            Self {
                admission,
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl ColumnarCatalog for FakeOps {
        fn table_info(
            &self,
            _namespace: &str,
            _database: Option<&str>,
            table: &str,
        ) -> Result<ColumnarTableInfo, ExecError> {
            Ok(ColumnarTableInfo {
                table_id: Uuid::nil(),
                namespace: "ns".into(),
                database: "default".into(),
                name: table.into(),
                engine: "MergeTree".into(),
                columns: vec![ColumnDef {
                    name: "a".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                }],
                order_by: vec!["a".into()],
                primary_key: Vec::new(),
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 8192,
                settings: Default::default(),
                create_query: String::new(),
                sample_by: None,
                source: crate::columnar_ir::TableSource::User {
                    database: "default".into(),
                    table: table.into(),
                },
            })
        }

        fn list_tables(&self, _namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError> {
            Ok(Vec::new())
        }
    }

    impl ColumnarCapability for FakeOps {
        fn supports(&self, op: ColumnarOp) -> bool {
            matches!(op, ColumnarOp::Scan | ColumnarOp::Insert)
        }
    }

    #[async_trait::async_trait]
    impl ColumnarOps for FakeOps {
        async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = ctx;
            Ok(ColumnarResult {
                tag: "SELECT 0".into(),
                ..Default::default()
            })
        }

        fn admission(&self) -> &AdmissionController {
            &self.admission
        }
    }

    #[tokio::test]
    async fn capability_absent_is_not_supported_by_type() {
        let engine = PlannerEngine::new(empty_catalog());
        let error = engine
            .execute_relational(
                "ns",
                "s",
                "http",
                scan_plan(),
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        match error {
            ExecError::NotSupportedByType { ty, op } => {
                assert_eq!(ty, "columnar_table");
                assert_eq!(op, "scan");
            }
            other => panic!("expected NotSupportedByType, got {other:?}"),
        }
    }

    /// T022: one statement, one plan, one record, one capability call.
    #[tokio::test]
    async fn prepare_runs_once_per_relational_statement() {
        let admission = AdmissionController::new(AdmissionLimits::default());
        let ops = Arc::new(FakeOps::new(admission.clone()));
        let engine = PlannerEngine::new(empty_catalog())
            .with_shared_admission(admission)
            .with_columnar_capability(ops.clone());
        let out = engine
            .execute_relational(
                "ns",
                "s",
                "http",
                scan_plan(),
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.tag, "SELECT 0");
        assert_eq!(
            ops.calls.load(Ordering::SeqCst),
            1,
            "the capability must be dispatched exactly once"
        );
        let records = engine.records_snapshot();
        assert_eq!(records.len(), 1, "one record per statement");
        assert!(records[0].plan_id.is_some(), "prepare planned the request");
    }

    /// T022: the planner and the columnar engine share one admission
    /// controller, so a slot held elsewhere refuses the relational statement.
    #[tokio::test]
    async fn relational_path_shares_the_admission_controller() {
        let limits = AdmissionLimits {
            max_concurrent_per_node: 1,
            max_concurrent_per_namespace: 1,
            ..AdmissionLimits::default()
        };
        let admission = AdmissionController::new(limits);
        let held = admission.try_acquire("ns", 64 * 1024).unwrap();
        let ops = Arc::new(FakeOps::new(admission.clone()));
        let engine = PlannerEngine::new(empty_catalog())
            .with_shared_admission(admission)
            .with_columnar_capability(ops.clone());
        let error = engine
            .execute_relational(
                "ns",
                "s",
                "http",
                scan_plan(),
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ExecError::Admission { .. }), "{error}");
        assert_eq!(ops.calls.load(Ordering::SeqCst), 0);
        drop(held);
    }

    /// The capability names the statement shape it supports; an `Insert` plan is
    /// not silently treated as a scan.
    #[tokio::test]
    async fn columnar_op_follows_the_root_node() {
        let admission = AdmissionController::new(AdmissionLimits::default());
        let ops = Arc::new(FakeOps::new(admission.clone()));
        let engine = PlannerEngine::new(empty_catalog())
            .with_shared_admission(admission)
            .with_columnar_capability(ops);
        // A DDL plan is not in `FakeOps::supports`, so it refuses by type/op.
        let ddl = RelationalPlan {
            root: RelationalNode::Ddl(crate::relational::DdlNode {
                on_cluster: None,
                op: crate::relational::DdlOp::Drop {
                    database: None,
                    table: "t".into(),
                    if_exists: false,
                },
            }),
            ..scan_plan()
        };
        let error = engine
            .execute_relational(
                "ns",
                "s",
                "http",
                ddl,
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        match error {
            ExecError::NotSupportedByType { ty, op } => {
                assert_eq!(ty, "columnar_table");
                assert_eq!(op, "ddl");
            }
            other => panic!("expected NotSupportedByType, got {other:?}"),
        }
        // The insert plan is supported and reaches the capability.
        engine
            .execute_relational(
                "ns",
                "s",
                "http",
                insert_plan(),
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap();
    }

    /// `LogicalRequest::Relational` on the sync path is a wiring bug, never a
    /// second execution path.
    #[tokio::test]
    async fn relational_request_is_refused_by_the_sync_path() {
        use crate::engine::QueryEngine;
        let engine = PlannerEngine::new(empty_catalog());
        let error = engine
            .execute(
                "ns",
                "s",
                "http",
                LogicalRequest::Relational(Box::new(scan_plan())),
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("relational:execute_async"),
            "{error}"
        );
    }
}
