//! PostgreSQL first-binary dialect (002) — async Handler::serve over wire 3.0.
//!
//! Classifies via `spacestorage_compat::classify_pg_verb` before catalog IR.
//! Startup uses SCRAM-SHA-256 ([`auth`]); SQL is auto-commit only.

mod auth;
mod cancel_registry;
mod serve;
mod sql;
mod vector;
mod wire;

pub use auth::{
    UserStore, refuse_database_open, refuse_database_open_with_admin,
    refuse_tenant_login_with_admin,
};
pub use serve::{exec_sql_sync, serve};
pub use sql::{
    ExecError, ExecResult, SharedCatalog, SqlSessionSettings, execute_sql,
    execute_sql_cancel_tenancy_async, execute_sql_session, execute_sql_vector,
};
pub use wire::FEATURE_NOT_SUPPORTED;

pub const WIRE_VERSION: &str = "3.0";

use spacestorage_compat::{DialectProfile, LimitServices};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;

pub use spacestorage_tenancy::{NamespaceControl, PermissiveNamespaceControl};

/// Node-facing PostgreSQL handler (async serve only — Constitution II).
pub struct PostgresqlHandler {
    pub catalog: SharedCatalog,
    pub users: Arc<UserStore>,
    /// Release dialect (`016` / `015`). Wire classify uses this, not a hard-coded first-binary profile.
    pub profile: DialectProfile,
    pub limit_services: LimitServices,
    pub namespace_control: Arc<dyn NamespaceControl>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    /// Wired vector capability (020 US5; FR-131). `None` in the first binary, so
    /// the pgvector surface is not reachable and every statement keeps the
    /// ordinary SQL path.
    pub vector: Option<spacestorage_query::capability::SharedVectorCapability>,
    /// Wired `030` commit service for committed PostgreSQL document rows.
    pub commit: Option<Arc<dyn spacestorage_commit::CommitService>>,
    /// `031` FR-021 cumulative frontend message cap.
    pub max_message_bytes: u64,
    /// `031` FR-022 idle close after authentication completes.
    pub idle_timeout: Duration,
    /// Awaited before each frontend message (`031` FR-009).
    pub identity_refresh: Option<IdentityRefresh>,
}

