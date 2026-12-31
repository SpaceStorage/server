//! Drive accepted `data_*` jobs against node catalog / storage (010 T058–T075).
//!
//! It also owns the scheduled time-series tick (`021` T151): the node's
//! `jobs { rollup … }` declarations are resolved against the Prometheus engine
//! registry and each engine runs one rollup tick plus the retention pass on the
//! async job tick. Both engine calls offload their work to the bounded blocking
//! pool and process only closed windows, so the tick itself never aggregates or
//! fsyncs on a Tokio worker.

use crate::Node;
use spacestorage_config::model::RollupJobDecl;
use spacestorage_handler_prometheus::EngineRegistry;
use spacestorage_migrate::{
    AuthzContext, BackupScope, BackupSpec, ContainerRef, JobId, JobKind, JobRecord, JobStatus,
    MigrateError, MigratePolicy, MigrationSpec, PlacementCheck, RestoreSpec, Strategy,
    TransformSpec, admit_dest_bytes, recheck_dest_bytes,
};
use spacestorage_placement::topology::NodeTopo;
use spacestorage_storage::{ContentStore, StorageMode};
use spacestorage_timeseries::{RetentionArgs, RollupTickOutcome};
use spacestorage_types::{L3Model, StorageModeChoice};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// How often the scheduled time-series tick runs (`021` T151).
pub const TIMESERIES_JOB_TICK: Duration = Duration::from_secs(30);

/// How often the single lifecycle executor runs (`023` T158).
pub const LIFECYCLE_TICK: Duration = Duration::from_secs(15);

/// Install drive + persist + dual-write hooks on a freshly built node.
pub fn install(node: &Arc<Node>) {
    let n = Arc::clone(node);
    node.jobs.set_drive_hook(Some(Arc::new(move |id| {
        let n2 = Arc::clone(&n);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    // T075: bump `08` job series on terminal states via JobService.
                    match drive_job(&n2, id).await {
                        Ok(()) => {
                            let _ = n2.jobs.complete(id);
                        }
                        Err(e) => {
                            let _ = n2.jobs.fail(id, &e);
                        }
                    }
                });
            }
            Err(_) => {
                tracing::debug!(job_id = %id, "job drive deferred: no tokio runtime");
            }
        }
    })));

    let n = Arc::clone(node);
    node.jobs
        .set_persist_hook(Some(Arc::new(move |job| persist_job_record(&n, job))));

    // Dual-write interceptor (T067/T069, `030` T029): mapped target apply at write
    // quorum before the source ack.
    //
    // The commit moved out from under the catalog lock, so this hook is a gate
    // only: a live or paused window makes the synchronous `put` refuse instead of
    // acking a source write whose target was never committed. The supported path
    // is [`commit_dual_write`], which commits the target and only then projects
    // the source (`030` FR-019).
    {
        let jobs = Arc::clone(&node.jobs);
        if let Ok(mut cat) = node.catalog.write() {
            cat.set_write_interceptor(Some(Arc::new(move |_cat, source_id, _key, _value| {
                if jobs.dual.writes_paused(source_id) {
                    return Err("source writes while offline migration runs".into());
                }
                if jobs.dual.get(source_id).is_some() {
                    return Err("dual_write_requires_async_commit".into());
                }
                Ok(())
            })));
        }
    }

    // Hydrate jobs from controlplane when a runtime is already available.
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let n = Arc::clone(node);
        handle.spawn(async move {
            hydrate_from_controlplane(&n).await;
        });
    }
}

/// The report of one container's scheduled time-series pass (`021` T151).
#[derive(Debug, Clone, PartialEq)]
pub struct TimeseriesJobReport {
    pub name: String,
    pub container: String,
    pub rollup: Option<RollupTickOutcome>,
    pub retention: Option<String>,
    pub error: Option<String>,
}

/// Start the node's scheduled time-series tick (`021` T151).
///
/// The tick is skipped entirely when `jobs.enabled` is off, so a first-binary
/// configuration never starts a background writer it did not ask for.
pub fn spawn_timeseries_job_tick(node: Arc<Node>, engines: EngineRegistry) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("timeseries job tick deferred: no tokio runtime");
        return;
    };
    handle.spawn(async move {
        let mut interval = tokio::time::interval(TIMESERIES_JOB_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let node_now = Arc::clone(&node);
            let report = run_timeseries_job_tick(node_now.as_ref(), &engines).await;
            for entry in report {
                match (&entry.error, &entry.rollup) {
                    (Some(error), _) => tracing::warn!(
                        job = %entry.name,
                        container = %entry.container,
                        error = %error,
                        "timeseries job tick failed"
                    ),
                    (None, Some(outcome)) => tracing::debug!(
                        job = %entry.name,
                        container = %entry.container,
                        rules = outcome.rules_run,
                        windows = outcome.windows,
                        materialized = outcome.materialized,
                        "timeseries job tick"
                    ),
                    (None, None) => {}
                }
            }
        }
    });
}

/// Keep the daemon time-series registry aligned with catalog containers.
pub fn spawn_timeseries_reconcile(node: Arc<Node>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("timeseries reconcile deferred: no tokio runtime");
        return;
    };
    handle.spawn(async move {
        let mut interval = tokio::time::interval(TIMESERIES_JOB_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = node.timeseries.reconcile().await {
                tracing::warn!(%error, "timeseries reconcile failed");
            }
        }
    });
}

/// How often the MongoDB TTL sweep runs (`026` T069).
pub const MONGODB_TTL_TICK: Duration = Duration::from_secs(30);

/// Start the background MongoDB TTL pass (`026` T069).
///
/// Every document whose TTL index instant has passed is deleted from the
/// catalog together with its index entries. Visibility never waits for this
/// tick: `find` and `aggregate` already hide expired rows, so the sweep only
/// reclaims storage. It is cancelled with the node.
pub fn spawn_mongodb_ttl_tick(node: Arc<Node>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("mongodb ttl tick deferred: no tokio runtime");
        return;
    };
    let cancel = node.cancel.clone();
    handle.spawn(async move {
        let mut interval = tokio::time::interval(MONGODB_TTL_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0);
            let catalog = Arc::clone(&node.catalog);
            let commit = node
                .commit
                .read()
                .ok()
                .and_then(|guard| guard.as_ref().map(Arc::clone));
            let removed = if let Some(commit) = commit {
                spacestorage_query::document_scan::sweep_expired_committed(
                    &catalog, commit, now, "QUORUM",
                )
                .await
            } else {
                match catalog.write() {
                    Ok(mut cat) => {
                        spacestorage_query::document_scan::sweep_expired_by_namespace(&mut cat, now)
                    }
                    Err(poisoned) => {
                        let mut cat = poisoned.into_inner();
                        spacestorage_query::document_scan::sweep_expired_by_namespace(&mut cat, now)
                    }
                }
            };
            let total: usize = removed.iter().map(|(_, count)| *count).sum();
            for (namespace, count) in removed {
                spacestorage_handler_mongodb::handler::record_ttl_deletes(&namespace, count as u64);
            }
            if total > 0 {
                tracing::debug!(removed = total, "mongodb ttl sweep");
            }
        }
    });
}

