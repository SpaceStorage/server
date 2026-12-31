//! Classify-gated ClickHouse SQL verbs via shared `PlannerEngine` (005 T085).

use std::sync::{Arc, RwLock};

use spacestorage_compat::{
    ClassifyOutcome, CompatError, DialectProfile, LimitServices, PrincipalHold, ProtocolId,
    classify_outcome, record_must_not,
};
use spacestorage_query::capability::{ColumnarResult, SharedColumnarOps};
use spacestorage_query::columnar_ir::OutputFormat;
use spacestorage_query::{
    AggFn, CancelToken, LogicalRequest, PlannerEngine, QueryOptions, QueryResult,
};
use spacestorage_tenancy::{NamespaceControl, Result as TenancyResult};
use spacestorage_types::ContainerCatalog;

/// A refusal rendered as the ClickHouse `Exception` packet / HTTP header on both
/// transports (`contracts/wire-refusals.md` §2/§3.4). The numeric code is the
/// same on native and HTTP; `name` is the symbolic name for the same code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireException {
    pub code: u32,
    pub name: String,
    pub message: String,
}

impl WireException {
    pub fn new(code: u32, name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            name: name.into(),
            message: message.into(),
        }
    }
}

/// `T249`: a product-authorization refusal is always `497 ACCESS_DENIED`, never
/// the generic `1000 POCO_EXCEPTION` the planner's `ExecError::Msg` would take.
fn access_denied(message: impl Into<String>) -> WireException {
    WireException::new(497, "ACCESS_DENIED", message)
}

/// The symbolic name for a W1 code, plus the two auth codes the tenancy path
/// raises. Unknown codes collapse to `1000` only at the wire edge.
pub fn clickhouse_name(code: u32) -> &'static str {
    match code {
        36 => "BAD_ARGUMENTS",
        27 => "CANNOT_PARSE_INPUT_ASSERTION_FAILED",
        46 => "UNKNOWN_FUNCTION",
        47 => "UNKNOWN_IDENTIFIER",
        48 => "NOT_IMPLEMENTED",
        53 => "TYPE_MISMATCH",
        57 => "TABLE_ALREADY_EXISTS",
        60 => "UNKNOWN_TABLE",
        62 => "SYNTAX_ERROR",
        81 => "UNKNOWN_DATABASE",
        159 => "TIMEOUT_EXCEEDED",
        201 => "QUOTA_EXCEEDED",
        202 => "TOO_MANY_SIMULTANEOUS_QUERIES",
        241 => "MEMORY_LIMIT_EXCEEDED",
        243 => "NOT_ENOUGH_SPACE",
        497 => "ACCESS_DENIED",
        516 => "AUTHENTICATION_FAILED",
        _ => "POCO_EXCEPTION",
    }
}

