//! `025` W6 in-process harness for the ClickHouse admin console gates.
//!
//! The tests drive the **real** `ch_ui_router` over a real `ColumnarEngine`
//! with the shipped `ChUiService`. Only session resolution is replaced: a
//! [`FixedAuth`] returns a `014`-shaped [`UiPrincipal`] without a browser cookie,
//! because a conformance binary has no admin HTTP listener. Every panel still
//! executes through `spacestorage_handler_clickhouse::execute_sql_async` on a
//! real `SessionState`, so catalog, editor, history, browse and parts all hit
//! the same authorization/admission path a SQL client reaches.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

use spacestorage_admin_ui::UiPrincipal;
use spacestorage_authz::{LoginName, PrincipalRecord, PrincipalStore, SCRAM_ITERATIONS_DEFAULT};
use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::ClickHouseAuth;
use spacestorage_node::handler::clickhouse_ui::{
    ChUiAuthenticator, ChUiConfig, ChUiService, ChUiState, ch_ui_router,
};
use spacestorage_query::capability::SharedColumnarOps;
use spacestorage_tenancy::roles::ScopeKind;
use spacestorage_tenancy::{Role, Tenancy};
use spacestorage_types::ContainerCatalog;

/// A console session resolver with no HTTP cookie: the test names the principal
/// it wants and every request is that principal.
pub struct FixedAuth(pub UiPrincipal);

#[async_trait]
impl ChUiAuthenticator for FixedAuth {
    async fn authenticate(&self, _headers: &HeaderMap) -> Result<UiPrincipal, Response> {
        Ok(self.0.clone())
    }
}

/// One admin-console router bound to a real engine.
pub struct Harness {
    pub router: Router,
    pub service: ChUiService,
    pub engine: Arc<ColumnarEngine>,
    /// The engine directory, so [`Harness::restart`] reopens the same state.
    pub dir: PathBuf,
    principal: UiPrincipal,
    tenancy: Option<Arc<Tenancy>>,
    auth: Option<Arc<ClickHouseAuth>>,
    config: ChUiConfig,
    _dir: Option<tempfile::TempDir>,
}

impl Harness {
    /// A demo-path console: no identity store, no tenancy authority.
    pub async fn demo(principal: UiPrincipal) -> Self {
        Self::build(principal, None, None, ChUiConfig::default()).await
    }

    /// A demo-path console whose shell starts in `database`. Partition
    /// operations are exercised against the engine's `default` database.
    pub async fn demo_in(principal: UiPrincipal, database: &str) -> Self {
        let config = ChUiConfig {
            default_database: database.to_string(),
            ..ChUiConfig::default()
        };
        Self::build(principal, None, None, config).await
    }

    /// A product console with the `014` identity store and tenancy wired, as the
    /// shipped node does.
    pub async fn product(
        principal: UiPrincipal,
        tenancy: Arc<Tenancy>,
        auth: Arc<ClickHouseAuth>,
    ) -> Self {
        Self::build(principal, Some(tenancy), Some(auth), ChUiConfig::default()).await
    }

    /// Mount the console over an engine the caller already owns (a `ClusterLab`
    /// node, a counting wrapper): the panel still runs on that one engine.
    pub async fn on_engine(
        engine: Arc<ColumnarEngine>,
        dir: PathBuf,
        principal: UiPrincipal,
    ) -> Self {
        Self::with_ops(
            engine.clone(),
            engine,
            dir,
            principal,
            None,
            None,
            ChUiConfig::default(),
            None,
        )
    }

    /// Mount the console over a caller-supplied `ColumnarOps` handle (a counting
    /// wrapper around the real engine) while still holding that engine for the
    /// test's own fixtures and a [`Harness::restart`].
    pub async fn on_ops(
        ops: SharedColumnarOps,
        engine: Arc<ColumnarEngine>,
        dir: PathBuf,
        principal: UiPrincipal,
    ) -> Self {
        Self::with_ops(
            engine,
            ops,
            dir,
            principal,
            None,
            None,
            ChUiConfig::default(),
            None,
        )
    }

    async fn build(
        principal: UiPrincipal,
        tenancy: Option<Arc<Tenancy>>,
        auth: Option<Arc<ClickHouseAuth>>,
        config: ChUiConfig,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let engine = ColumnarEngine::open(path.clone(), ColumnarEngineConfig::default())
            .await
            .unwrap();
        Self::with_ops(
            engine.clone(),
            engine,
            path,
            principal,
            tenancy,
            auth,
            config,
            Some(dir),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_ops(
        engine: Arc<ColumnarEngine>,
        ops: SharedColumnarOps,
        dir: PathBuf,
        principal: UiPrincipal,
        tenancy: Option<Arc<Tenancy>>,
        auth: Option<Arc<ClickHouseAuth>>,
        config: ChUiConfig,
        temp: Option<tempfile::TempDir>,
    ) -> Self {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut service = ChUiService::new(catalog, ops).with_config(config.clone());
        if let Some(auth) = auth.clone() {
            service = service.with_auth(auth);
        }
        if let Some(tenancy) = tenancy.clone() {
            service = service.with_tenancy(tenancy);
        }
        let state = ChUiState::new(service.clone(), Arc::new(FixedAuth(principal.clone())));
        let router = ch_ui_router::<()>(state);
        Self {
            router,
            service,
            engine,
            dir,
            principal,
            tenancy,
            auth,
            config,
            _dir: temp,
        }
    }

    /// Reopen the engine over the same directory and mount a fresh console on
    /// it, as a process restart would. State that survived is the engine's.
    pub async fn restart(&mut self) {
        let engine = ColumnarEngine::open(self.dir.clone(), ColumnarEngineConfig::default())
            .await
            .unwrap();
        let rebuilt = Self::with_ops(
            engine.clone(),
            engine,
            self.dir.clone(),
            self.principal.clone(),
            self.tenancy.clone(),
            self.auth.clone(),
            self.config.clone(),
            None,
        );
        self.router = rebuilt.router;
        self.service = rebuilt.service;
        self.engine = rebuilt.engine;
    }

    /// Send one request. A JSON body is encoded; the reply is parsed as JSON.
    pub async fn request(&self, method: Method, uri: &str, body: Option<Value>) -> ConsoleReply {
        let mut builder = Request::builder().method(method).uri(uri);
        let request = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                builder.body(Body::from(value.to_string())).unwrap()
            }
            None => builder.body(Body::empty()).unwrap(),
        };
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        ConsoleReply {
            status,
            body,
            raw: bytes.to_vec(),
        }
    }

