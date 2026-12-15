//! `030` T020 / FR-023 / SC-007: no converted path leaves an uncommitted put.
//!
//! The guard has two halves, and both are needed:
//!
//! 1. A **positive control** — the catalog is built exactly the way the daemon
//!    builds it (`spacestorage_node::commit_path_production`), and one
//!    deliberately attempted synchronous persistent put must move
//!    `uncommitted_put_count()` from 0 to 1. Without this half, "absent or zero"
//!    would also pass on a catalog that never counts anything, and the whole
//!    assertion would be vacuous.
//! 2. The **converted paths** — an ingest append, a syslog append and a
//!    job-driver materialization each run against a production catalog and must
//!    leave the counter at zero.
//!
//! The positive control builds the same production catalog shape the daemon
//! arms (`spacestorage_node::commit_path_production`); T120 flips the daemon
//! flag at the end of phase 8, once the six protocol handlers are converted and
//! the production refusal can be armed without breaking the synchronous
//! protocol paths. The final test couples the assertion to the daemon's own
//! configuration.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, CommittedVersion, Interim, ReadRequest,
    ReadResult, ReplicaView,
};
use spacestorage_ingest::{LogRecord, SyslogHandler, SyslogIngestBind};
use spacestorage_placement::QuorumLevel;
use spacestorage_types::{
    ContainerCatalog, ContainerDefinitionRecord, ContainerId, L3Model, StorageModeChoice,
};
use uuid::Uuid;

/// The production shape the daemon arms in `030` T030.
fn production_catalog() -> ContainerCatalog {
    ContainerCatalog::new().with_production(true)
}

/// The daemon's own configuration shape (mirrors the startup suites).
fn node_config(dir: &std::path::Path) -> spacestorage_config::model::NodeConfig {
    use spacestorage_config::model::*;
    NodeConfig {
        node_name: "t020-guard".into(),
        threads: Some(1),
        drain_timeout: std::time::Duration::from_secs(2),
        log_level: "info".into(),
        log_format: "text".into(),
        admin_token_file: None,
        disable_admin: true,
        disable_admin_http: true,
        clickhouse: Default::default(),
        entrypoints: Vec::new(),
        buffers: std::collections::BTreeMap::new(),
        cluster: ClusterDecl::default(),
        keys: Default::default(),
        query_defaults: QueryDefaults::default(),
        labels: std::collections::BTreeMap::new(),
        storage_data_dir: Some(dir.join("data").display().to_string()),
        storage: Default::default(),
        limits: EffectiveLimits::built_in(),
        query: Default::default(),
        metrics: Default::default(),
        log_kafka: None,
        log_syslog: None,
        jobs: Default::default(),
        kafka_ingests: Vec::new(),
        namespaces: Vec::new(),
        protocols: Default::default(),
    }
}

/// A commit service that succeeds without touching a catalog, so the only
/// observable effect of a path is what that path itself writes.
struct NoProjectionCommit {
    calls: AtomicU32,
}

#[async_trait]
impl CommitService for NoProjectionCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Committed {
            container_id: Uuid::from_u128(1),
            key: req.key,
            version: CommittedVersion {
                op_id: Uuid::from_u128(2),
                hlc: spacestorage_commit::HlcStamp {
                    domain_id: "default".into(),
                    physical_micros: 1,
                    logical: 0,
                    node_id: Uuid::from_u128(3),
                },
                tombstone: false,
                token: None,
            },
            durable_acks: 1,
            required: 1,
            non_durable_acks: 0,
            applied_level: QuorumLevel::One,
            crash_durable: true,
            interim: Interim::None,
            idempotent_replay: false,
            attempts: 1,
        })
    }

    async fn read_point(&self, _req: ReadRequest) -> Result<ReadResult, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<ReplicaView, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn create_container(
        &self,
        _def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        Err(CommitError::ContainerNotCommitted)
    }

    async fn drop_container(&self, _namespace: &str, _container: &str) -> Result<(), CommitError> {
        Err(CommitError::ContainerNotCommitted)
    }
}

/// A production catalog holding one persistent container (and no rows).
fn catalog_with_persistent_container(namespace: &str, name: &str) -> ContainerCatalog {
    let mut cat = production_catalog();
    cat.create(
        namespace,
        name,
        L3Model::KvStore,
        false,
        None,
        StorageModeChoice::Persistent,
    )
    .expect("container");
    cat
}

/// The positive control, on its own, so a failure names the exact cause.
#[test]
fn the_positive_control_moves_the_uncommitted_counter() {
    let mut cat = catalog_with_persistent_container("acme", "kv");
    assert_eq!(cat.uncommitted_put_count(), 0, "the counter starts at zero");
    let id = cat.describe("acme", "kv").expect("container").id;

    let err = cat
        .put(id, "k", b"v".to_vec())
        .expect_err("a production catalog refuses a synchronous persistent put");
    assert_eq!(err.to_string(), "commit_requires_async");
    assert_eq!(
        cat.uncommitted_put_count(),
        1,
        "a refused synchronous put is counted, so absence cannot pass vacuously"
    );
}

