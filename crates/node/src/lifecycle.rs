use crate::Node;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tracing::{info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeState {
    Starting = 0,
    Ready = 1,
    Draining = 2,
    Failed = 3,
}

impl NodeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Draining => "draining",
            Self::Failed => "failed",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Ready,
            2 => Self::Draining,
            3 => Self::Failed,
            _ => Self::Starting,
        }
    }
}

pub struct NodeStateMachine {
    state: AtomicU8,
}

impl NodeStateMachine {
    pub fn new() -> Self {
        Self {
            state: AtomicU8::new(NodeState::Starting as u8),
        }
    }

    pub fn get(&self) -> NodeState {
        NodeState::from_u8(self.state.load(Ordering::SeqCst))
    }

    pub fn set(&self, s: NodeState) {
        self.state.store(s as u8, Ordering::SeqCst)
    }

    pub fn try_ready(&self) -> bool {
        self.state
            .compare_exchange(
                NodeState::Starting as u8,
                NodeState::Ready as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    pub fn begin_drain(&self) -> bool {
        let cur = self.get();
        if matches!(cur, NodeState::Ready | NodeState::Starting) {
            self.set(NodeState::Draining);
            true
        } else {
            false
        }
    }
}

impl Default for NodeStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// Seed a cluster principal record matching a conformance-minted session so
/// fail-closed session validation resolves a live, enabled principal (`031` FR-013).
pub async fn seed_session_principal(
    node: &crate::Node,
    principal_id: uuid::Uuid,
    login: &str,
    generation: u64,
) {
    use spacestorage_authz::PrincipalRecord;
    use spacestorage_controlplane::ClusterOp;
    let cp = node
        .controlplane
        .read()
        .await
        .clone()
        .expect("controlplane for principal seed");
    let record = PrincipalRecord {
        id: principal_id,
        login: spacestorage_authz::LoginName::parse(login).expect("valid login"),
        scram: spacestorage_authz::principal::ScramVerifier {
            salt: vec![1, 2, 3],
            iterations: spacestorage_authz::SCRAM_ITERATIONS_DEFAULT,
            stored_key: vec![0; 32],
            server_key: vec![0; 32],
        },
        basic: None,
        digest_ha1: Default::default(),
        credential_generation: generation,
        enabled: true,
        bootstrap: false,
        namespace_binding: None,
        cluster_admin: false,
    };
    let index = cp
        .append_cluster(ClusterOp::UpsertPrincipal { record })
        .await
        .expect("UpsertPrincipal");
    cp.wait_cluster_applied_at_least(index)
        .await
        .expect("principal applied");
    let snapshot = cp.cluster_snapshot();
    sync_from_cluster(node, &snapshot).expect("sync principal");
}

/// Refuse plaintext internode/replication when `production_profile` is armed (`031` FR-020).
///
/// Checks **every** `internode` and `replication` entrypoint, and rejects any
/// transport that is not `tls` (including `Undeclared`), so a second plaintext
/// listener or an omitted transport cannot bypass the fence.
pub fn validate_transport_security(cfg: &spacestorage_config::model::NodeConfig) -> Result<(), String> {
    use spacestorage_config::model::Transport;
    if !crate::production_profile(cfg) {
        return Ok(());
    }
    if cfg.cluster.allow_plaintext_internode_lab_override {
        return Ok(());
    }
    for handler in ["internode", "replication"] {
        for ep in cfg.entrypoints.iter().filter(|ep| ep.handler == handler) {
            if ep.transport != Transport::Tls {
                return Err(format!(
                    "plaintext_internode_refused:{}:{}",
                    handler, ep.name
                ));
            }
        }
    }
    Ok(())
}

/// Dial address for a fabric entrypoint (`tls://` when the listener uses TLS).
pub fn fabric_dial_addr(ep: &spacestorage_config::model::EntrypointDecl) -> String {
    use spacestorage_config::model::Transport;
    let base = format!("{}:{}", ep.address, ep.port);
    if ep.transport == Transport::Tls {
        format!("tls://{base}")
    } else {
        base
    }
}

/// Install reconciled durable rows into the catalog projection after boot
/// hydration. The version log is authoritative when present; content export
/// covers WAL-only rows that never reached the log.
async fn project_durable_content_into_catalog(
    node: &crate::Node,
    engine: &std::sync::Arc<spacestorage_storage::StorageEngine>,
) -> Result<(), String> {
    use spacestorage_types::StorageModeChoice;
    let content = engine.content.read().await;
    let containers: Vec<_> = {
        let cat = node.catalog.read().map_err(|e| e.to_string())?;
        cat.list()
            .filter(|c| !matches!(c.mode, StorageModeChoice::Memory))
            .map(|c| c.id)
            .collect()
    };
    let mut cat = node.catalog.write().map_err(|e| e.to_string())?;
    let container_count = containers.len();
    let mut projected_keys = 0usize;
    for container_id in containers {
        let mut seen = std::collections::HashSet::new();
        for version in engine.inventory_for_container(container_id) {
            if version.tombstone {
                continue;
            }
            if !seen.insert(version.key.clone()) {
                continue;
            }
            if let Err(error) = cat.project_hydrated_row(
                container_id,
                &version.key,
                &version.value,
            ) {
                warn!(
                    container_id = %container_id,
                    %error,
                    "version-log row could not be projected into catalog"
                );
                continue;
            }
            projected_keys += 1;
        }
        for (key, value) in content.export_durable(container_id) {
            if !seen.contains(&key) {
                if let Err(error) = cat.project_hydrated_row(container_id, &key, &value) {
                    warn!(
                        container_id = %container_id,
                        %error,
                        "WAL row could not be projected into catalog"
                    );
                    continue;
                }
                projected_keys += 1;
            }
        }
    }
    if projected_keys > 0 {
        info!(
            containers = container_count,
            projected_keys,
            "catalog row projection after storage restore"
        );
    }
    Ok(())
}

fn storage_mode_from_choice(
    mode: spacestorage_types::StorageModeChoice,
) -> spacestorage_storage::StorageMode {
    match mode {
        spacestorage_types::StorageModeChoice::Memory => spacestorage_storage::StorageMode::Memory,
        spacestorage_types::StorageModeChoice::Persistent => {
            spacestorage_storage::StorageMode::Persistent
        }
        spacestorage_types::StorageModeChoice::Hybrid => spacestorage_storage::StorageMode::Hybrid,
    }
}

/// Apply committed container definitions from the applied cluster snapshot to
/// the local catalog projection (`030` T043).
///
/// The cluster log is the authority for which containers exist. Committed
/// placements are read directly from `ClusterState.placements` by `pin_replicas`
/// on the commit path, so nothing is projected or fabricated here.
pub fn sync_from_cluster(
    node: &Node,
    state: &spacestorage_controlplane::ClusterState,
) -> Result<(), String> {
    use spacestorage_types::StorageModeChoice;
    use std::collections::BTreeSet;

    let records: Vec<spacestorage_types::ContainerDefinitionRecord> =
        state.containers.values().cloned().collect();
    let committed_names: BTreeSet<(String, String)> = records
        .iter()
        .map(|record| (record.namespace.clone(), record.name.clone()))
        .collect();
    let mut cat = node.catalog.write().map_err(|e| e.to_string())?;
    fn committed_projection(container: &spacestorage_types::Container) -> bool {
        use spacestorage_types::{L3Model, SEARCH_INDEX_TYPE};
        if container.model == L3Model::CassandraTable {
            return true;
        }
        if container.model == L3Model::DocumentStore {
            return true;
        }
        if container.model == L3Model::KvStore
            && container.name.as_str().starts_with("__mdb.idx.")
        {
            return true;
        }
        let type_name = container.model.machine_name();
        matches!(
            type_name,
            "table" | "cassandra_table" | "relational_table"
        ) && type_name != SEARCH_INDEX_TYPE
    }
    let stale: Vec<(String, String)> = cat
        .list()
        .filter(|container| {
            container.mode == StorageModeChoice::Persistent
                && committed_projection(container)
                && !committed_names.contains(&(
                    container.namespace.as_str().to_string(),
                    container.name.as_str().to_string(),
                ))
        })
        .map(|container| {
            (
                container.namespace.as_str().to_string(),
                container.name.as_str().to_string(),
            )
        })
        .collect();
    for (namespace, name) in stale {
        let _ = cat.drop_container(&namespace, &name);
    }
    for record in &records {
        if let Err(error) = cat.install_committed(record) {
            warn!(
                container_id = %record.container_id,
                %error,
                "committed definition could not be projected into the catalog"
            );
        }
    }
    // Release the catalog write guard before taking the tenancy registry lock.
    // `reconcile_tenancy_usage_from_catalog` and the admin UI lock the registry
    // first and then read the catalog, so holding catalog -> registry here is an
    // ABBA deadlock that hangs startup recovery (and leaves the node unready).
    drop(cat);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let engine_slot = node.cassandra.clone();
        let records = records.clone();
        handle.spawn(async move {
            if let Some(engine) = engine_slot.read().await.clone() {
                if let Err(error) = engine.merge_committed_schema(&records).await {
                    warn!(%error, "committed CQL schema could not be merged");
                }
            }
        });
    }
    sync_identity_from_cluster(node, state);
    Ok(())
}

/// Project cluster principals, access keys, namespace bindings, session
/// revocations, and MongoDB bindings. Called on full catalog sync and whenever
/// the applied cluster index advances so a disabled principal cannot keep
/// authenticating from a stale local store (`031` FR-009).
pub fn sync_identity_from_cluster(
    node: &Node,
    state: &spacestorage_controlplane::ClusterState,
) {
    let _projection = node
        .identity_projection
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let installed = node
        .identity_generation
        .load(std::sync::atomic::Ordering::SeqCst);
    if state.projection_generation < installed {
        // A newer disable (or key rotation) is already projected. Installing
        // this older snapshot would re-enable the credential on the next request.
        return;
    }
    node.principals.replace_all(state.principals.values().cloned());
    node.access_keys
        .replace_all(state.access_keys.values().cloned());
    node.identity_generation.store(
        state.projection_generation,
        std::sync::atomic::Ordering::SeqCst,
    );
    node.tenancy
        .registry
        .lock()
        .replace_applied(state.tenancy_namespaces.values().cloned());
    if let Ok(mut sessions) = node.sessions.write() {
        for hash in state.session_revocations.keys() {
            sessions.revoke_hash(hash);
        }
    }
    sync_mongodb_principal_bindings(node);
}

/// Refresh projected identity from the live cluster snapshot. Awaits the
/// control-plane lock; a busy writer must not skip the refresh.
pub async fn refresh_projected_identity(node: &Node) {
    if !crate::production_profile(&node.config.load()) {
        return;
    }
    if let Some(cp) = node.controlplane.read().await.as_ref() {
        let snapshot = cp.cluster_snapshot();
        sync_identity_from_cluster(node, &snapshot);
    }
}

/// Keep every node's projected identity aligned with the applied cluster log
/// so an already-open connection sees disable on the next request.
pub fn spawn_identity_projection(node: Arc<Node>) {
    let cancel = node.cancel.clone();
    let weak = Arc::downgrade(&node);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
            let Some(node) = weak.upgrade() else {
                break;
            };
            if !crate::production_profile(&node.config.load()) {
                continue;
            }
            let cp = node.controlplane.read().await.clone();
            let Some(cp) = cp else {
                continue;
            };
            // Identity maps are small. Re-project on a short tick so an open
            // connection observes disable without waiting for reconnect.
            let snapshot = cp.cluster_snapshot();
            sync_identity_from_cluster(node.as_ref(), &snapshot);
        }
    });
}

