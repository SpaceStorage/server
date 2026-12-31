//! ClickHouse admin console (`025` W6, `FR-CH-222`–`FR-CH-227`).
//!
//! Every panel is a thin view over the *same* entry point a ClickHouse client
//! uses: [`spacestorage_handler_clickhouse::execute_sql_async`] on a real
//! [`SessionState`] built from the node's own catalog, columnar engine,
//! `014` identity store and tenancy authority. There is no second SQL path, no
//! second authorization check and no cached sample data:
//!
//! - catalog inspection reads `system.databases` / `system.tables` /
//!   `system.columns` (`FR-CH-222`);
//! - editor execution is an ordinary statement, so it passes the same
//!   `authorize_columnar` gate and the same admission controller as a client
//!   statement (`FR-CH-223`);
//! - history/profile read `system.query_log`, which the engine records for the
//!   statement's principal and tenant (`FR-CH-224`);
//! - the data browser composes one bounded `SELECT` and the insert/export paths
//!   execute one bounded statement through the handler (`FR-CH-225/226`);
//! - parts, partitions and skipping indexes read `system.parts` /
//!   `system.data_skipping_indices`, and `DETACH`/`ATTACH`/`DROP PARTITION` run
//!   as `ALTER TABLE` statements through that same gate (`FR-CH-227`).
//!
//! A build without the `ch-ui` feature links none of this, and a runtime without
//! a wired service registers no `/ui/ch` or `/v1/ch` route at all: a panel with
//! no backend is absent, not an empty page.
//!
//! The shell half (section, `/ui/ch` tab markup, `ch-ui.js`/`ch-ui.css`) lives in
//! `spacestorage-admin-ui`, which declares no analytics dependency; this module
//! owns the engine-facing half and is mounted only by a node that links the
//! engine (`ch-ui` implies `clickhouse`).
//!
//! W6 batch B extends the same rule to views and dictionaries (`FR-CH-228`),
//! cluster/replica health and merges/mutations/processes with authorized
//! cancellation (`FR-CH-229/230`), the system-table/settings browser
//! (`FR-CH-231`) and the caller's real rights (`FR-CH-232`).

mod adapter;
mod browse;
mod catalog;
mod editor;
mod history;
mod http;
mod operations;
mod parts;
mod views;

pub use adapter::{console_router, engine, mounted};
pub use http::{CH_UI_PATHS, ChUiAuthenticator, ChUiState, ch_ui_limits, ch_ui_router};

use std::sync::{Arc, RwLock};
use std::time::Instant;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use spacestorage_columnar::format::{FormatConfig, FormatKind, encode_to_vec, type_name};
use spacestorage_compat::{DialectProfile, ProtocolId};
use spacestorage_handler_clickhouse::{
    ClickHouseAuth, ClickHouseReply, SessionState, WireException, execute_sql_async,
};
use spacestorage_query::CancelToken;
use spacestorage_query::capability::{ColumnarResult, SharedColumnarOps};
use spacestorage_tenancy::{NamespaceControl, Tenancy};
use spacestorage_types::ContainerCatalog;

use spacestorage_admin_ui::UiPrincipal;
use spacestorage_admin_ui::refusal::{MSG_NAMESPACE, MSG_SECTION};

/// Largest page the data browser may request (`FR-CH-225`). A larger page is
/// refused **by name**, never silently clamped.
pub const CH_UI_MAX_PAGE_ROWS: usize = 1_000;
/// Page size the browser uses when the caller does not ask for one.
pub const CH_UI_DEFAULT_PAGE_ROWS: usize = 100;
/// Largest export this build renders in one response (`FR-CH-226`).
pub const CH_UI_MAX_EXPORT_ROWS: u64 = 100_000;
/// Export size when the caller does not ask for one.
pub const CH_UI_DEFAULT_EXPORT_ROWS: u64 = 10_000;
/// Largest multi-row insert the browser submits in one statement.
pub const CH_UI_MAX_INSERT_ROWS: usize = 10_000;
/// Largest query-history page.
pub const CH_UI_MAX_HISTORY_ROWS: usize = 500;
/// Query-history page when the caller does not ask for one.
pub const CH_UI_DEFAULT_HISTORY_ROWS: usize = 100;
/// Largest schema-aware completion list.
pub const CH_UI_MAX_COMPLETIONS: usize = 200;
/// Largest `system.*` page the system browser may request (`FR-CH-231`).
pub const CH_UI_MAX_SYSTEM_ROWS: usize = 1_000;
/// System-browser page size when the caller does not ask for one.
pub const CH_UI_DEFAULT_SYSTEM_ROWS: usize = 200;
/// Largest activity page (merges, mutations, processes) the panel may request.
pub const CH_UI_MAX_ACTIVITY_ROWS: usize = 500;
/// Activity page size when the caller does not ask for one.
pub const CH_UI_DEFAULT_ACTIVITY_ROWS: usize = 200;

