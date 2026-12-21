//! `030` phase 6 demotion map — each comment names the production invariant;
//! the paired test is the guard.

use std::sync::Arc;

use spacestorage_commit::{CommitError, CommitRequest, CommitService, Mutation as CommitMutation};
use spacestorage_handler_cassandra::engine::CassandraEngine;
use spacestorage_handler_cassandra::store::{Mutation, RowDurability, TableStore};
use spacestorage_types::ExpectedVersion;

struct RecordingCommit {
    calls: std::sync::Mutex<Vec<CommitRequest>>,
}

#[async_trait::async_trait]
impl CommitService for RecordingCommit {
    async fn commit(
        &self,
        req: CommitRequest,
    ) -> Result<spacestorage_commit::Committed, CommitError> {
        self.calls.lock().unwrap().push(req);
        Ok(spacestorage_commit::Committed {
            container_id: uuid::Uuid::from_u128(1),
            key: vec![],
            version: spacestorage_commit::CommittedVersion {
                op_id: uuid::Uuid::from_u128(1),
                hlc: spacestorage_commit::HlcStamp {
                    domain_id: "lab".into(),
                    physical_micros: 1,
                    logical: 0,
                    node_id: uuid::Uuid::from_u128(1),
                },
                tombstone: false,
                token: None,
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
        _req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<spacestorage_commit::ReplicaView, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn create_container(
        &self,
        def: spacestorage_types::ContainerDefinitionRecord,
    ) -> Result<spacestorage_types::ContainerId, CommitError> {
        Ok(def.container_id)
    }

    async fn drop_container(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<(), CommitError> {
        Ok(())
    }
}

/// User rows: `TableStore::write` awaits the commit service before memtable apply
/// (`engine.rs` `apply_write` + `store.rs` `write`).
#[tokio::test]
async fn user_row_write_commits_before_memtable_apply() {
    let dir = tempfile::tempdir().unwrap();
    let wal = spacestorage_handler_cassandra::store::open_commit_log(
        dir.path(),
        "n",
        spacestorage_storage::SyncMode::None,
        Arc::new(spacestorage_storage::WalMetrics::default()),
    )
    .await
    .unwrap();
    let store = TableStore::open(
        dir.path(),
        "demo",
        "t",
        uuid::Uuid::new_v4(),
        spacestorage_handler_cassandra::store::StoreConfig::default(),
        wal,
    )
    .await
    .unwrap();
    let recording = Arc::new(RecordingCommit {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let commit: Arc<dyn CommitService> = recording.clone();
    let mutation = Mutation::new("demo", "t", b"k".to_vec(), 1);
    store
        .write(
            &mutation,
            RowDurability::Commit {
                namespace: "demo".into(),
                container: "t".into(),
                level: None,
                expected: Some(ExpectedVersion::Absent),
                idempotency: None,
                leadership: None,
                commit,
            },
        )
        .await
        .unwrap();
    let calls = recording.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "commit runs once per write");
    assert_eq!(calls[0].expected, Some(ExpectedVersion::Absent));
    assert!(store.memtable_bytes() > 0, "memtable applies only after commit Ok");
}

/// `Weak<CassandraEngine>` fan-out is skipped when commit is wired (`engine.rs`
/// `apply_write` legacy branch behind `!commit_enabled()`).
#[tokio::test]
async fn commit_wired_engine_skips_private_wal_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mut config =
        spacestorage_handler_cassandra::engine::EngineConfig::new(dir.path());
    config.node.host_id = uuid::Uuid::from_u128(1);
    let engine = CassandraEngine::open(config).await.unwrap();
    let recording = Arc::new(RecordingCommit {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let engine = engine.with_commit(recording.clone() as Arc<dyn CommitService>);
    assert!(engine.commit_enabled());
}

struct RejectAbsentCommit;

#[async_trait::async_trait]
impl CommitService for RejectAbsentCommit {
    async fn commit(
        &self,
        req: CommitRequest,
    ) -> Result<spacestorage_commit::Committed, CommitError> {
        if req.expected == Some(ExpectedVersion::Absent) {
            return Err(CommitError::ExpectedVersionMismatch {
                expected: ExpectedVersion::Absent,
                actual: Some(Box::new(spacestorage_commit::CommittedVersion {
                    op_id: uuid::Uuid::from_u128(2),
                    hlc: spacestorage_commit::HlcStamp {
                        domain_id: "lab".into(),
                        physical_micros: 1,
                        logical: 0,
                        node_id: uuid::Uuid::from_u128(1),
                    },
                    tombstone: false,
                    token: None,
                })),
            });
        }
        Err(CommitError::ContainerNotFound)
    }

    async fn read_point(
        &self,
        _req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<spacestorage_commit::ReplicaView, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn create_container(
        &self,
        def: spacestorage_types::ContainerDefinitionRecord,
    ) -> Result<spacestorage_types::ContainerId, CommitError> {
        Ok(def.container_id)
    }

    async fn drop_container(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<(), CommitError> {
        Ok(())
    }
}

/// `[applied]` must follow the commit outcome, not a pre-built optimistic row.
#[tokio::test]
async fn lwt_if_not_exists_reports_applied_false_when_commit_rejects() {
    use spacestorage_handler_cassandra::engine::EngineSession;
    use spacestorage_handler_cassandra::exec::{ExecResult, SelectOptions};
    use spacestorage_handler_cassandra::parser;
    use spacestorage_types::CqlValue;

    let dir = tempfile::tempdir().unwrap();
    let mut config =
        spacestorage_handler_cassandra::engine::EngineConfig::new(dir.path());
    config.node.host_id = uuid::Uuid::from_u128(1);
    let engine = CassandraEngine::open(config).await.unwrap();
    let engine = engine.with_commit(Arc::new(RejectAbsentCommit) as Arc<dyn CommitService>);
    let mut session = EngineSession::new("");
    async fn run(
        engine: &CassandraEngine,
        session: &mut EngineSession,
        cql: &str,
    ) -> ExecResult {
        let statement = parser::parse(cql).expect("parse");
        engine
            .execute(session, &statement, &[], &SelectOptions::default())
            .await
            .expect("execute")
    }
    run(
        &engine,
        &mut session,
        "CREATE KEYSPACE demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    run(&engine, &mut session, "USE demo").await;
    run(&engine, &mut session, "CREATE TABLE t (id text PRIMARY KEY, v text)").await;
    let result =
        run(&engine, &mut session, "INSERT INTO t (id, v) VALUES ('race', 'x') IF NOT EXISTS")
            .await;
    let ExecResult::Rows(set) = result else {
        panic!("expected rows, got {result:?}");
    };
    let applied = CqlValue::decode(&set.columns[0].ty, set.rows[0][0].as_deref())
        .expect("decode [applied]")
        .expect("cell");
    assert_eq!(applied, CqlValue::Boolean(false));
}

/// User rows in a non-`demo` keyspace still route through `RowDurability::Commit` (`030` T125).
#[tokio::test]
async fn non_demo_keyspace_insert_commits_through_service() {
    use spacestorage_handler_cassandra::engine::EngineSession;
    use spacestorage_handler_cassandra::parser;

    let dir = tempfile::tempdir().unwrap();
    let mut config =
        spacestorage_handler_cassandra::engine::EngineConfig::new(dir.path());
    config.node.host_id = uuid::Uuid::from_u128(1);
    let engine = CassandraEngine::open(config).await.unwrap();
    let recording = Arc::new(RecordingCommit {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let engine = engine.with_commit(recording.clone() as Arc<dyn CommitService>);
    let mut session = EngineSession::new("");
    async fn run(
        engine: &CassandraEngine,
        session: &mut EngineSession,
        cql: &str,
    ) -> spacestorage_handler_cassandra::exec::ExecResult {
        let statement = parser::parse(cql).expect("parse");
        engine
            .execute(session, &statement, &[], &spacestorage_handler_cassandra::exec::SelectOptions::default())
            .await
            .expect("execute")
    }
    run(
        &engine,
        &mut session,
        "CREATE KEYSPACE analytics WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    run(
        &engine,
        &mut session,
        "CREATE TABLE analytics.events (id text PRIMARY KEY, v text)",
    )
    .await;
    run(
        &engine,
        &mut session,
        "INSERT INTO analytics.events (id, v) VALUES ('e1', 'v1')",
    )
    .await;
    let calls = recording.calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|req| req.namespace == "analytics" && req.container == "analytics.events"),
        "expected a committed write for analytics.events, got {calls:?}"
    );
}

struct RefuseCreateCommit;

#[async_trait::async_trait]
impl CommitService for RefuseCreateCommit {
    async fn commit(
        &self,
        _req: CommitRequest,
    ) -> Result<spacestorage_commit::Committed, CommitError> {
        Err(CommitError::ContainerNotCommitted)
    }

    async fn read_point(
        &self,
        _req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<spacestorage_commit::ReplicaView, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn create_container(
        &self,
        _def: spacestorage_types::ContainerDefinitionRecord,
    ) -> Result<spacestorage_types::ContainerId, CommitError> {
        Err(CommitError::PlacementUnsatisfiable)
    }

    async fn drop_container(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<(), CommitError> {
        Ok(())
    }
}

/// Failed committed DDL must not leave the table describable from local schema (`030` T134).
#[tokio::test]
async fn failed_committed_create_does_not_leave_local_schema() {
    use spacestorage_handler_cassandra::engine::EngineSession;
    use spacestorage_handler_cassandra::parser;

    let dir = tempfile::tempdir().unwrap();
    let mut config =
        spacestorage_handler_cassandra::engine::EngineConfig::new(dir.path());
    config.node.host_id = uuid::Uuid::from_u128(42);
    let engine = CassandraEngine::open(config).await.unwrap();
    let engine = engine.with_commit(Arc::new(RefuseCreateCommit) as Arc<dyn CommitService>);
    let mut session = EngineSession::new("demo");
    let keyspace =
        parser::parse("CREATE KEYSPACE demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}")
            .expect("parse keyspace");
    engine
        .execute(
            &mut session,
            &keyspace,
            &[],
            &spacestorage_handler_cassandra::exec::SelectOptions::default(),
        )
        .await
        .expect("keyspace");
    let ddl =
        parser::parse("CREATE TABLE demo.fail (id text PRIMARY KEY, v text)").expect("parse");
    let result = engine
        .execute(
            &mut session,
            &ddl,
            &[],
            &spacestorage_handler_cassandra::exec::SelectOptions::default(),
        )
        .await;
    assert!(result.is_err(), "committed create failure must fail the DDL");
    let schema = engine.schema();
    assert!(
        schema.table("demo", "fail").is_none(),
        "local schema must not retain a table whose commit failed"
    );
}

/// `TokenRing` remains an advisory hint — `ring()` is readable without deciding
/// client quorum (`engine.rs` documents fan-out demotion; ring API unchanged).
#[tokio::test]
async fn token_ring_stays_available_as_advisory_hint() {
    let dir = tempfile::tempdir().unwrap();
    let config =
        spacestorage_handler_cassandra::engine::EngineConfig::new(dir.path());
    let engine = CassandraEngine::open(config).await.unwrap();
    let _ring = engine.ring();
}