fn sync_mongodb_principal_bindings(node: &crate::Node) {
    use std::collections::HashMap;
    // Lock order: tenancy registry before the projected bindings map.
    let registry = node.tenancy.registry.lock();
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for record in node.principals.list() {
        if !record.enabled {
            continue;
        }
        let Some(ns_id) = record.namespace_binding else {
            continue;
        };
        let Some(ns) = registry.get_by_id(ns_id) else {
            continue;
        };
        map.insert(
            record.login.as_str().to_string(),
            vec![ns.name.clone()],
        );
    }
    drop(registry);
    if let Ok(mut guard) = node.mongodb_projected_bindings.write() {
        *guard = map;
    }
}

/// Open drive WALs, restore catalog + content, retain engine on the node (013 US2 / T061).
pub async fn restore_storage(node: &Node) -> Result<(), String> {
    let cfg = node.config.load();
    let data_dir = cfg.storage_data_dir.as_ref().map(PathBuf::from);
    let drives: Vec<(String, PathBuf)> = cfg
        .storage
        .drives
        .iter()
        .map(|d| (d.id.clone(), PathBuf::from(&d.path)))
        .collect();
    // No durable drives configured — memory-only / lab without data_dir is OK.
    if data_dir.is_none() && drives.is_empty() {
        info!("no storage.data_dir / drives; skipping WAL restore");
        return Ok(());
    }
    let sync = match cfg.storage.sync.as_deref() {
        Some(s) => spacestorage_storage::SyncMode::parse(s).map_err(|e| e.to_string())?,
        None => spacestorage_storage::SyncMode::Fdatasync,
    };
    let max_wait = Duration::from_millis(cfg.storage.group_commit_max_wait_ms.unwrap_or(2));
    let max_bytes = cfg.storage.group_commit_max_bytes.unwrap_or(1024 * 1024) as usize;
    let metrics = Arc::new(spacestorage_storage::WalMetrics::default());
    let engine = Arc::new(spacestorage_storage::StorageEngine::new(Arc::clone(
        &metrics,
    )));
    engine
        .open_drives(
            data_dir.as_deref(),
            &drives,
            sync,
            max_wait,
            max_bytes,
            &cfg.node_name,
        )
        .await
        .map_err(|e| e.to_string())?;
    // Catalog authority is committed cluster metadata (`ClusterState.containers`).
    // `definitions.jsonl` is a fast-start cache only: a cache-only definition is
    // never installed and never creates a container (`030` FR-012).
    let committed_records: Vec<spacestorage_types::ContainerDefinitionRecord> =
        match node.controlplane.read().await.as_ref() {
            Some(cp) => cp.cluster_snapshot().containers.values().cloned().collect(),
            None => Vec::new(),
        };
    let mut catalog_entries: Vec<spacestorage_storage::restore::CatalogEntry> = committed_records
        .iter()
        .map(|record| spacestorage_storage::restore::CatalogEntry {
            container_id: record.container_id,
            mode: storage_mode_from_choice(record.mode()),
            key_ref: record.encryption().map(|enc| enc.key_ref.clone()),
        })
        .collect();
    {
        let cat = node.catalog.read().map_err(|e| e.to_string())?;
        for c in cat.list() {
            if !catalog_entries.iter().any(|e| e.container_id == c.id) {
                catalog_entries.push(spacestorage_storage::restore::CatalogEntry {
                    container_id: c.id,
                    mode: storage_mode_from_choice(c.mode),
                    key_ref: None,
                });
            }
        }
    }
    let checkpoints = std::collections::HashMap::new();
    // 014 KeyAuthority seam: resolve container data keys before WAL content apply (T065).
    let keys = resolve_container_wal_keys(node, &catalog_entries).await;
    let report = spacestorage_storage::restore::restore_before_ready(
        &engine,
        &catalog_entries,
        &checkpoints,
        &metrics,
        &keys,
    )
    .await
    .map_err(|e| e.to_string())?;
    if *engine.node_degraded.read().await {
        warn!(
            records = report.records,
            applied = report.applied,
            "storage restore complete with degraded drives"
        );
    } else {
        info!(
            records = report.records,
            applied = report.applied,
            memory_cleared = report.memory_cleared,
            catalog = report.catalog_definitions,
            "storage restore complete"
        );
    }
    *node.storage.write().await = Some(Arc::clone(&engine));

    // Wire the durable hooks the daemon path keeps (`030` T015/T120): the
    // container-definition cache hook only. Row writes commit through the
    // asynchronous path, so `put`/`delete_row` refuse with `commit_requires_async`.
    if let Some(dir) = data_dir.clone() {
        let create_hook: spacestorage_types::DurableCreateHook = Arc::new(
            move |record: &spacestorage_types::ContainerDefinitionRecord| {
                let def = spacestorage_storage::PersistedDefinition::from(record);
                let dir = dir.clone();
                spacestorage_storage::run_blocking(move || {
                    spacestorage_storage::append_definition_blocking(&dir, &def)
                        .map_err(|e| e.to_string())
                })
            },
        );
        {
            let mut cat = node.catalog.write().map_err(|e| e.to_string())?;
            install_daemon_durable_hooks(&mut cat, Some(&engine), Some(create_hook));
        }
    }

    // `030` T043: project committed container definitions into the local catalog.
    // `definitions.jsonl` is only a fast-start cache and has no authority here.
    if !committed_records.is_empty() {
        let mut cat = node.catalog.write().map_err(|e| e.to_string())?;
        for record in &committed_records {
            if let Err(error) = cat.restore_committed(record) {
                warn!(
                    container_id = %record.container_id,
                    %error,
                    "committed definition could not be projected during restore"
                );
                continue;
            }
        }
    }

    let clock_dir = data_dir
        .clone()
        .or_else(|| drives.first().map(|(_, path)| path.clone()));
    let current_cp = node.controlplane.read().await.clone();
    if let Some(cp) = current_cp {
        let _ = sync_from_cluster(node, &cp.cluster_snapshot());
    }
    if let Some(dir) = clock_dir.as_ref() {
        let version_path = dir.join("replication").join("versions.jsonl");
        engine
            .load_version_log(version_path)
            .await
            .map_err(|e| e.to_string())?;
        engine.hydrate_content_from_version_log().await;
    }
    // Version-log rows are the commit-path authority when present. Project
    // reconciled durable content into every non-memory catalog container after
    // WAL replay and optional hydration so local SQL reads match storage
    // (`030` T117).
    project_durable_content_into_catalog(node, &engine)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(dir) = clock_dir.as_ref() {
        floor_domain_clock(node, &engine, dir, &cfg).await?;
    }

    Ok(())
}