/// The ClickHouse login a cluster-scoped `014` session runs as. The handler
/// already treats this login as cluster admin (`authorize_columnar_as`); the UI
/// never derives it from a caller-supplied name.
const CLUSTER_ADMIN_LOGIN: &str = "admin";

/// One column of a result or catalog row, with the engine's own type text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChUiColumn {
    pub name: String,
    /// The ClickHouse type the engine reports (`UInt64`, `Nullable(String)`, …).
    #[serde(rename = "type")]
    pub type_name: String,
}

/// What a panel call can fail with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChUiError {
    /// The caller has no session, or the session is invalid.
    Unauthorized,
    /// The caller may not address the object (cross-tenant is `497`).
    Forbidden(String),
    /// The named object does not exist in real engine state.
    UnknownObject(String),
    /// The request itself is invalid (bad body, unknown column, …).
    Invalid(String),
    /// A bounded page/export was asked for beyond its declared bound.
    Bound {
        what: &'static str,
        requested: u64,
        max: u64,
    },
    /// The engine answered with its own ClickHouse code.
    Engine {
        code: u32,
        name: String,
        message: String,
    },
    /// The engine is not available on this node (no columnar engine open).
    Absent(String),
}

impl ChUiError {
    pub fn engine(error: WireException) -> Self {
        Self::Engine {
            code: error.code,
            name: error.name,
            message: error.message,
        }
    }

    /// HTTP status for a panel failure. `497` stays `403` on HTTP and keeps its
    /// wire code in the body, so the parity gate can assert the same number the
    /// ClickHouse transport returns.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::UnknownObject(_) => StatusCode::NOT_FOUND,
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Bound { .. } => StatusCode::BAD_REQUEST,
            Self::Absent(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Engine { code, .. } => match code {
                497 | 516 => StatusCode::FORBIDDEN,
                60 | 81 => StatusCode::NOT_FOUND,
                202 => StatusCode::TOO_MANY_REQUESTS,
                241 => StatusCode::PAYLOAD_TOO_LARGE,
                159 => StatusCode::GATEWAY_TIMEOUT,
                201 => StatusCode::TOO_MANY_REQUESTS,
                _ => StatusCode::BAD_REQUEST,
            },
        }
    }

    /// The JSON error body. Every panel error names its code and, when the
    /// engine produced it, the ClickHouse exception name and numeric code.
    pub fn body(&self) -> Value {
        match self {
            Self::Unauthorized => json!({
                "code": "unauthorized",
                "message": "an authenticated session is required",
            }),
            Self::Forbidden(message) => json!({
                "code": "forbidden",
                "message": message,
            }),
            Self::UnknownObject(message) => json!({
                "code": "not_found",
                "message": message,
            }),
            Self::Invalid(message) => json!({
                "code": "invalid",
                "message": message,
            }),
            Self::Bound {
                what,
                requested,
                max,
            } => json!({
                "code": "bound_exceeded",
                "what": what,
                "requested": requested,
                "max": max,
                "message": format!("{what} {requested} exceeds the declared bound {max}"),
            }),
            Self::Engine {
                code,
                name,
                message,
            } => json!({
                "code": code,
                "name": name,
                "message": message,
            }),
            Self::Absent(message) => json!({
                "code": "absent",
                "message": message,
            }),
        }
    }
}

impl From<WireException> for ChUiError {
    fn from(error: WireException) -> Self {
        Self::engine(error)
    }
}

/// Which tenant/database a panel request addresses.
#[derive(Debug, Clone, Default)]
pub struct ChUiScope {
    /// `?database=` — the same presented database a client sends.
    pub database: Option<String>,
}

