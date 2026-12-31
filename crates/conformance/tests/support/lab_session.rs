//! In-process handlers wired to a booted `LabNode`'s unified commit path (`030`).
//!
//! Persistent containers must be created through `wal_reboot::commit_container`
//! so placement RF matches the running membership (one node → RF 1 → default
//! write level `ONE`). Session-local demo state alone is not authoritative.

use std::sync::Arc;

use spacestorage_commit::CommitService;
use spacestorage_compat::{DialectProfile, LimitServices, Limits};
use spacestorage_conformance::LabNode;
use spacestorage_handler_postgresql::{
    execute_sql_cancel_tenancy_async, ExecResult, SqlSessionSettings,
};
use spacestorage_handler_cassandra::SessionState as CassandraSessionState;
use spacestorage_handler_redis::SessionState;
use spacestorage_handler_s3::SessionState as S3SessionState;
use spacestorage_handler_webdav::SessionState as WebDavSessionState;
use spacestorage_query::CancelToken;
use spacestorage_commit::QuorumLevel;

pub fn commit_service(lab: &LabNode) -> Arc<dyn CommitService> {
    lab.node
        .commit
        .read()
        .expect("commit slot")
        .clone()
        .expect("complete-product lab installs NodeCommit")
}

/// Cassandra dispatch session on the unified commit path (`030`).
pub fn cassandra_session(lab: &LabNode) -> CassandraSessionState {
    CassandraSessionState::demo(Arc::clone(&lab.node.catalog))
        .with_commit(commit_service(lab))
}

/// S3 `SessionState` on the unified commit path (`030`).
pub fn s3_session(lab: &LabNode) -> S3SessionState {
    S3SessionState::demo(Arc::clone(&lab.node.catalog)).with_commit(commit_service(lab))
}

/// WebDAV session whose delegated S3 layer uses `NodeCommit` (`030`).
pub fn webdav_session(lab: &LabNode) -> WebDavSessionState {
    let mut session = WebDavSessionState::demo(Arc::clone(&lab.node.catalog));
    session.s3 = s3_session(lab);
    session.s3.namespace = session.namespace.clone();
    session.s3.namespace_bound = session.namespace_bound;
    session.s3.grants = session.grants;
    session
}

/// Redis `SessionState` on the complete-product command path with `NodeCommit`.
pub fn redis_session(lab: &LabNode, container: &str) -> SessionState {
    let mut session = SessionState::demo(Arc::clone(&lab.node.catalog));
    session.profile = DialectProfile::CompleteProduct;
    session.limit_services = LimitServices::built_in();
    session.container = container.into();
    session.commit = Some(commit_service(lab));
    session.write_quorum = "one".into();
    session.read_quorum = "one".into();
    session
}

/// PostgreSQL settings for a one-node lab: explicit write/read `ONE` so
/// `QueryOptions` defaults (`TWO`) do not over-require replicas.
pub fn one_node_pg_settings() -> SqlSessionSettings {
    SqlSessionSettings {
        read_consistency: Some(QuorumLevel::One),
        write_consistency: Some(QuorumLevel::One),
        idempotency_key: None,
        cluster_admin: false,
    }
}

pub async fn pg_exec(
    lab: &LabNode,
    sql: &str,
    settings: &mut SqlSessionSettings,
) -> ExecResult {
    let commit = commit_service(lab);
    execute_sql_cancel_tenancy_async(
        DialectProfile::FirstBinary,
        &lab.node.catalog,
        "demo",
        "default",
        sql,
        CancelToken::new(),
        &Limits::default(),
        None,
        None,
        Some(&commit),
        settings,
    )
    .await
    .unwrap_or_else(|error| panic!("PG {sql}: {error:?}"))
}