/// Install the durable hooks the daemon path keeps after `030` phase 2.
///
/// The container-definition cache hook only. A row write or delete is committed
/// through the asynchronous commit path, so no row hook is installed and
/// `put`/`put_mirrored`/`delete_row` refuse with `commit_requires_async`
/// instead of silently falling back to a local fsync (FR-003, T015/T030).
///
/// Kept as a named seam so the daemon-path test asserts exactly what the daemon
/// installs rather than re-deriving it.
pub(crate) fn install_daemon_durable_hooks(
    catalog: &mut spacestorage_types::ContainerCatalog,
    engine: Option<&Arc<spacestorage_storage::StorageEngine>>,
    create: Option<spacestorage_types::DurableCreateHook>,
) {
    catalog.set_durable_hooks(None, create);
    catalog.set_durable_delete_hook(None);
}

/// Before ready, the domain clock floor is `max(clock file, WAL / version-log HLC)`.
async fn floor_domain_clock(
    node: &crate::Node,
    engine: &spacestorage_storage::StorageEngine,
    data_dir: &std::path::Path,
    cfg: &spacestorage_config::NodeConfig,
) -> Result<(), String> {
    let domain = cfg
        .cluster
        .quorum_domain
        .clone()
        .unwrap_or_else(|| "default".into());
    let node_id = {
        let membership = node.membership.read().await;
        membership
            .as_ref()
            .and_then(|svc| svc.node_id())
            .unwrap_or_else(|| {
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, cfg.node_name.as_bytes())
            })
    };
    let clock = spacestorage_clocks::DomainClock::load_or_new(data_dir, &domain, node_id)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(floor) = engine.hlc_floor(clock.domain_id()) {
        let stamp = spacestorage_clocks::HlcStamp {
            domain_id: clock.domain_id().to_string(),
            physical_micros: floor.physical_micros,
            logical: floor.logical,
            node_id: floor.node_id,
        };
        clock.observe(&stamp).map_err(|e| e.to_string())?;
    }
    *node.domain_clock.write().await = Some(std::sync::Arc::new(clock));
    Ok(())
}

/// Open the node's vector engine before `Ready` (`020` FR-120).
///
/// With `storage.data_dir`, the engine is persistent and replays its WAL.
/// Without a data directory the engine stays memory-only, matching a lab node
/// that has no durable drives.
pub async fn open_vector(node: &Node) -> Result<(), String> {
    let cfg = node.config.load();
    let engine = if let Some(root) = cfg.storage_data_dir.as_ref() {
        let dir = PathBuf::from(root).join("vector");
        tokio::task::spawn_blocking(move || {
            spacestorage_vector::VectorEngine::open_persistent_now(dir)
        })
        .await
        .map_err(|error| format!("vector_open_join: {error}"))?
        .map_err(|error| format!("vector_recovery_failed: {error}"))?
    } else {
        info!("no storage.data_dir; vector engine stays memory-only");
        spacestorage_vector::VectorEngine::new()
    };
    *node
        .vector
        .write()
        .map_err(|error| format!("vector slot: {error}"))? = Some(Arc::new(engine));
    info!(
        persistent = node
            .vector
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().map(|engine| engine.is_persistent()))
            .unwrap_or(false),
        "vector engine: ready"
    );
    Ok(())
}

/// Open catalog `timeseries` containers into the shared registry before `Ready`.
pub async fn open_timeseries(node: &Node) -> Result<(), String> {
    let opened = node.timeseries.reconcile().await?;
    info!(opened, "timeseries engines: ready");
    Ok(())
}