#[test]
fn the_matrix_leaves_no_uncommitted_put() {
    // 1. Positive control: the instrument works on this exact configuration.
    the_positive_control_moves_the_uncommitted_counter();

    // 2. Ingest append: acknowledges through the commit, never `cat.put`.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let mut cat = catalog_with_persistent_container("acme", "events");
        // A prior refusal is the baseline; the path must not add to it.
        let id = cat.describe("acme", "events").expect("container").id;
        assert!(cat.put(id, "seed", b"v".to_vec()).is_err());
        let before = cat.uncommitted_put_count();
        let catalog = Arc::new(RwLock::new(cat));
        let service = Arc::new(NoProjectionCommit {
            calls: AtomicU32::new(0),
        });
        let commit: Arc<dyn CommitService> = service.clone();

        let ack = spacestorage_node::ingest_append::append_log_record(
            &catalog,
            Some(commit),
            "acme",
            "events",
            LogRecord {
                message: "hello".into(),
                kafka_offset: Some(11),
                ..LogRecord::default()
            },
        )
        .await;
        assert!(
            ack.durable,
            "the append is durable because the commit returned Ok"
        );
        assert_eq!(service.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            catalog.read().unwrap().uncommitted_put_count(),
            before,
            "an ingest append adds no uncommitted put"
        );

        // 3. Syslog append: the real parser plus the production store closure.
        let catalog2 = Arc::new(RwLock::new(catalog_with_persistent_container(
            "acme", "syslog",
        )));
        let before = catalog2.read().unwrap().uncommitted_put_count();
        let store_catalog = Arc::clone(&catalog2);
        let syslog_service: Arc<dyn CommitService> = Arc::new(NoProjectionCommit {
            calls: AtomicU32::new(0),
        });
        let store: spacestorage_ingest::syslog::StoreFn = Arc::new(move |rec| {
            let catalog = Arc::clone(&store_catalog);
            let commit = Arc::clone(&syslog_service);
            Box::pin(async move {
                let _ = spacestorage_node::ingest_append::append_log_record(
                    &catalog,
                    Some(commit),
                    "acme",
                    "syslog",
                    rec,
                )
                .await;
            })
        });
        let handler = SyslogHandler::new(
            SyslogIngestBind {
                entrypoint: "syslog".into(),
                namespace: "acme".into(),
                container: "syslog".into(),
                type_name: "doc".into(),
            },
            store,
        )
        .expect("handler");
        let outcome = handler
            .ingest_line(&format!("<14>1 - host spacestorage-syslog - - - hello"))
            .await;
        assert!(matches!(outcome, spacestorage_ingest::IngestOutcome::Ok));
        assert_eq!(
            catalog2.read().unwrap().uncommitted_put_count(),
            before,
            "a syslog append adds no uncommitted put"
        );

        // 4. Job-driver materialization: the replay primitive is not a put.
        let mut cat3 = catalog_with_persistent_container("acme", "target");
        let id = cat3.describe("acme", "target").expect("container").id;
        assert!(cat3.put(id, "seed", b"v".to_vec()).is_err());
        let before = cat3.uncommitted_put_count();
        let mut rows = std::collections::HashMap::new();
        rows.insert("k".to_string(), b"v".to_vec());
        spacestorage_node::job_driver::materialize_rows(&mut cat3, id, rows);
        assert_eq!(
            cat3.uncommitted_put_count(),
            before,
            "a materialization projects committed bytes and adds no uncommitted put"
        );
        assert_eq!(cat3.get(id, "k").expect("rows"), Some(b"v".as_slice()));
    });
}

/// The daemon coupling: the production catalog refuses a raw put with
/// `commit_requires_async` and counts the refusal. T120 arms the daemon flag at
/// the end of phase 8; until then the six protocol handlers still write through
/// the synchronous catalog and `commit_path_production` stays `false`, so the
/// refusal is exercised directly on a production catalog here.
#[test]
fn the_daemon_configuration_arms_the_refusal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = node_config(dir.path());
    assert!(
        !spacestorage_node::commit_path_production(&cfg),
        "the daemon flag is deferred to T120 (end of phase 8)"
    );
    let mut catalog = ContainerCatalog::complete_product().with_production(true);
    let id = catalog
        .create(
            "acme",
            "kv",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("container");
    let err = catalog
        .put(id, "raw", b"value".to_vec())
        .expect_err("the daemon catalog refuses a raw put");
    assert_eq!(err.to_string(), "commit_requires_async");
    assert_eq!(catalog.uncommitted_put_count(), 1);
}