    pub async fn get(&self, uri: &str) -> ConsoleReply {
        self.request(Method::GET, uri, None).await
    }

    pub async fn post(&self, uri: &str, body: Value) -> ConsoleReply {
        self.request(Method::POST, uri, Some(body)).await
    }
}

pub struct ConsoleReply {
    pub status: StatusCode,
    pub body: Value,
    pub raw: Vec<u8>,
}

impl ConsoleReply {
    pub fn rows(&self) -> &Vec<Value> {
        self.body
            .as_array()
            .unwrap_or_else(|| panic!("expected a JSON array, got {}", self.body))
    }

    pub fn ok(&self) -> bool {
        self.status.is_success()
    }

    pub fn message(&self) -> String {
        self.body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    pub fn code(&self) -> Option<&str> {
        self.body.get("code").and_then(Value::as_str)
    }
}

/// A cluster-scoped console principal.
pub fn cluster_admin() -> UiPrincipal {
    UiPrincipal::cluster_admin("test-admin")
}

/// A tenant principal (not cluster admin) with the `014` session shape.
pub fn tenant(id: &str) -> UiPrincipal {
    UiPrincipal {
        id: id.to_string(),
        cluster_admin: false,
        metrics_read_cluster: false,
        namespace_admin: vec![],
        write_containers: vec![],
        read_containers: vec![],
        create_namespaces: vec![],
    }
}

/// Create the table and insert the rows the panel tests read.
pub async fn seed_table(harness: &Harness, principal: &UiPrincipal) {
    use spacestorage_node::handler::clickhouse_ui::EditorReply;
    for sql in [
        "CREATE TABLE sales (d Date, id UInt64, s String, amount Int64) \
         ENGINE = MergeTree() PARTITION BY toYYYYMM(d) ORDER BY id",
        "INSERT INTO sales VALUES \
         ('2026-01-15', 1, 'alpha', 10), ('2026-01-20', 2, 'beta', 20), \
         ('2026-02-15', 3, 'gamma', 30)",
    ] {
        match harness
            .service
            .execute(principal, &Default::default(), sql)
            .await
        {
            Ok(EditorReply::Ok { .. }) | Ok(EditorReply::Batch { .. }) => {}
            Ok(other) => panic!("seed {sql}: unexpected {other:?}"),
            Err(error) => panic!("seed {sql}: {error:?}"),
        }
    }
}

/// A two-tenant product console: `alpha` and `beta` each own a table, and each
/// principal is bound to its own database through the real `ClickHouseAuth`.
pub async fn two_tenant(principal: UiPrincipal) -> (Harness, Arc<ClickHouseAuth>) {
    let tenancy = Arc::new(Tenancy::new());
    for namespace in ["alpha", "beta"] {
        tenancy
            .registry
            .lock()
            .create(spacestorage_authz::Verb::CLUSTER_ADMIN.bits(), namespace)
            .unwrap();
    }
    let read_write = spacestorage_authz::Verb::READ.bits() | spacestorage_authz::Verb::WRITE.bits();
    for login in ["alice", "bob"] {
        tenancy.roles.lock().insert(
            login.to_string(),
            Role {
                name: login.to_string(),
                scope_kind: ScopeKind::Namespace,
                verbs: read_write,
                container_ids: Vec::new(),
            },
        );
    }
    let store = Arc::new(PrincipalStore::new());
    store.insert(principal_record("alice", "alice-pw"));
    store.insert(principal_record("bob", "bob-pw"));
    let auth = Arc::new(
        ClickHouseAuth::new(store)
            .bind("alice", "alpha")
            .bind("bob", "beta"),
    );
    let harness = Harness::product(principal, tenancy, Arc::clone(&auth)).await;
    (harness, auth)
}

fn principal_record(login: &str, password: &str) -> PrincipalRecord {
    let id = uuid::Uuid::new_v4();
    let mut record = PrincipalRecord {
        id,
        login: LoginName::parse(login).unwrap(),
        scram: spacestorage_authz::principal::ScramVerifier {
            salt: id.as_bytes().to_vec(),
            iterations: SCRAM_ITERATIONS_DEFAULT,
            stored_key: vec![0; 32],
            server_key: vec![0; 32],
        },
        basic: None,
        digest_ha1: Default::default(),
        credential_generation: 1,
        enabled: true,
        bootstrap: false,
        namespace_binding: None,
        cluster_admin: false,
    };
    record.set_password(password, &[], id.as_bytes().to_vec(), 2048);
    record
}