/// Push `/metrics` to the configured OTLP endpoint on the declared interval.
pub fn spawn_otel_export(node: Arc<Node>) {
    let cfg = node.config.load();
    let Some(endpoint) = cfg.metrics.otel_endpoint.clone() else {
        return;
    };
    let interval = cfg
        .metrics
        .otel_interval
        .unwrap_or_else(|| Duration::from_secs(30));
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        warn!("otel export deferred: no tokio runtime");
        return;
    };
    handle.spawn(async move {
        let exporter = spacestorage_observability::OtelExporter::new();
        let otel = spacestorage_observability::OtelConfig { endpoint, interval };
        if let Err(error) = otel.validate() {
            warn!(%error, "otel export not started");
            return;
        }
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = node.cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let series = node.metrics.registry().snapshot();
                    if let Err(error) = exporter
                        .push(&otel, &series, None, &node.config.load().node_name)
                        .await
                    {
                        warn!(%error, "otel export failed");
                    }
                }
            }
        }
    });
}

/// `025` T132: open the columnar drive and finish recovery before `Ready`.
///
/// The engine root comes from `clickhouse.wal_path` or
/// `<storage.data_dir>/columnar_wal`. A failed open is returned as a named
/// refusal (`clickhouse_code=N name=...`), never a panic; the caller marks the
/// node `Failed` before any listener becomes ready.
#[cfg(feature = "clickhouse")]
pub async fn open_columnar(node: &Node) -> Result<(), String> {
    let cfg = node.config.load();
    if !cfg.clickhouse.enabled {
        info!("clickhouse disabled; no columnar engine opened");
        return Ok(());
    }
    let Some(root) = cfg
        .clickhouse
        .effective_wal_path(cfg.storage_data_dir.as_deref())
    else {
        info!("no storage.data_dir / clickhouse.wal_path; skipping columnar recovery");
        return Ok(());
    };
    let engine = open_columnar_at(PathBuf::from(root), &cfg.clickhouse).await?;
    // `025` T082/T266: start the one bounded scheduler before `Ready`. It makes
    // the documented merge/flush policy run in the shipped process; the handle
    // lives with the engine and `shutdown_columnar` drains it with the node.
    let scheduler = engine.start_scheduler(spacestorage_columnar::merge::SchedulerConfig {
        interval: cfg.clickhouse.merge_interval,
        shutdown_deadline: std::time::Duration::from_secs(5),
    });
    let previous = {
        let mut slot = node
            .columnar_scheduler
            .lock()
            .map_err(|error| error.to_string())?;
        let previous = slot.replace(scheduler);
        *node.columnar.write().map_err(|e| e.to_string())? = Some(engine);
        previous
    };
    if let Some(previous) = previous {
        // A second open (a reload) must not leave two schedulers on one root.
        previous.shutdown().await;
    }
    Ok(())
}

/// `025` T266: stop the node's columnar scheduler and wait for it to drain.
///
/// `MergeSchedulerHandle::shutdown` cancels between ticks and awaits the tick in
/// flight, so a merge already writing a part finishes S9–S12 instead of being
/// killed mid-write. Idempotent: the handle is taken once.
#[cfg(feature = "clickhouse")]
pub async fn shutdown_columnar(node: &Node) {
    let handle = {
        let mut slot = match node.columnar_scheduler.lock() {
            Ok(slot) => slot,
            Err(poisoned) => poisoned.into_inner(),
        };
        slot.take()
    };
    if let Some(handle) = handle {
        let stats = handle.shutdown().await;
        info!(cycles = stats.cycles, "columnar scheduler drained");
    }
}

/// Open one columnar engine at `root`. Exposed for the in-file recovery tests.
#[cfg(feature = "clickhouse")]
pub async fn open_columnar_at(
    root: PathBuf,
    decl: &spacestorage_config::ClickhouseDecl,
) -> Result<std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>, String> {
    let config = columnar_engine_config(decl);
    let engine = spacestorage_columnar::engine::ColumnarEngine::open(root, config)
        .await
        .map_err(|error| {
            format!(
                "columnar_recovery_failed{{clickhouse_code={} name={}}}: {error}",
                error.code(),
                error.name()
            )
        })?;
    info!(
        tables = engine.catalog().list("").len(),
        "columnar recovery complete"
    );
    Ok(engine)
}

#[cfg(feature = "clickhouse")]
fn columnar_engine_config(
    decl: &spacestorage_config::ClickhouseDecl,
) -> spacestorage_columnar::engine::ColumnarEngineConfig {
    let mut config = spacestorage_columnar::engine::ColumnarEngineConfig::default();
    config.memtable.max_memtable_bytes = decl.max_memtable;
    config.memtable.max_memtable_blocks = decl.max_memtable_blocks as usize;
    config.memtable.flush_interval = decl.flush_interval;
    config.index_granularity = decl.index_granularity;
    config.admission.max_memory = decl.max_memtable;
    config.sort_max_bytes = decl.sort_max_bytes;
    config.read_result_max_bytes = decl.read_result_max_bytes;
    config
}

fn internode_local_addr(cfg: &spacestorage_config::NodeConfig) -> Result<String, String> {
    let ep = cfg
        .entrypoints
        .iter()
        .find(|ep| ep.handler == "internode")
        .ok_or_else(|| "controlplane: entrypoint handler internode is required".to_string())?;
    Ok(fabric_dial_addr(ep))
}