/// Start the node's single lifecycle executor (`023` T158).
///
/// The tick resolves the cluster leader from the control plane and passes its
/// identity only when this node owns the cluster primary. `crates/search` never
/// links the control plane, so a node that is not the primary always calls the
/// tick with `None` and the engine performs no lifecycle work.
pub fn spawn_lifecycle_tick(node: Arc<Node>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::debug!("lifecycle tick deferred: no tokio runtime");
        return;
    };
    let cancel = node.cancel.clone();
    handle.spawn(async move {
        let mut interval = tokio::time::interval(LIFECYCLE_TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            let Some(engine) = node.search.clone() else {
                continue;
            };
            let leader = lifecycle_leader(&node, engine.node_id()).await;
            match engine.run_lifecycle_tick(leader.as_deref()).await {
                Ok(report) if report.leader => {
                    if report.applied > 0 || !report.errors.is_empty() {
                        tracing::debug!(
                            applied = report.applied,
                            errors = report.errors.len(),
                            "lifecycle tick"
                        );
                    }
                    for error in &report.errors {
                        tracing::warn!(error = %error, "lifecycle tick failed");
                    }
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(error = %error, "lifecycle tick failed"),
            }
        }
    });
}

/// The leader identity to hand the lifecycle executor, or `None` when this node
/// is not the cluster primary.
async fn lifecycle_leader(node: &Node, node_id: &str) -> Option<String> {
    let cp = node.controlplane.read().await.clone()?;
    let view = cp.controllers_view().await;
    (view.cluster_primary == Some(cp.node_id)).then(|| node_id.to_string())
}

/// Run one scheduled pass over every declared container (`021` T151).
///
/// Each engine runs its own rollup rules — only closed windows — and then the
/// retention pass. A container that is not registered is reported, not silently
/// skipped, so an operator can see a `jobs rollup` declaration with no engine.
pub async fn run_timeseries_job_tick(
    node: &Node,
    engines: &EngineRegistry,
) -> Vec<TimeseriesJobReport> {
    let declarations = {
        let cfg = node.config.load();
        if !cfg.jobs.enabled {
            return Vec::new();
        }
        cfg.jobs.rollups.clone()
    };
    run_engine_job_tick(engines, &declarations).await
}

/// The engine-only half of the tick, so it is testable without a `Node`.
pub async fn run_engine_job_tick(
    engines: &EngineRegistry,
    declarations: &[RollupJobDecl],
) -> Vec<TimeseriesJobReport> {
    let mut reports = Vec::with_capacity(declarations.len());
    let mut seen = std::collections::BTreeSet::new();
    for declaration in declarations {
        // One pass per container, even when several rollup rules live in it.
        if !seen.insert(declaration.container.clone()) {
            continue;
        }
        let mut report = TimeseriesJobReport {
            name: declaration.name.clone(),
            container: declaration.container.clone(),
            rollup: None,
            retention: None,
            error: None,
        };
        let Some(engine) = engines.get(&declaration.container) else {
            report.error = Some(format!(
                "timeseries_container: '{}' is declared by jobs rollup '{}' but is not registered",
                declaration.container, declaration.name
            ));
            reports.push(report);
            continue;
        };
        match engine.run_rollup_tick().await {
            Ok(outcome) => report.rollup = Some(outcome),
            Err(error) => {
                report.error = Some(error.to_string());
                reports.push(report);
                continue;
            }
        }
        // The retention pass runs on the same tick, off the worker pool.
        match engine
            .retention_apply(RetentionArgs { expire_ttl: true })
            .await
        {
            Ok(outcome) => {
                report.retention = Some(format!(
                    "dropped_parts={} rewritten_parts={} ttl_expired={}",
                    outcome.dropped_parts, outcome.ttl_rewritten_parts, outcome.ttl_expired_samples
                ))
            }
            Err(error) => report.error = Some(error.to_string()),
        }
        reports.push(report);
    }
    reports
}

/// Commit the mapped target of one dual-write source write, then project the
/// source row (`030` FR-019, T019/T029).
///
/// The order is the requirement: the target commit runs **first**, on the commit
/// service, with no catalog lock held across the `.await`; the source projection
/// happens only after that commit returned `Ok`. A failed or missing target
/// commit leaves the source unprojected, so no client can be acked for it.
///
/// Returns the dual-write sequence when a window was live, `None` for a plain
/// write (which is still projected).
pub async fn commit_dual_write(
    dual: &spacestorage_migrate::DualWriteRegistry,
    catalog: &std::sync::RwLock<spacestorage_types::ContainerCatalog>,
    service: &dyn spacestorage_commit::CommitService,
    source_id: Uuid,
    key: &[u8],
    value: &[u8],
) -> Result<Option<u64>, MigrateError> {
    let prepared = dual.prepare_source_write(source_id, key, value)?;
    let Some(prepared) = prepared else {
        project_source_rows(catalog, source_id, key, value)?;
        return Ok(None);
    };

    // Resolve the target names from committed metadata, then drop the read guard
    // before dialing: the lock must not be held across the commit.
    let target = {
        let cat = catalog
            .read()
            .map_err(|e| MigrateError::Io(e.to_string()))?;
        cat.list()
            .find(|c| c.id == prepared.target_id)
            .map(|c| (c.namespace.as_str().to_owned(), c.name.as_str().to_owned()))
    };
    let Some((namespace, container)) = target else {
        return Err(MigrateError::InvalidState);
    };

    let request = spacestorage_commit::CommitRequest {
        namespace,
        container,
        key: prepared.key.clone(),
        mutation: spacestorage_commit::Mutation::Put(prepared.value.clone()),
        // The product write default comes from the committed view, not a constant.
        level: None,
        // Token / expected-version semantics land in phase 9.
        idempotency: None,
        expected: None,
        leadership: None,
    };
    service.commit(request).await.map_err(|e| {
        MigrateError::Io(format!(
            "dual-write target commit failed for job {}: {e}",
            prepared.job_id
        ))
    })?;

    let seq = prepared.seq;
    dual.complete_source_write(source_id, prepared);
    project_source_rows(catalog, source_id, key, value)?;
    Ok(Some(seq))
}