/// Panel bounds and defaults. The bounds are declared constants; a caller may
/// lower them for one deployment but never raise them past the constants.
#[derive(Debug, Clone)]
pub struct ChUiConfig {
    /// Database a session without a binding or a presented `database` starts in.
    pub default_database: String,
    /// Dialect profile the UI statements run under. The node's ClickHouse ports
    /// speak [`DialectProfile::CompleteProduct`]; the default matches them.
    pub profile: DialectProfile,
    pub max_page_rows: usize,
    pub default_page_rows: usize,
    pub max_export_rows: u64,
    pub default_export_rows: u64,
    pub max_insert_rows: usize,
    pub max_history_rows: usize,
    pub default_history_rows: usize,
}

impl Default for ChUiConfig {
    fn default() -> Self {
        Self {
            default_database: "demo".into(),
            profile: DialectProfile::CompleteProduct,
            max_page_rows: CH_UI_MAX_PAGE_ROWS,
            default_page_rows: CH_UI_DEFAULT_PAGE_ROWS,
            max_export_rows: CH_UI_MAX_EXPORT_ROWS,
            default_export_rows: CH_UI_DEFAULT_EXPORT_ROWS,
            max_insert_rows: CH_UI_MAX_INSERT_ROWS,
            max_history_rows: CH_UI_MAX_HISTORY_ROWS,
            default_history_rows: CH_UI_DEFAULT_HISTORY_ROWS,
        }
    }
}

impl ChUiConfig {
    /// Declared `ch-ui` bounds may only be tightened, never widened, so a
    /// configuration cannot silently lift the page/export/insert limits.
    pub fn tighten(mut self) -> Self {
        self.max_page_rows = self.max_page_rows.clamp(1, CH_UI_MAX_PAGE_ROWS);
        self.default_page_rows = self.default_page_rows.min(self.max_page_rows).max(1);
        self.max_export_rows = self.max_export_rows.min(CH_UI_MAX_EXPORT_ROWS).max(1);
        self.default_export_rows = self.default_export_rows.min(self.max_export_rows).max(1);
        self.max_insert_rows = self.max_insert_rows.min(CH_UI_MAX_INSERT_ROWS).max(1);
        self.max_history_rows = self.max_history_rows.min(CH_UI_MAX_HISTORY_ROWS).max(1);
        self.default_history_rows = self.default_history_rows.min(self.max_history_rows).max(1);
        self
    }
}

struct Inner {
    catalog: Arc<RwLock<ContainerCatalog>>,
    columnar: SharedColumnarOps,
    auth: Option<Arc<ClickHouseAuth>>,
    tenancy: Option<Arc<Tenancy>>,
    namespace_control: Option<Arc<dyn NamespaceControl>>,
    config: ChUiConfig,
}

/// The ClickHouse console service. Cheap to clone; the node builds one and hands
/// it to the router.
#[derive(Clone)]
pub struct ChUiService {
    inner: Arc<Inner>,
}

