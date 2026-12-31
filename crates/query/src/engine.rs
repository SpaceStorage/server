//! PlannerEngine — default production QueryEngine (005).

use crate::admission::{AdmissionController, AdmissionLimits};
use crate::cancel::{CancelToken, check_deadline};
use crate::capability::{
    ColumnarOp, SharedColumnarOps, SharedTimeseriesCapability, SharedVectorCapability,
};
use crate::catalog_exec::{
    QueryResult, SharedCatalog, copy_in, copy_out, ensure_container, ensure_container_local,
    execute_adhoc_sql, execute_adhoc_sql_async, key_delete, key_delete_async, key_get,
    key_get_async, key_scan, object_delete, object_delete_async, object_get, object_get_async,
    object_put, object_put_async, object_scan, parse_set_transaction_isolation,
};
use crate::error::ExecError;
use crate::options::{IsolationLevel, QueryOptions};
use crate::planner::{self, explain_text};
use crate::record::{ExecutionRecord, ExecutionStage};
use crate::request::LogicalRequest;
use crate::schedule;
use crate::subscribe::{JobRegistry, SharedJobRegistry};
use crate::txn::{SharedTxnRegistry, TxnRegistry, commit_distributed};
use parking_lot::Mutex;
use spacestorage_commit::CommitService;
use spacestorage_compat::{ClassifyOutcome, DialectProfile};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use uuid::Uuid;

/// Process-wide txn/job registries so handlers constructing a fresh
/// `PlannerEngine` per statement still share session txn state.
fn shared_txns() -> SharedTxnRegistry {
    static TXNS: OnceLock<SharedTxnRegistry> = OnceLock::new();
    Arc::clone(TXNS.get_or_init(|| Arc::new(TxnRegistry::new())))
}

fn shared_jobs() -> SharedJobRegistry {
    static JOBS: OnceLock<SharedJobRegistry> = OnceLock::new();
    Arc::clone(JOBS.get_or_init(|| Arc::new(JobRegistry::new())))
}

/// Shared query engine trait — handlers call only this + LogicalRequest.
#[async_trait::async_trait]
pub trait QueryEngine: Send + Sync {
    async fn execute(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        request: LogicalRequest,
        options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<QueryResult, ExecError>;

    fn explain(&self, request: LogicalRequest, options: QueryOptions) -> Result<String, ExecError> {
        let (lp, pp) = planner::plan(request, options)?;
        Ok(explain_text(&lp, &pp))
    }

    fn cancel(&self, exec_id: Uuid) -> bool {
        let _ = exec_id;
        false
    }

    fn subscribe_wait(&self, exec_id: Uuid) -> Result<crate::subscribe::Subscription, ExecError> {
        Err(ExecError::NotSupported(format!("subscribe_wait:{exec_id}")))
    }
}

pub struct PlannerEngine {
    catalog: SharedCatalog,
    admission: AdmissionController,
    txns: SharedTxnRegistry,
    jobs: SharedJobRegistry,
    records: Arc<Mutex<VecDeque<ExecutionRecord>>>,
    coordinator: String,
    data_dir: Option<PathBuf>,
    #[cfg(feature = "query-distributed")]
    shuffle: crate::engines::shuffle::ShuffleTransport,
    /// When false, BEGIN/COPY/distributed engines refuse (first-binary / HC dialect).
    distributed: bool,
    tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    /// Optional wired vector capability (020 T021). `None` on the baseline engine,
    /// so a registered vector op with no capability wired still refuses explicitly.
    vector: Option<SharedVectorCapability>,
    /// Optional wired time-series capability (`021` T086). `None` on the
    /// baseline engine, so a registered time-series op with no capability wired
    /// still refuses explicitly.
    timeseries: Option<SharedTimeseriesCapability>,
    /// Optional wired columnar engine (`025`). `None` keeps the baseline
    /// behavior and makes a relational request an honest
    /// [`ExecError::NotSupportedByType`].
    columnar: Option<SharedColumnarOps>,
    /// Optional `030` commit service. When wired, container creation is
    /// committed through `create_container` and the synchronous create path is
    /// refused on this engine.
    commit: Option<Arc<dyn CommitService>>,
}

/// State a statement accumulates between [`PlannerEngine::prepare`] and
/// [`PlannerEngine::finish`]: the record, the one physical plan, the admission
/// token and spill guard (both RAII) and any quota hold to release on failure.
struct Prepared {
    rec: ExecutionRecord,
    plan: planner::PhysicalPlan,
    _token: crate::admission::AdmissionToken,
    _spill_dir: Option<crate::spill::SpillDir>,
    quota_hold: Option<(Uuid, Vec<(spacestorage_tenancy::QuotaSpec, u64)>)>,
    started: Instant,
    partial_ok: bool,
}

impl PlannerEngine {
    pub fn new(catalog: SharedCatalog) -> Self {
        Self::with_limits(catalog, AdmissionLimits::default(), false)
    }

    pub fn with_distributed(catalog: SharedCatalog, distributed: bool) -> Self {
        let mut limits = AdmissionLimits::default();
        // Complete-product (distributed) spills sort/hash/agg past query memory (FR-010).
        if distributed {
            limits.spill = true;
        }
        Self::with_limits(catalog, limits, distributed)
    }

    pub fn with_limits(catalog: SharedCatalog, limits: AdmissionLimits, distributed: bool) -> Self {
        Self {
            catalog,
            admission: AdmissionController::new(limits),
            txns: shared_txns(),
            jobs: shared_jobs(),
            // Per-engine buffer: short-lived PlannerEngines (e.g. S3 point-gets during
            // ListMultipartUploads) must not retain records in a process-wide deque.
            records: Arc::new(Mutex::new(VecDeque::new())),
            coordinator: "local".into(),
            data_dir: None,
            #[cfg(feature = "query-distributed")]
            shuffle: crate::engines::shuffle::ShuffleTransport::new(),
            distributed,
            tenancy: None,
            vector: None,
            timeseries: None,
            columnar: None,
            commit: None,
        }
    }