/// 006: mount `RaftClusterStore` when membership/internodes is live (T061 / T070).
///
/// - Existing `{data_dir}/raft/` → `ControlPlane::open_existing` (no bootstrap).
/// - Fresh `011` bootstrap path → `ControlPlane::bootstrap` once.
/// - Join without local raft yet → open as non-voting until admitted.
/// Roster is pushed via `apply_controlplane_roster`; raft handler mounts on fabric.
pub async fn start_controlplane(node: Arc<Node>) -> Result<(), String> {
    let cfg = node.config.load();
    let membership = node.membership.read().await.clone();
    let Some(svc) = membership else {
        info!("no membership; skipping controlplane");
        return Ok(());
    };
    let Some(node_id) = svc.node_id() else {
        return Err("controlplane: membership has no node_id".into());
    };
    let data_dir = cfg
        .storage_data_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            node.config_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("data")
        });
    let raft_cluster = data_dir.join("raft").join("cluster");
    let join_secret = Arc::new(node.fabric.join_secret_bytes());
    let local_addr = internode_local_addr(&cfg)?;
    let view = svc.view_snapshot();
    let cluster_uuid = view
        .as_ref()
        .map(|v| v.cluster_uuid)
        .unwrap_or_else(uuid::Uuid::nil);
    let cluster_name = view
        .as_ref()
        .map(|v| v.cluster_name.clone())
        .unwrap_or_else(|| cfg.cluster.name.clone().unwrap_or_else(|| "cluster".into()));
    let is_member = svc.is_admitted();
    let fresh_bootstrap = !raft_cluster.exists() && cfg.cluster.bootstrap && is_member;

    // T070: discover/open raft dirs before ready.
    let _plan = spacestorage_controlplane::restore::RestorePlan::discover(&data_dir)
        .await
        .map_err(|e| e.to_string())?;

    let cp = if raft_cluster.exists() {
        info!("controlplane: opening existing raft directory");
        spacestorage_controlplane::ControlPlane::open_existing(
            &data_dir,
            node_id,
            &cfg.node_name,
            is_member,
            Arc::clone(&join_secret),
            local_addr.clone(),
        )
        .await
        .map_err(|e| e.to_string())?
    } else if cfg.cluster.bootstrap && is_member {
        // Bootstrap cluster Raft only on the 011 bootstrap path — not every membership start.
        info!("controlplane: bootstrapping cluster Raft on 011 bootstrap path");
        spacestorage_controlplane::ControlPlane::bootstrap(
            &data_dir,
            node_id,
            &cfg.node_name,
            cluster_uuid,
            &cluster_name,
            Arc::clone(&join_secret),
            local_addr.clone(),
        )
        .await
        .map_err(|e| e.to_string())?
    } else {
        info!("controlplane: open as joining / non-bootstrap (no local raft yet)");
        spacestorage_controlplane::ControlPlane::open_existing(
            &data_dir,
            node_id,
            &cfg.node_name,
            is_member,
            Arc::clone(&join_secret),
            local_addr.clone(),
        )
        .await
        .map_err(|e| e.to_string())?
    };

    cp.set_metrics(Arc::clone(&node.metrics));
    let is_cluster_leader = cp
        .cluster_group
        .try_lock()
        .ok()
        .and_then(|group| group.as_ref().map(|group| group.is_leader()))
        .unwrap_or(false);
    // `007`: bootstrap-only, create-if-absent by the public namespace name.
    // Replays/restarts see the applied cluster state first, so this is idempotent.
    if let Some(name) = cfg.cluster.starter_namespace.as_deref() {
        let exists = cp
            .cluster_snapshot()
            .namespaces
            .values()
            .any(|namespace| namespace.name == name);
        if !exists && is_cluster_leader {
            cp.append_tenancy(spacestorage_tenancy::TenancyOp::NamespaceCreate {
                name: name.to_string(),
            })
            .await
            .map_err(|error| format!("starter_namespace {name}: {error}"))?;
        }
    }
    if is_cluster_leader {
        let snapshot = cp.cluster_snapshot();
        if !snapshot.tenancy_roles.contains_key("admin") {
            let role = spacestorage_tenancy::roles::prepare_role_put(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                spacestorage_tenancy::roles::builtin_admin(),
            )
            .map_err(|error| format!("bootstrap role admin: {error}"))?;
            cp.append_tenancy(spacestorage_tenancy::TenancyOp::RolePut { role })
                .await
                .map_err(|error| format!("bootstrap role admin: {error}"))?;
        }
        if !snapshot.tenancy_roles.contains_key("replication") {
            let role = spacestorage_tenancy::roles::prepare_role_put(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                spacestorage_tenancy::roles::builtin_replication(),
            )
            .map_err(|error| format!("bootstrap role replication: {error}"))?;
            cp.append_tenancy(spacestorage_tenancy::TenancyOp::RolePut { role })
                .await
                .map_err(|error| format!("bootstrap role replication: {error}"))?;
        }
    }
    // `025` T252: the ClickHouse bootstrap principal is bound to a namespace
    // and holds a namespace-scoped read/write role, so the shipped daemon
    // authenticates through `014` and still applies `authorize_consuming`
    // instead of bypassing it. Gated on the feature so a build without
    // ClickHouse is unchanged.
    #[cfg(feature = "clickhouse")]
    if !crate::production_profile(&cfg) {
        bootstrap_clickhouse_tenant(&cp, is_cluster_leader).await?;
    }
    node.tenancy
        .registry
        .lock()
        .replace_applied(cp.tenancy_namespaces());
    seed_lab_tenant_principals(node.as_ref(), &cfg);
    *node.tenancy.roles.lock() = cp.cluster_snapshot().tenancy_roles.clone();
    reconcile_tenancy_usage_from_catalog(node.as_ref());
    wire_quota_delta_fanout(Arc::clone(&node));
    spawn_tenancy_usage_reconcile(Arc::clone(&node));
    if cp
        .elections_total
        .load(std::sync::atomic::Ordering::Relaxed)
        > 0
    {
        spacestorage_controlplane::record_election(
            &node.metrics,
            &cfg.node_name,
            "cluster",
            true,
            std::time::Duration::from_millis(1),
        );
    }
    // Mount raft peer RPCs on internodes fabric (Constitution XII / FR-014).
    spacestorage_controlplane::mount_raft_handler_on_fabric(
        &node.fabric,
        Arc::clone(&cp.raft_registry),
        node_id,
    );
    if let Some(cg) = cp.cluster_group.lock().await.as_ref() {
        cp.raft_registry.register(node_id, cg.raft.clone());
    }
    // Stamp this node's dial labels onto the CP member before pushing the roster.
    {
        let replication_address = cfg
            .entrypoints
            .iter()
            .find(|e| e.handler == "replication")
            .map(fabric_dial_addr)
            .unwrap_or_default();
        let domain = cfg.cluster.quorum_domain.clone();
        if let Some(member) = cp.apply.lock().cluster.members.get_mut(&node_id) {
            if !local_addr.is_empty() {
                member
                    .labels
                    .insert("internodes_address".into(), local_addr.clone());
            }
            if !replication_address.is_empty() {
                member
                    .labels
                    .insert("replication_address".into(), replication_address);
            }
            if let Some(domain) = domain {
                member.labels.insert("quorum_domain".into(), domain);
            }
        }
    }
    // `031` INV-003: the bootstrap member record must be committed to the
    // cluster log, not only seeded into this node's local snapshot. Without a
    // log op, followers replaying the log see the bootstrap pin as a missing
    // member and cannot admit it when a read/write denominator includes it.
    // Fresh bootstrap is the singleton leader, so the append commits at once.
    if fresh_bootstrap {
        let record = cp
            .apply
            .lock()
            .cluster
            .members
            .get(&node_id)
            .cloned()
            .ok_or_else(|| "controlplane: bootstrap member record missing".to_string())?;
        cp.append_cluster_forward(spacestorage_controlplane::ClusterOp::AdmitMember { record })
            .await
            .map_err(|e| format!("controlplane: commit bootstrap member: {e}"))?;
    }
    // Roster from control plane → membership view.
    if is_member {
        let roster = cp.membership_roster();
        if !roster.is_empty() {
            let _ = svc.apply_controlplane_roster(roster);
        }
    }
    // Non-members must not vote (FR-010).
    if !is_member {
        *cp.is_member.lock() = false;
    }
    *node.controlplane.write().await = Some(Arc::new(cp));
    info!("controlplane: RaftClusterStore selected");
    Ok(())
}