impl ChUiService {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>, columnar: SharedColumnarOps) -> Self {
        Self {
            inner: Arc::new(Inner {
                catalog,
                columnar,
                auth: None,
                tenancy: None,
                namespace_control: None,
                config: ChUiConfig::default(),
            }),
        }
    }

    /// Wire the product `014` identity store. With a store wired, a principal
    /// must be bound to the database it addresses (`FR-CH-234`).
    pub fn with_auth(mut self, auth: Arc<ClickHouseAuth>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("service is not shared yet")
            .auth = Some(auth);
        self
    }

    /// Wire the tenancy authority. Authorization then goes through
    /// `authorize_consuming`, exactly like a client statement.
    pub fn with_tenancy(mut self, tenancy: Arc<Tenancy>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("service is not shared yet")
            .tenancy = Some(tenancy);
        self
    }

    pub fn with_namespace_control(mut self, control: Arc<dyn NamespaceControl>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("service is not shared yet")
            .namespace_control = Some(control);
        self
    }

    pub fn with_config(mut self, config: ChUiConfig) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("service is not shared yet")
            .config = config.tighten();
        self
    }

    pub fn config(&self) -> &ChUiConfig {
        &self.inner.config
    }

    /// The engine the panels execute on. `cancel_process` needs it directly:
    /// cancelling a statement is not a SQL statement in this build.
    pub(crate) fn columnar(&self) -> &SharedColumnarOps {
        &self.inner.columnar
    }

    /// The wired tenancy authority, for the caller's own role bits.
    pub(crate) fn tenancy(&self) -> Option<&Arc<Tenancy>> {
        self.inner.tenancy.as_ref()
    }

    /// Whether an identity store is wired. A UI without one runs the documented
    /// handler demo path; the console pays for that with no cross-tenant gate.
    pub fn has_identity_store(&self) -> bool {
        self.inner.auth.is_some()
    }

    /// Bound tenancy namespace for a namespace-scoped console principal.
    pub(crate) fn tenant_bound_namespace(principal: &UiPrincipal) -> Option<&str> {
        if principal.cluster_admin {
            None
        } else {
            principal.namespace_admin.first().map(|s| s.as_str())
        }
    }

    pub(crate) fn refuse_cluster_panel(principal: &UiPrincipal) -> Result<(), ChUiError> {
        if Self::tenant_bound_namespace(principal).is_some() {
            return Err(ChUiError::Forbidden(MSG_SECTION.into()));
        }
        Ok(())
    }

    /// Build the `SessionState` one panel request runs on: the same shape the
    /// HTTP transport builds, bound to the console principal.
    fn session(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
    ) -> Result<SessionState, ChUiError> {
        let login = self.login_for(principal)?;
        let presented = scope
            .database
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let target = if let Some(bound) = Self::tenant_bound_namespace(principal) {
            if let Some(database) = presented {
                if database != bound {
                    return Err(ChUiError::Forbidden(MSG_NAMESPACE.into()));
                }
                database.to_string()
            } else {
                bound.to_string()
            }
        } else {
            match presented {
                Some(database) => database.to_string(),
                None if principal.cluster_admin => self
                    .first_registered_namespace()
                    .unwrap_or_else(|| self.inner.config.default_database.clone()),
                None => self.inner.config.default_database.clone(),
            }
        };
        let mut session = SessionState::demo_http(Arc::clone(&self.inner.catalog));
        session.protocol = ProtocolId::ClickHouseHttp;
        session.profile = self.inner.config.profile;
        session.namespace = target.clone();
        session.columnar = Some(Arc::clone(&self.inner.columnar));
        session.tenancy = self.inner.tenancy.clone();
        session.namespace_control = self.inner.namespace_control.clone();
        // `031` FR-017: with no product identity store wired (the in-process
        // demo console), construct the explicit lab bootstrap identity for the
        // already-authenticated console principal and its target namespace.
        // The anonymous/auth-`None` fallback is gone, so every panel session
        // carries a real principal/auth pair. A product console always wires
        // `ClickHouseAuth` and uses that store unchanged.
        let auth = match &self.inner.auth {
            Some(auth) => Arc::clone(auth),
            None => Arc::new(ClickHouseAuth::bootstrap(
                if principal.cluster_admin {
                    CLUSTER_ADMIN_LOGIN.to_string()
                } else {
                    login.clone()
                },
                "demo",
                &target,
            )),
        };
        session.auth = Some(auth);
        session.admin_granted = principal.cluster_admin;
        // The same bind a client performs: a foreign presented database is
        // `497` before any descriptor lookup, never a silent switch.
        session
            .bind_product_principal(&login, presented)
            .map_err(ChUiError::engine)?;
        // `bind_product_principal` points a tenant login at its own namespace;
        // the cluster login keeps the namespace this console selected.
        session.namespace = target;
        // A panel request is not a ClickHouse port connection, so it does not
        // take a `connections` quota hold. It does keep the data path's
        // "namespace must be registered" gate, which is what `81` answers.
        if let Some(tenancy) = self.inner.tenancy.as_ref() {
            spacestorage_tenancy::session::ensure_namespace_registered(tenancy, &session.namespace)
                .map_err(|error| ChUiError::Engine {
                    code: 81,
                    name: "UNKNOWN_DATABASE".into(),
                    message: error.to_string(),
                })?;
            session.registry_accepted = true;
        }
        Ok(session)
    }

    /// The first namespace the cluster registry knows, by name. This is real
    /// registry state; an empty registry returns `None` and the configured
    /// default applies.
    fn first_registered_namespace(&self) -> Option<String> {
        let tenancy = self.inner.tenancy.as_ref()?;
        let registry = tenancy.registry.lock();
        let mut names: Vec<String> = registry
            .list()
            .into_iter()
            .map(|record| record.name.clone())
            .collect();
        names.sort();
        names.into_iter().next()
    }

    /// The ClickHouse login a console principal runs as.
    fn login_for(&self, principal: &UiPrincipal) -> Result<String, ChUiError> {
        if principal.cluster_admin {
            return Ok(CLUSTER_ADMIN_LOGIN.to_string());
        }
        // The handler reserves the `admin` login for cluster scope; a
        // non-cluster session may not borrow it by choosing that name.
        if principal.id == CLUSTER_ADMIN_LOGIN {
            return Err(ChUiError::Forbidden(
                "a non-cluster session may not use the reserved cluster login".into(),
            ));
        }
        Ok(principal.id.clone())
    }

    /// Run one statement and decode the result as JSON rows plus the engine's
    /// column types. This is the only execution helper in the module: every
    /// panel goes through it, so every panel goes through the handler.
    pub(crate) async fn rows(
        &self,
        session: &mut SessionState,
        sql: &str,
    ) -> Result<QueryRows, ChUiError> {
        let reply = execute_sql_async(session, sql).await;
        self.decode(reply)
    }

    pub(crate) fn decode(&self, reply: ClickHouseReply) -> Result<QueryRows, ChUiError> {
        match reply {
            ClickHouseReply::Columnar { result, .. } => Ok(decode_result(&result)?),
            ClickHouseReply::Ok => Ok(QueryRows::default()),
            ClickHouseReply::Rows(pairs) => Ok(QueryRows {
                columns: vec![
                    ChUiColumn {
                        name: "key".into(),
                        type_name: "String".into(),
                    },
                    ChUiColumn {
                        name: "value".into(),
                        type_name: "String".into(),
                    },
                ],
                rows: pairs
                    .into_iter()
                    .map(|(key, value)| json!([key, value]))
                    .collect(),
            }),
            ClickHouseReply::Payload(payload) => Ok(QueryRows {
                columns: vec![ChUiColumn {
                    name: "payload".into(),
                    type_name: "String".into(),
                }],
                rows: vec![json!([payload])],
            }),
            ClickHouseReply::Batch(replies) => {
                let mut columns = Vec::new();
                let mut rows = Vec::new();
                for reply in replies {
                    let part = self.decode(reply)?;
                    if columns.is_empty() {
                        columns = part.columns;
                    }
                    rows.extend(part.rows);
                }
                Ok(QueryRows { columns, rows })
            }
            ClickHouseReply::Exception(exception) => Err(ChUiError::engine(exception)),
            ClickHouseReply::Error { code, message } => {
                let numeric = code.parse::<u32>().unwrap_or(1000);
                Err(ChUiError::Engine {
                    code: numeric,
                    name: spacestorage_handler_clickhouse::clickhouse_name(numeric).to_string(),
                    message,
                })
            }
        }
    }

    /// Execute one statement for the editor and report what happened.
    pub async fn execute(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        sql: &str,
    ) -> Result<EditorReply, ChUiError> {
        editor::execute(self, principal, scope, sql).await
    }

    /// One bounded `SELECT` with column selection, filters and an order.
    pub async fn browse(
        &self,
        principal: &UiPrincipal,
        request: &BrowseRequest,
    ) -> Result<BrowsePage, ChUiError> {
        browse::browse(self, principal, request).await
    }

    /// Insert rows through the browser's insert form.
    pub async fn insert(
        &self,
        principal: &UiPrincipal,
        request: &InsertRequest,
    ) -> Result<InsertOutcome, ChUiError> {
        browse::insert(self, principal, request).await
    }

    /// Render a bounded `SELECT` in a supported format.
    pub async fn export(
        &self,
        principal: &UiPrincipal,
        request: &ExportRequest,
    ) -> Result<ExportBody, ChUiError> {
        browse::export(self, principal, request).await
    }

    /// Databases, tables and columns from the real catalog.
    pub async fn catalog_databases(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
    ) -> Result<Vec<Value>, ChUiError> {
        catalog::databases(self, principal, scope).await
    }

    pub async fn catalog_tables(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        database: &str,
    ) -> Result<Vec<Value>, ChUiError> {
        catalog::tables(self, principal, scope, database).await
    }

    pub async fn catalog_table(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        database: &str,
        table: &str,
    ) -> Result<Value, ChUiError> {
        catalog::table(self, principal, scope, database, table).await
    }

    /// Schema-aware completion for the editor.
    pub async fn complete(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        request: &CompletionRequest,
    ) -> Result<Vec<Completion>, ChUiError> {
        editor::complete(self, principal, scope, request).await
    }

    /// Query history recorded by the engine for the console principal.
    pub async fn history(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        limit: Option<usize>,
    ) -> Result<Vec<Value>, ChUiError> {
        history::history(self, principal, scope, limit).await
    }

    /// One history entry with its recorded profile.
    pub async fn history_entry(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        query_id: &str,
    ) -> Result<Value, ChUiError> {
        history::entry(self, principal, scope, query_id).await
    }

    /// The real plan for one statement (`EXPLAIN` through the same path).
    pub async fn explain(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        sql: &str,
    ) -> Result<QueryRows, ChUiError> {
        history::explain(self, principal, scope, sql).await
    }

    /// Parts, partitions and skipping indexes of one table.
    pub async fn parts(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        database: &str,
        table: &str,
    ) -> Result<Value, ChUiError> {
        parts::parts(self, principal, scope, database, table).await
    }

    /// `DETACH` / `ATTACH` / `DROP PARTITION` through the SQL gate.
    pub async fn part_action(
        &self,
        principal: &UiPrincipal,
        request: &PartActionRequest,
    ) -> Result<Value, ChUiError> {
        parts::action(self, principal, request).await
    }

    /// Views and materialized views the tenant owns, with refresh state.
    pub async fn views(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
    ) -> Result<Value, ChUiError> {
        views::views(self, principal, scope).await
    }

    /// Dictionaries the tenant owns, with their live definition and status.
    pub async fn dictionaries(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
    ) -> Result<Value, ChUiError> {
        views::dictionaries(self, principal, scope).await
    }

    /// `DROP VIEW` / `DROP DICTIONARY` / `SYSTEM RELOAD DICTIONARY`.
    pub async fn object_action(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        request: &ObjectActionRequest,
    ) -> Result<Value, ChUiError> {
        views::action(self, principal, scope, request).await
    }

    /// Cluster topology, replica health and the replication queues.
    pub async fn cluster(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
    ) -> Result<Value, ChUiError> {
        operations::cluster(self, principal, scope).await
    }

    /// Live merges, mutations, running statements and resource counters.
    pub async fn activity(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        limit: Option<usize>,
    ) -> Result<Value, ChUiError> {
        operations::activity(self, principal, scope, limit).await
    }

    /// Cancel one live statement the caller is authorized to address.
    pub async fn cancel_query(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        request: &CancelQueryRequest,
    ) -> Result<Value, ChUiError> {
        operations::cancel(self, principal, scope, request).await
    }

    /// One bounded page of a live `system.*` table.
    pub async fn system_table(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
        table: &str,
        limit: Option<usize>,
    ) -> Result<Value, ChUiError> {
        operations::system_table(self, principal, scope, table, limit).await
    }

    /// The caller's real rights, its tenancy role and the declared settings.
    pub async fn permissions(
        &self,
        principal: &UiPrincipal,
        scope: &ChUiScope,
    ) -> Result<Value, ChUiError> {
        operations::permissions(self, principal, scope).await
    }
}

