pub mod admin;
pub mod buffer;
pub mod commit;
pub mod engine_mount;
pub mod effective;
pub mod entrypoint;
pub mod handler;
pub mod ingest_append;
pub mod job_driver;
pub mod kafka_runtime;
pub mod later_surfaces;
pub mod lifecycle;
pub mod logging;
pub mod namespace_catalog;
pub mod quorum;
pub mod reload;
pub mod replica_plan;
pub mod runtime;
pub mod stats;

use crate::buffer::BufferRegistry;
use crate::effective::EffectiveStore;
use crate::handler::elasticsearch::{SearchEngineDecision, decide_search_engine};
use crate::handler::{HandlerRegistry, admin_http, admin_tcp, echo, fabric, postgresql, redis};
use crate::later_surfaces::LaterSurfaces;
use crate::lifecycle::{NodeState, NodeStateMachine};
use crate::stats::Stats;
use arc_swap::ArcSwap;
use spacestorage_config::NodeConfig;
use spacestorage_crypto::SharedKeyAuthority;
use spacestorage_handler_cassandra::engine::{CassandraEngine, EngineConfig};
use spacestorage_membership::MembershipService;
use spacestorage_storage::StorageEngine;
use spacestorage_types::{ContainerCatalog, RowMaterialization};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};
use uuid::Uuid;

pub struct Node {
    pub config_path: PathBuf,
    pub config: Arc<ArcSwap<NodeConfig>>,
    pub state: Arc<NodeStateMachine>,
    pub effective: Arc<EffectiveStore>,
    pub handlers: Arc<RwLock<HandlerRegistry>>,
    pub buffers: Arc<BufferRegistry>,
    pub stats: Arc<Stats>,
    /// First-binary L3 container catalog (create/describe/CRUD/drop before protocol wiring).
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    /// The one `023` search engine of this process (`None` → the `elasticsearch`
    /// handler refuses with `503 search_engine_unavailable`).
    pub search: Option<Arc<spacestorage_search::index::IndexEngine>>,
    /// Why `search` is absent (`023` T065): the refusal names this reason.
    pub search_refusal: Option<String>,
    /// Open storage engine after restore (013); held for runtime I/O.
    pub storage: tokio::sync::RwLock<Option<Arc<StorageEngine>>>,
    /// Domain HLC. Floor is `max(clock file, WAL / version-log HLC)` before ready.
    pub domain_clock: tokio::sync::RwLock<Option<Arc<spacestorage_clocks::DomainClock>>>,
    /// The node's one columnar engine (`025` T132/T133). Empty until
    /// `restore_storage` opens and recovers it, before `NodeState::Ready`.
    pub columnar: Arc<std::sync::RwLock<Option<spacestorage_query::capability::SharedColumnarOps>>>,
    /// The node's one bounded columnar scheduler (`025` T082/T266). `open_columnar`
    /// starts it after recovery and `run` drains it before the process exits, so
    /// the documented merge policy actually runs and a merge is never killed
    /// mid-write on shutdown.
    #[cfg(feature = "clickhouse")]
    pub columnar_scheduler:
        Arc<std::sync::Mutex<Option<spacestorage_columnar::engine::MergeSchedulerHandle>>>,
    /// Optional `014` envelope KeyAuthority for WAL decrypt-on-restore (T065).
    key_authority: tokio::sync::RwLock<Option<SharedKeyAuthority>>,
    /// Cluster membership (011); `None` when no cluster bootstrap/join/name configured.
    pub membership: Arc<tokio::sync::RwLock<Option<Arc<MembershipService>>>>,
    /// Raft control plane (006); `None` until membership starts with internodes.
    pub controlplane:
        Arc<tokio::sync::RwLock<Option<Arc<spacestorage_controlplane::ControlPlane>>>>,
    /// Coordinator-local quota usage and cluster-applied namespace cache (`007`).
    pub tenancy: Arc<spacestorage_tenancy::Tenancy>,
    /// Local `004` replica describe when RaftClusterStore is not selected yet (T098/T099).
    /// When controlplane is live, prefer `cluster_snapshot().replica_describe`.
    pub placement_describe: Arc<RwLock<spacestorage_placement::DescribeSnapshot>>,
    /// Shared internode/replication fabric (012); join secret injected after membership.
    pub fabric: Arc<spacestorage_internode::FabricRuntime>,
    /// Global `/metrics` exposition (008 / 016 G1).
    pub metrics: Arc<spacestorage_observability::Metrics>,
    /// Data migration / transform / backup jobs (010).
    pub jobs: Arc<spacestorage_migrate::JobService>,
    /// The node's Cassandra engine (real CQL engine + native protocol). Opened
    /// lazily by [`Node::cassandra_engine`] and eagerly during startup.
    pub cassandra: Arc<
        tokio::sync::RwLock<Option<Arc<spacestorage_handler_cassandra::engine::CassandraEngine>>>,
    >,
    /// Base data directory the Cassandra engine opens (`<dir>/cassandra`).
    cassandra_data_dir: PathBuf,
    /// Membership id for Redis mutable-key leases; filled before ready.
    redis_key_lease_holder: Arc<std::sync::RwLock<Option<Uuid>>>,
    /// Admin UI (009 slice 11).
    pub admin_ui: Arc<std::sync::RwLock<spacestorage_admin_ui::AdminUiState>>,
    /// `014` SessionToken store for admin/UI bearer sessions.
    pub sessions: Arc<std::sync::RwLock<spacestorage_authz::SessionTokenStore>>,
    /// Shared `014` principal credentials (admin-http password login).
    pub principals: Arc<spacestorage_authz::PrincipalStore>,
    /// Projected durable protocol access keys (`031` FR-012).
    pub access_keys: Arc<spacestorage_authz::AccessKeyStore>,
    /// In-process audit log for `audit_list` (018); cluster-log apply deferred.
    pub audit: Arc<spacestorage_authz::SharedAuditLog>,
    /// Kafka / syslog ingest (009 slice 11).
    pub ingest: Arc<spacestorage_ingest::IngestRuntime>,
    /// Later-not-first product surfaces (L0, legal-hold, CDC, compositions, billing).
    pub later: LaterSurfaces,
    /// Cancelled when drain begins — wakes `run` (does **not** stop accept loops).
    pub drain_started: CancellationToken,
    /// Cancelled to stop accept loops (after drain period, startup abort, or test shutdown).
    pub cancel: CancellationToken,
    /// Cancelled after drain timeout or second signal — aborts in-flight handlers.
    pub force_cancel: CancellationToken,
    pub tasks: TaskTracker,
    pub reload_lock: Mutex<()>,
    pub started_at: Instant,
    pub worker_threads: u32,
    pub threads_source: String,
    pub drain_flag: Arc<AtomicBool>,
    /// Process-local connection / query admission counters (015 FR-011).
    pub session_counters: Arc<spacestorage_compat::SessionCounters>,
    /// Vector engine slot filled during startup (`020` FR-120). Handlers hold a
    /// [`engine_mount::SlotVectorCapability`] that reads this slot.
    pub vector: Arc<std::sync::RwLock<Option<Arc<spacestorage_vector::VectorEngine>>>>,
    /// Shared Prometheus / dialect time-series registry (`021` FR-116).
    pub timeseries: engine_mount::TimeseriesHub,
    /// The node's one `030` commit service.
    ///
    /// `Some` for every release profile above `first-binary`, filled in
    /// [`Node::boot`] after the `Arc<Node>` exists and before handlers register.
    /// The service holds `Weak<Node>` and resolves the control plane lazily, so
    /// it outlives the gap between boot and [`lifecycle::start_controlplane`].
    /// The same injection shape as `with_engine_handle`: an `Arc`'d slot shared
    /// with the handler, no global, no `OnceLock`.
    pub commit: Arc<std::sync::RwLock<Option<Arc<dyn spacestorage_commit::CommitService>>>>,
    /// MongoDB SCRAM namespace bindings projected from cluster principals (`031`).
    pub mongodb_projected_bindings:
        Arc<std::sync::RwLock<std::collections::HashMap<String, Vec<String>>>>,
    /// Last cluster apply generation installed into the local identity stores.
    pub identity_generation: std::sync::atomic::AtomicU64,
    /// Serializes identity `replace_all` so a stale snapshot cannot land after a newer one.
    pub identity_projection: std::sync::Mutex<()>,
}