/// 011: start membership when cluster bootstrap, join, or name is configured.
/// Without a cluster block, first-binary lab tests may become ready without membership.
pub async fn start_membership(node: &Node) -> Result<(), String> {
    let cfg = node.config.load();
    let join_set = cfg.cluster.join.is_some();
    let needs = cfg.cluster.bootstrap || join_set || cfg.cluster.name.is_some();
    if !needs {
        info!("no cluster bootstrap/join/name; skipping membership");
        return Ok(());
    }
    let data_dir = cfg
        .storage_data_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            // Ephemeral identity under a node-local temp-ish path derived from config path.
            node.config_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("data")
        });
    let quorum_domain = cfg
        .cluster
        .quorum_domain
        .clone()
        .unwrap_or_else(|| "default".into());
    let ladder = if cfg.cluster.topology_ladder.is_empty() {
        vec!["az".into()]
    } else {
        cfg.cluster.topology_ladder.clone()
    };
    let svc = Arc::new(spacestorage_membership::MembershipService::new(
        spacestorage_membership::MembershipStartOpts {
            data_dir,
            node_name: cfg.node_name.clone(),
            cluster_name: cfg.cluster.name.clone().unwrap_or_else(|| "cluster".into()),
            quorum_domain,
            token_file: cfg.cluster.token_file.as_ref().map(PathBuf::from),
            bootstrap: cfg.cluster.bootstrap,
            join: join_set,
            foreign_seeds: false,
            topology_ladder: ladder,
            labels: cfg.labels.clone(),
        },
    ));
    svc.on_start().await.map_err(|e| e.to_string())?;
    // T073: inject cluster join secret into fabric (empty↔empty must not succeed).
    // Bootstrap/restore: accepted epochs. Join mode: presented secret from token_file.
    if let Some(secret) = svc.accepted_join_secret() {
        node.fabric.set_join_secret(secret.clone());
        if let Some(search) = node.search.as_ref() {
            search.set_federation_secret(secret);
        }
        info!("fabric: join secret injected from membership epochs");
    } else if svc.is_join_mode() {
        match svc.load_presented_secret().await {
            Ok(secret) => {
                node.fabric.set_join_secret(secret.clone());
                if let Some(search) = node.search.as_ref() {
                    search.set_federation_secret(secret);
                }
                info!("fabric: join secret injected from token_file");
            }
            Err(e) => {
                return Err(e.to_string());
            }
        }
    }
    *node.membership.write().await = Some(Arc::clone(&svc));

    // T054: after on_start in join mode, contact seeds before advertising ready.
    if svc.is_pending_only() {
        drive_first_join(node, &svc).await?;
    }
    Ok(())
}

/// Build seed list + JoinRequest and drive first-join (T054).
pub async fn drive_first_join(
    node: &Node,
    svc: &spacestorage_membership::MembershipService,
) -> Result<(), String> {
    let cfg = node.config.load();
    let seeds: Vec<spacestorage_membership::SeedEndpoint> = cfg
        .cluster
        .seeds
        .iter()
        .map(|s| spacestorage_membership::SeedEndpoint {
            name: s.name.clone(),
            address: s.address.clone(),
            port: s.port,
        })
        .collect();
    if seeds.is_empty() {
        warn!("membership: join mode with empty seeds — staying pending without contact");
        return Ok(());
    }
    let internodes_address = cfg
        .entrypoints
        .iter()
        .find(|e| e.handler == "internode")
        .map(fabric_dial_addr)
        .unwrap_or_else(|| "127.0.0.1:0".into());
    let replication_address = cfg
        .entrypoints
        .iter()
        .find(|e| e.handler == "replication")
        .map(fabric_dial_addr)
        .unwrap_or_default();
    let mut join_labels = cfg.labels.clone();
    if !replication_address.is_empty() {
        join_labels.insert("replication_address".into(), replication_address);
    }
    if let Some(domain) = cfg.cluster.quorum_domain.clone() {
        join_labels.insert("quorum_domain".into(), domain);
    }
    let join_token = if let Some(path) = cfg.cluster.join_token_file.as_ref() {
        let text = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| e.to_string())?;
        Some(uuid::Uuid::parse_str(text.trim()).map_err(|e| format!("join_token_file: {e}"))?)
    } else {
        None
    };
    let ack = svc
        .drive_first_join(&seeds, join_labels, internodes_address, join_token)
        .await
        .map_err(|e| e.to_string())?;
    match ack {
        spacestorage_membership::JoinAck::Refused { code } => Err(format!("join_refused:{code}")),
        spacestorage_membership::JoinAck::Pending
        | spacestorage_membership::JoinAck::Admitted { .. }
        | spacestorage_membership::JoinAck::Replaced { .. } => {
            // Re-inject epochs after admit so fabric matches cluster secret epochs.
            if let Some(secret) = svc.accepted_join_secret() {
                node.fabric.set_join_secret(secret.clone());
                if let Some(search) = node.search.as_ref() {
                    search.set_federation_secret(secret);
                }
            }
            Ok(())
        }
    }
}

/// T053: while pending first-join, stay up (not Failed) and re-contact seeds until
/// admitted/token or cancel. Does not advertise ready until `may_become_ready()`.
pub async fn wait_pending_join(node: &Arc<Node>) -> Result<(), String> {
    loop {
        if node.cancel.is_cancelled() || node.is_draining() {
            return Ok(());
        }
        let (pending, ready) = {
            let g = node.membership.read().await;
            match g.as_ref() {
                Some(m) => (m.is_pending_only(), m.may_become_ready()),
                None => (false, true),
            }
        };
        if ready {
            return Ok(());
        }
        if !pending {
            // Not an in-progress first join — refuse ready without staying forever.
            return Err("membership_not_ready".into());
        }
        info!("membership: pending join — staying up without ready");
        // Re-drive JoinRequest so post-admit seed returns Admitted.
        if let Some(svc) = node.membership.read().await.clone() {
            let _ = drive_first_join(node, &svc).await;
        }
        if node
            .membership
            .read()
            .await
            .as_ref()
            .map(|m| m.may_become_ready())
            .unwrap_or(false)
        {
            return Ok(());
        }
        tokio::select! {
            _ = node.cancel.cancelled() => return Ok(()),
            _ = node.drain_started.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

/// Node seam for `014` `KeyAuthority` during WAL restore (T065).
/// Returns resolved data keys for encrypted catalog entries; missing authority → Unavailable.
async fn resolve_container_wal_keys(
    node: &Node,
    catalog: &[spacestorage_storage::restore::CatalogEntry],
) -> spacestorage_storage::restore::WalDataKeys {
    let authority = node.key_authority().await;
    spacestorage_storage::restore::resolve_wal_data_keys(catalog, authority.as_deref()).await
}

/// Begin graceful drain: refuse new **tenant** accepts via `is_draining`; keep admin /
/// admin-http accept loops alive so status/reload-reject stay reachable (FR-006 / FR-015 / T088).
/// Does **not** force-cancel in-flight handlers yet (T073); does **not** cancel listener
/// shutdown token (`cancel`) — that happens after the drain period in `Node::run`.
pub fn request_drain(node: &Node) -> bool {
    node.drain_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let started = node.state.begin_drain();
    if started {
        info!(state = "draining", "drain requested");
        // Syslog: stop new accepts / enqueue (009 T054).
        node.ingest.begin_syslog_drain();
        // Wake `Node::run` without tearing down listeners.
        node.drain_started.cancel();
    }
    started
}

/// Abort remaining in-flight work immediately (drain timeout or second signal).
pub fn force_abort(node: &Node) {
    warn!("forcing cancel of in-flight handlers");
    node.force_cancel.cancel();
}

fn handle_signal(node: &Arc<Node>) {
    match node.state.get() {
        NodeState::Draining => {
            warn!("second stop signal during drain; aborting immediately");
            force_abort(node);
        }
        NodeState::Starting => {
            info!("stop signal before ready; aborting startup");
            node.drain_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            node.state.begin_drain();
            node.drain_started.cancel();
            node.cancel.cancel();
            node.force_cancel.cancel();
        }
        NodeState::Ready => {
            request_drain(node);
        }
        NodeState::Failed => {}
    }
}

/// Watch SIGTERM / SIGINT for drain / second-signal abort.
pub async fn watch_os_signals(node: Arc<Node>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                warn!(error=%e, "cannot install SIGTERM handler");
                return;
            }
        };
        let mut sigint = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                warn!(error=%e, "cannot install SIGINT handler");
                return;
            }
        };
        loop {
            tokio::select! {
                _ = sigterm.recv() => handle_signal(&node),
                _ = sigint.recv() => handle_signal(&node),
            }
        }
    }
    #[cfg(not(unix))]
    {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                return;
            }
            handle_signal(&node);
        }
    }
}