/// Node-side dual-write entry point: resolve the commit service, commit the
/// target, and pause the owning job when that commit fails.
///
/// A node without a commit service (first-binary profile) has no control plane,
/// so it can hold no dual window; the write is projected locally exactly as
/// before.
pub async fn commit_dual_source_write(
    node: &Arc<Node>,
    source_id: Uuid,
    key: &[u8],
    value: &[u8],
) -> Result<Option<u64>, MigrateError> {
    let service = node.commit.read().ok().and_then(|s| s.clone());
    let Some(service) = service else {
        let mut cat = node
            .catalog
            .write()
            .map_err(|e| MigrateError::Io(e.to_string()))?;
        cat.put_committed(source_id, key, value, false)
            .map_err(|e| MigrateError::Io(e.to_string()))?;
        return Ok(None);
    };
    let dual = node.jobs.dual.clone();
    match commit_dual_write(
        &dual,
        &node.catalog,
        service.as_ref(),
        source_id,
        key,
        value,
    )
    .await
    {
        Ok(seq) => Ok(seq),
        Err(e) => {
            if let Some(window) = dual.get(source_id) {
                let _ = node.jobs.pause_with_error(window.job_id, &e);
            }
            Err(e)
        }
    }
}

/// Install one already-durable row as a projection only (`030` FR-019).
fn project_source_rows(
    catalog: &std::sync::RwLock<spacestorage_types::ContainerCatalog>,
    id: Uuid,
    key: &[u8],
    value: &[u8],
) -> Result<(), MigrateError> {
    let mut cat = catalog
        .write()
        .map_err(|e| MigrateError::Io(e.to_string()))?;
    cat.put_committed(id, key, value, false)
        .map_err(|e| MigrateError::Io(e.to_string()))
}

/// Project a set of already-durable rows onto a container (`030` FR-019).
///
/// This is the job-driver materialization seam and replaces the `replace_rows`
/// bulk install: the bytes were made durable by the copy worker / runner, so the
/// projection runs no durable hook, allocates no version, and cannot be refused
/// as an uncommitted put. It is deliberately public so the anti-regression guard
/// (`030` T020) can assert it leaves the uncommitted-put counter untouched.
pub fn materialize_rows(
    cat: &mut spacestorage_types::ContainerCatalog,
    target_id: Uuid,
    rows: impl IntoIterator<Item = (String, Vec<u8>)>,
) {
    for (key, value) in rows {
        let _ = cat.put_committed(target_id, key.as_bytes(), &value, false);
    }
}

async fn hydrate_from_controlplane(node: &Arc<Node>) {
    let cp = node.controlplane.read().await;
    let Some(cp) = cp.as_ref() else {
        return;
    };
    let snap = cp.cluster_snapshot();
    let mut loaded = Vec::new();
    for (_id, v) in snap.data_jobs {
        if let Ok(job) = serde_json::from_value::<JobRecord>(v) {
            loaded.push(job);
        }
    }
    if !loaded.is_empty() {
        node.jobs.store.load_all(loaded);
    }
}

fn persist_job_record(node: &Node, job: &JobRecord) -> Result<(), String> {
    // Constitution II / T066: fsync on blocking pool; await 006 append before return.
    let prefer_cluster = spacestorage_migrate::JobStore::prefers_cluster_log(job);
    let job_json = serde_json::to_value(job).map_err(|e| e.to_string())?;
    let ns_name = job
        .body
        .get("source")
        .and_then(|s| s.get("namespace"))
        .and_then(|n| n.as_str())
        .unwrap_or("default")
        .to_string();
    let jsonl_dir = node
        .config
        .load()
        .storage_data_dir
        .clone()
        .map(PathBuf::from);

    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| {
            handle.block_on(persist_job_record_async(
                node,
                prefer_cluster,
                job_json,
                ns_name,
                jsonl_dir,
            ))
        }),
        Err(_) => {
            if let Some(dir) = jsonl_dir {
                append_jobs_jsonl_blocking(&dir.join("data_jobs.jsonl"), &job_json.to_string())?;
            }
            Ok(())
        }
    }
}

async fn persist_job_record_async(
    node: &Node,
    prefer_cluster: bool,
    job_json: serde_json::Value,
    ns_name: String,
    jsonl_dir: Option<PathBuf>,
) -> Result<(), String> {
    if let Some(dir) = jsonl_dir {
        let path = dir.join("data_jobs.jsonl");
        let line = job_json.to_string();
        tokio::task::spawn_blocking(move || append_jobs_jsonl_blocking(&path, &line))
            .await
            .map_err(|e| e.to_string())??;
    }

    // T074: do not swallow `006` append failures — surface as StateUnreadable to start/resume.
    if prefer_cluster {
        let guard = node.controlplane.read().await;
        if let Some(cp) = guard.as_ref() {
            cp.append_cluster(spacestorage_controlplane::ClusterOp::UpsertDataJob {
                job: job_json,
            })
            .await
            .map_err(|e| format!("StateUnreadable: {e}"))?;
        }
    } else {
        let guard = node.controlplane.read().await;
        if let Some(cp) = guard.as_ref() {
            let snap = cp.cluster_snapshot();
            if let Some(ns) = snap.namespaces.values().find(|n| n.name == ns_name) {
                let ns_id = ns.id;
                let body = serde_json::json!({"op":"upsert_data_job","job": job_json});
                cp.append_namespace(ns_id, body)
                    .await
                    .map_err(|e| format!("StateUnreadable: {e}"))?;
            }
        }
    }
    Ok(())
}

fn append_jobs_jsonl_blocking(path: &std::path::Path, line: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    Ok(())
}

/// Build `04` placement check from membership + config (T068).
async fn placement_check_for(node: &Node) -> PlacementCheck {
    let cfg = node.config.load();
    let ladder = if cfg.cluster.topology_ladder.is_empty() {
        vec!["az".into()]
    } else {
        cfg.cluster.topology_ladder.clone()
    };
    let available_drives: Vec<String> = cfg.storage.drives.iter().map(|d| d.id.clone()).collect();

    let mut candidates = Vec::new();
    if let Some(m) = node.membership.read().await.as_ref() {
        if let Some(view) = m.view_snapshot() {
            for rec in view.replica_targets() {
                candidates.push(NodeTopo {
                    name: rec.node_name.clone(),
                    labels: rec.labels.clone(),
                    quorum_domain: rec.quorum_domain.clone(),
                    no_tenant_data: false,
                });
            }
        }
    }
    if candidates.is_empty() {
        candidates.push(NodeTopo {
            name: cfg.node_name.clone(),
            labels: if cfg.labels.is_empty() {
                BTreeMap::from([("az".into(), "local".into())])
            } else {
                cfg.labels.clone()
            },
            quorum_domain: cfg
                .cluster
                .quorum_domain
                .clone()
                .unwrap_or_else(|| "default".into()),
            no_tenant_data: false,
        });
    }

    let rf = candidates.len().max(1) as u32;
    PlacementCheck {
        candidates,
        topology_ladder: ladder,
        replication_factor: rf.min(3),
        anti_affinity_keys: vec![],
        available_drives,
    }
}

