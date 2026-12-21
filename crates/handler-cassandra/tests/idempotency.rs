//! `030` T102 — `X-SS-Idempotency-Key` on non-LWT commits.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, CommittedVersion, HlcStamp, Interim,
    Mutation as CommitMutation,
};
use spacestorage_handler_cassandra::engine::{CassandraEngine, EngineConfig, EngineSession};
use spacestorage_handler_cassandra::exec::{ExecResult, SelectOptions};
use spacestorage_handler_cassandra::idempotency::{CUSTOM_PAYLOAD_KEY, token_from_custom_payload};
use spacestorage_handler_cassandra::parser;
use spacestorage_types::IdempotencyToken;

struct ReplayCommit {
    calls: Mutex<Vec<CommitRequest>>,
    op_id: uuid::Uuid,
}

#[async_trait::async_trait]
impl CommitService for ReplayCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        let mut calls = self.calls.lock().unwrap();
        let replay = calls.iter().any(|first| {
            first.idempotency == req.idempotency
                && first.key == req.key
                && first.mutation == req.mutation
        });
        calls.push(req);
        Ok(Committed {
            container_id: uuid::Uuid::from_u128(9),
            key: calls.last().unwrap().key.clone(),
            version: CommittedVersion {
                op_id: self.op_id,
                hlc: HlcStamp {
                    domain_id: "lab".into(),
                    physical_micros: 1,
                    logical: 0,
                    node_id: uuid::Uuid::from_u128(1),
                },
                tombstone: false,
                token: calls.last().unwrap().idempotency,
            },
            durable_acks: 1,
            required: 1,
            non_durable_acks: 0,
            applied_level: spacestorage_commit::QuorumLevel::One,
            crash_durable: true,
            interim: Interim::None,
            idempotent_replay: replay,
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

async fn exec(
    engine: &Arc<CassandraEngine>,
    session: &mut EngineSession,
    cql: &str,
) -> Result<ExecResult, spacestorage_handler_cassandra::error::CassandraError> {
    let statement = parser::parse(cql).expect("parse");
    engine
        .execute(session, &statement, &[], &SelectOptions::default())
        .await
}

#[test]
fn custom_payload_token_round_trips() {
    let token = IdempotencyToken::from_bytes([0x11; 16]);
    let mut payload = BTreeMap::new();
    payload.insert(CUSTOM_PAYLOAD_KEY.into(), token.to_hex().into_bytes());
    assert_eq!(token_from_custom_payload(&payload).unwrap(), Some(token));
}

#[test]
fn malformed_custom_payload_token_is_refused_by_name() {
    let mut payload = BTreeMap::new();
    payload.insert(CUSTOM_PAYLOAD_KEY.into(), b"not-hex".to_vec());
    let err = token_from_custom_payload(&payload).unwrap_err();
    assert!(
        err.contains("malformed_idempotency_key"),
        "{err}"
    );
}

#[tokio::test]
async fn non_lwt_retry_sets_idempotent_replay_on_commit() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = EngineConfig::new(dir.path());
    config.node.host_id = uuid::Uuid::from_u128(1);
    let engine = CassandraEngine::open(config).await.unwrap();
    let token = IdempotencyToken::from_bytes([0x22; 16]);
    let commit = Arc::new(ReplayCommit {
        calls: Mutex::new(Vec::new()),
        op_id: uuid::Uuid::from_u128(42),
    });
    let engine = engine.with_commit(commit.clone() as Arc<dyn CommitService>);
    let mut session = EngineSession::new("demo");
    exec(
        &engine,
        &mut session,
        "CREATE KEYSPACE IF NOT EXISTS demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await
    .unwrap();
    exec(&engine, &mut session, "USE demo").await.unwrap();
    exec(
        &engine,
        &mut session,
        "CREATE TABLE IF NOT EXISTS t (id int PRIMARY KEY, v text)",
    )
    .await
    .unwrap();
    session.write_idempotency = Some(token);
    exec(
        &engine,
        &mut session,
        "INSERT INTO t (id, v) VALUES (1, 'a')",
    )
    .await
    .unwrap();
    session.write_idempotency = Some(token);
    exec(
        &engine,
        &mut session,
        "INSERT INTO t (id, v) VALUES (1, 'a')",
    )
    .await
    .unwrap();
    let calls = commit.calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "both attempts reach commit");
    assert_eq!(calls[0].idempotency, Some(token));
    assert_eq!(calls[1].idempotency, Some(token));
}

#[tokio::test]
async fn lwt_with_idempotency_token_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let engine = CassandraEngine::open(EngineConfig::new(dir.path()))
        .await
        .unwrap();
    let mut session = EngineSession::new("demo");
    exec(
        &engine,
        &mut session,
        "CREATE KEYSPACE IF NOT EXISTS demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await
    .unwrap();
    exec(&engine, &mut session, "USE demo").await.unwrap();
    exec(
        &engine,
        &mut session,
        "CREATE TABLE IF NOT EXISTS t (id int PRIMARY KEY, v text)",
    )
    .await
    .unwrap();
    session.write_idempotency = Some(IdempotencyToken::from_bytes([0x33; 16]));
    let err = exec(
        &engine,
        &mut session,
        "INSERT INTO t (id, v) VALUES (2, 'x') IF NOT EXISTS",
    )
    .await
    .unwrap_err();
    let message = match err {
        spacestorage_handler_cassandra::error::CassandraError::Invalid(msg) => msg,
        other => panic!("expected Invalid, got {other:?}"),
    };
    assert!(message.contains("idempotency_token_refused_on_lwt"), "{message}");
}