/// Render a legacy named/numeric error code as the one wire exception.
pub fn legacy_error(code: &str, message: &str) -> WireException {
    let numeric = code
        .parse::<u32>()
        .unwrap_or_else(|_| match code {
            "limit_exceeded" => 241,
            "not_supported_by_type" | "not_supported" => 48,
            "admin_right_missing" => 497,
            "quorum_unsatisfiable" | "timeout" => 159,
            "admission_rejected" => 202,
            _ => 1000,
        });
    WireException::new(numeric, clickhouse_name(numeric), message.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickHouseReply {
    Ok,
    Rows(Vec<(String, String)>),
    /// A canonical `$type` payload (`021` T171/T176).
    Payload(String),
    /// A typed columnar result the transport encodes itself (`025` T121/T123).
    Columnar {
        result: ColumnarResult,
        /// The format the statement/HTTP request asked for; the native transport
        /// always writes `Native` blocks.
        format: OutputFormat,
    },
    Error {
        code: String,
        message: String,
    },
    /// A named ClickHouse exception with the wire code, used by the CH path.
    Exception(WireException),
    /// A multi-statement batch (`FR-CH-023`). Statements execute in order; the
    /// vector stops at the first failed statement, whose reply is the last
    /// element. Each element still carries its own result/error framing.
    Batch(Vec<ClickHouseReply>),
}

pub struct SessionState {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub profile: DialectProfile,
    pub protocol: ProtocolId,
    pub limit_services: LimitServices,
    pub principal_hold: Option<PrincipalHold>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub namespace_control: Option<Arc<dyn NamespaceControl>>,
    pub connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    /// Namespace currently holding the `connections` quota (when tenancy is attached).
    pub connection_charged_namespace: Option<String>,
    pub principal: Option<String>,
    /// `T249`: the shared `014` credential store and per-login namespace
    /// binding. `None` keeps the documented `demo` compatibility path.
    pub auth: Option<Arc<crate::auth::ClickHouseAuth>>,
    /// The namespace the authenticated principal is bound to (`T249`).
    pub principal_namespace: Option<String>,
    /// Set once when hello/auth passes registry check; data SQL does not re-query the registry.
    pub registry_accepted: bool,
    /// The node's single time-series engine handle (`021` T180).
    pub timeseries: Option<spacestorage_query::SharedTimeseriesOps>,
    /// Whether this session holds the `014` `container_admin` right.
    pub admin_granted: bool,
    /// The node's one columnar engine, when the `clickhouse` feature is on
    /// (`025` T121). A session without it keeps the legacy path.
    pub columnar: Option<SharedColumnarOps>,
    /// One planner per session, built lazily and shared with every statement so
    /// the columnar engine and the admission controller are constructed once
    /// (`025` T121/T127). `None` until the first statement needs it.
    pub planner: Option<PlannerEngine>,
    /// The connection's statement cancellation token (`T230`). The transports
    /// cancel it when the connection goes away so a long result stream stops
    /// producing instead of encoding into a dead socket.
    pub cancel: CancelToken,
    /// Connection-level read consistency (`T234`): the HTTP
    /// `select_sequential_consistency` query parameter. A statement-level
    /// `SETTINGS` value wins over it; `None` keeps the statement default.
    pub read_consistency: Option<spacestorage_query::columnar_ir::ReadConsistency>,
    /// Session-scoped settings (`FR-CH-019`). Seeded with the documented
    /// defaults and updated by `SET`; a statement `SETTINGS` value wins over it.
    pub settings: std::collections::BTreeMap<String, String>,
    /// Query-parameter values (`FR-CH-021`), keyed without the `param_` prefix.
    /// The HTTP transport fills them per request; native fills them from the
    /// parameter packet.
    pub parameters: std::collections::BTreeMap<String, String>,
}

impl SessionState {
    pub fn demo_native(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        // `031` FR-017: an in-process lab session carries the explicit lab
        // identity (`admin`, bootstrap store) so authorization never falls
        // back to an unauthenticated bypass.
        Self {
            catalog,
            namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            protocol: ProtocolId::ClickHouse,
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            namespace_control: None,
            connection_quota: None,
            connection_charged_namespace: None,
            principal: Some("admin".into()),
            auth: Some(Arc::new(crate::auth::ClickHouseAuth::bootstrap(
                "admin", "demo", "demo",
            ))),
            principal_namespace: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            columnar: None,
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            // Empty means "documented defaults": `system.settings` reports
            // `changed = 0` until `SET` stores an override.
            settings: Default::default(),
            parameters: Default::default(),
        }
    }

    /// Inject the node's one time-series engine handle (`021` T180).
    pub fn with_timeseries(mut self, timeseries: spacestorage_query::SharedTimeseriesOps) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    /// Inject the node's one columnar engine (`025` T121/T133). The session's
    /// planner is built lazily over this same handle and its admission
    /// controller, so every statement shares one budget.
    pub fn with_columnar(mut self, columnar: SharedColumnarOps) -> Self {
        self.columnar = Some(columnar);
        self
    }

    /// Attach the engine on a live session (HTTP reuses one session object).
    pub fn attach_columnar(&mut self, columnar: SharedColumnarOps) {
        self.columnar = Some(columnar);
        self.planner = None;
    }

    /// Grant (or withhold) `container_admin` for admin time-series ops.
    pub fn with_admin_granted(mut self, granted: bool) -> Self {
        self.admin_granted = granted;
        self
    }

    pub fn demo_http(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        // `031` FR-017: an in-process lab session carries the explicit lab
        // identity (`admin`, bootstrap store) so authorization never falls
        // back to an unauthenticated bypass.
        Self {
            catalog,
            namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            protocol: ProtocolId::ClickHouseHttp,
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            namespace_control: None,
            connection_quota: None,
            connection_charged_namespace: None,
            principal: Some("admin".into()),
            auth: Some(Arc::new(crate::auth::ClickHouseAuth::bootstrap(
                "admin", "demo", "demo",
            ))),
            principal_namespace: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            columnar: None,
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            settings: Default::default(),
            parameters: Default::default(),
        }
    }

    /// One session, one connections hold — admit on `namespace` first, then release the previous hold (T096).
    pub fn reconcile_connection_quota_for_namespace(
        &mut self,
        namespace: &str,
    ) -> TenancyResult<()> {
        if self.tenancy.is_none() {
            return Ok(());
        }
        if self.connection_charged_namespace.as_deref() == Some(namespace) {
            return Ok(());
        }
        let Some(t) = self.tenancy.as_ref() else {
            return Ok(());
        };
        let new_hold = t.admit_connection(namespace)?;
        self.connection_quota = None;
        self.connection_charged_namespace = None;
        if let Some(hold) = new_hold {
            self.connection_charged_namespace = Some(namespace.to_string());
            self.connection_quota = Some(hold);
        }
        Ok(())
    }

    pub(crate) fn refuse_data_without_registry_accept(&self) -> Option<ClickHouseReply> {
        if self.tenancy.is_none() || self.registry_accepted {
            return None;
        }
        Some(ClickHouseReply::Error {
            code: "81".into(),
            message: spacestorage_tenancy::TenancyError::NamespaceNotFound {
                name: self.namespace.clone(),
            }
            .to_string(),
        })
    }

    /// Native hello / HTTP `database=`: accept and charge when the presented name is registered (T096).
    pub fn try_registry_accept_presented_database(&mut self, name: &str) -> TenancyResult<()> {
        if self.registry_accepted {
            return Ok(());
        }
        let Some(t) = self.tenancy.as_ref() else {
            return Ok(());
        };
        if spacestorage_tenancy::session::ensure_namespace_registered(t, name).is_err() {
            return Ok(());
        }
        match t.admit_connection(name)? {
            Some(hold) => {
                self.connection_quota = Some(hold);
                self.connection_charged_namespace = Some(name.to_string());
                self.namespace = name.to_string();
                self.registry_accepted = true;
            }
            None => {
                self.namespace = name.to_string();
                self.registry_accepted = true;
            }
        }
        Ok(())
    }

    /// `USE` against the cluster registry: charge the new name before releasing the previous hold (T096).
    pub fn try_use_registry_namespace(&mut self, name: &str) -> TenancyResult<()> {        if self.tenancy.is_none() {
            self.namespace = name.to_string();
            return Ok(());
        }
        let Some(t) = self.tenancy.as_ref() else {
            self.namespace = name.to_string();
            return Ok(());
        };
        spacestorage_tenancy::session::ensure_namespace_registered(t, name)?;
        if self.registry_accepted && self.namespace == name {
            return Ok(());
        }
        self.reconcile_connection_quota_for_namespace(name)?;
        self.namespace = name.to_string();
        self.registry_accepted = true;
        Ok(())
    }

    /// `T249`: bind an authenticated product principal to its namespace. A
    /// non-admin login must have a binding and may present only that namespace;
    /// a foreign `?database=` / Hello database is `497`, not a silent switch.
    /// `replication` is never a tenant login (`admit_tenant_login`).
    pub fn bind_product_principal(
        &mut self,
        login: &str,
        presented_database: Option<&str>,
    ) -> Result<(), WireException> {
        self.principal = Some(login.to_string());
        let Some(auth) = self.auth.clone() else {
            return Err(access_denied("no identity store is wired"));
        };
        let bound = auth.namespace_of(login);
        let admin_granted = auth.is_cluster_admin(login);
        self.admin_granted = admin_granted;
        if !admin_granted {
            let Some(bound) = bound.as_deref() else {
                return Err(access_denied(format!(
                    "principal {login} has no namespace binding"
                )));
            };
            if let Some(presented) = presented_database {
                if presented != bound {
                    return Err(access_denied(format!(
                        "principal {login} is bound to {bound}, not {presented}"
                    )));
                }
            }
            spacestorage_tenancy::admit_tenant_login_with_admin(false, login, Some(bound))
                .map_err(|error| access_denied(error.to_string()))?;
            self.namespace = bound.to_string();
        }
        self.principal_namespace = bound;
        Ok(())
    }

    /// `T249`: deny-by-default authorization for one columnar statement, before
    /// any descriptor lookup. The principal must be bound to the addressed
    /// namespace, hold a role in the tenancy authority, and that role must pass
    /// `authorize_consuming` for the requested verb (FR-CH-234/235).
    pub fn authorize_columnar(
        &self,
        database: &str,
        write: bool,
    ) -> Result<(), WireException> {
        self.authorize_columnar_as(self.principal.as_deref(), database, write)
    }

    /// A `SELECT <expr>` without `FROM` names no table; the principal need only
    /// be authenticated and bound to the addressed database.
    pub fn authorize_constant_select(&self, database: &str) -> Result<(), WireException> {
        self.authorize_constant_select_as(self.principal.as_deref(), database)
    }

    /// `T192`/`T193`: authorize one read/write as an explicit principal. A
    /// view's definer body runs under the definer here, never under the
    /// caller's grants; the definer must still be bound to the addressed
    /// namespace or the read is `497`.
    pub fn authorize_columnar_as(
        &self,
        principal: Option<&str>,
        database: &str,
        write: bool,
    ) -> Result<(), WireException> {
        let Some(auth) = self.auth.as_ref() else {
            return Err(access_denied("no identity store is wired"));
        };
        let Some(login) = principal else {
            return Err(access_denied("no authenticated principal"));
        };
        if auth.is_cluster_admin(login) {
            return Ok(());
        }
        let bound = if Some(login) == self.principal.as_deref() {
            self.principal_namespace
                .clone()
                .or_else(|| auth.namespace_of(login))
        } else {
            auth.namespace_of(login)
        };
        self.ensure_database_binding(login, database, bound)?;
        self.authorize_columnar_role(login, database, auth, write)
    }

    fn authorize_constant_select_as(
        &self,
        principal: Option<&str>,
        database: &str,
    ) -> Result<(), WireException> {
        let Some(auth) = self.auth.as_ref() else {
            return Err(access_denied("no identity store is wired"));
        };
        let Some(login) = principal else {
            return Err(access_denied("no authenticated principal"));
        };
        if auth.is_cluster_admin(login) {
            return Ok(());
        }
        let bound = if Some(login) == self.principal.as_deref() {
            self.principal_namespace
                .clone()
                .or_else(|| auth.namespace_of(login))
        } else {
            auth.namespace_of(login)
        };
        self.ensure_database_binding(login, database, bound)
    }

    fn ensure_database_binding(
        &self,
        login: &str,
        database: &str,
        bound: Option<String>,
    ) -> Result<(), WireException> {
        match bound.as_deref() {
            Some(namespace) if namespace == database => Ok(()),
            _ => Err(access_denied(format!(
                "principal {login} may not address database {database}"
            ))),
        }
    }

    fn authorize_columnar_role(
        &self,
        login: &str,
        database: &str,
        auth: &crate::auth::ClickHouseAuth,
        write: bool,
    ) -> Result<(), WireException> {
        // The explicit lab bootstrap login is confined to its one bound
        // namespace above; in a non-production lab it does not need a tenancy
        // role (the shipped non-production node still seeds one). Production
        // auth is built with `ClickHouseAuth::production`, so `lab_bootstrap`
        // is false there and full role authorization applies.
        if auth.is_lab_bootstrap() {
            return Ok(());
        }
        let Some(tenancy) = self.tenancy.as_ref() else {
            return Err(access_denied("no tenancy authority is attached"));
        };
        let record = tenancy
            .registry
            .lock()
            .get_by_name(database)
            .cloned()
            .ok_or_else(|| {
                WireException::new(
                    81,
                    "UNKNOWN_DATABASE",
                    format!("database {database} is not registered"),
                )
            })?;
        let role = tenancy
            .roles
            .lock()
            .get(login)
            .cloned()
            .ok_or_else(|| access_denied(format!("principal {login} has no role")))?;
        let verb = if write {
            spacestorage_authz::Verb::WRITE.bits()
        } else {
            spacestorage_authz::Verb::READ.bits()
        };
        spacestorage_tenancy::authorize_consuming_with_admin(
            false,
            login,
            &role,
            &record,
            "columnar_table",
            verb,
        )
        .map_err(|error| access_denied(error.to_string()))
    }

    fn build_engine(&self, columnar: Option<SharedColumnarOps>) -> PlannerEngine {
        let distributed = matches!(self.profile, DialectProfile::CompleteProduct);
        let mut engine = PlannerEngine::with_distributed(Arc::clone(&self.catalog), distributed);
        if let Some(t) = &self.tenancy {
            engine = engine.with_tenancy(Arc::clone(t));
        }
        if let Some(columnar) = columnar {
            // One admission budget for the planner, the columnar engine and the
            // merge scheduler (`025` T127/T130).
            engine = engine
                .with_shared_admission(columnar.admission().clone())
                .with_columnar_capability(columnar);
        }
        engine
    }

    /// The session's one planner, built on first use (`025` T121/T127).
    pub fn planner_mut(&mut self) -> &mut PlannerEngine {
        if self.planner.is_none() {
            let columnar = self.columnar.clone();
            self.planner = Some(self.build_engine(columnar));
        }
        self.planner.as_mut().expect("planner was just built")
    }

    fn exec_opts(&self) -> QueryOptions {
        let mut options = QueryOptions::default();
        if let Some(login) = self.principal.as_deref() {
            options.principal = Some(login.to_string());
            // Explicit grant from the wired identity store (or an explicit
            // session flag), never from the login string itself.
            options.cluster_admin = self.admin_granted
                || self
                    .auth
                    .as_ref()
                    .is_some_and(|auth| auth.is_cluster_admin(login));
        }
        options
    }

    fn exec(&mut self, req: LogicalRequest) -> Result<QueryResult, ClickHouseReply> {
        let namespace = self.namespace.clone();
        let options = self.exec_opts();
        self.planner_mut()
            .execute_blocking(
                &namespace,
                "ch",
                "clickhouse",
                req,
                options,
                CancelToken::new(),
            )
            .map_err(|e| ClickHouseReply::Error {
                code: "server_error".into(),
                message: e.to_string(),
            })
    }

    fn ensure_table(&mut self, table: &str) -> Result<(), ClickHouseReply> {
        self.exec(LogicalRequest::TypeOp {
            container: table.into(),
            op: "ensure_table".into(),
        })?;
        Ok(())
    }
}

fn refuse(protocol: ProtocolId, verb: &str, err: CompatError) -> ClickHouseReply {
    record_must_not(protocol.as_str(), verb);
    ClickHouseReply::Error {
        code: err.code().into(),
        message: err.to_string(),
    }
}

fn rows_from(result: QueryResult) -> ClickHouseReply {
    let mut rows = Vec::new();
    for r in result.rows {
        let k = r.first().and_then(|x| x.clone()).unwrap_or_default();
        let v = r.get(1).and_then(|x| x.clone()).unwrap_or_default();
        rows.push((k, v));
    }
    ClickHouseReply::Rows(rows)
}

pub fn dispatch(session: &mut SessionState, verb: &str, args: &[&str]) -> ClickHouseReply {
    let upper = verb.to_ascii_uppercase().replace('-', "_");
    match classify_outcome(session.profile, session.protocol, &upper) {
        ClassifyOutcome::Must => {}
        ClassifyOutcome::MustNot(err) => return refuse(session.protocol, &upper, err),
    }

    if let Some(reply) = session.refuse_data_without_registry_accept() {
        return reply;
    }

    match upper.as_str() {
        "CREATE" => {
            let table = args
                .iter()
                .find(|a| {
                    !matches!(
                        a.to_ascii_uppercase().as_str(),
                        "TABLE" | "IF" | "NOT" | "EXISTS"
                    )
                })
                .copied()
                .unwrap_or("t");
            match session.ensure_table(table) {
                Ok(()) => ClickHouseReply::Ok,
                Err(e) => e,
            }
        }
        "INSERT" => {
            let table = args.first().copied().unwrap_or("t");
            let key = args.get(1).copied().unwrap_or("k");
            let val = args.get(2).copied().unwrap_or("");
            if let Err(e) = session.ensure_table(table) {
                return e;
            }
            match session.exec(LogicalRequest::Object {
                container: table.into(),
                key: key.into(),
                bytes: val.as_bytes().to_vec(),
            }) {
                Ok(_) => ClickHouseReply::Ok,
                Err(e) => e,
            }
        }
        "SELECT" | "SELECT_WHERE" => {
            let table = args.first().copied().unwrap_or("t");
            let filter = args.get(1).map(|s| (*s).to_string());
            if let Err(e) = session.ensure_table(table) {
                return e;
            }
            match session.exec(LogicalRequest::Scan {
                container: table.into(),
                filter,
            }) {
                Ok(r) => rows_from(r),
                Err(e) => e,
            }
        }
        "GROUP_BY" | "SELECT_GROUP_BY" => {
            let table = args.first().copied().unwrap_or("t");
            let group_col = args.get(1).copied().unwrap_or("id");
            let agg_col = args.get(2).copied().unwrap_or(group_col);
            if let Err(e) = session.ensure_table(table) {
                return e;
            }
            match session.exec(LogicalRequest::Aggregate {
                container: table.into(),
                func: AggFn::Count,
                group_by: Some(group_col.into()),
                column: Some(agg_col.into()),
                filter: None,
            }) {
                Ok(r) => rows_from(r),
                Err(e) => e,
            }
        }
        "DICTIONARY" | "MATERIALIZED_VIEW" => {
            // The `015` ceiling amendment makes these product-native MUST
            // surfaces, but this wave has not built them. A MUST verb may not
            // answer `compat_must_not`; the honest answer is the named
            // ClickHouse refusal, `48 NOT_IMPLEMENTED`, with the construct in
            // the message. `REPLICATION` is the native/Keeper shape and stays
            // `MustNot`, so it is refused above.
            let construct = if upper == "DICTIONARY" {
                "DICTIONARY"
            } else {
                "MATERIALIZED VIEW"
            };
            ClickHouseReply::Exception(WireException::new(
                48,
                "NOT_IMPLEMENTED",
                format!("{construct} is a MUST surface but this wave has not built it"),
            ))
        }
        other => refuse(
            session.protocol,
            other,
            CompatError::CompatMustNot {
                protocol: session.protocol.as_str().into(),
                verb: other.into(),
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_where_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo_native(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "t"]),
            ClickHouseReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "INSERT", &["t", "1", "x"]),
            ClickHouseReply::Ok
        ));
        match dispatch(&mut s, "SELECT_WHERE", &["t", "1"]) {
            ClickHouseReply::Rows(r) => assert_eq!(r.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn data_sql_refuses_unregistered_database_when_tenancy_attached() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;
        use std::sync::Arc;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "demo")
            .unwrap();

        let mut s = SessionState {
            catalog: cat,
            namespace: "ghost".into(),
            profile: DialectProfile::HandlersComplete,
            protocol: ProtocolId::ClickHouse,
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(tenancy),
            namespace_control: None,
            connection_quota: None,
            connection_charged_namespace: None,
            principal: Some("demo".into()),
            auth: None,
            principal_namespace: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            columnar: None,
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            settings: Default::default(),
            parameters: Default::default(),
        };
        match dispatch(&mut s, "SELECT", &["t"]) {
            ClickHouseReply::Error { message, .. } => {
                assert!(message.contains("NamespaceNotFound"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    fn tenancy_session(tenancy: Arc<spacestorage_tenancy::Tenancy>) -> SessionState {
        SessionState {
            catalog: Arc::new(RwLock::new(ContainerCatalog::new())),
            namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            protocol: ProtocolId::ClickHouse,
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(tenancy),
            namespace_control: None,
            connection_quota: None,
            connection_charged_namespace: None,
            principal: Some("demo".into()),
            auth: None,
            principal_namespace: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            columnar: None,
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            settings: Default::default(),
            parameters: Default::default(),
        }
    }

    fn register_with_connection_quota(
        tenancy: &spacestorage_tenancy::Tenancy,
        name: &str,
        limit: u64,
    ) {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::{QuotaSpec, QuotaUnit};

        let rec = tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), name)
            .unwrap();
        tenancy
            .registry
            .lock()
            .replace_quotas(
                Verb::CLUSTER_ADMIN.bits(),
                rec.id,
                vec![QuotaSpec {
                    unit: QuotaUnit::Connections,
                    limit,
                    datatype: None,
                }],
            )
            .unwrap();
    }

    #[test]
    fn presented_database_charged_demo_full_does_not_refuse_hello() {
        use spacestorage_tenancy::{QuotaUnit, Tenancy};

        let tenancy = Arc::new(Tenancy::new());
        register_with_connection_quota(&tenancy, "demo", 1);
        register_with_connection_quota(&tenancy, "acme", 1);
        let demo_id = tenancy.registry.lock().get_by_name("demo").unwrap().id;
        tenancy.usage.set(demo_id, QuotaUnit::Connections, &None, 1);

        let mut s = tenancy_session(Arc::clone(&tenancy));
        s.try_registry_accept_presented_database("acme").unwrap();
        assert_eq!(s.connection_charged_namespace.as_deref(), Some("acme"));
        assert!(s.connection_quota.is_some());
        assert!(s.registry_accepted);
        assert_eq!(s.namespace, "acme");
    }

    #[test]
    fn unregistered_presented_database_takes_no_connection_hold() {
        use spacestorage_tenancy::Tenancy;

        let tenancy = Arc::new(Tenancy::new());
        register_with_connection_quota(&tenancy, "demo", 10);

        let mut s = tenancy_session(Arc::clone(&tenancy));
        s.try_registry_accept_presented_database("ghost").unwrap();
        assert!(!s.registry_accepted);
        assert!(s.connection_quota.is_none());
        assert!(s.connection_charged_namespace.is_none());
    }

    #[test]
    fn use_quota_exceeded_keeps_previous_hold_and_namespace() {
        use spacestorage_tenancy::{QuotaUnit, Tenancy, TenancyError};

        let tenancy = Arc::new(Tenancy::new());
        register_with_connection_quota(&tenancy, "acme", 1);
        register_with_connection_quota(&tenancy, "beta", 1);
        let beta_id = tenancy.registry.lock().get_by_name("beta").unwrap().id;
        tenancy.usage.set(beta_id, QuotaUnit::Connections, &None, 1);

        let mut s = tenancy_session(Arc::clone(&tenancy));
        s.try_registry_accept_presented_database("acme").unwrap();
        assert_eq!(s.namespace, "acme");
        let charged = s.connection_charged_namespace.clone();
        assert_eq!(charged.as_deref(), Some("acme"));

        let err = s.try_use_registry_namespace("beta").unwrap_err();
        assert!(matches!(err, TenancyError::QuotaExceeded { .. }));
        assert_eq!(s.namespace, "acme");
        assert!(s.registry_accepted);
        assert_eq!(s.connection_charged_namespace, charged);
        assert!(s.connection_quota.is_some());
    }

    #[test]
    fn group_by_refused_and_dictionary_is_a_named_refusal() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo_http(cat);
        match dispatch(&mut s, "GROUP_BY", &[]) {
            ClickHouseReply::Error { .. } => {}
            other => panic!("GROUP_BY must refuse in HC, got {other:?}"),
        }
        // T224: dictionary is MUST under the amended ceiling, so the handler
        // refuses it with `48 NOT_IMPLEMENTED` instead of `compat_must_not`.
        match dispatch(&mut s, "DICTIONARY", &[]) {
            ClickHouseReply::Exception(exception) => {
                assert_eq!(exception.code, 48);
                assert_eq!(exception.name, "NOT_IMPLEMENTED");
                assert!(exception.message.contains("DICTIONARY"));
            }
            other => panic!("DICTIONARY must refuse by name, got {other:?}"),
        }
    }

    /// T127: one `PlannerEngine` per session, built over the engine's single
    /// admission controller. Holding the only slot rejects every further
    /// statement with `202` — an `INSERT` and a merge share the same budget.
    #[cfg(feature = "clickhouse")]
    #[tokio::test]
    async fn one_planner_engine_per_session_and_shared_admission() {
        use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
        use spacestorage_query::admission::AdmissionLimits;
        use spacestorage_query::columnar_ir::ReadConsistency;
        use spacestorage_query::relational::{
            RelationalNode, RelationalPlan, ScanNode, TableSource,
        };

        let root = std::env::temp_dir().join(format!("ch-t127-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&root).unwrap();
        let config = ColumnarEngineConfig {
            admission: AdmissionLimits {
                max_concurrent_per_node: 1,
                max_concurrent_per_namespace: 1,
                max_memory: 1024 * 1024,
                spill: false,
            },
            ..Default::default()
        };
        let engine = ColumnarEngine::open(root.clone(), config).await.unwrap();
        let mut session =
            SessionState::demo_http(Arc::new(RwLock::new(ContainerCatalog::new())))
                .with_columnar(engine.clone());

        // The session reuses one planner object for every statement.
        let first: *const PlannerEngine = session.planner_mut();
        let second: *const PlannerEngine = session.planner_mut();
        assert!(
            std::ptr::eq(first, second),
            "a session must build exactly one planner"
        );

        let plan = RelationalPlan {
            ir_version: spacestorage_query::relational::IR_VERSION,
            namespace: "demo".into(),
            database: None,
            table: "t".into(),
            root: RelationalNode::Scan(ScanNode {
                source: TableSource::User {
                    database: "demo".into(),
                    table: "t".into(),
                },
                projection: Vec::new(),
                alias: None,
                final_state: false,
                predicates: Vec::new(),
                sample: None,
            }),
            read_consistency: ReadConsistency::Local,
            settings: Default::default(),
        };

        // One held slot (a merge, or the first of N+1 statements) rejects the
        // next statements from the same session planner with `202`.
        let held = engine.admission().try_acquire("demo", 0).unwrap();
        for _ in 0..3 {
            let error = session
                .planner_mut()
                .execute_relational_typed(
                    "demo",
                    "ch",
                    "clickhouse",
                    plan.clone(),
                    QueryOptions::default(),
                    CancelToken::new(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(error, spacestorage_query::ExecError::Admission { .. }),
                "{error:?}"
            );
        }
        drop(held);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "query-distributed")]
    #[test]
    fn complete_product_group_by_both_protocols() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        for mut s in [
            SessionState::demo_native(Arc::clone(&cat)),
            SessionState::demo_http(Arc::clone(&cat)),
        ] {
            s.profile = DialectProfile::CompleteProduct;
            assert!(matches!(
                dispatch(&mut s, "CREATE", &["TABLE", "t"]),
                ClickHouseReply::Ok
            ));
            assert!(matches!(
                dispatch(&mut s, "INSERT", &["t", "1", r#"{"id":"a","n":1}"#]),
                ClickHouseReply::Ok
            ));
            match dispatch(&mut s, "GROUP_BY", &["t", "id", "n"]) {
                ClickHouseReply::Rows(_) | ClickHouseReply::Ok => {}
                other => panic!("{:?} group_by: {other:?}", s.protocol),
            }
        }
    }
}