/// Awaited cluster-identity refresh installed by the node adapter.
pub type IdentityRefresh = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl PostgresqlHandler {
    pub fn new(catalog: SharedCatalog, users: Arc<UserStore>) -> Self {
        Self::with_profile(catalog, users, DialectProfile::FirstBinary)
    }

    pub fn with_profile(
        catalog: SharedCatalog,
        users: Arc<UserStore>,
        profile: DialectProfile,
    ) -> Self {
        Self::with_profile_limits(catalog, users, profile, LimitServices::built_in())
    }

    pub fn with_profile_limits(
        catalog: SharedCatalog,
        users: Arc<UserStore>,
        profile: DialectProfile,
        limit_services: LimitServices,
    ) -> Self {
        Self {
            catalog,
            users,
            profile,
            limit_services,
            namespace_control: Arc::new(PermissiveNamespaceControl::default()),
            tenancy: None,
            vector: None,
            commit: None,
            max_message_bytes: 64 * 1024 * 1024,
            idle_timeout: Duration::from_secs(5 * 60),
            identity_refresh: None,
        }
    }

    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    pub fn with_protocol_limits(
        mut self,
        max_message_bytes: u64,
        idle_timeout: Duration,
    ) -> Self {
        self.max_message_bytes = max_message_bytes;
        self.idle_timeout = idle_timeout;
        self
    }

    /// Wire a shared vector capability into the session (020 T108; FR-131). The
    /// pgvector-style surface becomes reachable through [`Self::serve`].
    pub fn with_vector(
        mut self,
        vector: spacestorage_query::capability::SharedVectorCapability,
    ) -> Self {
        self.vector = Some(vector);
        self
    }

    pub fn with_namespace_control(mut self, control: Arc<dyn NamespaceControl>) -> Self {
        self.namespace_control = control;
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    /// Wire the node's shared `030` commit service (`030` T063).
    pub fn with_commit(mut self, commit: Arc<dyn spacestorage_commit::CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    /// `release` is `first-binary`, `handlers-complete`, or `complete-product`.
    pub fn with_release(catalog: SharedCatalog, users: Arc<UserStore>, release: &str) -> Self {
        let profile = spacestorage_compat::profile_from_release(release)
            .unwrap_or(DialectProfile::FirstBinary);
        Self::with_profile(catalog, users, profile)
    }

    pub fn with_release_limits(
        catalog: SharedCatalog,
        users: Arc<UserStore>,
        release: &str,
        limit_services: LimitServices,
    ) -> Self {
        let profile = spacestorage_compat::profile_from_release(release)
            .unwrap_or(DialectProfile::FirstBinary);
        Self::with_profile_limits(catalog, users, profile, limit_services)
    }

    pub fn with_demo_users(catalog: SharedCatalog) -> Self {
        Self::new(catalog, Arc::new(UserStore::demo()))
    }

    /// Async request path used by `crates/node` `Handler::serve`.
    pub async fn serve<S>(&self, stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        serve(
            stream,
            cancel,
            Arc::clone(&self.catalog),
            self.profile,
            Arc::clone(&self.users),
            self.limit_services.clone(),
            Arc::clone(&self.namespace_control),
            self.tenancy.clone(),
            self.vector.clone(),
            self.commit.clone(),
            self.max_message_bytes,
            self.idle_timeout,
            self.identity_refresh.clone(),
        )
        .await;
    }

    /// Unit-test helper (no I/O). Prefer [`Self::serve`] for connections.
    pub fn exec_sql(&self, sql: &str) -> Result<(), (String, String)> {
        execute_sql(self.profile, &self.catalog, "default", sql)
            .map(|_| ())
            .map_err(|e| (e.sqlstate, e.message))
    }

    /// Same dialect and catalog as [`Self::serve`], on an explicit session.
    pub fn exec_sql_session(
        &self,
        namespace: &str,
        session: &str,
        sql: &str,
    ) -> Result<(), (String, String)> {
        sql::execute_sql_session_with_commit(
            self.profile,
            &self.catalog,
            namespace,
            session,
            sql,
            self.commit.as_ref(),
        )
        .map(|_| ())
        .map_err(|e| (e.sqlstate, e.message))
    }

    /// Execute on the pgvector-capable path and return the full result (rows and
    /// columns), so a native-client nearest query can be asserted (020 T097).
    /// Falls through to the ordinary SQL path for a non-vector statement.
    pub fn exec_sql_vector(
        &self,
        namespace: &str,
        session: &str,
        sql: &str,
    ) -> Result<ExecResult, (String, String)> {
        let mut settings = sql::SqlSessionSettings::default();
        sql::execute_sql_vector_sync(
            self.profile,
            &self.catalog,
            namespace,
            session,
            sql,
            spacestorage_query::CancelToken::new(),
            &self.limit_services.limits(),
            self.tenancy.as_ref(),
            None,
            self.vector.as_ref(),
            self.commit.as_ref(),
            &mut settings,
        )
        .map_err(|e| (e.sqlstate, e.message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_compat::DialectProfile;
    use spacestorage_types::ContainerCatalog;
    use std::sync::RwLock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[test]
    fn begin_returns_0a000() {
        let h = PostgresqlHandler::with_demo_users(Arc::new(RwLock::new(ContainerCatalog::new())));
        let err = h.exec_sql("BEGIN").unwrap_err();
        assert_eq!(err.0, FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn update_delete_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = PostgresqlHandler::with_demo_users(Arc::clone(&cat));
        h.exec_sql("CREATE TABLE t (id text, v text)").unwrap();
        h.exec_sql("INSERT INTO t VALUES ('1', 'a')").unwrap();
        h.exec_sql("UPDATE t SET v = 'b' WHERE id = '1'").unwrap();
        h.exec_sql("DELETE FROM t WHERE id = '1'").unwrap();
        h.exec_sql("DROP TABLE t").unwrap();
    }

    #[tokio::test]
    async fn serve_startup_advertises_scram() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = PostgresqlHandler::with_demo_users(Arc::clone(&catalog));
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let join = tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        let mut startup = Vec::new();
        let mut body = Vec::new();
        body.extend_from_slice(&196608i32.to_be_bytes());
        body.extend_from_slice(b"user\0demo\0database\0demo\0\0");
        startup.extend_from_slice(&((4 + body.len()) as i32).to_be_bytes());
        startup.extend_from_slice(&body);
        client.write_all(&startup).await.unwrap();

        let mut buf = vec![0u8; 1024];
        let n = client.read(&mut buf).await.unwrap();
        assert!(n > 0);
        // AuthenticationSASL
        assert_eq!(buf[0], b'R');
        assert_eq!(i32::from_be_bytes(buf[5..9].try_into().unwrap()), 10);

        cancel.cancel();
        drop(client);
        let _ = join.await;
    }

    #[test]
    fn complete_product_profile_accepts_begin() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = PostgresqlHandler::with_release(
            Arc::clone(&cat),
            Arc::new(UserStore::demo()),
            "complete-product",
        );
        assert_eq!(h.profile, DialectProfile::CompleteProduct);
        // Unique session: PlannerEngine txn state is process-wide and keyed by session id.
        super::sql::execute_sql_session(h.profile, &cat, "ns", "cp-begin-t108", "BEGIN")
            .expect("BEGIN is in the complete-product MUST set");
        super::sql::execute_sql_session(h.profile, &cat, "ns", "cp-begin-t108", "ROLLBACK")
            .unwrap();
    }

    #[test]
    fn first_binary_release_still_refuses_begin() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = PostgresqlHandler::with_release(cat, Arc::new(UserStore::demo()), "first-binary");
        let err = h.exec_sql("BEGIN").unwrap_err();
        assert_eq!(err.0, FEATURE_NOT_SUPPORTED);
        assert_eq!(h.profile, DialectProfile::FirstBinary);
    }
}