pub async fn drive_job(node: &Arc<Node>, id: JobId) -> Result<(), MigrateError> {
    let job = node.jobs.status(id)?;
    if matches!(job.status, JobStatus::Completed | JobStatus::Failed) {
        return Ok(());
    }
    if node.jobs.is_cancel_requested(id) {
        return Err(MigrateError::Cancelled);
    }
    match job.kind {
        JobKind::DataMigration => drive_migrate(node, job).await,
        JobKind::DataTransformation => drive_transform(node, job).await,
        JobKind::DataBackup => drive_backup(node, job).await,
        JobKind::DataRestore => drive_restore(node, job).await,
    }
}

async fn drive_migrate(node: &Arc<Node>, job: JobRecord) -> Result<(), MigrateError> {
    let spec: MigrationSpec =
        serde_json::from_value(job.body.clone()).map_err(|e| MigrateError::Io(e.to_string()))?;
    let placement = placement_check_for(node).await;
    spec.validate_destination_placement(&placement)?;
    let (source_id, rows, names, mut content, source_bytes) = snapshot_source(node, &spec.source)?;
    let source_head = job
        .progress
        .last_source_seq
        .or(job.progress.last_applied_source_seq)
        .unwrap_or(rows.len() as u64)
        .max(1);
    let runner = node.jobs.migrate_runner_with_placement(placement);
    // T070: read destination namespace quota from `07` at start.
    let quota = admit_dest_bytes(&node.jobs.tenancy, spec.dest_ns(), source_bytes)?;
    let mut names = names;
    let done = match job.strategy {
        Strategy::Offline => runner.run_offline(
            job,
            &spec,
            source_id,
            &rows,
            source_head,
            &mut names,
            &mut content,
            quota,
            source_bytes,
        )?,
        Strategy::Snapshot => {
            // T072: invoke 013 snapshot of source + restore into destination (no dual-write).
            let meta = {
                let cat = node
                    .catalog
                    .read()
                    .map_err(|e| MigrateError::Io(e.to_string()))?;
                let c = cat
                    .describe(&spec.source.namespace, &spec.source.container)
                    .map_err(|_| MigrateError::NotFound)?;
                spacestorage_backup::ContainerSnapshotMeta {
                    id: c.id,
                    namespace: c.namespace.as_str().into(),
                    name: c.name.as_str().into(),
                    type_name: c.model.machine_name().into(),
                    mode: format!("{:?}", c.mode).to_ascii_lowercase(),
                    key_ref: None,
                }
            };
            let engine = {
                let g = node.storage.read().await;
                g.clone()
                    .ok_or_else(|| MigrateError::Io("storage engine not open".into()))?
            };
            let data_dir = node
                .config
                .load()
                .storage_data_dir
                .clone()
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    node.config_path
                        .parent()
                        .unwrap_or(std::path::Path::new("."))
                        .join("data")
                });
            // Re-check quota immediately before cutover materialisation.
            let quota = recheck_dest_bytes(&node.jobs.tenancy, spec.dest_ns(), source_bytes)?;
            let done = runner
                .run_snapshot(
                    job,
                    &spec,
                    source_id,
                    meta,
                    &mut names,
                    &engine,
                    data_dir,
                    quota,
                    source_bytes,
                )
                .await?;
            // Pull restored dest rows from the engine into the local content map for catalog publish.
            if let Some(((_, _), tid)) = names
                .iter()
                .find(|((ns, name), _)| *ns == spec.dest_ns() && *name == spec.dest_public_name())
            {
                let exported = engine.content.read().await.export_durable(*tid);
                content.register_mode(*tid, StorageMode::Persistent);
                for (k, v) in exported {
                    content.put(*tid, k, v);
                }
            }
            done
        }
        Strategy::Live => {
            let quota = recheck_dest_bytes(&node.jobs.tenancy, spec.dest_ns(), source_bytes)
                .unwrap_or(quota);
            runner.run_live(
                job,
                &spec,
                source_id,
                &rows,
                source_head,
                &mut names,
                &mut content,
                quota,
                source_bytes,
            )?
        }
    };
    let dest_key = (spec.dest_ns().to_string(), spec.dest_public_name());
    let target_id = names.get(&dest_key).copied();
    if let Some(tid) = target_id {
        // Absorb any pending dual-writes that landed after the runner's last drain.
        for (k, v) in node.jobs.dual.take_pending(tid) {
            content.put(tid, k, v);
        }
    }
    apply_name_content_to_catalog(node, &spec.source, &names, &content, &spec)?;
    // T078: unregister only after the target is published (no-op when no window, e.g. snapshot).
    let leftover = node.jobs.dual.unregister(source_id);
    if let Some(tid) = target_id {
        merge_leftover_into_catalog(node, tid, leftover)?;
    }
    let _ = done;
    Ok(())
}

async fn drive_transform(node: &Arc<Node>, job: JobRecord) -> Result<(), MigrateError> {
    let spec: TransformSpec =
        serde_json::from_value(job.body.clone()).map_err(|e| MigrateError::Io(e.to_string()))?;
    let job_id = job.id;
    let (source_id, rows, names, mut content, source_bytes) = snapshot_source(node, &spec.source)?;
    let source_head = job
        .progress
        .last_applied_source_seq
        .unwrap_or(rows.len() as u64)
        .max(1);
    let runner = node.jobs.transform_runner();
    let mut names = names;
    // T070: quota at transform start; T077 re-reads grown size + `07` inside runner before swap.
    let quota = admit_dest_bytes(&node.jobs.tenancy, &spec.source.namespace, source_bytes)?;
    let done = runner.run(
        job,
        &spec,
        source_id,
        &rows,
        source_head,
        &mut names,
        &mut content,
        quota,
        source_bytes,
    )?;
    let Some(target_id) = transform_publish_target_id(&spec, &names, source_id, job_id) else {
        let _ = node.jobs.dual.unregister(source_id);
        return Err(MigrateError::InvalidState);
    };
    for (k, v) in node.jobs.dual.take_pending(target_id) {
        content.put(target_id, k, v);
    }
    // Publish only the transform target; retain_source rebinds without wiping rows (T078).
    apply_transform_to_catalog(node, &spec, &names, &content, source_id, target_id)?;
    // T078: unregister only after catalog publish so a source ack cannot miss the swap.
    let leftover = node.jobs.dual.unregister(source_id);
    merge_leftover_into_catalog(node, target_id, leftover)?;
    let _ = done;
    Ok(())
}