/// Rows decoded from a [`ColumnarResult`] as the engine's own `JSONEachRow`
/// bytes, so the grid shows what a client would see for the same statement.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryRows {
    pub columns: Vec<ChUiColumn>,
    pub rows: Vec<Value>,
}

impl QueryRows {
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

fn decode_result(result: &ColumnarResult) -> Result<QueryRows, ChUiError> {
    let columns: Vec<ChUiColumn> = result
        .schema
        .iter()
        .map(|meta| ChUiColumn {
            name: meta.name.clone(),
            type_name: type_name(meta),
        })
        .collect();
    let bytes = encode_to_vec(
        result,
        FormatKind::JsonEachRow,
        &FormatConfig::default(),
        &CancelToken::new(),
    )
    .map_err(|error| ChUiError::Engine {
        code: u32::from(error.code()),
        name: "CANNOT_PARSE_INPUT_ASSERTION_FAILED".into(),
        message: error.to_string(),
    })?;
    let mut rows = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|error| ChUiError::Engine {
            code: 27,
            name: "CANNOT_PARSE_INPUT_ASSERTION_FAILED".into(),
            message: format!("JSONEachRow result line is not JSON: {error}"),
        })?;
        rows.push(value);
    }
    Ok(QueryRows { columns, rows })
}

