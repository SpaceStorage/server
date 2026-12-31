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
//! The positive control and `the_daemon_configuration_arms_the_refusal` build
//! the production catalog shape from `spacestorage_node::commit_path_production`
//! on a daemon-shaped [`node_config`], so the guard tracks the live seam.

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
        mongodb: Default::default(),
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

const CONVERTED_HANDLER_ROOTS: &[&str] = &[
    "crates/handler-redis/src",
    "crates/handler-postgresql/src",
    "crates/handler-cassandra/src",
    "crates/handler-s3/src",
    "crates/handler-webdav/src",
    "crates/handler-mongodb/src",
];

const SYNC_CATALOG_PATTERNS: &[(&str, &str)] = &[
    ("cat.put(", "synchronous catalog put"),
    ("catalog.put(", "synchronous catalog put"),
    (".delete_row(", "synchronous catalog delete_row"),
    ("put_mirrored(", "synchronous catalog put_mirrored"),
    ("replace_rows(", "synchronous replace_rows without RowMaterialization"),
];

const FORBIDDEN_DURABLE_SYMBOLS: &[(&str, &str)] = &[
    ("DurablePutHook", "private durable put hook"),
    ("WriteQuorum", "private WriteQuorum trait"),
    ("LIVE_REPLICAS", "clamped MongoDB replica count"),
    ("LIVE: u32 = 1", "clamped S3 live-replica constant"),
    ("session_read_quorum_met", "session_read_quorum_met fake read quorum"),
];

/// First-binary catalog fallbacks on otherwise converted handlers (`030` T111).
const ALLOWED_SYNC_LINES: &[(&str, &str)] = &[];

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

fn strip_test_module(text: &str) -> String {
    let mut offset = 0usize;
    for line in text.lines() {
        let start = offset;
        offset += line.len() + 1;
        if line.trim() != "#[cfg(test)]" {
            continue;
        }
        let tail: String = text[offset..].lines().take(2).collect::<Vec<_>>().join("\n");
        if tail.contains("mod ") {
            return text[..start].to_string();
        }
    }
    text.to_string()
}

fn rust_sources(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(rust_sources(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files
}

#[test]
fn converted_handlers_do_not_reintroduce_synchronous_catalog_writes() {
    let root = workspace_root();
    let mut defects = Vec::new();
    for entry in CONVERTED_HANDLER_ROOTS {
        let dir = root.join(entry);
        for file in rust_sources(&dir) {
            let relative = file
                .strip_prefix(&root)
                .expect("inside workspace")
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&file).expect("read source");
            let source = strip_test_module(&text);
            for (number, line) in source.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for (token, what) in SYNC_CATALOG_PATTERNS {
                    if !line.contains(token) {
                        continue;
                    }
                    if ALLOWED_SYNC_LINES
                        .iter()
                        .any(|(path, snippet)| relative == *path && line.contains(snippet))
                    {
                        continue;
                    }
                    defects.push(format!(
                        "{relative}:{}: {what} (`{token}`) on a converted path: {trimmed}",
                        number + 1,
                    ));
                }
                for (token, what) in FORBIDDEN_DURABLE_SYMBOLS {
                    if line.contains(token) {
                        defects.push(format!(
                            "{relative}:{}: {what} (`{token}`) on a converted path: {trimmed}",
                            number + 1,
                        ));
                    }
                }
            }
        }
    }
    assert!(
        defects.is_empty(),
        "anti-regression scan failed:\n{}",
        defects.join("\n")
    );
}

/// The daemon configuration arms production refusal (`030` T120/T121).
#[test]
fn the_daemon_configuration_arms_the_refusal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = node_config(dir.path());
    assert!(
        spacestorage_node::commit_path_production(&cfg),
        "commit_path_production must be true on the daemon configuration seam"
    );
    let mut catalog = ContainerCatalog::complete_product()
        .with_production(spacestorage_node::commit_path_production(&cfg));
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
        .expect_err("the daemon-shaped catalog refuses a synchronous persistent put");
    assert_eq!(err.to_string(), "commit_requires_async");
    assert_eq!(catalog.uncommitted_put_count(), 1);
}