async fn drive_backup(node: &Arc<Node>, job: JobRecord) -> Result<(), MigrateError> {
    let mut spec: BackupSpec = serde_json::from_value(job.body.clone()).unwrap_or(BackupSpec {
        scope: BackupScope::Namespace {
            name: "default".into(),
        },
        pitr: false,
        containers: vec![],
        available_key_refs: vec![],
    });
    if spec.containers.is_empty() {
        let cat = node
            .catalog
            .read()
            .map_err(|e| MigrateError::Io(e.to_string()))?;
        for c in cat.list() {
            let include = match &spec.scope {
                BackupScope::Namespace { name } => c.namespace.as_str() == name,
                BackupScope::Container {
                    namespace,
                    container,
                } => c.namespace.as_str() == namespace && c.name.as_str() == container,
            };
            if include {
                spec.containers
                    .push(spacestorage_backup::ContainerSnapshotMeta {
                        id: c.id,
                        namespace: c.namespace.as_str().into(),
                        name: c.name.as_str().into(),
                        type_name: c.model.machine_name().into(),
                        mode: format!("{:?}", c.mode).to_ascii_lowercase(),
                        key_ref: None,
                    });
            }
        }
    }
    let engine = {
        let g = node.storage.read().await;
        g.clone()
            .ok_or_else(|| MigrateError::Io("storage engine not open".into()))?
    };
    let data_dir = node
        .config
        .load()
        .storage_data_dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            node.config_path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join("data")
        });
    let orch = node.jobs.backup_orchestrator();
    orch.run_backup(
        job,
        &spec,
        &engine,
        data_dir,
        &AuthzContext::cluster_admin(),
    )
    .await?;
    Ok(())
}

async fn drive_restore(node: &Arc<Node>, job: JobRecord) -> Result<(), MigrateError> {
    let spec: RestoreSpec =
        serde_json::from_value(job.body.clone()).map_err(|e| MigrateError::Io(e.to_string()))?;
    let engine = {
        let g = node.storage.read().await;
        g.clone()
            .ok_or_else(|| MigrateError::Io("storage engine not open".into()))?
    };
    let data_dir = node
        .config
        .load()
        .storage_data_dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            node.config_path
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join("data")
        });
    let orch = node.jobs.backup_orchestrator();
    orch.run_restore(
        job,
        &spec,
        &engine,
        data_dir,
        &AuthzContext::cluster_admin(),
    )
    .await?;
    Ok(())
}

fn snapshot_source(
    node: &Node,
    source: &ContainerRef,
) -> Result<
    (
        Uuid,
        HashMap<Vec<u8>, Vec<u8>>,
        HashMap<(String, String), Uuid>,
        ContentStore,
        u64,
    ),
    MigrateError,
> {
    let cat = node
        .catalog
        .read()
        .map_err(|e| MigrateError::Io(e.to_string()))?;
    let c = cat
        .describe(&source.namespace, &source.container)
        .map_err(|_| MigrateError::NotFound)?;
    let source_id = c.id;
    let mut rows = HashMap::new();
    let mut bytes = 0u64;
    for k in cat.keys(source_id).unwrap_or_default() {
        if let Ok(Some(v)) = cat.get(source_id, &k) {
            bytes += (k.len() + v.len()) as u64;
            rows.insert(k.into_bytes(), v.to_vec());
        }
    }
    let mut names = HashMap::new();
    for c in cat.list() {
        names.insert((c.namespace.as_str().into(), c.name.as_str().into()), c.id);
    }
    let mut content = ContentStore::default();
    for c in cat.list() {
        content.register_mode(c.id, StorageMode::Persistent);
        if let Ok(keys) = cat.keys(c.id) {
            for k in keys {
                if let Ok(Some(v)) = cat.get(c.id, &k) {
                    content.put(c.id, k.into_bytes(), v.to_vec());
                }
            }
        }
    }
    Ok((source_id, rows, names, content, bytes))
}

fn apply_name_content_to_catalog(
    node: &Node,
    source: &ContainerRef,
    names: &HashMap<(String, String), Uuid>,
    content: &ContentStore,
    spec: &MigrationSpec,
) -> Result<(), MigrateError> {
    let mut cat = node
        .catalog
        .write()
        .map_err(|e| MigrateError::Io(e.to_string()))?;
    let dest_key = (spec.dest_ns().to_string(), spec.dest_public_name());
    let Some(&target_id) = names.get(&dest_key) else {
        return Ok(());
    };
    if cat.describe(&dest_key.0, &dest_key.1).is_err() {
        let _ = cat.restore_container(
            target_id,
            dest_key.0.clone(),
            dest_key.1.clone(),
            L3Model::KvStore,
            StorageModeChoice::Persistent,
            None,
        );
    }
    let exported = content.export_durable(target_id);
    let mut rowmap = HashMap::new();
    for (k, v) in exported {
        rowmap.insert(String::from_utf8_lossy(&k).into_owned(), v);
    }
    // Replay, not a write: the copy worker already appended the target's rows
    // durably, so this installs the projection only (`030` FR-019).
    materialize_rows(&mut cat, target_id, rowmap);
    if matches!(spec.policy, MigratePolicy::Move) {
        let _ = cat.drop_container(&source.namespace, &source.container);
    }
    Ok(())
}

/// Target id the transform runner published into `names` (swap → public source name).
fn transform_publish_target_id(
    spec: &TransformSpec,
    names: &HashMap<(String, String), Uuid>,
    live_source_id: Uuid,
    job_id: Uuid,
) -> Option<Uuid> {
    if spec.swap {
        names
            .get(&(spec.source.namespace.clone(), spec.source.container.clone()))
            .copied()
            .filter(|id| *id != live_source_id)
    } else {
        let new_name = spec.new_name.clone().unwrap_or_else(|| {
            format!("{}_xf_{}", spec.source.container, &job_id.to_string()[..8])
        });
        names
            .get(&(spec.source.namespace.clone(), new_name))
            .copied()
    }
}

fn merge_leftover_into_catalog(
    node: &Node,
    target_id: Uuid,
    leftover: HashMap<Vec<u8>, Vec<u8>>,
) -> Result<(), MigrateError> {
    if leftover.is_empty() {
        return Ok(());
    }
    let mut cat = node
        .catalog
        .write()
        .map_err(|e| MigrateError::Io(e.to_string()))?;
    // The buffer only ever holds rows whose target commit already returned `Ok`
    // (the interceptor buffers after the commit), so this is the projection of
    // committed bytes, not a write (`030` FR-019).
    for (k, v) in leftover {
        cat.put_committed(target_id, &k, &v, false)
            .map_err(|e| MigrateError::Io(e.to_string()))?;
    }
    Ok(())
}