/// Whether the daemon-built catalog is a **production** catalog (`030` FR-003).
///
/// This is the daemon's configuration seam: [`Node::new`] passes the result to
/// [`ContainerCatalog::with_production`], so the decision is made once, where
/// the process is built, and not by a build feature or a `storage {}` key that
/// an operator could use to re-open a local acknowledgement path.
///
/// `030` T030 builds the daemon-set seam and the refusal; T120 arms the flag
/// once every protocol surface commits through [`CommitService`].
pub fn commit_path_production(_cfg: &NodeConfig) -> bool {
    true
}

/// Whether cluster safety credentials and listeners are fail-closed (`031`).
pub fn production_profile(cfg: &NodeConfig) -> bool {
    cfg.cluster.production_profile
}

/// Resolve the namespace a listener binds when no credential names one:
/// configured `starter_namespace` wins, then the first non-empty declared
/// namespace, then `fallback` (`031` FR-009/FR-010).
pub fn resolve_listener_namespace<'a, I>(starter: Option<&str>, declared: I, fallback: &str) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    if let Some(name) = starter.map(str::trim).filter(|name| !name.is_empty()) {
        return name.to_string();
    }
    for name in declared {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    fallback.to_string()
}

impl Node {
    pub fn is_draining(&self) -> bool {
        self.drain_flag.load(Ordering::SeqCst) || matches!(self.state.get(), NodeState::Draining)
    }

    /// Optional `014` KeyAuthority used when decrypting encrypted WAL payloads on restore.
    pub async fn key_authority(&self) -> Option<SharedKeyAuthority> {
        self.key_authority.read().await.clone()
    }