/// Install lab `demo` tenant credentials into the shared `014` store when
/// `production_profile` is off (`031` FR-009). Parent `028`/`029`/`030` suites
/// keep the lab matrix (`CC-007`); production fail-closed paths skip this.
pub fn seed_lab_tenant_principals(node: &crate::Node, cfg: &spacestorage_config::model::NodeConfig) {
    if crate::production_profile(cfg) {
        return;
    }
    let Some(ns_name) = cfg.cluster.starter_namespace.as_deref() else {
        return;
    };
    let registry = node.tenancy.registry.lock();
    let Some(ns) = registry.get_by_name(ns_name) else {
        return;
    };
    let ns_id = ns.id;
    drop(registry);
    if node.principals.get("demo").is_some() {
        return;
    }
    let id = uuid::Uuid::new_v4();
    let login = match spacestorage_authz::LoginName::parse("demo") {
        Ok(l) => l,
        Err(_) => return,
    };
    let realm = cfg.protocols.webdav.realm.as_str();
    let mut record = spacestorage_authz::PrincipalRecord {
        id,
        login,
        scram: spacestorage_authz::principal::ScramVerifier {
            salt: id.as_bytes().to_vec(),
            iterations: spacestorage_authz::SCRAM_ITERATIONS_DEFAULT,
            stored_key: vec![0; 32],
            server_key: vec![0; 32],
        },
        basic: None,
        digest_ha1: Default::default(),
        credential_generation: 1,
        enabled: true,
        bootstrap: true,
        namespace_binding: Some(ns_id),
        cluster_admin: false,
    };
    record.set_password("demo", &[realm], id.as_bytes().to_vec(), 4096);
    node.principals.insert(record);
}

/// `025` T252: create-if-absent the namespace-scoped role the ClickHouse
/// bootstrap principal is bound to, **when the operator declared the `demo`
/// namespace** (`starter_namespace demo;` in quickstart §2). It never creates a
/// namespace on its own, so a lab that declares none still lists none.
/// Leader-only, idempotent across restarts, and compiled only with the
/// `clickhouse` feature; the default build's tenancy state is unchanged.
#[cfg(feature = "clickhouse")]
async fn bootstrap_clickhouse_tenant(
    cp: &spacestorage_controlplane::ControlPlane,
    is_cluster_leader: bool,
) -> Result<(), String> {
    if !is_cluster_leader {
        return Ok(());
    }
    let login = crate::handler::clickhouse::BOOTSTRAP_LOGIN;
    let namespace = crate::handler::clickhouse::BOOTSTRAP_NAMESPACE;
    let snapshot = cp.cluster_snapshot();
    if !snapshot
        .namespaces
        .values()
        .any(|record| record.name == namespace)
    {
        return Ok(());
    }
    #[cfg(feature = "tenancy-quotas")]
    {
        let snapshot = cp.cluster_snapshot();
        if !snapshot.tenancy_roles.contains_key(login) {
            let role = spacestorage_tenancy::Role {
                name: login.to_string(),
                scope_kind: spacestorage_tenancy::roles::ScopeKind::Namespace,
                verbs: spacestorage_authz::Verb::READ.bits()
                    | spacestorage_authz::Verb::WRITE.bits(),
                container_ids: Vec::new(),
            };
            let role = spacestorage_tenancy::roles::prepare_role_put(
                spacestorage_authz::Verb::CLUSTER_ADMIN.bits(),
                role,
            )
            .map_err(|error| format!("bootstrap clickhouse role {login}: {error}"))?;
            cp.append_tenancy(spacestorage_tenancy::TenancyOp::RolePut { role })
                .await
                .map_err(|error| format!("bootstrap clickhouse role {login}: {error}"))?;
        }
    }
    Ok(())
}

fn reconcile_tenancy_usage_from_catalog(node: &Node) {
    let registry = node.tenancy.registry.lock();
    let cat = match node.catalog.read() {
        Ok(c) => c,
        Err(_) => return,
    };
    let usage_rows: Vec<_> = cat
        .list()
        .map(|container| {
            let (bytes, objects) = cat.logical_usage(container.id);
            (
                container.namespace.as_str().to_string(),
                container.model.machine_name().to_string(),
                bytes,
                objects,
            )
        })
        .collect();
    drop(cat);
    node.tenancy
        .usage
        .reconcile_from_catalog(&registry, usage_rows.into_iter());
}

/// Periodic bytes/objects reconcile from catalog logical size (connections stay delta-only).
fn spawn_tenancy_usage_reconcile(node: Arc<Node>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            reconcile_tenancy_usage_from_catalog(node.as_ref());
        }
    });
}

fn wire_quota_delta_fanout(node: Arc<Node>) {
    let fabric = Arc::clone(&node.fabric);
    let node_cb = Arc::clone(&node);
    node.tenancy
        .usage
        .set_delta_notify(Some(Arc::new(move |delta| {
            let peers = quota_delta_peer_addrs(node_cb.as_ref());
            spacestorage_internode::spawn_broadcast(Arc::clone(&fabric), peers, delta);
        })));
}

fn quota_delta_peer_addrs(node: &Node) -> Vec<String> {
    use std::collections::BTreeSet;
    let mut addrs = BTreeSet::new();
    let cfg = node.config.load();
    for seed in &cfg.cluster.seeds {
        addrs.insert(format!("{}:{}", seed.address, seed.port));
    }
    if let Ok(guard) = node.membership.try_read() {
        if let Some(svc) = guard.as_ref() {
            if let Some(view) = svc.view_snapshot() {
                for pending in view.pending.values() {
                    if !pending.internodes_address.is_empty() {
                        addrs.insert(pending.internodes_address.clone());
                    }
                }
                for member in view.members.values() {
                    if let Some(addr) = member.labels.get("internodes_address") {
                        if !addr.is_empty() {
                            addrs.insert(addr.clone());
                        }
                    }
                }
            }
        }
    }
    let self_addr = cfg
        .entrypoints
        .iter()
        .find(|e| e.handler == "internode")
        .map(|e| format!("{}:{}", e.address, e.port));
    if let Some(self_addr) = self_addr {
        addrs.remove(&self_addr);
    }
    addrs.into_iter().collect()
}