fn apply_transform_to_catalog(
    node: &Node,
    spec: &TransformSpec,
    names: &HashMap<(String, String), Uuid>,
    content: &ContentStore,
    live_source_id: Uuid,
    target_id: Uuid,
) -> Result<(), MigrateError> {
    let mut cat = node
        .catalog
        .write()
        .map_err(|e| MigrateError::Io(e.to_string()))?;

    // T078: publish only the transform target. `names` still holds every pre-job container
    // from `snapshot_source`; never project those unrelated ids from the snapshot.
    if spec.swap {
        if spec.retain_source {
            // Rebind previous under `<old>__pre_transform_<job_id>` without drop_container
            // deleting that id's rows.
            if let Some(((ns, retain_name), _)) =
                names.iter().find(|(_, id)| **id == live_source_id)
            {
                if cat
                    .describe(&spec.source.namespace, &spec.source.container)
                    .is_ok()
                {
                    cat.rename_container(
                        &spec.source.namespace,
                        &spec.source.container,
                        retain_name,
                    )
                    .map_err(|e| match e {
                        spacestorage_types::TypeError::AlreadyExists => MigrateError::NameExists {
                            container: format!("{}.{}", spec.source.namespace, retain_name),
                        },
                        other => MigrateError::Io(other.to_string()),
                    })?;
                } else if cat.describe(ns, retain_name).is_err() {
                    let _ = cat.restore_container(
                        live_source_id,
                        ns.clone(),
                        retain_name.clone(),
                        L3Model::KvStore,
                        StorageModeChoice::Persistent,
                        None,
                    );
                }
            }
        } else {
            let _ = cat.drop_container(&spec.source.namespace, &spec.source.container);
        }
        let ns = &spec.source.namespace;
        let name = &spec.source.container;
        if cat.describe(ns, name).is_err() {
            let _ = cat.restore_container(
                target_id,
                ns.clone(),
                name.clone(),
                L3Model::KvStore,
                StorageModeChoice::Persistent,
                None,
            );
        }
    } else if let Some(((ns, name), _)) = names.iter().find(|(_, id)| **id == target_id) {
        if cat.describe(ns, name).is_err() {
            let _ = cat.restore_container(
                target_id,
                ns.clone(),
                name.clone(),
                L3Model::KvStore,
                StorageModeChoice::Persistent,
                None,
            );
        }
    }

    let exported = content.export_durable(target_id);
    let mut rowmap = HashMap::new();
    for (k, v) in exported {
        rowmap.insert(String::from_utf8_lossy(&k).into_owned(), v);
    }
    // Replay of content the copy path already made durable; non-acknowledging.
    materialize_rows(&mut cat, target_id, rowmap);
    Ok(())
}

#[cfg(test)]
mod dual_write_ordering {
    use super::*;
    use async_trait::async_trait;
    use spacestorage_commit::{
        CommitError, CommitRequest, CommitService, Committed, CommittedVersion, Interim, Mutation,
        ReadRequest, ReadResult, ReplicaView,
    };
    use spacestorage_migrate::{DualWriteRegistry, DualWriteWindow, JobId};
    use spacestorage_placement::QuorumLevel;
    use spacestorage_types::{ContainerCatalog, IdempotencyToken};
    use std::sync::Mutex;

    /// A commit service that records what the target commit saw.
    ///
    /// The whole point of the case is ordering, so the stub looks at the source
    /// catalog *inside* `commit`: if the source row is already there, the code
    /// projected before committing, and if the catalog lock is still held the
    /// source write never left the lock (`Err(())`, not a deadlock).
    struct RecordingService {
        catalog: Arc<std::sync::RwLock<ContainerCatalog>>,
        source_id: Uuid,
        source_key: String,
        outcome: Result<(), CommitError>,
        commits: Mutex<Vec<CommitRequest>>,
        observed: Mutex<Vec<Result<Option<Vec<u8>>, ()>>>,
        reads: Mutex<Vec<ReadRequest>>,
    }

    impl RecordingService {
        fn new(
            catalog: Arc<std::sync::RwLock<ContainerCatalog>>,
            source_id: Uuid,
            outcome: Result<(), CommitError>,
        ) -> Self {
            Self {
                catalog,
                source_id,
                source_key: "k".into(),
                outcome,
                commits: Mutex::new(Vec::new()),
                observed: Mutex::new(Vec::new()),
                reads: Mutex::new(Vec::new()),
            }
        }

        fn commits(&self) -> Vec<CommitRequest> {
            self.commits.lock().unwrap().clone()
        }