    /// Wire the `030` commit service used by async create-or-describe.
    pub fn with_commit(mut self, commit: Arc<dyn CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    /// Wire the vector capability (020 T021). Without it, a registered vector op
    /// is refused as [`ExecError::NotSupportedByType`].
    pub fn with_vector_capability(mut self, vector: SharedVectorCapability) -> Self {
        self.vector = Some(vector);
        self
    }

    /// Wire the time-series capability (`021` T086). Without it, a registered
    /// time-series op is refused as [`ExecError::NotSupportedByType`].
    pub fn with_timeseries_capability(mut self, timeseries: SharedTimeseriesCapability) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    pub fn set_data_dir(&mut self, dir: PathBuf) {
        self.data_dir = Some(dir);
    }

    pub fn jobs(&self) -> SharedJobRegistry {
        Arc::clone(&self.jobs)
    }

    pub fn txns(&self) -> SharedTxnRegistry {
        Arc::clone(&self.txns)
    }

    pub fn records_snapshot(&self) -> Vec<ExecutionRecord> {
        self.records.lock().iter().cloned().collect()
    }

    fn push_record(&self, rec: ExecutionRecord) {
        let mut q = self.records.lock();
        if q.len() >= 10_000 {
            q.pop_front();
        }
        q.push_back(rec);
    }

    fn require_distributed(&self, feature: &str) -> Result<(), ExecError> {
        if self.distributed {
            Ok(())
        } else {
            Err(ExecError::NotSupported(format!(
                "{feature} requires query-distributed / complete-product"
            )))
        }
    }

    /// `030` T058: when a commit service is wired, the synchronous executor may
    /// not acknowledge a persistent/hybrid row write. It refuses by the contract
    /// name before any catalog write or durable hook runs. Memory writes and
    /// local DDL/CREATE/DROP keep working for the first-binary/quickstart path.
    fn refuse_sync_persistent_write(
        &self,
        namespace: &str,
        session: &str,
        request: &LogicalRequest,
    ) -> Result<(), ExecError> {
        if self.commit.is_none() {
            return Ok(());
        }
        let refuse = || Err(ExecError::NotSupported("commit_requires_async".into()));
        match request {
            LogicalRequest::AdHocSql { sql } => {
                // A write buffered inside an open transaction is executed at
                // COMMIT; the COMMIT arm refuses it there.
                if self
                    .txns
                    .get(session)
                    .is_some_and(|txn| txn.state == crate::txn::TxnState::Open)
                    && is_dml_verb(sql)
                {
                    return Ok(());
                }
                if self.sql_targets_persistent(namespace, sql, None) {
                    return refuse();
                }
                Ok(())
            }
            LogicalRequest::Ddl { sql, container } => {
                if self.sql_targets_persistent(namespace, sql, container.as_deref()) {
                    return refuse();
                }
                Ok(())
            }
            LogicalRequest::Mutate { container, op, sql } => {
                if op.eq_ignore_ascii_case("delete") && !sql.to_ascii_uppercase().contains("FROM") {
                    if self.container_is_persistent(namespace, container) {
                        return refuse();
                    }
                    return Ok(());
                }
                if self.sql_targets_persistent(namespace, sql, Some(container)) {
                    return refuse();
                }
                Ok(())
            }
            LogicalRequest::Object { container, .. }
            | LogicalRequest::KeyDelete { container, .. } => {
                if self.container_is_persistent(namespace, container) {
                    return refuse();
                }
                Ok(())
            }
            LogicalRequest::CopyIn {
                container, rows, ..
            } => {
                if !rows.is_empty() && self.container_is_persistent(namespace, container) {
                    return refuse();
                }
                Ok(())
            }
            LogicalRequest::TxnCommit => {
                if let Some(txn) = self.txns.get(session) {
                    for write in &txn.buffered {
                        if self.sql_targets_persistent(&write.namespace, &write.sql, None) {
                            return refuse();
                        }
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn container_is_persistent(&self, namespace: &str, container: &str) -> bool {
        let cat = self.catalog.read().expect("catalog");
        cat.describe(namespace, container)
            .map(|c| {
                matches!(
                    c.mode,
                    spacestorage_types::StorageModeChoice::Persistent
                        | spacestorage_types::StorageModeChoice::Hybrid
                )
            })
            .unwrap_or(false)
    }

    fn sql_targets_persistent(&self, namespace: &str, sql: &str, fallback: Option<&str>) -> bool {
        if !is_dml_verb(sql) {
            return false;
        }
        let upper = sql.to_ascii_uppercase();
        let table = extract_table_from_dml(&upper, sql).or_else(|| fallback.map(str::to_string));
        match table {
            Some(table) => self.container_is_persistent(namespace, &table),
            None => false,
        }
    }

    /// Refuse SNAPSHOT when a touched type is not snapshot-capable; freeze rows for capable types.
    fn ensure_snapshot_for_sql(
        &self,
        namespace: &str,
        session: &str,
        sql: &str,
    ) -> Result<(), ExecError> {
        let upper = sql.to_ascii_uppercase();
        let table = extract_table_from_dml(&upper, sql);
        let Some(table) = table else {
            return Ok(());
        };
        self.txns.with_mut(session, |txn| {
            if txn.snapshot_checked.iter().any(|t| t == &table) {
                return Ok(());
            }
            let cat = self.catalog.read().expect("catalog");
            let container = match cat.describe(namespace, &table) {
                Ok(c) => c,
                Err(_) => {
                    // Table may be created later in the txn; defer capability check.
                    return Ok(());
                }
            };
            let model = container.model;
            let type_name = model.display_name().to_string();
            let capable = model.snapshot_capable();
            spacestorage_compat::check_snapshot_capable(&type_name, capable).map_err(
                |e| match e {
                    spacestorage_compat::CompatError::SnapshotUnsupported { type_name } => {
                        ExecError::SnapshotUnsupported(type_name)
                    }
                    other => ExecError::Isolation(other.to_string()),
                },
            )?;
            // Freeze current rows for subsequent SELECTs in this SNAPSHOT txn.
            if let Ok(id) = cat.describe(namespace, &table).map(|c| c.id) {
                if let Ok(keys) = cat.keys(id) {
                    let mut snap = std::collections::HashMap::new();
                    for k in keys {
                        if let Ok(Some(v)) = cat.get(id, &k) {
                            snap.insert(k, v.to_vec());
                        }
                    }
                    txn.read_snapshots.insert(table.clone(), snap);
                }
            }
            txn.snapshot_checked.push(table);
            Ok(())
        })
    }

    fn snapshot_select(
        &self,
        namespace: &str,
        session: &str,
        sql: &str,
    ) -> Option<Result<QueryResult, ExecError>> {
        let upper = sql.trim_start().to_ascii_uppercase();
        if !upper.starts_with("SELECT") {
            return None;
        }
        let txn = self.txns.get(session)?;
        if txn.isolation != IsolationLevel::Snapshot || txn.state != crate::txn::TxnState::Open {
            return None;
        }
        let table = extract_table_from_dml(&upper, sql)?;
        let snap = txn.read_snapshots.get(&table)?;
        // Materialize frozen rows as SELECT result (key, value columns).
        let mut rows = Vec::new();
        for (k, v) in snap {
            let text = String::from_utf8_lossy(v).into_owned();
            rows.push(vec![Some(k.clone()), Some(text)]);
        }
        let _ = namespace;
        Some(Ok(QueryResult {
            tag: format!("SELECT {}", rows.len()),
            columns: vec!["id".into(), "v".into()],
            rows,
            ..Default::default()
        }))
    }

    /// Synchronous execute path (handlers + unit tests).
    pub fn execute_blocking(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        request: LogicalRequest,
        options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<QueryResult, ExecError> {
        // A relational request is async-only: its durability contract needs the
        // columnar engine, never the sync planner path.
        if matches!(request, LogicalRequest::Relational(_)) {
            return Err(ExecError::NotSupported("relational:execute_async".into()));
        }

        let start = Instant::now();
        let deadline = *options.timeout.value();

        if let LogicalRequest::Explain { inner } = &request {
            let mut rec = ExecutionRecord::new(namespace, &self.coordinator);
            rec.isolation_applied = Some(*options.isolation.value());
            rec.concurrency_applied = *options.concurrency.value();
            rec.set_stage(ExecutionStage::Bound);
            let (lp, pp) = planner::plan((**inner).clone(), options.clone())?;
            rec.plan_id = Some(lp.id);
            rec.set_stage(ExecutionStage::Planned);
            rec.set_stage(ExecutionStage::Done);
            rec.elapsed = start.elapsed();
            let text = explain_text(&lp, &pp);
            self.push_record(rec);
            return Ok(QueryResult {
                tag: "EXPLAIN".into(),
                columns: vec!["QUERY PLAN".into()],
                rows: text.lines().map(|l| vec![Some(l.to_string())]).collect(),
                ..Default::default()
            });
        }

        let prepared = self.prepare(namespace, &request, &options, start, deadline, &cancel)?;

        if let Err(error) = self.refuse_sync_persistent_write(namespace, session, &request) {
            self.finish(prepared, Some(&error));
            return Err(error);
        }

        let result = self.dispatch(
            namespace,
            session,
            protocol,
            request,
            options.clone(),
            &cancel,
        );

        self.finish(prepared, result.as_ref().err());
        result
    }

    /// Plan → datatype/authz → quota → schedule → deadline, once per statement.
    ///
    /// Both the sync path and [`Self::execute_relational_typed`] call this, so a
    /// relational statement is planned exactly once and shares the admission
    /// controller with every other request.
    fn prepare(
        &self,
        namespace: &str,
        request: &LogicalRequest,
        options: &QueryOptions,
        start: Instant,
        deadline: std::time::Duration,
        cancel: &CancelToken,
    ) -> Result<Prepared, ExecError> {
        let mut rec = ExecutionRecord::new(namespace, &self.coordinator);
        rec.isolation_applied = Some(*options.isolation.value());
        rec.concurrency_applied = *options.concurrency.value();

        cancel.check()?;
        rec.set_stage(ExecutionStage::Bound);

        let (lp, pp) = planner::plan(request.clone(), options.clone())?;
        rec.plan_id = Some(lp.id);
        rec.set_stage(ExecutionStage::Planned);

        // `007`: quota admission is coordinator-local and happens before query
        // scheduling. It never contacts the cluster primary.
        let mut quota_hold: Option<(uuid::Uuid, Vec<(spacestorage_tenancy::QuotaSpec, u64)>)> =
            None;
        if let Some(tenancy) = &self.tenancy {
            let namespace_record = tenancy.registry.lock().get_by_name(namespace).cloned();
            if let Some(namespace_record) = namespace_record {
                let datatype = request_datatype(&self.catalog, namespace, request);
                if let Some(login) = options.principal.as_deref() {
                    if options.cluster_admin {
                        // Explicit authenticated cluster-admin grant: bypass
                        // per-role verbs/policies, never derived from the login.
                    } else {
                        let roles = tenancy.roles.lock();
                        if let Some(role) = roles.get(login) {
                            let (bytes, objects) = request_usage(request);
                            let verb = if bytes > 0 || objects > 0 {
                                spacestorage_authz::Verb::WRITE.bits()
                            } else {
                                spacestorage_authz::Verb::READ.bits()
                            };
                            spacestorage_tenancy::authorize_consuming_with_admin(
                                false,
                                login,
                                role,
                                &namespace_record,
                                datatype.as_deref().unwrap_or("*"),
                                verb,
                            )
                            .map_err(|error| ExecError::Msg(error.to_string()))?;
                        }
                    }
                }
                let (bytes, objects) = request_usage(request);
                let consuming: Vec<_> = namespace_record
                    .quotas
                    .iter()
                    .filter(|spec| spec.applies_to(datatype.as_deref()))
                    .filter_map(|spec| {
                        let amount = match spec.unit {
                            spacestorage_tenancy::QuotaUnit::Bytes if bytes > 0 => bytes,
                            spacestorage_tenancy::QuotaUnit::Objects if objects > 0 => objects,
                            spacestorage_tenancy::QuotaUnit::OpsPerSec if consumes_ops(request) => {
                                1
                            }
                            _ => return None,
                        };
                        Some((spec.clone(), amount))
                    })
                    .collect();
                spacestorage_tenancy::admit(&tenancy.usage, &namespace_record, &consuming)
                    .map_err(|error| ExecError::Msg(error.to_string()))?;
                if !consuming.is_empty() {
                    quota_hold = Some((namespace_record.id, consuming));
                }
            }
        }

        let mem = pp
            .tasks
            .iter()
            .map(|t| t.estimated_memory)
            .sum::<u64>()
            .max(1024);
        let sched = schedule::schedule(
            &self.admission,
            namespace,
            &pp,
            *options.concurrency.value(),
            mem,
            vec![],
        )?;
        let spill_dir = if sched.token.spilled {
            if let Some(dir) = &self.data_dir {
                Some(crate::spill::SpillDir::create(dir, rec.id)?)
            } else {
                // Spill admitted without a data_dir — still honour the spill path
                // by creating under a temp sibling of CWD when needed for tests.
                let tmp = std::env::temp_dir().join("spacestorage-spill");
                Some(crate::spill::SpillDir::create(&tmp, rec.id)?)
            }
        } else {
            None
        };
        if spill_dir.is_some() {
            rec.spill_bytes = mem;
        }
        rec.set_stage(ExecutionStage::Scheduled);

        if let Some(task) = pp.tasks.first() {
            rec.set_stage(ExecutionStage::Running { task: task.id });
        }

        check_deadline(start, deadline, cancel)?;

        Ok(Prepared {
            rec,
            plan: pp,
            _token: sched.token,
            _spill_dir: spill_dir,
            quota_hold,
            started: start,
            partial_ok: *options.partial_ok.value(),
        })
    }

    /// Record the outcome and release a quota hold on failure.
    fn finish(&self, mut prepared: Prepared, error: Option<&ExecError>) {
        prepared.rec.set_stage(ExecutionStage::Finalizing);
        match error {
            None => {
                prepared.rec.partial = prepared.partial_ok;
                prepared.rec.set_stage(ExecutionStage::Done);
            }
            Some(ExecError::Cancelled) => prepared.rec.set_stage(ExecutionStage::Cancelled),
            Some(ExecError::Timeout) => {
                prepared.rec.set_stage(ExecutionStage::Failed);
                prepared.rec.error = Some("timeout".into());
            }
            Some(error) => {
                prepared.rec.set_stage(ExecutionStage::Failed);
                prepared.rec.error = Some(error.to_string());
            }
        }
        prepared.rec.elapsed = prepared.started.elapsed();
        if let Some(dir) = &self.data_dir {
            let _ = crate::spill::SpillDir::create(dir, prepared.rec.id);
        }
        self.push_record(prepared.rec);
        if let (Some(tenancy), Some((ns_id, specs))) = (&self.tenancy, prepared.quota_hold) {
            if error.is_some() {
                spacestorage_tenancy::admit::release(&tenancy.usage, ns_id, &specs);
            }
        }
    }

    /// The wired columnar engine, when the `clickhouse` feature is on.
    pub fn columnar(&self) -> Option<SharedColumnarOps> {
        self.columnar.clone()
    }

    /// Wire the shared columnar engine (`025`). Without it, a relational request
    /// is refused as [`ExecError::NotSupportedByType`].
    pub fn with_columnar_capability(mut self, columnar: SharedColumnarOps) -> Self {
        self.columnar = Some(columnar);
        self
    }

    /// Share one admission controller between the planner engine, the columnar
    /// engine and the merge scheduler on this node.
    pub fn with_shared_admission(mut self, admission: AdmissionController) -> Self {
        self.admission = admission;
        self
    }

    /// Execute a relational plan on the async path, returning the legacy row
    /// shape. The typed [`Self::execute_relational_typed`] is what format paths
    /// consume; this wrapper exists for handlers that still speak `QueryResult`.
    pub async fn execute_relational(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        plan: crate::relational::RelationalPlan,
        options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<QueryResult, ExecError> {
        let typed = self
            .execute_relational_typed(namespace, session, protocol, plan, options, cancel, None)
            .await?;
        Ok(QueryResult {
            tag: typed.tag,
            columns: typed.schema.into_iter().map(|meta| meta.name).collect(),
            rows: Vec::new(),
            blob: None,
            ..Default::default()
        })
    }

    /// Execute a lowered `document_store` plan and return BSON documents
    /// (`026` T048a). Same `prepare`/`finish` sequence as every other request,
    /// so admission, quota, deadline, and the execution record are shared; the
    /// node tree is evaluated by `document_scan`, never by `ColumnarOps`.
    pub fn execute_document_plan(
        &self,
        namespace: &str,
        _session: &str,
        _protocol: &str,
        plan: crate::relational::RelationalPlan,
        options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<Vec<bson::Document>, ExecError> {
        let start = Instant::now();
        let deadline = *options.timeout.value();
        let request = LogicalRequest::Relational(Box::new(plan.clone()));
        let prepared = self.prepare(namespace, &request, &options, start, deadline, &cancel)?;
        let result =
            crate::document_scan::execute_document_rows(&plan, &self.catalog).and_then(|rows| {
                // The node-tree executor does not stop mid-node; the command
                // deadline is enforced once the plan has run, so an expired
                // deadline is a named timeout rather than a partial result
                // (FR-MDB-045).
                check_deadline(start, deadline, &cancel)?;
                Ok(rows)
            });
        self.finish(prepared, result.as_ref().err());
        result
    }

    /// Bounded first page of a `document_store` find (`031` T105). Returns
    /// `Ok(None)` when the plan shape is not a supported bounded find so the
    /// caller keeps the full executor path.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_document_find_page(
        &self,
        namespace: &str,
        _session: &str,
        _protocol: &str,
        plan: crate::relational::RelationalPlan,
        options: QueryOptions,
        cancel: CancelToken,
        batch_size: usize,
        result_cap: u64,
    ) -> Result<Option<crate::document_scan::FindFirstPage>, ExecError> {
        if !crate::document_scan::can_execute_find_page(&plan, batch_size) {
            return Ok(None);
        }
        let start = Instant::now();
        let deadline = *options.timeout.value();
        let request = LogicalRequest::Relational(Box::new(plan.clone()));
        let prepared = self.prepare(namespace, &request, &options, start, deadline, &cancel)?;
        let result =
            crate::document_scan::execute_find_first_page(&plan, &self.catalog, batch_size, result_cap)
                .and_then(|page| {
                    check_deadline(start, deadline, &cancel)?;
                    Ok(page)
                });
        match result {
            Ok(page) => {
                self.finish(prepared, None);
                Ok(Some(page))
            }
            Err(error) => {
                self.finish(prepared, Some(&error));
                Err(error)
            }
        }
    }

    /// Plan once, then hand the plan and its prune to the columnar engine. The
    /// same `prepare`/`finish` sequence serves the sync path, so quota, authz,
    /// scheduling and the deadline run exactly once.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_relational_typed(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        plan: crate::relational::RelationalPlan,
        options: QueryOptions,
        cancel: CancelToken,
        format: Option<crate::columnar_ir::OutputFormat>,
    ) -> Result<crate::capability::ColumnarResult, ExecError> {
        let op = match &plan.root {
            crate::relational::RelationalNode::Insert(_) => crate::capability::ColumnarOp::Insert,
            crate::relational::RelationalNode::Ddl(_) => crate::capability::ColumnarOp::Ddl,
            crate::relational::RelationalNode::Scan(_) => crate::capability::ColumnarOp::Scan,
            _ => crate::capability::ColumnarOp::System,
        };

        let start = Instant::now();
        let deadline = *options.timeout.value();
        let request = LogicalRequest::Relational(Box::new(plan.clone()));
        let prepared = self.prepare(namespace, &request, &options, start, deadline, &cancel)?;

        // `026`: a plan whose every source is a `document_store` container is
        // executed by the document executor, never by `ColumnarOps`
        // (plan.md Query, research R5).
        if crate::document_scan::plan_is_document_store(&plan, &self.catalog) {
            let result = crate::document_scan::execute_document_scan(
                namespace, session, protocol, &plan, &options, &cancel,
            );
            self.finish(prepared, result.as_ref().err());
            return result;
        }

        let Some(capability) = self.columnar.as_ref() else {
            let error = ExecError::NotSupportedByType {
                ty: "columnar_table".into(),
                op: columnar_op_name(op).into(),
            };
            self.finish(prepared, Some(&error));
            return Err(error);
        };
        if !capability.supports(op) {
            let error = ExecError::NotSupportedByType {
                ty: "columnar_table".into(),
                op: columnar_op_name(op).into(),
            };
            self.finish(prepared, Some(&error));
            return Err(error);
        }

        let ctx = crate::capability::ColumnarExec {
            namespace,
            session,
            protocol,
            plan: &plan,
            prune: prepared.plan.columnar.as_ref(),
            options: &options,
            cancel: &cancel,
            protocol_format: format,
        };
        let result = capability.execute(ctx).await;
        self.finish(prepared, result.as_ref().err());
        result
    }

    fn dispatch(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        request: LogicalRequest,
        options: QueryOptions,
        cancel: &CancelToken,
    ) -> Result<QueryResult, ExecError> {
        match request {
            LogicalRequest::AdHocSql { sql } => {
                cancel.check()?;
                if let Some(txn) = self.txns.get(session) {
                    if txn.state == crate::txn::TxnState::Open {
                        if txn.isolation == IsolationLevel::Snapshot {
                            self.ensure_snapshot_for_sql(namespace, session, &sql)?;
                        }
                        let verb = sql
                            .trim_start()
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_ascii_uppercase();
                        if matches!(verb.as_str(), "INSERT" | "UPDATE" | "DELETE") {
                            self.txns.with_mut(session, |t| {
                                t.buffered.push(crate::txn::BufferedWrite {
                                    namespace: namespace.into(),
                                    sql: sql.clone(),
                                });
                                Ok(())
                            })?;
                            return Ok(QueryResult {
                                tag: format!("{verb} 0"),
                                ..Default::default()
                            });
                        }
                    }
                }
                // SNAPSHOT reads: prefer frozen table copy when present.
                if let Some(snap) = self.snapshot_select(namespace, session, &sql) {
                    return snap;
                }
                execute_adhoc_sql(&self.catalog, namespace, &sql)
            }
            LogicalRequest::Relational(_) => {
                Err(ExecError::NotSupported("relational:execute_async".into()))
            }
            LogicalRequest::TxnBegin { isolation } => {
                self.require_distributed("BEGIN")?;
                self.txns.begin(session.into(), protocol, isolation)?;
                Ok(QueryResult {
                    tag: "BEGIN".into(),
                    ..Default::default()
                })
            }
            LogicalRequest::TxnSetIsolation { isolation } => {
                self.require_distributed("SET TRANSACTION")?;
                self.txns.with_mut(session, |txn| {
                    if txn.state != crate::txn::TxnState::Open {
                        return Err(ExecError::Msg("no_active_txn".into()));
                    }
                    txn.isolation = isolation;
                    Ok(())
                })?;
                Ok(QueryResult {
                    tag: "SET".into(),
                    ..Default::default()
                })
            }
            LogicalRequest::TxnCommit => {
                self.require_distributed("COMMIT")?;
                let mut txn = self
                    .txns
                    .take(session)
                    .ok_or_else(|| ExecError::Msg("no_active_txn".into()))?;
                txn.clear_portals();
                for w in txn.buffered.clone() {
                    execute_adhoc_sql(&self.catalog, &w.namespace, &w.sql)?;
                }
                commit_distributed(&mut txn, |_| true)?;
                Ok(QueryResult {
                    tag: "COMMIT".into(),
                    ..Default::default()
                })
            }
            LogicalRequest::TxnRollback => {
                self.require_distributed("ROLLBACK")?;
                let mut txn = self
                    .txns
                    .take(session)
                    .ok_or_else(|| ExecError::Msg("no_active_txn".into()))?;
                txn.clear_portals();
                txn.rollback()?;
                Ok(QueryResult {
                    tag: "ROLLBACK".into(),
                    ..Default::default()
                })
            }
            LogicalRequest::CopyIn {
                container,
                format,
                rows,
            } => {
                self.require_distributed("COPY")?;
                copy_in(&self.catalog, namespace, &container, format, &rows)
            }
            LogicalRequest::CopyOut {
                container, format, ..
            } => {
                self.require_distributed("COPY")?;
                copy_out(&self.catalog, namespace, &container, format)
            }
            LogicalRequest::Join {
                left,
                right,
                kind,
                left_key,
                right_key,
            } => {
                self.require_distributed("JOIN")?;
                #[cfg(feature = "query-distributed")]
                {
                    crate::engines::join::run(
                        &self.catalog,
                        namespace,
                        &left,
                        &right,
                        kind,
                        &left_key,
                        &right_key,
                    )
                }
                #[cfg(not(feature = "query-distributed"))]
                {
                    let _ = (left, right, kind, left_key, right_key);
                    Err(ExecError::NotSupported("join".into()))
                }
            }
            LogicalRequest::Aggregate {
                container,
                func,
                group_by,
                column,
                ..
            } => {
                self.require_distributed("AGGREGATE")?;
                #[cfg(feature = "query-distributed")]
                {
                    crate::engines::aggregate::run(
                        &self.catalog,
                        namespace,
                        &container,
                        func,
                        group_by.as_deref(),
                        column.as_deref(),
                    )
                }
                #[cfg(not(feature = "query-distributed"))]
                {
                    let _ = (container, func, group_by, column);
                    Err(ExecError::NotSupported("aggregate".into()))
                }
            }
            LogicalRequest::MapReduce {
                container,
                map_expr,
                reduce_expr,
            } => {
                self.require_distributed("MAPREDUCE")?;
                #[cfg(feature = "query-distributed")]
                {
                    crate::engines::mapreduce::run(
                        &self.catalog,
                        namespace,
                        &container,
                        &map_expr,
                        &reduce_expr,
                        &self.shuffle,
                    )
                }
                #[cfg(not(feature = "query-distributed"))]
                {
                    let _ = (container, map_expr, reduce_expr);
                    Err(ExecError::NotSupported("mapreduce".into()))
                }
            }
            LogicalRequest::SubscribeWait { exec_id } => {
                self.require_distributed("SUBSCRIBE")?;
                #[cfg(feature = "query-distributed")]
                {
                    let sub = crate::engines::subscribe::wait(&self.jobs, exec_id)?;
                    Ok(crate::engines::subscribe::result_from_job(&sub))
                }
                #[cfg(not(feature = "query-distributed"))]
                {
                    let _ = exec_id;
                    Err(ExecError::NotSupported("subscribe".into()))
                }
            }
            LogicalRequest::Cancel { exec_id } => {
                cancel.cancel();
                let _ = self.jobs.cancel(exec_id);
                Ok(QueryResult {
                    tag: "CANCEL".into(),
                    ..Default::default()
                })
            }
            LogicalRequest::Ddl { sql, .. } => execute_adhoc_sql(&self.catalog, namespace, &sql),
            LogicalRequest::Mutate { container, op, sql } => {
                if op.eq_ignore_ascii_case("delete") && !sql.to_ascii_uppercase().contains("FROM") {
                    // Protocol IR: key in `sql` field (Cassandra/ES/S3/WebDAV/Redis).
                    object_delete(&self.catalog, namespace, &container, &sql)
                } else {
                    execute_adhoc_sql(&self.catalog, namespace, &sql)
                }
            }
            LogicalRequest::TypeOp { container, op } => {
                let o = op.to_ascii_lowercase();
                if o.starts_with("ensure") {
                    if self.commit.is_some() {
                        return Err(ExecError::NotSupported("commit_requires_async".into()));
                    }
                    let model = o.strip_prefix("ensure_").unwrap_or("table");
                    ensure_container_local(&self.catalog, namespace, &container, model)
                } else if o == "drop" {
                    execute_adhoc_sql(
                        &self.catalog,
                        namespace,
                        &format!("DROP TABLE IF EXISTS {container}"),
                    )
                } else {
                    self.dispatch_catalog_type_op(namespace, &container, &op)
                }
            }
            LogicalRequest::Object {
                container,
                key,
                bytes,
            } => object_put(&self.catalog, namespace, &container, &key, bytes),
            LogicalRequest::KeyGet { container, key } => {
                key_get(&self.catalog, namespace, &container, &key)
            }
            LogicalRequest::KeyDelete { container, key } => {
                key_delete(&self.catalog, namespace, &container, &key)
            }
            LogicalRequest::KeyScan {
                container,
                cursor,
                count,
                pattern,
            } => key_scan(
                &self.catalog,
                namespace,
                &container,
                cursor,
                count,
                pattern.as_deref(),
            ),
            LogicalRequest::Scan { container, filter } => {
                // Relational SQL scan when filter looks like a column predicate; else KV scan.
                if filter
                    .as_ref()
                    .map(|f| f.contains('=') || f.to_ascii_uppercase().starts_with("WHERE"))
                    .unwrap_or(false)
                    || protocol == "postgresql"
                {
                    let sql = match &filter {
                        Some(f) if f.to_ascii_uppercase().starts_with("WHERE") => {
                            format!("SELECT * FROM {container} {f}")
                        }
                        Some(f) if f.contains('=') => {
                            format!("SELECT * FROM {container} WHERE {f}")
                        }
                        Some(f) => format!("SELECT * FROM {container} WHERE id = '{f}'"),
                        None => format!("SELECT * FROM {container}"),
                    };
                    execute_adhoc_sql(&self.catalog, namespace, &sql)
                } else {
                    object_scan(&self.catalog, namespace, &container, filter.as_deref())
                }
            }
            LogicalRequest::Point { container, key } => {
                if protocol == "postgresql" {
                    let sql = format!("SELECT * FROM {container} WHERE id = '{key}'");
                    execute_adhoc_sql(&self.catalog, namespace, &sql)
                } else {
                    object_get(&self.catalog, namespace, &container, &key)
                }
            }
            LogicalRequest::Batch { requests } => {
                let mut last = QueryResult::default();
                for r in requests {
                    last = self.execute_blocking(
                        namespace,
                        session,
                        protocol,
                        r,
                        options.clone(),
                        cancel.clone(),
                    )?;
                }
                Ok(last)
            }
            LogicalRequest::Knn { container, args } => {
                self.dispatch_vector_op(namespace, &container, "knn", &args)
            }
            LogicalRequest::FilteredKnn { container, args } => {
                self.dispatch_vector_op(namespace, &container, "filtered_knn", &args)
            }
            LogicalRequest::VectorQuery {
                container,
                op,
                args,
            } => self.dispatch_vector_op(namespace, &container, &op, &args),
            LogicalRequest::TimeSeriesQuery {
                container,
                op,
                args,
            } => self.dispatch_timeseries_op(namespace, &container, &op, &args),
            other => Err(ExecError::NotSupported(format!("{other:?}"))),
        }
    }

    /// Catalog-driven capability dispatch for a bare `TypeOp` (020 T021; FR-010).
    ///
    /// For a container whose registered operation set is non-empty (e.g.
    /// `vector_collection`) an op in the set is handed to the wired
    /// [`SharedVectorCapability`]; an op **not** in the set — or a registered op
    /// with no capability wired yet — is refused as
    /// [`ExecError::NotSupportedByType`] naming the type and op. A type with no
    /// registered op set (or an unknown container) keeps the historical
    /// `NotSupported("type_op:{op}")` behaviour so the baseline extension path
    /// (`017`/ES/PG/first-binary) is unchanged.
    fn dispatch_catalog_type_op(
        &self,
        namespace: &str,
        container: &str,
        op: &str,
    ) -> Result<QueryResult, ExecError> {
        let resolved = {
            let cat = self.catalog.read().expect("catalog");
            cat.describe(namespace, container).ok().map(|c| {
                let ty = c.model.machine_name().to_string();
                let ops = cat
                    .types
                    .get(&ty)
                    .map(|d| d.operations.clone())
                    .unwrap_or_default();
                (ty, ops)
            })
        };
        let Some((ty, ops)) = resolved else {
            return Err(ExecError::NotSupported(format!("type_op:{op}")));
        };
        if ops.is_empty() {
            return Err(ExecError::NotSupported(format!("type_op:{op}")));
        }
        if !ops.iter().any(|o| o.eq_ignore_ascii_case(op)) {
            return Err(ExecError::NotSupportedByType { ty, op: op.into() });
        }
        // Catalog-driven dispatch: whichever wired capability answers this
        // registered (type, op) pair does so; time-series first because its
        // type names are the newer additive layer.
        if let Some(timeseries) = &self.timeseries {
            if timeseries.supports(&ty, op) {
                return timeseries.dispatch(namespace, container, &ty, op, "");
            }
        }
        if let Some(vector) = &self.vector {
            if vector.supports(&ty, op) {
                return vector.dispatch(namespace, container, &ty, op, "");
            }
        }
        Err(ExecError::NotSupportedByType { ty, op: op.into() })
    }

    /// Dispatch a typed `TimeSeriesQuery` (`021` T086; FR-006/FR-064).
    ///
    /// The typed IR is the lowered form of the registered read operations, so it
    /// accepts the six declared ops plus the executor form `eval` (a lowered
    /// expression plan, never a client `TypeOp`, and therefore not advertised in
    /// the type's operation set). A type with no registered operation set keeps
    /// the historical `NotSupported` fallback; an op outside the declared set is
    /// refused naming the type and op.
    fn dispatch_timeseries_op(
        &self,
        namespace: &str,
        container: &str,
        op: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        let ty = {
            let cat = self.catalog.read().expect("catalog");
            match cat.describe(namespace, container) {
                Ok(described) => described.model.machine_name().to_string(),
                Err(error) => return Err(ExecError::Msg(error.to_string())),
            }
        };
        let registered = {
            let cat = self.catalog.read().expect("catalog");
            cat.types
                .get(&ty)
                .map(|descriptor| !descriptor.operations.is_empty())
                .unwrap_or(false)
        };
        if !registered {
            return Err(ExecError::NotSupported(format!("timeseries_op:{op}")));
        }
        if !timeseries_op_declared(op) {
            return Err(ExecError::NotSupportedByType { ty, op: op.into() });
        }
        match &self.timeseries {
            Some(timeseries) if timeseries.supports(&ty, op) => {
                timeseries.dispatch(namespace, container, &ty, op, args)
            }
            _ => Err(ExecError::NotSupportedByType { ty, op: op.into() }),
        }
    }

    /// Dispatch a `Knn`/`FilteredKnn`/`VectorQuery` request (020 T021). The op
    /// must be registered on the container's type; otherwise it is refused as
    /// `NotSupportedByType` naming the type and op.
    fn dispatch_vector_op(
        &self,
        namespace: &str,
        container: &str,
        op: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        let ty = {
            let cat = self.catalog.read().expect("catalog");
            match cat.describe(namespace, container) {
                Ok(c) => c.model.machine_name().to_string(),
                Err(e) => return Err(ExecError::Msg(e.to_string())),
            }
        };
        let registered = {
            let cat = self.catalog.read().expect("catalog");
            cat.types
                .get(&ty)
                .map(|d| d.operations.iter().any(|o| o.eq_ignore_ascii_case(op)))
                .unwrap_or(false)
        };
        if !registered {
            return Err(ExecError::NotSupportedByType { ty, op: op.into() });
        }
        match &self.vector {
            Some(vector) if vector.supports(&ty, op) => {
                vector.dispatch(namespace, container, &ty, op, args)
            }
            _ => Err(ExecError::NotSupportedByType { ty, op: op.into() }),
        }
    }
}

/// Whether `op` is one the typed `TimeSeriesQuery` IR may carry: the six
/// declared engine ops plus the executor form `eval` (`021` T086).
fn columnar_op_name(op: ColumnarOp) -> &'static str {
    match op {
        ColumnarOp::Scan => "scan",
        ColumnarOp::Insert => "insert",
        ColumnarOp::Ddl => "ddl",
        ColumnarOp::System => "system",
    }
}

fn timeseries_op_declared(op: &str) -> bool {
    [
        "append",
        "range",
        "aggregate_window",
        "downsample",
        "retention_apply",
        "last",
        "eval",
    ]
    .iter()
    .any(|declared| declared.eq_ignore_ascii_case(op))
}

pub(crate) fn consumes_ops(request: &LogicalRequest) -> bool {
    !matches!(
        request,
        LogicalRequest::Explain { .. }
            | LogicalRequest::TxnBegin { .. }
            | LogicalRequest::TxnSetIsolation { .. }
    )
}

pub(crate) fn request_datatype(
    catalog: &SharedCatalog,
    namespace: &str,
    request: &LogicalRequest,
) -> Option<String> {
    if matches!(request, LogicalRequest::Relational(_)) {
        return Some("columnar_table".into());
    }
    let container = match request {
        LogicalRequest::Object { container, .. } => container.as_str(),
        LogicalRequest::Mutate { container, .. } => container.as_str(),
        LogicalRequest::CopyIn { container, .. } => container.as_str(),
        _ => return None,
    };
    catalog
        .read()
        .ok()?
        .describe(namespace, container)
        .ok()
        .map(|d| d.model.machine_name().to_string())
}

pub(crate) fn request_usage(request: &LogicalRequest) -> (u64, u64) {
    match request {
        LogicalRequest::Object { bytes, .. } => (bytes.len() as u64, 1),
        LogicalRequest::Mutate { op, .. } if op.eq_ignore_ascii_case("delete") => (0, 0),
        LogicalRequest::Mutate { .. } => (0, 1),
        LogicalRequest::CopyIn { rows, .. } => {
            let bytes = rows
                .iter()
                .flat_map(|row| row.iter())
                .map(|value| value.as_ref().map(|value| value.len() as u64).unwrap_or(0))
                .sum();
            (bytes, rows.len() as u64)
        }
        LogicalRequest::AdHocSql { sql } => crate::catalog_exec::adhoc_sql_usage(sql),
        LogicalRequest::Relational(plan) => relational_usage(plan),
        LogicalRequest::Batch { requests } => requests
            .iter()
            .map(request_usage)
            .fold((0u64, 0u64), |(ab, ao), (b, o)| {
                (ab.saturating_add(b), ao.saturating_add(o))
            }),
        _ => (0, 0),
    }
}

/// Tenancy estimate for a relational plan: literal bytes for an insert, the
/// projected row estimate for a read (the `LIMIT` bound when present).
fn relational_usage(plan: &crate::relational::RelationalPlan) -> (u64, u64) {
    use crate::relational::{LiteralValue, RelationalNode};

    fn literal_bytes(value: &LiteralValue) -> u64 {
        match value {
            LiteralValue::String(value) => value.len() as u64,
            LiteralValue::FixedString(value) => value.len() as u64,
            _ => 8,
        }
    }

    fn walk(node: &RelationalNode, bytes: &mut u64, rows: &mut u64) {
        match node {
            RelationalNode::Values(values) => {
                *rows = rows.saturating_add(values.rows.len() as u64);
                for row in &values.rows {
                    for expr in row {
                        collect_bytes(expr, bytes, rows);
                    }
                }
            }
            RelationalNode::Limit(limit) => {
                *rows = limit.limit.saturating_add(limit.offset);
                walk(&limit.input, bytes, rows);
            }
            RelationalNode::Scan(_) => *rows = (*rows).max(1),
            RelationalNode::TableFunction(function) => {
                let count = match function.args.as_slice() {
                    [LiteralValue::UInt(count)] if function.function == "generateRandom" => *count,
                    [_, LiteralValue::UInt(count), _]
                        if function.function.starts_with("numbers") =>
                    {
                        *count
                    }
                    _ => function.rows.len() as u64,
                };
                *rows = rows.saturating_add(count);
                *bytes = bytes.saturating_add(count.saturating_mul(8));
            }
            RelationalNode::Filter(filter) => walk(&filter.input, bytes, rows),
            RelationalNode::ArrayJoin(join) => walk(&join.input, bytes, rows),
            RelationalNode::Project(project) => walk(&project.input, bytes, rows),
            RelationalNode::Sort(sort) => walk(&sort.input, bytes, rows),
            RelationalNode::Insert(insert) => walk(&insert.input, bytes, rows),
            RelationalNode::Explain(explain) => walk(&explain.input, bytes, rows),
            RelationalNode::Ddl(_) => {}
            RelationalNode::Catalog(catalog) => {
                *rows = rows.saturating_add(catalog.rows.len() as u64);
                for row in &catalog.rows {
                    for value in row {
                        *bytes = bytes.saturating_add(literal_bytes(value));
                    }
                }
            }
            RelationalNode::Join(_)
            | RelationalNode::Aggregate(_)
            | RelationalNode::Window(_)
            | RelationalNode::Distributed(_)
            | RelationalNode::SetOp(_) => {}
        }
    }

    fn collect_bytes(expr: &crate::relational::Expr, bytes: &mut u64, rows: &mut u64) {
        use crate::relational::Expr;
        match expr {
            Expr::Literal(value) => *bytes = bytes.saturating_add(literal_bytes(value)),
            Expr::Column(_) => {}
            Expr::GroupKey(_) | Expr::AggregateRef(_) | Expr::WindowRef(_) => {}
            Expr::ScalarSubquery(node) => walk(node, bytes, rows),
            Expr::Exists { subquery, .. } => walk(subquery, bytes, rows),
            Expr::Unary { expr, .. } => collect_bytes(expr, bytes, rows),
            Expr::Cast { expr, .. } => collect_bytes(expr, bytes, rows),
            Expr::Call { args, .. } => {
                for arg in args {
                    collect_bytes(arg, bytes, rows);
                }
            }
            Expr::Binary { left, right, .. } => {
                collect_bytes(left, bytes, rows);
                collect_bytes(right, bytes, rows);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                collect_bytes(expr, bytes, rows);
                collect_bytes(low, bytes, rows);
                collect_bytes(high, bytes, rows);
            }
            Expr::InList { expr, list, .. } => {
                collect_bytes(expr, bytes, rows);
                for item in list {
                    collect_bytes(item, bytes, rows);
                }
            }
        }
    }

    let mut bytes = 0;
    let mut rows = 0;
    walk(&plan.root, &mut bytes, &mut rows);
    (bytes, rows)
}

impl PlannerEngine {
    async fn dispatch_async(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        request: LogicalRequest,
        options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<QueryResult, ExecError> {
        match request {
            LogicalRequest::Batch { requests } => {
                let mut last = QueryResult::default();
                for r in requests {
                    last = QueryEngine::execute(
                        self,
                        namespace,
                        session,
                        protocol,
                        r,
                        options.clone(),
                        cancel.clone(),
                    )
                    .await?;
                }
                Ok(last)
            }
            LogicalRequest::AdHocSql { sql } => {
                cancel.check()?;
                if let Some(txn) = self.txns.get(session) {
                    if txn.state == crate::txn::TxnState::Open {
                        if txn.isolation == IsolationLevel::Snapshot {
                            self.ensure_snapshot_for_sql(namespace, session, &sql)?;
                        }
                        let verb = sql
                            .trim_start()
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_ascii_uppercase();
                        if matches!(verb.as_str(), "INSERT" | "UPDATE" | "DELETE") {
                            self.txns.with_mut(session, |t| {
                                t.buffered.push(crate::txn::BufferedWrite {
                                    namespace: namespace.into(),
                                    sql: sql.clone(),
                                });
                                Ok(())
                            })?;
                            return Ok(QueryResult {
                                tag: format!("{verb} 0"),
                                ..Default::default()
                            });
                        }
                    }
                }
                if let Some(snap) = self.snapshot_select(namespace, session, &sql) {
                    return snap;
                }
                execute_adhoc_sql_async(
                    &self.catalog,
                    self.commit.as_ref(),
                    namespace,
                    &sql,
                    &options,
                )
                .await
            }
            LogicalRequest::TxnCommit => {
                self.require_distributed("COMMIT")?;
                let mut txn = self
                    .txns
                    .take(session)
                    .ok_or_else(|| ExecError::Msg("no_active_txn".into()))?;
                txn.clear_portals();
                for write in txn.buffered.clone() {
                    execute_adhoc_sql_async(
                        &self.catalog,
                        self.commit.as_ref(),
                        &write.namespace,
                        &write.sql,
                        &options,
                    )
                    .await?;
                }
                commit_distributed(&mut txn, |_| true)?;
                Ok(QueryResult {
                    tag: "COMMIT".into(),
                    ..Default::default()
                })
            }
            LogicalRequest::Ddl { sql, .. } => {
                execute_adhoc_sql_async(
                    &self.catalog,
                    self.commit.as_ref(),
                    namespace,
                    &sql,
                    &options,
                )
                .await
            }
            LogicalRequest::Mutate { container, op, sql } => {
                if op.eq_ignore_ascii_case("delete") && !sql.to_ascii_uppercase().contains("FROM") {
                    object_delete_async(
                        &self.catalog,
                        self.commit.as_ref(),
                        namespace,
                        &container,
                        &sql,
                        &options,
                    )
                    .await
                } else {
                    execute_adhoc_sql_async(
                        &self.catalog,
                        self.commit.as_ref(),
                        namespace,
                        &sql,
                        &options,
                    )
                    .await
                }
            }
            LogicalRequest::Object {
                container,
                key,
                bytes,
            } => {
                object_put_async(
                    &self.catalog,
                    self.commit.as_ref(),
                    namespace,
                    &container,
                    &key,
                    bytes,
                    &options,
                )
                .await
            }
            LogicalRequest::KeyGet { container, key } => {
                key_get_async(
                    &self.catalog,
                    self.commit.as_ref(),
                    namespace,
                    &container,
                    &key,
                    &options,
                )
                .await
            }
            LogicalRequest::KeyDelete { container, key } => {
                key_delete_async(
                    &self.catalog,
                    self.commit.as_ref(),
                    namespace,
                    &container,
                    &key,
                    &options,
                )
                .await
            }
            LogicalRequest::Point { container, key } => {
                if protocol == "postgresql" {
                    let sql = format!("SELECT * FROM {container} WHERE id = '{key}'");
                    execute_adhoc_sql_async(
                        &self.catalog,
                        self.commit.as_ref(),
                        namespace,
                        &sql,
                        &options,
                    )
                    .await
                } else {
                    object_get_async(
                        &self.catalog,
                        self.commit.as_ref(),
                        namespace,
                        &container,
                        &key,
                        &options,
                    )
                    .await
                }
            }
            LogicalRequest::TypeOp { container, op } => {
                let o = op.to_ascii_lowercase();
                if o.starts_with("ensure") {
                    let model = o.strip_prefix("ensure_").unwrap_or("table");
                    ensure_container(
                        &self.catalog,
                        self.commit.as_ref(),
                        namespace,
                        &container,
                        model,
                    )
                    .await
                } else if o == "drop" {
                    execute_adhoc_sql_async(
                        &self.catalog,
                        self.commit.as_ref(),
                        namespace,
                        &format!("DROP TABLE IF EXISTS {container}"),
                        &options,
                    )
                    .await
                } else {
                    let request = LogicalRequest::TypeOp { container, op };
                    self.dispatch(namespace, session, protocol, request, options, &cancel)
                }
            }
            request => self.dispatch(namespace, session, protocol, request, options, &cancel),
        }
    }
}

#[async_trait::async_trait]
impl QueryEngine for PlannerEngine {
    async fn execute(
        &self,
        namespace: &str,
        session: &str,
        protocol: &str,
        request: LogicalRequest,
        options: QueryOptions,
        cancel: CancelToken,
    ) -> Result<QueryResult, ExecError> {
        if matches!(request, LogicalRequest::Relational(_)) {
            return Err(ExecError::NotSupported("relational:execute_async".into()));
        }
        let start = Instant::now();
        let deadline = *options.timeout.value();
        if let LogicalRequest::Explain { inner } = &request {
            let mut rec = ExecutionRecord::new(namespace, &self.coordinator);
            rec.isolation_applied = Some(*options.isolation.value());
            rec.concurrency_applied = *options.concurrency.value();
            rec.set_stage(ExecutionStage::Bound);
            let (lp, pp) = planner::plan((**inner).clone(), options.clone())?;
            rec.plan_id = Some(lp.id);
            rec.set_stage(ExecutionStage::Planned);
            rec.set_stage(ExecutionStage::Done);
            rec.elapsed = start.elapsed();
            let text = explain_text(&lp, &pp);
            self.push_record(rec);
            return Ok(QueryResult {
                tag: "EXPLAIN".into(),
                columns: vec!["QUERY PLAN".into()],
                rows: text.lines().map(|l| vec![Some(l.to_string())]).collect(),
                ..Default::default()
            });
        }
        let prepared = self.prepare(namespace, &request, &options, start, deadline, &cancel)?;
        let result = self
            .dispatch_async(
                namespace,
                session,
                protocol,
                request,
                options.clone(),
                cancel,
            )
            .await;
        self.finish(prepared, result.as_ref().err());
        result
    }

    fn cancel(&self, exec_id: Uuid) -> bool {
        self.jobs.cancel(exec_id)
    }

    fn subscribe_wait(&self, exec_id: Uuid) -> Result<crate::subscribe::Subscription, ExecError> {
        self.jobs
            .get(exec_id)
            .ok_or_else(|| ExecError::Msg(format!("unknown_job:{exec_id}")))
    }
}

/// Lower SQL text to LogicalRequest for the active dialect profile.
fn is_dml_verb(sql: &str) -> bool {
    let verb = sql
        .trim_start()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(';')
        .to_ascii_uppercase();
    matches!(verb.as_str(), "INSERT" | "UPDATE" | "DELETE")
}

pub fn lower_sql(
    profile: spacestorage_compat::DialectProfile,
    sql: &str,
) -> Result<LogicalRequest, ExecError> {
    use spacestorage_compat::classify_pg_verb;
    let sql = sql.trim().trim_end_matches(';');
    let verb = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let outcome = classify_pg_verb(profile, &verb);
    if !outcome.is_must() {
        return Err(ExecError::NotSupported(format!(
            "feature_not_supported: {verb}"
        )));
    }
    match verb.as_str() {
        "BEGIN" | "START" => {
            let isolation = if sql.to_ascii_uppercase().contains("SERIALIZABLE") {
                return Err(ExecError::NotSupported(
                    "SERIALIZABLE refused; allowed: READ COMMITTED, SNAPSHOT".into(),
                ));
            } else if sql.to_ascii_uppercase().contains("SNAPSHOT")
                || sql.to_ascii_uppercase().contains("REPEATABLE READ")
            {
                IsolationLevel::Snapshot
            } else {
                IsolationLevel::ReadCommitted
            };
            Ok(LogicalRequest::TxnBegin { isolation })
        }
        "COMMIT" => Ok(LogicalRequest::TxnCommit),
        "ROLLBACK" => Ok(LogicalRequest::TxnRollback),
        "COPY" => lower_copy(profile, sql),
        "SET" => {
            if let Some(isolation) = parse_set_transaction_isolation(sql)? {
                return Ok(LogicalRequest::TxnSetIsolation { isolation });
            }
            Ok(LogicalRequest::AdHocSql {
                sql: sql.to_string(),
            })
        }
        "EXPLAIN" => {
            let inner_sql = sql["EXPLAIN".len()..].trim();
            let inner = lower_sql(profile, inner_sql)?;
            Ok(LogicalRequest::Explain {
                inner: Box::new(inner),
            })
        }
        "DECLARE" | "FETCH" | "CLOSE" => {
            // Forward-only cursors: represented as AdHoc for session portal in handler;
            // IR is AdHocSql so planner records stages.
            Ok(LogicalRequest::AdHocSql {
                sql: sql.to_string(),
            })
        }
        _ => Ok(LogicalRequest::AdHocSql {
            sql: sql.to_string(),
        }),
    }
}

fn refuse_pg_copy(outcome: ClassifyOutcome) -> ExecError {
    match outcome {
        ClassifyOutcome::MustNot(err) => {
            ExecError::NotSupported(format!("feature_not_supported: COPY ({})", err.code()))
        }
        ClassifyOutcome::Must => ExecError::NotSupported("feature_not_supported: COPY".into()),
    }
}

fn lower_copy(profile: DialectProfile, sql: &str) -> Result<LogicalRequest, ExecError> {
    let upper = sql.to_ascii_uppercase();
    let program = upper.contains("PROGRAM");
    let freeze = upper.contains("FREEZE");
    let format_label = if upper.contains("BINARY") {
        Some("binary")
    } else if upper.contains("CSV") {
        Some("csv")
    } else {
        Some("text")
    };
    let format = if upper.contains("BINARY") {
        crate::request::CopyFormat::Binary
    } else if upper.contains("CSV") {
        crate::request::CopyFormat::Csv
    } else {
        crate::request::CopyFormat::Text
    };
    let server_path = copy_target_is_server_path(&upper);
    let gate =
        spacestorage_compat::classify_pg_copy(profile, format_label, program, freeze, server_path);
    if !gate.is_must() {
        return Err(refuse_pg_copy(gate));
    }
    // COPY name FROM STDIN / TO STDOUT
    if upper.contains(" FROM ") {
        let name = extract_ident_after(&upper, sql, "COPY")?;
        Ok(LogicalRequest::CopyIn {
            container: name,
            format,
            rows: vec![],
        })
    } else if upper.contains(" TO ") {
        let name = extract_ident_after(&upper, sql, "COPY")?;
        Ok(LogicalRequest::CopyOut {
            container: name,
            format,
            filter: None,
        })
    } else {
        Err(ExecError::Msg("COPY requires FROM or TO".into()))
    }
}

fn copy_target_is_server_path(upper: &str) -> bool {
    let marker = if upper.contains(" FROM ") {
        " FROM "
    } else if upper.contains(" TO ") {
        " TO "
    } else {
        return false;
    };
    let Some(pos) = upper.find(marker) else {
        return false;
    };
    let target = upper[pos + marker.len()..].trim();
    let head = target
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches('"')
        .trim_matches('\'');
    !head.is_empty() && head != "STDIN" && head != "STDOUT" && !head.starts_with("(")
}

fn extract_table_from_dml(upper: &str, original: &str) -> Option<String> {
    for kw in ["FROM", "INTO", "UPDATE", "TABLE"] {
        if let Ok(name) = crate::catalog_exec::extract_table_name_after(upper, original, kw) {
            return Some(name);
        }
    }
    None
}

fn extract_ident_after(upper: &str, original: &str, keyword: &str) -> Result<String, ExecError> {
    let pos = upper
        .find(keyword)
        .ok_or_else(|| ExecError::Msg(format!("missing {keyword}")))?;
    let rest = original[pos + keyword.len()..].trim_start();
    Ok(rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::ContainerCatalog;
    use std::sync::RwLock;

    #[test]
    fn tenant_named_admin_requires_explicit_cluster_admin_grant() {
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        tenancy
            .roles
            .lock()
            .insert("admin".into(), spacestorage_tenancy::roles::builtin_admin());
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine = PlannerEngine::new(catalog).with_tenancy(tenancy);
        let request = LogicalRequest::Object {
            container: "items".into(),
            key: "k".into(),
            bytes: vec![1],
        };
        let mut options = QueryOptions::default();
        options.principal = Some("admin".into());
        let denied = engine
            .execute_blocking(
                "acme",
                "s",
                "postgresql",
                request.clone(),
                options.clone(),
                CancelToken::new(),
            )
            .unwrap_err();
        assert!(denied.to_string().contains("AccessDenied"), "{denied}");
        options.cluster_admin = true;
        let outcome = engine.execute_blocking(
            "acme",
            "s",
            "postgresql",
            request,
            options,
            CancelToken::new(),
        );
        if let Err(error) = outcome {
            assert!(
                !error.to_string().contains("AccessDenied"),
                "explicit grant must authorize: {error}"
            );
        }
    }

    #[cfg(feature = "tenancy-quotas")]
    #[test]
    fn tenancy_admit_rejects_before_scheduled() {
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        let namespace = tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        tenancy
            .registry
            .lock()
            .replace_quotas(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                namespace.id,
                vec![spacestorage_tenancy::QuotaSpec {
                    unit: spacestorage_tenancy::QuotaUnit::Bytes,
                    limit: 0,
                    datatype: None,
                }],
            )
            .unwrap();
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine = PlannerEngine::new(catalog).with_tenancy(tenancy);
        let error = engine
            .execute_blocking(
                "acme",
                "s",
                "postgresql",
                LogicalRequest::Object {
                    container: "items".into(),
                    key: "k".into(),
                    bytes: vec![1],
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("QuotaExceeded"), "{error}");
        assert!(
            engine
                .records_snapshot()
                .last()
                .map(|record| record.stage != ExecutionStage::Scheduled)
                .unwrap_or(true)
        );
    }

    #[cfg(feature = "tenancy-quotas")]
    #[test]
    fn adhoc_insert_admits_bytes_and_objects_quota() {
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        let namespace = tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        tenancy
            .registry
            .lock()
            .replace_quotas(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                namespace.id,
                vec![spacestorage_tenancy::QuotaSpec {
                    unit: spacestorage_tenancy::QuotaUnit::Objects,
                    limit: 1,
                    datatype: None,
                }],
            )
            .unwrap();
        tenancy.usage.set(
            namespace.id,
            spacestorage_tenancy::QuotaUnit::Objects,
            &None,
            1,
        );
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine = PlannerEngine::new(catalog).with_tenancy(tenancy);
        let sql = "INSERT INTO t VALUES ('1', 'a')";
        let err = engine
            .execute_blocking(
                "acme",
                "s",
                "postgresql",
                LogicalRequest::AdHocSql { sql: sql.into() },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("QuotaExceeded"),
            "insert must consume objects: {err}"
        );
        assert!(err.to_string().contains("limit=1"), "{err}");
        assert!(err.to_string().contains("usage=1"), "{err}");
    }

    #[cfg(feature = "tenancy-quotas")]
    #[test]
    fn adhoc_select_and_delete_skip_bytes_objects_quota() {
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        let namespace = tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        tenancy
            .registry
            .lock()
            .replace_quotas(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                namespace.id,
                vec![spacestorage_tenancy::QuotaSpec {
                    unit: spacestorage_tenancy::QuotaUnit::Objects,
                    limit: 0,
                    datatype: None,
                }],
            )
            .unwrap();
        tenancy.usage.set(
            namespace.id,
            spacestorage_tenancy::QuotaUnit::Objects,
            &None,
            0,
        );
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine = PlannerEngine::with_distributed(catalog.clone(), true).with_tenancy(tenancy);
        for sql in ["SELECT 1", "DELETE FROM t WHERE id = '1'"] {
            let outcome = engine.execute_blocking(
                "acme",
                "s",
                "postgresql",
                LogicalRequest::AdHocSql { sql: sql.into() },
                QueryOptions::default(),
                CancelToken::new(),
            );
            if let Err(err) = outcome {
                assert!(
                    !err.to_string().contains("QuotaExceeded"),
                    "{sql} must not admit objects: {err}"
                );
            }
        }
    }

    #[cfg(feature = "tenancy-quotas")]
    #[test]
    fn delete_mutate_does_not_admit_objects_quota() {
        let tenancy = Arc::new(spacestorage_tenancy::Tenancy::new());
        let namespace = tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        tenancy
            .registry
            .lock()
            .replace_quotas(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                namespace.id,
                vec![spacestorage_tenancy::QuotaSpec {
                    unit: spacestorage_tenancy::QuotaUnit::Objects,
                    limit: 1,
                    datatype: None,
                }],
            )
            .unwrap();
        tenancy.usage.set(
            namespace.id,
            spacestorage_tenancy::QuotaUnit::Objects,
            &None,
            1,
        );
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let engine = PlannerEngine::new(catalog).with_tenancy(tenancy);
        let err = engine
            .execute_blocking(
                "acme",
                "s",
                "cassandra",
                LogicalRequest::Mutate {
                    container: "t".into(),
                    op: "delete".into(),
                    sql: "k".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .unwrap_err();
        assert!(
            !err.to_string().contains("QuotaExceeded"),
            "delete must not consume objects quota: {err}"
        );
    }

    #[tokio::test]
    async fn engine_label_planner() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let eng = PlannerEngine::new(cat);
        let _ = eng
            .execute(
                "ns",
                "s",
                "postgresql",
                LogicalRequest::AdHocSql {
                    sql: "SELECT 1".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap();
        let recs = eng.records_snapshot();
        assert_eq!(recs.last().unwrap().engine, "planner");
        assert_eq!(recs.last().unwrap().stage, ExecutionStage::Done);
    }

    #[tokio::test]
    async fn begin_refused_without_distributed() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let eng = PlannerEngine::new(cat);
        let err = eng
            .execute(
                "ns",
                "s",
                "postgresql",
                LogicalRequest::TxnBegin {
                    isolation: IsolationLevel::ReadCommitted,
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "not_supported");
    }

    #[tokio::test]
    async fn begin_commit_with_distributed() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let eng = PlannerEngine::with_distributed(cat.clone(), true);
        eng.execute(
            "ns",
            "commit-dist",
            "postgresql",
            LogicalRequest::TxnBegin {
                isolation: IsolationLevel::ReadCommitted,
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .await
        .unwrap();
        eng.execute(
            "ns",
            "commit-dist",
            "postgresql",
            LogicalRequest::AdHocSql {
                sql: "CREATE TABLE t (id text, v text)".into(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .await
        .unwrap();
        eng.execute(
            "ns",
            "commit-dist",
            "postgresql",
            LogicalRequest::AdHocSql {
                sql: "INSERT INTO t VALUES ('1', 'a')".into(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .await
        .unwrap();
        eng.execute(
            "ns",
            "commit-dist",
            "postgresql",
            LogicalRequest::TxnCommit,
            QueryOptions::default(),
            CancelToken::new(),
        )
        .await
        .unwrap();
        let sel = eng
            .execute(
                "ns",
                "commit-dist-reader",
                "postgresql",
                LogicalRequest::AdHocSql {
                    sql: "SELECT * FROM t".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert!(!sel.rows.is_empty());
    }

    #[test]
    fn lower_set_transaction_maps_to_txn_set_isolation() {
        use spacestorage_compat::DialectProfile;
        let req = lower_sql(
            DialectProfile::CompleteProduct,
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        )
        .unwrap();
        assert!(matches!(
            req,
            LogicalRequest::TxnSetIsolation {
                isolation: IsolationLevel::Snapshot
            }
        ));
    }

    #[tokio::test]
    async fn set_transaction_updates_open_txn_isolation() {
        use spacestorage_compat::DialectProfile;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let eng = PlannerEngine::with_distributed(cat, true);
        let session = "iso-t078";
        eng.execute(
            "ns",
            session,
            "postgresql",
            LogicalRequest::TxnBegin {
                isolation: IsolationLevel::ReadCommitted,
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .await
        .unwrap();
        let req = lower_sql(
            DialectProfile::CompleteProduct,
            "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
        )
        .unwrap();
        eng.execute(
            "ns",
            session,
            "postgresql",
            req,
            QueryOptions::default(),
            CancelToken::new(),
        )
        .await
        .unwrap();
        let txn = eng.txns().get(session).expect("open txn");
        assert_eq!(txn.isolation, IsolationLevel::Snapshot);
    }

    #[test]
    fn copy_program_refused_before_copy_ir() {
        use spacestorage_compat::DialectProfile;
        let err = lower_copy(
            DialectProfile::CompleteProduct,
            "COPY t FROM PROGRAM 'echo hi'",
        )
        .unwrap_err();
        assert!(err.to_string().contains("feature_not_supported: COPY"));
    }

    #[test]
    fn copy_server_path_refused() {
        use spacestorage_compat::DialectProfile;
        let err = lower_copy(
            DialectProfile::CompleteProduct,
            "COPY t FROM '/tmp/data.csv'",
        )
        .unwrap_err();
        assert!(err.to_string().contains("feature_not_supported: COPY"));
    }

    // ---- T012: catalog-driven capability dispatch (020 FR-010) ----

    use crate::capability::VectorCapability;
    use spacestorage_types::{L3Model, StorageModeChoice, TypeCatalog};

    struct MockVector;

    impl VectorCapability for MockVector {
        fn supports(&self, type_name: &str, op: &str) -> bool {
            type_name == "vector_collection"
                && ["nearest", "filtered_knn", "knn"]
                    .iter()
                    .any(|o| o.eq_ignore_ascii_case(op))
        }

        fn dispatch(
            &self,
            _namespace: &str,
            container: &str,
            _type_name: &str,
            op: &str,
            args: &str,
        ) -> Result<QueryResult, ExecError> {
            Ok(QueryResult {
                tag: format!("vector:{op}:{container}:{args}"),
                ..Default::default()
            })
        }
    }

    /// A catalog with a registered `vector_collection` container.
    fn vector_catalog() -> Arc<RwLock<ContainerCatalog>> {
        let mut cat = ContainerCatalog::new();
        cat.types = TypeCatalog::complete_product();
        cat.create(
            "ns",
            "embeddings",
            L3Model::VectorCollection,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        Arc::new(RwLock::new(cat))
    }

    // ---- T069: the `005` time-series seam (FR-006 / FR-064) ----

    struct MockTimeseries;

    impl crate::capability::TimeseriesCapability for MockTimeseries {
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
            _type_name: &str,
            op: &str,
            args: &str,
        ) -> Result<QueryResult, ExecError> {
            Ok(QueryResult {
                tag: format!("timeseries:{op}:{container}:{args}"),
                ..Default::default()
            })
        }
    }

    fn timeseries_schema() -> spacestorage_types::ContainerSchema {
        use spacestorage_types::{ContainerSchema, Field, ValueDomain};
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "host".into(),
                    domain: ValueDomain::Utf8,
                    nullable: false,
                },
                Field {
                    name: "value".into(),
                    domain: ValueDomain::Float64,
                    nullable: false,
                },
            ],
        }
    }

    /// A complete-product catalog with one registered `timeseries` container,
    /// so the 021 descriptors and their operation set are live.
    fn timeseries_catalog() -> Arc<RwLock<ContainerCatalog>> {
        let mut cat = ContainerCatalog::complete_product();
        cat.create(
            "ns",
            "metrics",
            L3Model::TimeSeries,
            false,
            Some(timeseries_schema()),
            StorageModeChoice::Persistent,
        )
        .unwrap();
        Arc::new(RwLock::new(cat))
    }

    /// A registered time-series op — the bare `TypeOp` form and the typed
    /// `TimeSeriesQuery` form — dispatches through the wired capability (T069).
    #[test]
    fn registered_timeseries_op_dispatches() {
        let eng = PlannerEngine::new(timeseries_catalog())
            .with_timeseries_capability(Arc::new(MockTimeseries));
        let out = run(
            &eng,
            LogicalRequest::TypeOp {
                container: "metrics".into(),
                op: "range".into(),
            },
        )
        .unwrap();
        assert_eq!(out.tag, "timeseries:range:metrics:");

        let out = run(
            &eng,
            LogicalRequest::TimeSeriesQuery {
                container: "metrics".into(),
                op: "eval".into(),
                args: "{\"plan\":\"last\"}".into(),
            },
        )
        .unwrap();
        assert_eq!(out.tag, "timeseries:eval:metrics:{\"plan\":\"last\"}");
    }

    /// The typed IR refuses an op outside the declared set naming type + op, and
    /// a declared op with no wired support is refused the same way (T069).
    #[test]
    fn timeseries_query_refuses_undeclared_or_unsupported_ops() {
        let eng = PlannerEngine::new(timeseries_catalog())
            .with_timeseries_capability(Arc::new(MockTimeseries));

        let err = run(
            &eng,
            LogicalRequest::TimeSeriesQuery {
                container: "metrics".into(),
                op: "teleport".into(),
                args: "{}".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            ExecError::NotSupportedByType { ty, op }
                if ty == "timeseries" && op == "teleport"
        ));
        assert_eq!(err.code(), "not_supported_by_type");

        // `append` is declared on the type but is a write op the read capability
        // does not answer, so it is still an explicit refusal.
        let err = run(
            &eng,
            LogicalRequest::TimeSeriesQuery {
                container: "metrics".into(),
                op: "append".into(),
                args: "{}".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            ExecError::NotSupportedByType { ty, op }
                if ty == "timeseries" && op == "append"
        ));
    }

    /// A registered time-series op with no capability wired still refuses, and a
    /// baseline type without an op set keeps the historical fallback (T069).
    #[test]
    fn timeseries_query_keeps_the_baseline_fallback() {
        let eng = PlannerEngine::new(timeseries_catalog());
        let err = run(
            &eng,
            LogicalRequest::TimeSeriesQuery {
                container: "metrics".into(),
                op: "range".into(),
                args: "{}".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::NotSupportedByType { .. }));
        assert_eq!(err.code(), "not_supported_by_type");

        let eng =
            PlannerEngine::new(kv_catalog()).with_timeseries_capability(Arc::new(MockTimeseries));
        let err = run(
            &eng,
            LogicalRequest::TimeSeriesQuery {
                container: "kv".into(),
                op: "last".into(),
                args: "{}".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "not_supported");
        assert!(err.to_string().contains("timeseries_op:last"), "{err}");
    }

    /// T174 (FR-006; `contracts/timeseries-operations` §3): the bare `TypeOp`
    /// path resolves the registered op set from the catalog alone. A type with
    /// no op set keeps the historical `NotSupported` fallback, and an op outside
    /// a registered set is refused `NotSupportedByType` before any data is read.
    #[test]
    fn type_op_refusal_is_catalog_only_and_precedes_data() {
        struct PanicOnDispatch;
        impl crate::capability::TimeseriesCapability for PanicOnDispatch {
            fn supports(&self, _type_name: &str, _op: &str) -> bool {
                true
            }

            fn dispatch(
                &self,
                _namespace: &str,
                _container: &str,
                _type_name: &str,
                _op: &str,
                _args: &str,
            ) -> Result<QueryResult, ExecError> {
                panic!("engine touched before the op was refused");
            }
        }

        // The three `017` baseline families register no operation set: the
        // historical `NotSupported("type_op:<op>")` answer is retained and is a
        // catalog answer, not a catalog miss.
        let mut cat = ContainerCatalog::new();
        cat.create(
            "ns",
            "kv",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        cat.create(
            "ns",
            "rel",
            L3Model::RelationalTable,
            false,
            Some(timeseries_schema()),
            StorageModeChoice::Persistent,
        )
        .unwrap();
        cat.create(
            "ns",
            "doc",
            L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        let eng = PlannerEngine::new(Arc::new(RwLock::new(cat)))
            .with_timeseries_capability(Arc::new(PanicOnDispatch));
        for container in ["kv", "rel", "doc"] {
            let err = run(
                &eng,
                LogicalRequest::TypeOp {
                    container: container.into(),
                    op: "range".into(),
                },
            )
            .unwrap_err();
            assert_eq!(err.code(), "not_supported", "{container}: {err}");
            assert!(
                err.to_string().contains("type_op:range"),
                "{container}: {err}"
            );
        }

        // A registered op set is consulted from the catalog: an op outside it is
        // refused even though the wired capability would answer anything, so the
        // data plane was never reached.
        let eng = PlannerEngine::new(timeseries_catalog())
            .with_timeseries_capability(Arc::new(PanicOnDispatch));
        let err = run(
            &eng,
            LogicalRequest::TypeOp {
                container: "metrics".into(),
                op: "teleport".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            ExecError::NotSupportedByType { ty, op }
                if ty == "timeseries" && op == "teleport"
        ));
        assert_eq!(err.code(), "not_supported_by_type");
    }

    fn kv_catalog() -> Arc<RwLock<ContainerCatalog>> {
        let mut cat = ContainerCatalog::new();
        cat.create(
            "ns",
            "kv",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .unwrap();
        Arc::new(RwLock::new(cat))
    }

    fn run(eng: &PlannerEngine, request: LogicalRequest) -> Result<QueryResult, ExecError> {
        eng.execute_blocking(
            "ns",
            "s",
            "generic",
            request,
            QueryOptions::default(),
            CancelToken::new(),
        )
    }

    /// An op in a vector type's registered operation set dispatches to the wired
    /// capability (T012).
    #[test]
    fn registered_vector_op_dispatches() {
        let eng = PlannerEngine::new(vector_catalog()).with_vector_capability(Arc::new(MockVector));
        let out = run(
            &eng,
            LogicalRequest::TypeOp {
                container: "embeddings".into(),
                op: "nearest".into(),
            },
        )
        .unwrap();
        assert_eq!(out.tag, "vector:nearest:embeddings:");

        // The typed IR variants dispatch too.
        let out = run(
            &eng,
            LogicalRequest::Knn {
                container: "embeddings".into(),
                args: "{\"limit\":3}".into(),
            },
        )
        .unwrap();
        assert_eq!(out.tag, "vector:knn:embeddings:{\"limit\":3}");

        let out = run(
            &eng,
            LogicalRequest::FilteredKnn {
                container: "embeddings".into(),
                args: "{}".into(),
            },
        )
        .unwrap();
        assert_eq!(out.tag, "vector:filtered_knn:embeddings:{}");
    }

    /// An op not in the set is refused as `NotSupportedByType` naming both
    /// (T012).
    #[test]
    fn unregistered_op_refused_naming_type_and_op() {
        let eng = PlannerEngine::new(vector_catalog()).with_vector_capability(Arc::new(MockVector));
        let err = run(
            &eng,
            LogicalRequest::TypeOp {
                container: "embeddings".into(),
                op: "listen".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            ExecError::NotSupportedByType { ty, op }
                if ty == "vector_collection" && op == "listen"
        ));
        assert_eq!(err.code(), "not_supported_by_type");
        let msg = err.to_string();
        assert!(
            msg.contains("vector_collection") && msg.contains("listen"),
            "{msg}"
        );
    }

    /// A registered op with no capability wired still refuses explicitly (T012).
    #[test]
    fn registered_op_without_capability_refused() {
        let eng = PlannerEngine::new(vector_catalog());
        let err = run(
            &eng,
            LogicalRequest::TypeOp {
                container: "embeddings".into(),
                op: "nearest".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::NotSupportedByType { .. }));
        assert_eq!(err.code(), "not_supported_by_type");
    }

    /// The typed IR variants also refuse unknown ops naming type + op (T012).
    #[test]
    fn vector_query_unknown_op_refused() {
        let eng = PlannerEngine::new(vector_catalog()).with_vector_capability(Arc::new(MockVector));
        let err = run(
            &eng,
            LogicalRequest::VectorQuery {
                container: "embeddings".into(),
                op: "teleport".into(),
                args: "{}".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(
            &err,
            ExecError::NotSupportedByType { ty, op }
                if ty == "vector_collection" && op == "teleport"
        ));
    }

    /// A baseline type with an empty op set keeps the historical catch-all so the
    /// `017`/ES/PG/first-binary paths are unchanged (T012/T021).
    #[test]
    fn baseline_type_without_ops_keeps_historical_fallback() {
        let eng = PlannerEngine::new(kv_catalog()).with_vector_capability(Arc::new(MockVector));
        let err = run(
            &eng,
            LogicalRequest::TypeOp {
                container: "kv".into(),
                op: "totally_unknown".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "not_supported");
        assert!(err.to_string().contains("type_op:totally_unknown"), "{err}");
    }

    // ---- 030 phase 5 (T057, T059) ----

    struct RecordingCommit {
        calls: std::sync::Mutex<Vec<spacestorage_commit::CommitRequest>>,
        reads: std::sync::Mutex<Vec<spacestorage_commit::ReadRequest>>,
        read_value: Option<Vec<u8>>,
        fail_writes: bool,
    }

    impl RecordingCommit {
        fn new(fail_writes: bool, read_value: Option<Vec<u8>>) -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                reads: std::sync::Mutex::new(Vec::new()),
                read_value,
                fail_writes,
            }
        }

        fn commit_requests(&self) -> Vec<spacestorage_commit::CommitRequest> {
            self.calls.lock().unwrap().clone()
        }

        fn read_requests(&self) -> Vec<spacestorage_commit::ReadRequest> {
            self.reads.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl CommitService for RecordingCommit {
        async fn commit(
            &self,
            req: spacestorage_commit::CommitRequest,
        ) -> Result<spacestorage_commit::Committed, spacestorage_commit::CommitError> {
            self.calls.lock().unwrap().push(req.clone());
            if self.fail_writes {
                return Err(spacestorage_commit::CommitError::Storage("injected".into()));
            }
            let tombstone = matches!(req.mutation, spacestorage_commit::Mutation::Delete);
            Ok(spacestorage_commit::Committed {
                container_id: spacestorage_types::container_id_for(&req.namespace, &req.container),
                key: req.key,
                version: spacestorage_commit::CommittedVersion {
                    op_id: Uuid::from_u128(1),
                    hlc: spacestorage_commit::HlcStamp {
                        domain_id: "lab".into(),
                        physical_micros: 1,
                        logical: 0,
                        node_id: Uuid::from_u128(1),
                    },
                    tombstone,
                    token: req.idempotency,
                },
                durable_acks: 1,
                required: 1,
                non_durable_acks: 0,
                applied_level: spacestorage_commit::QuorumLevel::One,
                crash_durable: true,
                interim: spacestorage_commit::Interim::None,
                idempotent_replay: false,
                attempts: 1,
            })
        }

        async fn read_point(
            &self,
            req: spacestorage_commit::ReadRequest,
        ) -> Result<spacestorage_commit::ReadResult, spacestorage_commit::CommitError> {
            let container_id = spacestorage_types::container_id_for(&req.namespace, &req.container);
            let container = req.container.clone();
            let key = req.key.clone();
            self.reads.lock().unwrap().push(req);
            Ok(spacestorage_commit::ReadResult {
                container_id,
                key,
                value: self.read_value.clone(),
                version: None,
                tombstone: false,
                durable_acks: 1,
                required: 1,
                non_durable_acks: 0,
                applied_level: spacestorage_commit::QuorumLevel::One,
                crash_durable: true,
            })
            .map(|mut result: spacestorage_commit::ReadResult| {
                let _ = &container;
                result.value = self.read_value.clone();
                result
            })
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<spacestorage_commit::ReplicaView, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn create_container(
            &self,
            _def: spacestorage_types::ContainerDefinitionRecord,
        ) -> Result<spacestorage_types::ContainerId, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotCommitted)
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotCommitted)
        }
    }

    fn persistent_table_catalog() -> (
        Arc<RwLock<ContainerCatalog>>,
        spacestorage_types::ContainerId,
    ) {
        use spacestorage_types::{ContainerSchema, Field, L3Model, StorageModeChoice, ValueDomain};
        let mut cat = ContainerCatalog::new();
        let id = cat
            .create(
                "ns",
                "t",
                L3Model::RelationalTable,
                false,
                Some(ContainerSchema {
                    fields: vec![
                        Field {
                            name: "id".into(),
                            domain: ValueDomain::Utf8,
                            nullable: false,
                        },
                        Field {
                            name: "v".into(),
                            domain: ValueDomain::Utf8,
                            nullable: true,
                        },
                    ],
                }),
                StorageModeChoice::Persistent,
            )
            .expect("persistent table");
        (Arc::new(RwLock::new(cat)), id)
    }

    #[test]
    fn a_persistent_write_through_the_blocking_executor_is_refused() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (catalog, _id) = persistent_table_catalog();
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hook_calls);
        catalog.write().unwrap().set_durable_hooks(
            Some(Arc::new(move |_id, _mode, _key, _bytes| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            None,
        );
        let engine = PlannerEngine::new(Arc::clone(&catalog))
            .with_commit(Arc::new(RecordingCommit::new(false, None)));
        let err = engine
            .execute_blocking(
                "ns",
                "t057-session",
                "postgresql",
                LogicalRequest::Mutate {
                    container: "t".into(),
                    op: "insert".into(),
                    sql: "INSERT INTO t VALUES ('1', 'a')".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .unwrap_err();
        assert!(
            matches!(&err, ExecError::NotSupported(message) if message == "commit_requires_async"),
            "expected NotSupported(commit_requires_async), got {err:?}"
        );
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            0,
            "the synchronous refusal must run no durable hook"
        );
        let id = spacestorage_types::container_id_for("ns", "t");
        assert!(catalog.read().unwrap().get(id, "1").unwrap().is_none());
    }

    #[test]
    fn failed_commit_leaves_the_projection_unchanged() {
        let (catalog, id) = persistent_table_catalog();
        catalog
            .write()
            .unwrap()
            .put(id, "1", br#"{"id":"1","v":"a"}"#.to_vec())
            .unwrap();
        let commit = Arc::new(RecordingCommit::new(true, None));
        let engine = PlannerEngine::new(Arc::clone(&catalog)).with_commit(commit.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let err = runtime
            .block_on(async {
                engine
                    .execute(
                        "ns",
                        "t059-failure",
                        "postgresql",
                        LogicalRequest::Mutate {
                            container: "t".into(),
                            op: "insert".into(),
                            sql: "INSERT INTO t VALUES ('2', 'b')".into(),
                        },
                        QueryOptions::default(),
                        CancelToken::new(),
                    )
                    .await
            })
            .expect_err("a failed commit must fail the write");
        assert!(err.to_string().contains("storage:injected"), "{err}");
        assert_eq!(commit.commit_requests().len(), 1);
        let cat = catalog.read().unwrap();
        assert!(
            cat.get(id, "2").unwrap().is_none(),
            "a failed commit must not project the row"
        );
        assert_eq!(
            cat.get(id, "1").unwrap(),
            Some(&br#"{"id":"1","v":"a"}"#[..]),
            "existing rows must stay unchanged"
        );
    }

    #[test]
    fn nonlocal_key_get_and_point_route_to_read_point() {
        use spacestorage_types::{L3Model, StorageModeChoice};
        let mut cat = ContainerCatalog::new();
        let id = cat
            .create(
                "ns",
                "kv",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        cat.put(id, "k", b"local-value".to_vec()).unwrap();
        let catalog = Arc::new(RwLock::new(cat));
        let commit = Arc::new(RecordingCommit::new(false, Some(b"remote-value".to_vec())));
        let engine = PlannerEngine::new(Arc::clone(&catalog)).with_commit(commit.clone());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");

        let local = runtime
            .block_on(engine.execute(
                "ns",
                "t059-local-get",
                "redis",
                LogicalRequest::KeyGet {
                    container: "kv".into(),
                    key: "k".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            ))
            .unwrap();
        assert_eq!(local.blob.as_deref(), Some(&b"local-value"[..]));
        assert!(
            commit.read_requests().is_empty(),
            "ONE/LOCAL_ONE reads stay on the local projection"
        );

        let mut quorum = QueryOptions::default();
        quorum.quorum_read = crate::options::Sourced::Session("QUORUM".into());
        let remote = runtime
            .block_on(engine.execute(
                "ns",
                "t059-quorum-get",
                "redis",
                LogicalRequest::KeyGet {
                    container: "kv".into(),
                    key: "k".into(),
                },
                quorum.clone(),
                CancelToken::new(),
            ))
            .unwrap();
        assert_eq!(remote.blob.as_deref(), Some(&b"remote-value"[..]));
        let reads = commit.read_requests();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].namespace, "ns");
        assert_eq!(reads[0].container, "kv");
        assert_eq!(reads[0].key, b"k".to_vec());
        assert_eq!(
            reads[0].level,
            Some(spacestorage_commit::QuorumLevel::Quorum)
        );

        let local_point = runtime
            .block_on(engine.execute(
                "ns",
                "t059-local-point",
                "redis",
                LogicalRequest::Point {
                    container: "kv".into(),
                    key: "k".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            ))
            .unwrap();
        assert_eq!(local_point.rows[0][1].as_deref(), Some("local-value"));
        assert_eq!(commit.read_requests().len(), 1);

        let remote_point = runtime
            .block_on(engine.execute(
                "ns",
                "t059-quorum-point",
                "redis",
                LogicalRequest::Point {
                    container: "kv".into(),
                    key: "k".into(),
                },
                quorum,
                CancelToken::new(),
            ))
            .unwrap();
        assert_eq!(remote_point.rows[0][1].as_deref(), Some("remote-value"));
        let reads = commit.read_requests();
        assert_eq!(reads.len(), 2);
        assert_eq!(
            reads[1].level,
            Some(spacestorage_commit::QuorumLevel::Quorum)
        );
    }
}