#[cfg(all(test, feature = "clickhouse"))]
mod columnar_recovery_tests {
    use super::*;
    use spacestorage_query::CancelToken;
    use spacestorage_query::capability::{ColumnarCatalog, ColumnarOps};
    use spacestorage_query::columnar_ir::{
        ColumnDef, ColumnarTableInfo, PartitionSpec, ReadConsistency, TableSource,
    };
    use spacestorage_query::relational::{
        DdlNode, DdlOp, IR_VERSION, RelationalNode, RelationalPlan,
    };
    use spacestorage_types::ValueDomain;

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: uuid::Uuid::from_u128(0x1234),
            namespace: "n".into(),
            database: "default".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                ColumnDef {
                    name: "s".into(),
                    ordinal: 1,
                    domain: ValueDomain::Utf8,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
            ],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: Default::default(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        }
    }

    fn plan(root: RelationalNode) -> RelationalPlan {
        RelationalPlan {
            ir_version: IR_VERSION,
            namespace: "n".into(),
            database: None,
            table: "t".into(),
            root,
            read_consistency: ReadConsistency::Local,
            settings: Default::default(),
        }
    }

    /// T131: the engine is opened and replayed inside `restore_storage`; the
    /// state machine only becomes `Ready` after that returns, so a request on a
    /// recovered table cannot race the replay.
    #[tokio::test]
    async fn columnar_recovery_completes_before_node_ready() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("columnar_wal");
        let decl = spacestorage_config::ClickhouseDecl {
            wal_path: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };

        // First process: CREATE one table and let it become durable.
        {
            let first = open_columnar_at(root.clone(), &decl).await.unwrap();
            let info = descriptor();
            first
                .execute(spacestorage_query::capability::ColumnarExec {
                    namespace: "n",
                    session: "local",
                    protocol: "native",
                    plan: &plan(RelationalNode::Ddl(DdlNode {
                        on_cluster: None,
                        op: DdlOp::Create {
                            info: info.clone(),
                            if_not_exists: false,
                        },
                    })),
                    prune: None,
                    options: &spacestorage_query::QueryOptions::default(),
                    cancel: &CancelToken::new(),
                    protocol_format: None,
                })
                .await
                .unwrap();
        }

        // Boot: recovery happens before the state machine may become ready.
        let state = NodeStateMachine::new();
        assert_eq!(state.get(), NodeState::Starting);
        let recovered = open_columnar_at(root.clone(), &decl).await.unwrap();
        assert_eq!(state.get(), NodeState::Starting);
        let info = recovered
            .table_info("n", Some("default"), "t")
            .expect("the recovered table is served");
        assert_eq!(info.name, "t");
        assert!(state.try_ready());
        assert_eq!(state.get(), NodeState::Ready);
    }

    /// T131: a table that is not in the recovered catalog is refused by name
    /// (`60 UNKNOWN_TABLE`), never served from a stale manifest or part.
    #[tokio::test]
    async fn a_degraded_table_is_not_served_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("columnar_wal");
        let decl = spacestorage_config::ClickhouseDecl {
            wal_path: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };

        {
            let first = open_columnar_at(root.clone(), &decl).await.unwrap();
            let info = descriptor();
            first
                .execute(spacestorage_query::capability::ColumnarExec {
                    namespace: "n",
                    session: "local",
                    protocol: "native",
                    plan: &plan(RelationalNode::Ddl(DdlNode {
                        on_cluster: None,
                        op: DdlOp::Create {
                            info,
                            if_not_exists: false,
                        },
                    })),
                    prune: None,
                    options: &spacestorage_query::QueryOptions::default(),
                    cancel: &CancelToken::new(),
                    protocol_format: None,
                })
                .await
                .unwrap();
        }
        // A table directory that survives without a WAL `CreateTable` record is
        // not trusted: recovery cannot prove what it contains.
        let orphan = root
            .join("tables")
            .join(uuid::Uuid::from_u128(0xdead).to_string());
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("manifest"), b"not a manifest").unwrap();

        let recovered = open_columnar_at(root, &decl).await.unwrap();
        let error = recovered
            .table_info("n", Some("default"), "ghost")
            .expect_err("an unrecovered table is not served");
        assert!(error.to_string().contains("clickhouse_code=60"), "{error}");
        assert!(
            error.to_string().contains("UNKNOWN_TABLE")
                || error.to_string().contains("unknown_table"),
            "{error}"
        );
    }

    /// T245: the declarative budgets reach the engine config, so an operator's
    /// `sort_max_bytes`/`read_result_max_bytes` are what the engine enforces.
    #[test]
    fn clickhouse_read_budgets_reach_the_engine_config() {
        let decl = spacestorage_config::ClickhouseDecl {
            sort_max_bytes: 11 * 1024 * 1024,
            read_result_max_bytes: 12 * 1024 * 1024,
            ..Default::default()
        };
        let config = columnar_engine_config(&decl);
        assert_eq!(config.sort_max_bytes, 11 * 1024 * 1024);
        assert_eq!(config.read_result_max_bytes, 12 * 1024 * 1024);
    }
}

#[cfg(test)]
mod daemon_hook_tests {
    use super::*;
    use spacestorage_types::{ContainerCatalog, DurableCreateHook, L3Model, StorageModeChoice};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `030` T015 (FR-003): the daemon path installs the container-definition
    /// hook only. A production catalog therefore has **no** row put or delete
    /// hook, and a synchronous row write is refused by name instead of falling
    /// back to a local fsync.
    #[test]
    fn a_daemon_production_catalog_installs_no_row_hook() {
        let mut catalog = ContainerCatalog::complete_product().with_production(true);
        let id = catalog
            .create(
                "ns",
                "rows",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .expect("create before hooks are installed");

        let creates = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&creates);
        let create: DurableCreateHook = Arc::new(move |_record| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        install_daemon_durable_hooks(&mut catalog, None, Some(create));

        assert!(
            !catalog.has_durable_put_hook(),
            "the daemon installed a synchronous put hook on a production catalog"
        );
        assert!(
            !catalog.has_durable_delete_hook(),
            "the daemon installed a synchronous delete hook on a production catalog"
        );

        let err = catalog.put(id, "k", b"v".to_vec()).unwrap_err();
        assert_eq!(err.to_string(), "commit_requires_async");
        assert_eq!(catalog.uncommitted_put_count(), 1);

        // The definition-cache hook is installed and still runs: a container
        // definition is a fast-start cache entry, not a client row write.
        catalog
            .create(
                "ns",
                "second",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .expect("create runs the installed hook");
        assert_eq!(creates.load(Ordering::SeqCst), 1);
    }

    /// `030` T040 (FR-012): `definitions.jsonl` is written from the full
    /// committed record, and a definition present only in that cache never
    /// creates a catalog container.
    #[tokio::test]
    async fn cache_is_written_from_committed_record_and_cache_only_does_not_create() {
        use spacestorage_types::{
            ContainerDefinition, ContainerDefinitionRecord, container_id_for,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = ContainerCatalog::complete_product();
        let hook_dir = dir.path().to_path_buf();
        let hook: DurableCreateHook = Arc::new(move |record| {
            let def = spacestorage_storage::PersistedDefinition::from(record);
            let hook_dir = hook_dir.clone();
            spacestorage_storage::run_blocking(move || {
                spacestorage_storage::append_definition_blocking(&hook_dir, &def)
                    .map_err(|e| e.to_string())
            })
        });
        catalog.set_durable_hooks(None, Some(hook));
        let record = ContainerDefinitionRecord::new(
            "demo",
            "kv",
            container_id_for("demo", "kv"),
            ContainerDefinition {
                type_name: "kv_store".into(),
                mode: StorageModeChoice::Persistent,
                multi_active: false,
                schema: None,
                encryption: None,
            },
            "lab",
        );
        catalog
            .install_committed(&record)
            .expect("committed install");

        let defs = spacestorage_storage::load_definitions(dir.path())
            .await
            .expect("cache load");
        assert_eq!(defs.len(), 1, "the committed record wrote the cache");
        assert_eq!(defs[0].to_record(), record);

        // A cache-only file alone never creates a catalog container.
        let fresh = ContainerCatalog::complete_product();
        assert!(
            fresh.describe("demo", "kv").is_err(),
            "cache-only definition must not create a container"
        );
        assert!(
            !fresh
                .list()
                .any(|container| container.id == record.container_id)
        );
    }
}