/// One editor execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EditorReply {
    /// A statement that produced rows.
    Rows {
        columns: Vec<ChUiColumn>,
        rows: Vec<Value>,
        rows_count: u64,
        elapsed_ms: u64,
    },
    /// A statement that produced no rows (`INSERT`, `SET`, DDL).
    Ok { elapsed_ms: u64 },
    /// A multi-statement script (`FR-CH-023`); the vector stops at the first
    /// failure, whose reply is the last element.
    Batch { statements: Vec<EditorReply> },
}

/// One completion candidate from real engine state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub text: String,
    /// `keyword` | `database` | `table` | `column` | `function`.
    pub kind: &'static str,
    /// The column type for a `column`, the database for a `table`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CompletionRequest {
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub table: Option<String>,
    #[serde(default)]
    pub prefix: String,
}

/// One bounded browse page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowsePage {
    pub database: String,
    pub table: String,
    pub columns: Vec<ChUiColumn>,
    pub rows: Vec<Value>,
    pub page_size: u64,
    pub page_offset: u64,
    pub rows_count: u64,
    /// The statement the panel actually ran, so the page can show it.
    pub sql: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BrowseRequest {
    pub database: String,
    pub table: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub filters: Vec<BrowseFilter>,
    #[serde(default)]
    pub sort: Option<BrowseSort>,
    #[serde(default)]
    pub page_size: Option<u64>,
    #[serde(default)]
    pub page_offset: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BrowseFilter {
    pub column: String,
    /// `eq` | `ne` | `gt` | `gte` | `lt` | `lte` | `like`.
    pub op: String,
    pub value: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BrowseSort {
    pub column: String,
    /// `asc` | `desc`.
    #[serde(default = "default_direction")]
    pub direction: String,
}

fn default_direction() -> String {
    "asc".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct InsertRequest {
    pub database: String,
    pub table: String,
    pub columns: Vec<String>,
    pub values: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsertOutcome {
    pub database: String,
    pub table: String,
    pub inserted_rows: u64,
    pub sql: String,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportRequest {
    pub database: String,
    pub table: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub filters: Vec<BrowseFilter>,
    #[serde(default)]
    pub sort: Option<BrowseSort>,
    /// `csv` | `tsv` | `jsonl` (`JSONEachRow`).
    #[serde(default = "default_export_format")]
    pub format: String,
    #[serde(default)]
    pub limit: Option<u64>,
}

fn default_export_format() -> String {
    "csv".into()
}

#[derive(Debug, Clone)]
pub struct ExportBody {
    pub content_type: String,
    pub filename: String,
    pub bytes: Vec<u8>,
    pub rows: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PartActionRequest {
    pub database: String,
    pub table: String,
    /// `detach` | `attach` | `drop`.
    pub action: String,
    /// The stored `partition_id` from `system.parts` — never re-derived.
    pub partition_id: String,
}

/// `DROP`/`SYSTEM RELOAD` on one view or dictionary (`FR-CH-228`). `database`
/// is the object's own database as `system.tables`/`system.dictionaries`
/// reports it; the console scope stays the `?database=` the request addressed.
#[derive(Debug, Clone, Deserialize)]
pub struct ObjectActionRequest {
    pub database: String,
    pub name: String,
    /// `view` | `dictionary`.
    pub kind: String,
    /// `drop` | `reload`.
    pub action: String,
}

/// Cancel one live statement by its `system.processes` id (`FR-CH-230`).
#[derive(Debug, Clone, Deserialize)]
pub struct CancelQueryRequest {
    pub query_id: String,
}

// -- identifier / literal quoting -------------------------------------------

/// Quote one identifier with backticks, doubling any embedded backtick.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Quote one string literal the way the ClickHouse lexer expects.
pub(crate) fn quote_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for ch in text.chars() {
        match ch {
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

fn now_marker() -> Instant {
    Instant::now()
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