        fn observed(&self) -> Vec<Result<Option<Vec<u8>>, ()>> {
            self.observed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CommitService for RecordingService {
        async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
            let seen = match self.catalog.try_read() {
                Ok(cat) => Ok(cat
                    .get(self.source_id, &self.source_key)
                    .ok()
                    .flatten()
                    .map(|v| v.to_vec())),
                Err(_) => Err(()),
            };
            self.observed.lock().unwrap().push(seen);
            let container_id = Uuid::from_u128(3);
            let key = req.key.clone();
            self.commits.lock().unwrap().push(req);
            match &self.outcome {
                Err(e) => Err(e.clone()),
                Ok(()) => Ok(Committed {
                    container_id,
                    key,
                    version: CommittedVersion {
                        op_id: Uuid::from_u128(11),
                        hlc: spacestorage_clocks::HlcStamp {
                            domain_id: "lab".into(),
                            physical_micros: 1_700_000_000_000_000,
                            logical: 0,
                            node_id: Uuid::from_u128(1),
                        },
                        tombstone: false,
                        token: None,
                    },
                    durable_acks: 3,
                    required: 2,
                    non_durable_acks: 0,
                    applied_level: QuorumLevel::Two,
                    crash_durable: true,
                    interim: Interim::None,
                    idempotent_replay: false,
                    attempts: 1,
                }),
            }
        }

        async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError> {
            self.reads.lock().unwrap().push(req);
            Err(CommitError::ContainerNotCommitted)
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<ReplicaView, CommitError> {
            Err(CommitError::ContainerNotCommitted)
        }

        async fn create_container(
            &self,
            _def: spacestorage_types::ContainerDefinitionRecord,
        ) -> Result<Uuid, CommitError> {
            Err(CommitError::ContainerNotCommitted)
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), CommitError> {
            Err(CommitError::ContainerNotCommitted)
        }
    }

    struct Fixture {
        catalog: Arc<std::sync::RwLock<ContainerCatalog>>,
        dual: DualWriteRegistry,
        source_id: Uuid,
        target_id: Uuid,
        job_id: JobId,
    }

    /// A source container with a live dual window pointing at a target.
    fn fixture() -> Fixture {
        let mut cat = ContainerCatalog::new();
        let source_id = cat
            .create(
                "acme",
                "kv",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .expect("source");
        let target_id = cat
            .create(
                "acme",
                "kv_target",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .expect("target");
        let dual = DualWriteRegistry::new();
        let job_id = Uuid::now_v7();
        dual.register(DualWriteWindow {
            container_id: source_id,
            job_id,
            install_seq: 1,
            target_id,
            rewrite: None,
        })
        .expect("window");
        Fixture {
            catalog: Arc::new(std::sync::RwLock::new(cat)),
            dual,
            source_id,
            target_id,
            job_id,
        }
    }

    fn source_row(catalog: &std::sync::RwLock<ContainerCatalog>, id: Uuid) -> Option<Vec<u8>> {
        catalog
            .read()
            .expect("catalog")
            .get(id, "k")
            .expect("rows")
            .map(|v| v.to_vec())
    }

    /// `030` T019: the target commits first, and only then is the source
    /// projected. The stub observes the source row *inside* the commit.
    #[tokio::test]
    async fn the_target_commits_before_the_source_is_projected() {
        let f = fixture();
        let service = RecordingService::new(Arc::clone(&f.catalog), f.source_id, Ok(()));

        let seq = commit_dual_write(&f.dual, &f.catalog, &service, f.source_id, b"k", b"v")
            .await
            .expect("dual write");

        assert_eq!(seq, Some(2), "one live sequence after install_seq");
        let commits = service.commits();
        assert_eq!(commits.len(), 1, "exactly one target commit");
        assert_eq!(commits[0].namespace, "acme");
        assert_eq!(commits[0].container, "kv_target", "committed on the target");
        assert_eq!(commits[0].mutation, Mutation::Put(b"v".to_vec()));
        assert!(
            commits[0].level.is_none(),
            "the level resolves through the view, not a constant"
        );
        assert_eq!(
            service.observed(),
            vec![Ok(None)],
            "the source projection had not happened yet, and no catalog lock was held"
        );
        assert_eq!(
            source_row(&f.catalog, f.source_id),
            Some(b"v".to_vec()),
            "the source is projected after the commit returned Ok"
        );
        assert_eq!(
            f.dual
                .pending_for(f.target_id)
                .get(b"k".as_slice())
                .map(|v| v.as_slice()),
            Some(b"v".as_slice()),
            "the mapped bytes are buffered only after a successful commit"
        );
        assert_eq!(f.dual.grown_source_bytes(f.source_id, 10), 12);
        let _ = f.job_id;
    }

    /// `030` T019: a failed target commit leaves the source unprojected, so no
    /// client is acked for a write whose target never committed.
    #[tokio::test]
    async fn a_failed_target_commit_leaves_the_source_unprojected() {
        let f = fixture();
        let service = RecordingService::new(
            Arc::clone(&f.catalog),
            f.source_id,
            Err(CommitError::QuorumMiss {
                level: QuorumLevel::Two,
                required: 2,
                durable_acks: 1,
                non_durable_acks: 0,
                misses: vec![Uuid::from_u128(9)],
                attempts: 1,
            }),
        );

        let err = commit_dual_write(&f.dual, &f.catalog, &service, f.source_id, b"k", b"v")
            .await
            .expect_err("a failed target commit must not ack the source");

        assert_eq!(err.code(), "io");
        assert!(err.to_string().contains("quorum_miss"), "{err}");
        assert_eq!(source_row(&f.catalog, f.source_id), None);
        assert!(f.dual.pending_for(f.target_id).is_empty());
        assert_eq!(f.dual.grown_source_bytes(f.source_id, 10), 10);
        assert_eq!(service.observed(), vec![Ok(None)]);
    }

    /// No dual window is a plain write: it is still projected, and it commits
    /// nothing on another container.
    #[tokio::test]
    async fn a_write_outside_a_window_projects_the_source_without_a_commit() {
        let f = fixture();
        let service = RecordingService::new(Arc::clone(&f.catalog), f.source_id, Ok(()));
        f.dual.unregister(f.source_id);

        let seq = commit_dual_write(&f.dual, &f.catalog, &service, f.source_id, b"k", b"v")
            .await
            .expect("plain write");

        assert_eq!(seq, None);
        assert!(service.commits().is_empty(), "no window, no target");
        assert_eq!(source_row(&f.catalog, f.source_id), Some(b"v".to_vec()));
    }

    /// Paused writes are refused before any commit or projection (`010`).
    #[tokio::test]
    async fn a_paused_source_refuses_before_committing_or_projecting() {
        let f = fixture();
        let service = RecordingService::new(Arc::clone(&f.catalog), f.source_id, Ok(()));
        f.dual.pause_writes(f.source_id);

        let err = commit_dual_write(&f.dual, &f.catalog, &service, f.source_id, b"k", b"v")
            .await
            .expect_err("paused");

        assert_eq!(err.code(), "NotSupported");
        assert!(service.commits().is_empty());
        assert_eq!(source_row(&f.catalog, f.source_id), None);
    }

    #[test]
    fn the_stub_sees_idempotency_and_expected_as_absent() {
        // Guard: the tests above rely on the dual write not inventing a token or
        // an expected version — phases 9 owns those semantics.
        let f = fixture();
        let service = RecordingService::new(Arc::clone(&f.catalog), f.source_id, Ok(()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        rt.block_on(commit_dual_write(
            &f.dual,
            &f.catalog,
            &service,
            f.source_id,
            b"k",
            b"v",
        ))
        .expect("dual write");
        let commits = service.commits();
        assert!(commits[0].idempotency.is_none());
        assert!(commits[0].expected.is_none());
        let _: Option<IdempotencyToken> = commits[0].idempotency;
    }
}

#[cfg(test)]
mod timeseries_tick {
    use super::*;
    use spacestorage_timeseries::{
        AppendSeries, FixedClock, Selector, TimeSeriesEngine, TimeSeriesOptions,
    };
    use spacestorage_types::{ContainerSchema, Field, ValueDomain};

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: [
                ("ts", ValueDomain::Timestamp),
                ("host", ValueDomain::Utf8),
                ("value", ValueDomain::Float64),
            ]
            .into_iter()
            .map(|(name, domain)| Field {
                name: name.into(),
                domain,
                nullable: false,
            })
            .collect(),
        }
    }

    async fn memory_engine(now: i64) -> Arc<TimeSeriesEngine> {
        let options = TimeSeriesOptions::new()
            .with_rollup_rules(vec!["5m:sum".into()])
            .with_partition_interval_ms(3_600_000);
        let config = spacestorage_timeseries::EngineConfig::new("metrics", "metrics", schema())
            .with_mode(StorageModeChoice::Memory)
            .with_options(options);
        let engine = TimeSeriesEngine::open_memory(config, Arc::new(FixedClock::new(now)))
            .await
            .expect("memory engine");
        Arc::new(engine)
    }

    /// T151: the scheduled tick resolves the declared containers, runs only
    /// closed windows, writes the rollup through the engine, and the second tick
    /// has nothing left to do because the watermark advanced.
    #[tokio::test]
    async fn t151_the_tick_runs_only_closed_windows_and_is_idempotent() {
        let now = 599_999i64; // just before 10:00, so only `[0, 5m)` is closed
        let engine = memory_engine(now).await;
        engine
            .append(spacestorage_timeseries::AppendArgs::new([
                AppendSeries::floats(
                    [
                        ("__name__".to_string(), "m".to_string()),
                        ("job".to_string(), "app".to_string()),
                    ],
                    [(0i64, 1.0), (60_000, 2.0), (120_000, 3.0)],
                )
                .unwrap(),
            ]))
            .await
            .unwrap();

        let registry = EngineRegistry::new();
        registry.insert("metrics", Arc::clone(&engine));
        let declarations = vec![RollupJobDecl {
            name: "five".into(),
            container: "metrics".into(),
            selector: r#"{job="app"}"#.into(),
            interval_ms: 300_000,
            functions: vec!["sum".into()],
            resolution: "5m".into(),
        }];

        let reports = run_engine_job_tick(&registry, &declarations).await;
        assert_eq!(reports.len(), 1);
        let report = &reports[0];
        assert!(report.error.is_none(), "{report:?}");
        let rollup = report.rollup.as_ref().expect("a rollup outcome");
        assert_eq!(rollup.rules_run, 1);
        assert_eq!(rollup.windows, 1, "only the closed window");
        assert_eq!(rollup.materialized, 1);
        assert_eq!(engine.rollup_watermarks().watermarks.len(), 1);

        let selector = Selector::parse(["resolution=5m"], 0, now).unwrap();
        let range = engine.range(&selector).unwrap();
        assert_eq!(range.series.len(), 1);
        assert_eq!(range.series[0].samples.len(), 1);
        assert_eq!(
            range.series[0].samples[0].value,
            spacestorage_timeseries::SampleValue::F64(6.0)
        );

        // The watermark means the closed window is never recomputed.
        let again = run_engine_job_tick(&registry, &declarations).await;
        let again = again[0].rollup.as_ref().expect("a rollup outcome");
        assert_eq!(again.rules_run, 0);
        assert_eq!(again.windows, 0);
        assert_eq!(again.materialized, 0);
        assert!(engine.seam().all_off_worker());
    }

    /// T151: a declaration with no registered engine is reported, not ignored.
    #[tokio::test]
    async fn t151_an_unregistered_container_is_reported() {
        let registry = EngineRegistry::new();
        let declarations = vec![RollupJobDecl {
            name: "five".into(),
            container: "missing".into(),
            selector: r#"{job="app"}"#.into(),
            interval_ms: 300_000,
            functions: vec!["sum".into()],
            resolution: "5m".into(),
        }];
        let reports = run_engine_job_tick(&registry, &declarations).await;
        assert_eq!(reports.len(), 1);
        let error = reports[0].error.as_deref().expect("an error");
        assert!(error.contains("missing"), "{error}");
        assert!(error.contains("five"), "{error}");
    }
}

#[cfg(test)]
mod t078_catalog_publish {
    use super::*;
    use spacestorage_migrate::{ContainerRef, RewriteKind, TransformSpec};
    use spacestorage_types::ContainerCatalog;

    /// Minimal Node stand-in: exercise catalog helpers via a real catalog lock shape.
    fn publish_only_target_and_retain() {
        let mut cat = ContainerCatalog::new();
        let source_id = cat
            .create(
                "acme",
                "t",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        cat.put(source_id, "src", b"keep".to_vec()).unwrap();
        let other_id = cat
            .create(
                "acme",
                "unrelated",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .unwrap();
        cat.put(other_id, "live", b"ack".to_vec()).unwrap();

        let target_id = Uuid::now_v7();
        let job_id = Uuid::now_v7();
        let retain = format!("t__pre_transform_{job_id}");

        // Simulate post-runner names map (includes unrelated from snapshot_source).
        let mut names = HashMap::new();
        names.insert(("acme".into(), "t".into()), target_id);
        names.insert(("acme".into(), retain.clone()), source_id);
        names.insert(("acme".into(), "unrelated".into()), other_id);

        let mut content = ContentStore::default();
        content.register_mode(target_id, StorageMode::Persistent);
        content.register_mode(source_id, StorageMode::Persistent);
        content.register_mode(other_id, StorageMode::Persistent);
        // Stale pre-job snapshot for unrelated — must NOT be written back.
        content.put(other_id, b"live".to_vec(), b"STALE".to_vec());
        content.put(target_id, b"out".to_vec(), b"re_encode/v1|x".to_vec());
        content.put(source_id, b"src".to_vec(), b"keep".to_vec());

        // Inline the T078 catalog cutover (same steps as apply_transform_to_catalog).
        let spec = TransformSpec {
            source: ContainerRef {
                namespace: "acme".into(),
                container: "t".into(),
            },
            rewrite: RewriteKind::ReEncode,
            target_type: Some("kv_store".into()),
            mapping_query: None,
            new_name: Some("t_new".into()),
            swap: true,
            retain_source: true,
            source_type: "kv_store".into(),
        };
        assert_eq!(
            transform_publish_target_id(&spec, &names, source_id, job_id),
            Some(target_id)
        );

        cat.rename_container("acme", "t", &retain).unwrap();
        cat.restore_container(
            target_id,
            "acme",
            "t",
            L3Model::KvStore,
            StorageModeChoice::Persistent,
            None,
        )
        .unwrap();
        let exported = content.export_durable(target_id);
        let mut rowmap = HashMap::new();
        for (k, v) in exported {
            rowmap.insert(String::from_utf8_lossy(&k).into_owned(), v);
        }
        // The projection of already-durable target bytes (not a `replace_rows`).
        materialize_rows(&mut cat, target_id, rowmap);
        // Do NOT project `other_id` from the snapshot — live ack must remain.
        assert_eq!(cat.get(other_id, "live").unwrap(), Some(b"ack".as_slice()));
        assert_eq!(cat.get(source_id, "src").unwrap(), Some(b"keep".as_slice()));
        assert_eq!(cat.describe("acme", &retain).unwrap().id, source_id);
        assert_eq!(cat.describe("acme", "t").unwrap().id, target_id);
        assert_eq!(
            cat.get(target_id, "out").unwrap(),
            Some(b"re_encode/v1|x".as_slice())
        );
    }

    #[test]
    fn t078_publish_only_target_keeps_unrelated_and_retained_rows() {
        publish_only_target_and_retain();
    }
}