    /// Open (or return) the node's Cassandra engine. The engine owns the CQL
    /// schema, the per-table stores, the shared commit log and hinted handoff.
    pub async fn open_cassandra_engine(&self) -> Result<Arc<CassandraEngine>, String> {
        let mut guard = self.cassandra.write().await;
        if let Some(engine) = guard.as_ref() {
            return Ok(Arc::clone(engine));
        }
        let mut config = EngineConfig::new(&self.cassandra_data_dir);
        {
            let snapshot = self.config.load();
            if let Some(name) = snapshot.cluster.name.as_ref() {
                if !name.is_empty() {
                    config.cluster_name = name.clone();
                }
            }
        }
        let snapshot = self.config.load();
        let mut membership_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, snapshot.node_name.as_bytes());
        if let Some(svc) = self.membership.read().await.as_ref() {
            if let Some(id) = svc.node_id() {
                membership_id = id;
            }
        }
        config.node.host_id = membership_id;
        if production_profile(&snapshot) {
            config.production_auth = Some(Arc::new(
                spacestorage_handler_cassandra::auth::ProductionAuth::new(
                    Arc::clone(&self.principals),
                    Arc::clone(&self.tenancy),
                ),
            ));
        }
        let engine = CassandraEngine::open(config)
            .await
            .map_err(|error| error.to_string())?;
        let engine = if let Some(commit) = self.commit.read().ok().and_then(|slot| slot.clone()) {
            let engine = engine
                .with_commit(commit)
                .with_catalog(Arc::clone(&self.catalog));
            if let Ok(mut catalog) = self.catalog.write() {
                let trims = engine.recover_from_catalog(&catalog);
                for (container_id, catalog_after) in trims {
                    let _ = catalog.replace_rows(
                        container_id,
                        catalog_after,
                        RowMaterialization::Hydration,
                    );
                }
            }
            engine
        } else {
            engine
        };
        let committed_tables: Vec<spacestorage_types::ContainerDefinitionRecord> =
            match self.controlplane.read().await.as_ref() {
                Some(cp) => cp.cluster_snapshot().containers.values().cloned().collect(),
                None => Vec::new(),
            };
        engine
            .merge_committed_schema(&committed_tables)
            .await
            .map_err(|error| error.to_string())?;
        *guard = Some(Arc::clone(&engine));
        Ok(engine)
    }

    /// The node's Cassandra engine, opening it on first use.
    pub async fn cassandra_engine(&self) -> Result<Arc<CassandraEngine>, String> {
        if let Some(engine) = self.cassandra.read().await.as_ref() {
            return Ok(Arc::clone(engine));
        }
        self.open_cassandra_engine().await
    }

    /// Install envelope KeyAuthority (014) for WAL encrypt/decrypt seams.
    pub async fn set_key_authority(&self, auth: Option<SharedKeyAuthority>) {
        *self.key_authority.write().await = auth;
    }

    /// Load the on-disk master key so admin sessions can be HMAC bearers.
    /// A missing file leaves the in-memory token store in place.
    pub async fn install_session_hmac_key(&self) {
        if self
            .sessions
            .read()
            .map(|store| store.hmac_key_loaded())
            .unwrap_or(true)
        {
            return;
        }
        let path = self
            .config
            .load()
            .effective_master_key_file()
            .map(str::to_string);
        let Some(path) = path else {
            if let Ok(mut store) = self.sessions.write() {
                store.mark_hmac_key_absent();
            }
            return;
        };
        match spacestorage_crypto::MasterKey::load(path).await {
            Ok(key) => {
                if let Ok(mut store) = self.sessions.write() {
                    store.set_hmac_key(key.bytes().to_vec());
                }
            }
            Err(error) => {
                warn!(
                    %error,
                    "admin session hmac: master key not loaded; sessions stay process-local"
                );
                if let Ok(mut store) = self.sessions.write() {
                    store.mark_hmac_key_absent();
                }
            }
        }
    }

    pub fn handler_names(&self) -> Vec<String> {
        self.handlers.read().unwrap().names()
    }

    pub fn boot(
        config_path: PathBuf,
        cfg: NodeConfig,
        worker_threads: u32,
        threads_source: String,
    ) -> Arc<Self> {
        let domain = cfg
            .cluster
            .quorum_domain
            .clone()
            .unwrap_or_else(|| "default".into());
        let buffers = BufferRegistry::from_config(&cfg);
        let effective = EffectiveStore::new(&cfg, worker_threads, &threads_source, vec![]);
        let storage_data_dir = cfg.storage_data_dir.as_ref().map(PathBuf::from);
        let cassandra_data_dir = cfg
            .storage_data_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                config_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("data")
            });
        let replication_dir = cfg
            .storage_data_dir
            .as_ref()
            .map(|d| PathBuf::from(d).join("replication"))
            .unwrap_or_else(|| {
                config_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("data")
                    .join("replication")
            });
        let fabric_cfg =
            spacestorage_internode::FabricConfig::require_always_on(true, true, domain)
                .expect("internode+replication required");
        // Empty until membership bootstrap/restore injects the join secret (T073).
        let fabric_rt = Arc::new(spacestorage_internode::FabricRuntime::new(
            fabric_cfg,
            Vec::new(),
        ));
        let mut trust_pems: Vec<std::path::PathBuf> = Vec::new();
        for ep in cfg.entrypoints.iter().filter(|e| {
            e.handler == "internode" || e.handler == "replication"
        }) {
            if ep.transport == spacestorage_config::model::Transport::Tls {
                if let Some(tls) = ep.tls.as_ref() {
                    let path = std::path::PathBuf::from(&tls.certificate);
                    if !trust_pems.contains(&path) {
                        trust_pems.push(path);
                    }
                }
            }
        }
        if !trust_pems.is_empty() {
            spacestorage_internode::connect::install_tls_trust_pems(trust_pems);
        }
        let durable = Arc::new(spacestorage_replication::DurableAccept::new(
            replication_dir,
            1,
        ));
        let metrics = Arc::new(spacestorage_observability::Metrics::default());
        let slice10 = true;
        let slice11 = true;
        let jobs = Arc::new(
            spacestorage_migrate::JobService::new(slice10).with_metrics(Arc::clone(&metrics)),
        );
        let ingest = Arc::new(
            spacestorage_ingest::IngestRuntime::new(slice11).with_metrics(Arc::clone(&metrics)),
        );
        let token_file = cfg.admin_token_file.clone();
        let sessions = Arc::new(std::sync::RwLock::new(
            spacestorage_authz::SessionTokenStore::new(),
        ));
        let principals = Arc::new(spacestorage_authz::PrincipalStore::new());
        let access_keys = Arc::new(spacestorage_authz::AccessKeyStore::new());
        let audit = Arc::new(spacestorage_authz::SharedAuditLog::new());
        let sessions_for_ui = Arc::clone(&sessions);
        // The node is the complete product (`CLIENT_RELEASE`), so its single
        // catalog carries the complete-product type set. `new()` is the
        // first-binary baseline and would refuse the `search_index`/
        // `vector_collection`/`timeseries` descriptors the wired engines create.
        //
        // `production` comes from the daemon configuration: a daemon-built
        // catalog is a production catalog, and a production catalog refuses every
        // synchronous row write (`030` FR-003, T030).
        let catalog = Arc::new(RwLock::new(
            ContainerCatalog::complete_product().with_production(commit_path_production(&cfg)),
        ));
        let search_profile = spacestorage_release_profile::ReleaseProfile::parse(CLIENT_RELEASE)
            .expect("CLIENT_RELEASE names a release profile");
        let (search, search_refusal) = match decide_search_engine(
            search_profile,
            &cfg,
            &config_path,
            Arc::clone(&catalog),
        ) {
            SearchEngineDecision::Build(engine) => (Some(engine), None),
            SearchEngineDecision::Refuse(reason) => {
                warn!(%reason, "search engine not wired; the elasticsearch handler will refuse");
                (None, Some(reason))
            }
        };
        let admin_ui = {
            let st = if slice11 {
                spacestorage_admin_ui::AdminUiState {
                    slice11_enabled: true,
                    map: spacestorage_admin_ui::MapComposer::empty(),
                    console: spacestorage_admin_ui::ConsoleService::new(true),
                    resolve_principal: Arc::new(move |t| {
                        // Real `014` SessionToken resolve (AuthLogin). Fallback: static
                        // admin token file still mints an implicit cluster-admin session
                        // view only when it matches exactly (bootstrap seam).
                        if t.is_empty() {
                            return None;
                        }
                        if let Ok(store) = sessions_for_ui.read() {
                            if let Some(rec) = store.resolve(t) {
                                return Some(if rec.cluster_admin {
                                    spacestorage_admin_ui::UiPrincipal::cluster_admin(rec.login)
                                } else {
                                    spacestorage_admin_ui::UiPrincipal::unprivileged(rec.login)
                                });
                            }
                        }
                        let expected = token_file
                            .as_ref()
                            .and_then(|p| std::fs::read_to_string(p).ok())
                            .unwrap_or_default();
                        if crate::admin::auth::check_bearer(t, expected.trim()) {
                            // Static file token is not a SessionToken — refuse UI until AuthLogin.
                            return None;
                        }
                        None
                    }),
                }
            } else {
                spacestorage_admin_ui::AdminUiState::disabled()
            };
            Arc::new(std::sync::RwLock::new(st))
        };
        let node = Arc::new(Self {
            config_path,
            config: Arc::new(ArcSwap::from_pointee(cfg)),
            state: Arc::new(NodeStateMachine::new()),
            effective: Arc::new(effective),
            handlers: Arc::new(RwLock::new(HandlerRegistry::new())),
            buffers: Arc::new(buffers),
            stats: Arc::new(Stats::new(worker_threads)),
            catalog: Arc::clone(&catalog),
            search,
            search_refusal,
            storage: tokio::sync::RwLock::new(None),
            domain_clock: tokio::sync::RwLock::new(None),
            columnar: Arc::new(std::sync::RwLock::new(None)),
            #[cfg(feature = "clickhouse")]
            columnar_scheduler: Arc::new(std::sync::Mutex::new(None)),
            key_authority: tokio::sync::RwLock::new(None),
            membership: Arc::new(tokio::sync::RwLock::new(None)),
            controlplane: Arc::new(tokio::sync::RwLock::new(None)),
            tenancy: Arc::new(spacestorage_tenancy::Tenancy::new()),
            placement_describe: Arc::new(RwLock::new(
                spacestorage_placement::DescribeSnapshot::default(),
            )),
            fabric: Arc::clone(&fabric_rt),
            metrics,
            jobs,
            cassandra: Arc::new(tokio::sync::RwLock::new(None)),
            cassandra_data_dir,
            redis_key_lease_holder: Arc::new(std::sync::RwLock::new(None)),
            admin_ui,
            sessions,
            principals,
            access_keys,
            audit,
            ingest,
            later: LaterSurfaces::new(),
            drain_started: CancellationToken::new(),
            cancel: CancellationToken::new(),
            force_cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            reload_lock: Mutex::new(()),
            started_at: Instant::now(),
            worker_threads,
            threads_source,
            drain_flag: Arc::new(AtomicBool::new(false)),
            session_counters: Arc::new(spacestorage_compat::SessionCounters::new()),
            commit: Arc::new(std::sync::RwLock::new(None)),
            mongodb_projected_bindings: Arc::new(std::sync::RwLock::new(
                std::collections::HashMap::new(),
            )),
            identity_generation: std::sync::atomic::AtomicU64::new(0),
            identity_projection: std::sync::Mutex::new(()),
            vector: Arc::new(std::sync::RwLock::new(None)),
            timeseries: engine_mount::TimeseriesHub::new(
                spacestorage_handler_prometheus::EngineRegistry::new(),
                Arc::clone(&catalog),
                storage_data_dir.clone(),
            ),
        });
        // `030` T025: build the one commit service now, after `Arc<Node>` exists
        // and before any handler can be registered. The backend resolves the
        // control plane lazily, so the service is usable the moment
        // `start_controlplane` fills the slot.
        if let Some(service) = commit::service_for(search_profile, Arc::downgrade(&node)) {
            if let Ok(mut slot) = node.commit.write() {
                *slot = Some(service);
            }
        }
        {
            let mut reg = node.handlers.write().unwrap();
            reg.register(Arc::new(admin_tcp::AdminTcpHandler {
                node: Arc::clone(&node),
            }))
            .unwrap();
            reg.register(Arc::new(admin_http::AdminHttpHandler {
                node: Arc::clone(&node),
            }))
            .unwrap();
            reg.register(Arc::new(echo::EchoHandler)).unwrap();
            // 012: real internode/replication fabric (replaces stub_cluster).
            reg.register(Arc::new(fabric::InternodeHandler {
                fabric: Arc::clone(&fabric_rt),
                membership: Arc::clone(&node.membership),
                tenancy: Arc::clone(&node.tenancy),
                search: node.search.as_ref().map(Arc::clone),
            }))
            .unwrap();
            reg.register(Arc::new(fabric::ReplicationHandler {
                fabric: fabric_rt,
                durable: Arc::clone(&durable),
            }))
            .unwrap();
            // The apply hook is installed after `node` exists; see the end of this block.
            // 010: drive accepted data_* jobs; dual-write + durable JobStore hooks.
            crate::job_driver::install(&node);
            // FR-011: shared counters + live configured limits for auth/size gates.
            let limit_services = {
                let config = Arc::clone(&node.config);
                let counters = Arc::clone(&node.session_counters);
                spacestorage_compat::LimitServices::new(counters, move || {
                    config.load().limits.limits.clone()
                })
            };
            let node_commit = node.commit.read().ok().and_then(|slot| slot.clone());
            // 020 T108: one shared vector engine, injected into every protocol
            // session so a collection created in one dialect is reachable in all
            // four (FR-133). The slot is filled during startup with a persistent
            // engine when `storage.data_dir` is set (`020` FR-120).
            let vector: spacestorage_query::capability::SharedVectorCapability =
                engine_mount::shared_vector_slot(Arc::clone(&node.vector));
            let timeseries = engine_mount::shared_timeseries_hub(node.timeseries.clone());
            let cfg_snap = node.config.load();
            let protocol_limits = spacestorage_config::ProtocolLimitSettings::from_node(&cfg_snap);
            let mut pg_handler = postgresql::PostgresqlPortHandler::with_namespace_control(
                Arc::clone(&node.catalog),
                CLIENT_RELEASE,
                limit_services.clone(),
                Arc::clone(&node.controlplane),
                Arc::clone(&node.tenancy),
            )
            .with_vector(Arc::clone(&vector))
            .with_node_sync(std::sync::Arc::downgrade(&node));
            if production_profile(&cfg_snap) {
                pg_handler = pg_handler.with_production_auth(
                    Arc::clone(&node.principals),
                    Arc::clone(&node.tenancy),
                );
            }
            if let Some(commit) = node_commit.clone() {
                pg_handler = pg_handler.with_commit(commit);
            }
            pg_handler = pg_handler.with_protocol_limits(
                protocol_limits.postgresql_max_message_bytes,
                protocol_limits.postgresql_idle_timeout,
            );
            reg.register(Arc::new(pg_handler)).unwrap();
            // `017` US4 T051/T054: real node facts for `INFO` and the configured
            // `max_block` cap for blocking commands.
            let redis_info: Arc<dyn spacestorage_handler_redis::NodeInfoProvider> = Arc::new(
                redis::NodeRedisInfo::new(node.metrics.started, node.stats.workers()),
            );
            let redis_max_block = node.config.load().protocols.redis.max_block;
            // `031` FR-009/FR-010: the Redis listener namespace is the
            // configured starter (or first declared) namespace, never a
            // hard-coded `demo`.
            let redis_namespace = resolve_listener_namespace(
                cfg_snap.cluster.starter_namespace.as_deref(),
                cfg_snap.namespaces.iter().map(|declared| declared.name.as_str()),
                "demo",
            );
            let redis_namespace_id = node
                .tenancy
                .registry
                .lock()
                .get_by_name(&redis_namespace)
                .map(|record| record.id);
            let mut redis_handler = redis::RedisPortHandler::with_controlplane(
                Arc::clone(&node.catalog),
                limit_services.clone(),
                Arc::clone(&node.controlplane),
                Arc::clone(&node.tenancy),
                redis_namespace.clone(),
            )
            .with_namespace(redis_namespace)
            .with_node_info(redis_info)
            .with_max_block(redis_max_block)
            .with_max_frame_bytes(protocol_limits.redis_max_frame_bytes)
            .with_idle_timeout(protocol_limits.redis_idle_timeout)
            .with_pubsub_queue_depth(protocol_limits.redis_pubsub_queue_depth)
            .with_vector(Arc::clone(&vector))
            .with_key_lease_holder(Arc::clone(&node.redis_key_lease_holder));
            if let Some(namespace_id) = redis_namespace_id {
                redis_handler = redis_handler.with_production_namespace_id(namespace_id);
            }
            if production_profile(&cfg_snap) {
                redis_handler = redis_handler
                    .with_production_auth(Arc::clone(&node.principals))
                    .with_node_sync(std::sync::Arc::downgrade(&node));
            }
            if let Some(commit) = node_commit.clone() {
                redis_handler = redis_handler.with_commit(commit);
            }
            reg.register(Arc::new(redis_handler)).unwrap();
            let mut cassandra_handler =
                crate::handler::cassandra::CassandraPortHandler::with_namespace_control(
                    Arc::clone(&node.catalog),
                    limit_services.clone(),
                    Arc::clone(&node.controlplane),
                    Arc::clone(&node.tenancy),
                )
                .with_engine_handle(Arc::clone(&node.cassandra))
                .with_timeseries(Arc::clone(&timeseries))
                .with_idle_timeout(protocol_limits.cassandra_idle_timeout)
                .with_max_frame_bytes(protocol_limits.cassandra_max_frame_bytes);
            if production_profile(&cfg_snap) {
                cassandra_handler = cassandra_handler
                    .with_production_auth(
                        Arc::clone(&node.principals),
                        Arc::clone(&node.tenancy),
                    )
                    .with_node_sync(std::sync::Arc::downgrade(&node));
            }
            if let Some(commit) = node_commit.clone() {
                cassandra_handler = cassandra_handler.with_commit(commit);
            }
            reg.register(Arc::new(cassandra_handler)).unwrap();
            // 023 T064/T065: the node's single search engine is injected here; a
            // node without one keeps the handler registered and refuses every
            // route with `503 search_engine_unavailable` naming the reason.
            let search_namespace = resolve_listener_namespace(
                cfg_snap.cluster.starter_namespace.as_deref(),
                cfg_snap.namespaces.iter().map(|declared| declared.name.as_str()),
                crate::handler::elasticsearch::SEARCH_NAMESPACE,
            );
            let mut elasticsearch =
                crate::handler::elasticsearch::ElasticsearchPortHandler::with_tenancy(
                    Arc::clone(&node.catalog),
                    limit_services.clone(),
                    Arc::clone(&node.tenancy),
                )
                .with_namespace(search_namespace)
                .with_vector(Arc::clone(&vector))
                .with_idle_timeout(protocol_limits.opensearch_idle_timeout)
                .with_max_body_bytes(
                    usize::try_from(protocol_limits.opensearch_max_body_bytes)
                        .unwrap_or(16 * 1024 * 1024),
                );
            if production_profile(&cfg_snap) {
                let security = Arc::new(
                    spacestorage_search::security::SecurityModel::with_parts(
                        Arc::clone(&node.principals),
                        Arc::clone(&node.access_keys),
                        Arc::new(
                            spacestorage_search::security::RoleRegistry::with_builtins(),
                        ),
                        Arc::new(spacestorage_search::security::AuditSink::default()),
                    )
                    .with_tenancy(Arc::clone(&node.tenancy)),
                );
                elasticsearch = elasticsearch
                    .with_security(security)
                    .with_node_sync(std::sync::Arc::downgrade(&node));
            }
            let elasticsearch = match node.search.as_ref() {
                Some(engine) => elasticsearch.with_search(Arc::clone(engine)),
                None => elasticsearch.refusing_search(
                    node.search_refusal
                        .clone()
                        .unwrap_or_else(|| "no search engine is wired into this node".to_string()),
                ),
            };
            reg.register(Arc::new(elasticsearch)).unwrap();
            // `031` T101/FR-017: every non-production listener carries the
            // explicit lab bootstrap store (`demo`/`demo`, bound to `demo`),
            // even in a default build (`clickhouse` feature off). A
            // credential-less Hello/HTTP request is refused on every build;
            // production profile wires the projected cluster principals.
            let clickhouse_is_production = production_profile(&cfg_snap);
            let clickhouse_auth: Option<
                Arc<spacestorage_handler_clickhouse::ClickHouseAuth>,
            > = if clickhouse_is_production {
                Some(crate::handler::clickhouse::production_clickhouse_auth(
                    Arc::clone(&node.principals),
                    Arc::clone(&node.tenancy),
                ))
            } else {
                Some(crate::handler::clickhouse::bootstrap_clickhouse_auth())
            };
            let mut clickhouse_native =
                crate::handler::clickhouse::ClickHousePortHandler::with_namespace_control(
                    Arc::clone(&node.catalog),
                    limit_services.clone(),
                    Arc::clone(&node.controlplane),
                    Arc::clone(&node.tenancy),
                )
                .with_columnar_slot(Arc::clone(&node.columnar))
                .with_timeseries(Arc::clone(&timeseries))
                .with_production_profile(clickhouse_is_production)
                .with_idle_timeout(protocol_limits.clickhouse_idle_timeout)
                .with_max_body_bytes(protocol_limits.clickhouse_max_body_bytes)
                .with_node_sync(Arc::downgrade(&node));
            if let Some(auth) = &clickhouse_auth {
                clickhouse_native = clickhouse_native.with_auth(Arc::clone(auth));
            }
            reg.register(Arc::new(clickhouse_native)).unwrap();
            let mut clickhouse_http =
                crate::handler::clickhouse::ClickHouseHttpPortHandler::with_namespace_control(
                    Arc::clone(&node.catalog),
                    limit_services.clone(),
                    Arc::clone(&node.controlplane),
                    Arc::clone(&node.tenancy),
                )
                .with_columnar_slot(Arc::clone(&node.columnar))
                .with_timeseries(Arc::clone(&timeseries))
                .with_production_profile(clickhouse_is_production)
                .with_node_sync(Arc::downgrade(&node));
            if let Some(auth) = &clickhouse_auth {
                clickhouse_http = clickhouse_http.with_auth(Arc::clone(auth));
            }
            let clickhouse_http = clickhouse_http.with_body_limits(
                protocol_limits.clickhouse_max_body_bytes,
                protocol_limits.clickhouse_idle_timeout,
            );
            reg.register(Arc::new(clickhouse_http)).unwrap();
            let s3_proto = node.config.load().protocols.s3.clone();
            let mut s3_handler = crate::handler::s3::S3PortHandler::with_tenancy_and_protocol(
                Arc::clone(&node.catalog),
                limit_services.clone(),
                Arc::clone(&node.tenancy),
                s3_proto,
            );
            let webdav_proto = cfg_snap.protocols.webdav.clone();
            let mut webdav_handler = crate::handler::webdav::WebDavPortHandler::with_tenancy_and_protocol(
                Arc::clone(&node.catalog),
                limit_services.clone(),
                Arc::clone(&node.tenancy),
                webdav_proto,
            )
            .with_vector(Arc::clone(&vector));
            s3_handler = s3_handler.with_timeseries(Arc::clone(&timeseries));
            webdav_handler = webdav_handler.with_timeseries(Arc::clone(&timeseries));
            if production_profile(&cfg_snap) {
                s3_handler = s3_handler
                    .with_production_tenants(
                        Arc::clone(&node.principals),
                        Arc::clone(&node.access_keys),
                    )
                    .with_node_sync(std::sync::Arc::downgrade(&node));
                webdav_handler = webdav_handler
                    .with_production_tenants(Arc::clone(&node.principals))
                    .with_node_sync(std::sync::Arc::downgrade(&node));
            }
            if let Some(commit) = node_commit.clone() {
                s3_handler = s3_handler.with_commit(Arc::clone(&commit));
                webdav_handler = webdav_handler.with_commit(commit);
            }
            s3_handler = s3_handler.with_request_limits(
                protocol_limits.s3_max_request_bytes,
                protocol_limits.s3_idle_timeout,
            );
            reg.register(Arc::new(s3_handler)).unwrap();
            reg.register(Arc::new(webdav_handler)).unwrap();
            reg.register(Arc::new(crate::handler::syslog::SyslogPortHandler {
                node: Arc::clone(&node),
            }))
            .unwrap();
            let prometheus = crate::handler::prometheus::PrometheusPortHandler::from_config_with_registry(
                &node.config.load(),
                node.timeseries.registry.clone(),
            )
            .with_tenant_auth(Arc::clone(&node.access_keys))
            .with_principals(Arc::clone(&node.principals))
            .with_node_sync(Arc::downgrade(&node))
            .with_idle_timeout(protocol_limits.prometheus_idle_timeout)
            .with_max_request_bytes(protocol_limits.prometheus_max_request_bytes);
            // `021` T151: the scheduled rollup/retention tick shares this
            // entrypoint's engine registry, so the job runs over exactly the
            // containers the Prometheus surface serves.
            crate::job_driver::spawn_timeseries_job_tick(Arc::clone(&node), prometheus.registry());
            crate::job_driver::spawn_timeseries_reconcile(Arc::clone(&node));
            reg.register(Arc::new(prometheus)).unwrap();
            // `026` T024: dedicated MongoDB OP_MSG port on its own entrypoint.
            let mongodb_auth = if production_profile(&cfg_snap) {
                crate::handler::mongodb::production_mongodb_auth(
                    Arc::clone(&node.principals),
                    Arc::clone(&node.mongodb_projected_bindings),
                )
            } else {
                crate::handler::mongodb::bootstrap_mongodb_auth()
            };
            let mut mongodb_handler = crate::handler::mongodb::MongoDbPortHandler::with_limits(
                Arc::clone(&node.catalog),
                mongodb_auth,
                limit_services.clone(),
            )
            .with_idle_timeout(protocol_limits.mongodb_idle_timeout);
            if production_profile(&cfg_snap) {
                mongodb_handler =
                    mongodb_handler.with_node_sync(std::sync::Arc::downgrade(&node));
            }
            if let Some(commit) = node_commit.clone() {
                mongodb_handler = mongodb_handler.with_commit(commit);
            }
            {
                use spacestorage_config::model::RenameInventoryMode as CfgRenameInventoryMode;
                use spacestorage_handler_mongodb::rename::{
                    RenameInventoryMode, RenamePolicy,
                };
                let cfg = node.config.load();
                let mode = match cfg.mongodb.rename_inventory {
                    CfgRenameInventoryMode::Committed => RenameInventoryMode::Committed,
                    CfgRenameInventoryMode::LocalCatalog => RenameInventoryMode::LocalCatalog,
                };
                mongodb_handler = mongodb_handler.with_rename_policy(RenamePolicy {
                    mode,
                    production_profile: production_profile(&cfg),
                });
            }
            reg.register(Arc::new(mongodb_handler)).unwrap();
            let _ = limit_services;
        }
        let backend = Arc::new(crate::handler::console_backend::CatalogConsoleBackend::new(
            Arc::clone(&node),
        ));
        if let Ok(mut ui) = node.admin_ui.write() {
            ui.console.set_backend(backend);
        }
        quorum::install_replication_apply(&node, &durable);
        node
    }

    pub async fn run(self: Arc<Self>) -> Result<(), String> {
        let result = Arc::clone(&self).run_inner().await;
        // `025` T266: the columnar merge/flush scheduler is drained after the
        // listeners stop and before the process exits, on every path (ready,
        // drain, startup refusal). It is cancelled and awaited, so an in-flight
        // merge finishes its write instead of being killed mid-part.
        #[cfg(feature = "clickhouse")]
        lifecycle::shutdown_columnar(&self).await;
        result
    }

    async fn run_inner(self: Arc<Self>) -> Result<(), String> {
        // `031` FR-019: refuse a production plaintext fabric before any side
        // effect (membership, Raft, storage recovery, listener bind).
        if let Err(error) = lifecycle::validate_transport_security(&self.config.load()) {
            tracing::error!(%error, "transport security validation failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(error);
        }
        self.install_session_hmac_key().await;
        let sig_node = self.clone();
        tokio::spawn(async move {
            lifecycle::watch_os_signals(sig_node).await;
        });

        // 011: membership before ready when cluster bootstrap/join/name is set.
        if let Err(e) = lifecycle::start_membership(&self).await {
            tracing::error!(error = %e, "membership start failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(e);
        }

        // 006 T061/T070: open RaftClusterStore + restore plan before ready / 013 content.
        if let Err(e) = lifecycle::start_controlplane(Arc::clone(&self)).await {
            tracing::error!(error = %e, "controlplane start failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(e);
        }
        // `031` FR-009: project disable/rotation onto this node as soon as the
        // cluster log applies, including connections that authenticated earlier.
        lifecycle::spawn_identity_projection(Arc::clone(&self));

        // 023 T158: exactly one elected lifecycle executor per cluster.
        crate::job_driver::spawn_lifecycle_tick(Arc::clone(&self));

        // `026` T069: background TTL pass for MongoDB document collections.
        crate::job_driver::spawn_mongodb_ttl_tick(Arc::clone(&self));

        // 013 US2: open per-drive WAL and restore content after Raft definitions (T070).
        if let Err(e) = lifecycle::restore_storage(&self).await {
            tracing::error!(error = %e, "storage restore failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(e);
        }

        // 025 T132: columnar recovery finishes here, before `NodeState::Ready`;
        // a failed open is a named refusal, never a panic.
        #[cfg(feature = "clickhouse")]
        if let Err(e) = lifecycle::open_columnar(&self).await {
            tracing::error!(error = %e, "columnar recovery failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(e);
        }

        if let Err(e) = lifecycle::open_vector(&self).await {
            tracing::error!(error = %e, "vector recovery failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(e);
        }
        if let Err(e) = lifecycle::open_timeseries(&self).await {
            tracing::error!(error = %e, "timeseries recovery failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(e);
        }

        // Cassandra: open the real CQL engine (schema, commit log, hints) before
        // ready, so the port speaks the native protocol from the first connection.
        if let Err(error) = self.open_cassandra_engine().await {
            tracing::error!(error = %error, "cassandra engine open failed");
            self.state.set(lifecycle::NodeState::Failed);
            return Err(format!("cassandra engine open failed: {error}"));
        }

        // 023 T065: recovery of catalog-backed search indexes happens before ready,
        // so an index is searchable the moment the node advertises ready.
        if let Some(search) = self.search.as_ref() {
            if let Err(error) = search.load_open_indexes().await {
                tracing::error!(error = %error, "search index recovery failed");
                self.state.set(lifecycle::NodeState::Failed);
                return Err(format!("search index recovery failed: {error}"));
            }
            info!(indexes = search.index_names().len(), "search engine: ready");
        }

        let handles = entrypoint::bind_all(self.clone()).await?;
        if self.is_draining() || self.cancel.is_cancelled() {
            // Stop before ready (FR-007): listeners already opened are dropped when
            // accept tasks see cancel; never enter ready.
            self.cancel.cancel();
            self.force_cancel.cancel();
            self.tasks.close();
            let _ = self.tasks.wait().await;
            for h in handles {
                let _ = h.await;
            }
            return Ok(());
        }
        // Gate ready on membership admit (pending join must not become ready).
        // T053: in-progress first join stays up — do not Failed / membership_not_ready.
        let pending_wait = {
            let g = self.membership.read().await;
            match g.as_ref() {
                Some(m) if !m.may_become_ready() && m.is_pending_only() => true,
                Some(m) if !m.may_become_ready() => {
                    warn!("membership: not admitted; refusing ready");
                    false
                }
                _ => false,
            }
        };
        let must_fail_not_ready = {
            let g = self.membership.read().await;
            match g.as_ref() {
                Some(m) if !m.may_become_ready() && !m.is_pending_only() => true,
                _ => false,
            }
        };
        if must_fail_not_ready {
            self.state.set(lifecycle::NodeState::Failed);
            self.cancel.cancel();
            self.force_cancel.cancel();
            self.tasks.close();
            let _ = self.tasks.wait().await;
            for h in handles {
                let _ = h.await;
            }
            return Err("membership_not_ready".into());
        }
        if pending_wait {
            if let Err(e) = lifecycle::wait_pending_join(&self).await {
                warn!(error = %e, "membership: pending wait ended without ready");
                self.state.set(lifecycle::NodeState::Failed);
                self.cancel.cancel();
                self.force_cancel.cancel();
                self.tasks.close();
                let _ = self.tasks.wait().await;
                for h in handles {
                    let _ = h.await;
                }
                return Err(e);
            }
            if self.cancel.is_cancelled() || self.is_draining() {
                self.cancel.cancel();
                self.force_cancel.cancel();
                self.tasks.close();
                let _ = self.tasks.wait().await;
                for h in handles {
                    let _ = h.await;
                }
                return Ok(());
            }
        }
        if let Some(m) = self.membership.read().await.as_ref() {
            if let Some(id) = m.node_id() {
                if let Ok(mut slot) = self.redis_key_lease_holder.write() {
                    *slot = Some(id);
                }
            }
            if !m.may_become_ready() {
                warn!("membership: still not ready after pending wait");
                self.state.set(lifecycle::NodeState::Failed);
                self.cancel.cancel();
                self.force_cancel.cancel();
                self.tasks.close();
                let _ = self.tasks.wait().await;
                for h in handles {
                    let _ = h.await;
                }
                return Err("membership_not_ready".into());
            }
        }
        if !self.state.try_ready() {
            return Ok(());
        }
        // Start drain/rebalance workers only after recovery and listeners are up (`031` T085).
        crate::replica_plan::spawn_supervisor(Arc::clone(&self));
        info!(state = "ready", "node ready");

        lifecycle::spawn_otel_export(Arc::clone(&self));
        let _kafka_sup = crate::kafka_runtime::bootstrap_kafka(&self).await;

        // Wait until drain is requested (stop / SIGTERM / SIGINT) or external cancel.
        // Drain does **not** cancel accept loops yet — admin stays reachable (FR-015 / T088).
        tokio::select! {
            _ = self.drain_started.cancelled() => {}
            _ = self.cancel.cancelled() => {}
        }

        let timeout = self.config.load().drain_timeout;
        self.tasks.close();
        let drained = tokio::time::timeout(timeout, self.tasks.wait()).await;
        if drained.is_err() {
            self.stats.mark_drain_timed_out();
            lifecycle::force_abort(&self);
            // Brief grace for handlers to notice force_cancel.
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(1), self.tasks.wait()).await;
        }
        // Drain period over — stop all accept loops (including admin) so the process can exit.
        self.cancel.cancel();
        for h in handles {
            let _ = h.await;
        }
        Ok(())
    }
}

/// Release string this process speaks on every client protocol.
pub const CLIENT_RELEASE: &str = "complete-product";

/// Namespace quotas are on only when `spacestoraged` enables `tenancy-quotas`
/// and that feature reaches config and the query engine.
pub const TENANCY_QUOTAS: bool = cfg!(feature = "tenancy-quotas")
    && spacestorage_config::TENANCY_QUOTAS
    && spacestorage_query::TENANCY_QUOTAS;

pub const HANDLER_NAMES: &[&str] = &[
    "admin",
    "admin-http",
    "internode",
    "replication",
    "postgresql",
    "redis",
    "echo",
    "cassandra",
    "elasticsearch",
    "clickhouse",
    "clickhouse-http",
    "s3",
    "webdav",
    "syslog",
    "prometheus",
    "mongodb",
];

pub fn built_handler_names() -> Vec<&'static str> {
    HANDLER_NAMES.to_vec()
}

#[cfg(all(test, feature = "clickhouse"))]
mod columnar_wiring_tests {
    use super::*;
    use spacestorage_query::capability::{ColumnarOps, SharedColumnarOps};

    /// T133/T134: the node opens one engine and both ClickHouse ports read that
    /// same handle, so the admission budget and metrics are shared per node.
    #[tokio::test]
    async fn handler_receives_the_shared_columnar_ops_and_admission_controller() {
        let dir = tempfile::tempdir().unwrap();
        let engine = spacestorage_columnar::engine::ColumnarEngine::open(
            dir.path().to_path_buf(),
            spacestorage_columnar::engine::ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let ops: SharedColumnarOps = engine.clone();

        let slot: Arc<std::sync::RwLock<Option<SharedColumnarOps>>> =
            Arc::new(std::sync::RwLock::new(None));
        let catalog = Arc::new(std::sync::RwLock::new(ContainerCatalog::new()));
        let native = crate::handler::clickhouse::ClickHousePortHandler::new(Arc::clone(&catalog))
            .with_columnar_slot(Arc::clone(&slot));
        let http = crate::handler::clickhouse::ClickHouseHttpPortHandler::new(Arc::clone(&catalog))
            .with_columnar_slot(Arc::clone(&slot));

        assert!(native.wired_columnar().is_none(), "slot starts empty");
        *slot.write().unwrap() = Some(Arc::clone(&ops));

        let native_ops = native.wired_columnar().expect("native sees the engine");
        let http_ops = http.wired_columnar().expect("http sees the engine");
        assert!(std::ptr::eq(native_ops.admission(), ops.admission()));
        assert!(std::ptr::eq(http_ops.admission(), ops.admission()));
        assert!(std::ptr::eq(native_ops.admission(), http_ops.admission()));
    }
}

#[cfg(test)]
mod listener_namespace_tests {
    use super::resolve_listener_namespace;

    #[test]
    fn starter_namespace_wins_over_declared() {
        assert_eq!(
            resolve_listener_namespace(Some("starter"), ["first", "second"], "demo"),
            "starter"
        );
    }

    #[test]
    fn first_declared_namespace_is_used_without_starter() {
        assert_eq!(
            resolve_listener_namespace(None, ["", "first", "second"], "demo"),
            "first"
        );
        assert_eq!(
            resolve_listener_namespace(Some("  "), ["first"], "demo"),
            "first"
        );
    }

    #[test]
    fn demo_fallback_when_nothing_declared() {
        assert_eq!(resolve_listener_namespace(None, [], "demo"), "demo");
        assert_eq!(resolve_listener_namespace(Some(""), ["", "  "], "demo"), "demo");
    }
}
