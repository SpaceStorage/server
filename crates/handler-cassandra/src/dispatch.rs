//! Classify-gated CQL verb dispatch (015 Cassandra HC MUST) via shared `PlannerEngine` (005 T084).

use std::sync::{Arc, RwLock};

use spacestorage_compat::{
    ClassifyOutcome, CompatError, DialectProfile, LimitServices, PrincipalHold, ProtocolId,
    classify_outcome, record_must_not,
};
use spacestorage_commit::CommitService;
use spacestorage_query::{
    CancelToken, LogicalRequest, PlannerEngine, QueryEngine, QueryOptions, QueryResult,
    SharedTimeseriesOps,
};
use spacestorage_tenancy::NamespaceControl;
use spacestorage_types::ContainerCatalog;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CassandraReply {
    Ok,
    Rows(Vec<(String, String)>),
    Prepared(String),
    /// A canonical `$type` payload (`021` T171/T175): rendered as one `payload`
    /// row so the wire keeps its single-result shape.
    Payload(String),
    Error {
        code: String,
        message: String,
    },
}

pub struct SessionState {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    /// Namespace bound at authentication (unchanged by `USE`).
    pub bound_namespace: String,
    pub profile: DialectProfile,
    /// Native PREPARE id (hex) → CQL text.
    pub prepared: std::collections::HashMap<String, String>,
    pub limit_services: LimitServices,
    pub principal_hold: Option<PrincipalHold>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub namespace_control: Option<Arc<dyn NamespaceControl>>,
    pub connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    pub principal: Option<String>,
    /// Principal id and credential generation captured at SASL (`014` FR-016).
    pub principal_id: Option<uuid::Uuid>,
    pub credential_generation: Option<u64>,
    /// Set once when bind/`USE` passes registry check; data CQL does not re-query the registry.
    pub registry_accepted: bool,
    /// The **one** engine handle every dialect shares (`021` T180; FR-116).
    pub timeseries: Option<SharedTimeseriesOps>,
    /// Whether this session holds the `014` `container_admin` right. Admin
    /// time-series ops (tombstones, cleanup, snapshot) are gated on it before
    /// anything is mutated (`FR-121`).
    pub admin_granted: bool,
    /// The level declared by the last `CONSISTENCY` statement.
    pub consistency: Option<crate::timeseries::ConsistencyDeclaration>,
    /// Neutral commit service for durable row writes (`030`).
    pub commit: Option<Arc<dyn CommitService>>,
}

impl SessionState {
    pub fn demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self {
            catalog,
            namespace: "demo".into(),
            bound_namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            prepared: std::collections::HashMap::new(),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            namespace_control: None,
            connection_quota: None,
            principal: None,
            principal_id: None,
            credential_generation: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            consistency: None,
            commit: None,
        }
    }

    pub fn with_commit(mut self, commit: Arc<dyn CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    /// Attach the node's single time-series engine handle (`021` T180).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    /// Grant (or withhold) the `container_admin` right for admin time-series ops.
    pub fn with_admin_granted(mut self, granted: bool) -> Self {
        self.admin_granted = granted;
        self
    }

    fn refuse_data_without_registry_accept(&self) -> Option<CassandraReply> {
        if self.tenancy.is_none() || self.registry_accepted {
            return None;
        }
        Some(tenancy_error_reply(
            &spacestorage_tenancy::TenancyError::NamespaceNotFound {
                name: self.namespace.clone(),
            },
        ))
    }

    /// `STARTUP` keyspace option or other presented name: accept once when registered.
    pub fn try_registry_accept_presented_keyspace(&mut self, name: &str) {
        let before = self.registry_accepted;
        spacestorage_tenancy::session::accept_registry_presented(
            self.tenancy.as_ref(),
            &mut self.registry_accepted,
            name,
        );
        if !before && self.registry_accepted {
            self.namespace = name.to_string();
        }
    }

    fn engine(&self) -> PlannerEngine {
        let mut engine = PlannerEngine::new(Arc::clone(&self.catalog));
        if let Some(t) = &self.tenancy {
            engine = engine.with_tenancy(Arc::clone(t));
        }
        if let Some(commit) = &self.commit {
            engine = engine.with_commit(Arc::clone(commit));
        }
        engine
    }

    fn exec_opts(&self) -> QueryOptions {
        let mut options = QueryOptions::default();
        if let Some(login) = self.principal.as_deref() {
            options.principal = Some(login.to_string());
            options.cluster_admin = self.admin_granted;
        }
        options
    }

    fn exec_blocking(&self, req: LogicalRequest) -> Result<QueryResult, CassandraReply> {
        self.engine()
            .execute_blocking(
                &self.namespace,
                "cql",
                "cassandra",
                req,
                self.exec_opts(),
                CancelToken::new(),
            )
            .map_err(exec_error_reply)
    }

    async fn exec(&self, req: LogicalRequest) -> Result<QueryResult, CassandraReply> {
        if self.commit.is_some() {
            self.engine()
                .execute(
                    &self.namespace,
                    "cql",
                    "cassandra",
                    req,
                    self.exec_opts(),
                    CancelToken::new(),
                )
                .await
                .map_err(exec_error_reply)
        } else {
            self.exec_blocking(req)
        }
    }

    async fn ensure_table(&self, table: &str) -> Result<(), CassandraReply> {
        self.exec(LogicalRequest::TypeOp {
            container: table.into(),
            op: "ensure_table".into(),
        })
        .await?;
        Ok(())
    }
}

fn exec_error_reply(e: spacestorage_query::ExecError) -> CassandraReply {
    CassandraReply::Error {
        code: "server_error".into(),
        message: e.to_string(),
    }
}

fn tenancy_error_reply(err: &spacestorage_tenancy::TenancyError) -> CassandraReply {
    CassandraReply::Error {
        code: "authorization".into(),
        message: err.to_string(),
    }
}

fn refuse(verb: &str, err: CompatError) -> CassandraReply {
    record_must_not(ProtocolId::Cassandra.as_str(), verb);
    CassandraReply::Error {
        code: err.code().into(),
        message: err.to_string(),
    }
}

fn rows_from(result: QueryResult) -> CassandraReply {
    let mut rows = Vec::new();
    if result.columns.iter().any(|c| c == "key" || c == "value") {
        for r in result.rows {
            let k = r.first().and_then(|x| x.clone()).unwrap_or_default();
            let v = r.get(1).and_then(|x| x.clone()).unwrap_or_default();
            rows.push((k, v));
        }
    } else {
        for r in result.rows {
            let k = r.first().and_then(|x| x.clone()).unwrap_or_default();
            let v = r
                .get(1)
                .and_then(|x| x.clone())
                .or_else(|| r.first().and_then(|x| x.clone()))
                .unwrap_or_default();
            rows.push((k, v));
        }
    }
    CassandraReply::Rows(rows)
}

async fn create_keyspace_via_control(session: &mut SessionState, args: &[&str]) -> CassandraReply {
    let ks = args
        .get(1)
        .map(|s| s.trim_matches('"').to_string())
        .unwrap_or_default();
    if ks.is_empty() {
        return CassandraReply::Error {
            code: "invalid".into(),
            message: "missing keyspace name".into(),
        };
    }
    if !session.admin_granted {
        return tenancy_error_reply(&spacestorage_tenancy::TenancyError::NotClusterAdmin);
    }
    let Some(control) = session.namespace_control.as_ref() else {
        if session.tenancy.is_some() {
            return CassandraReply::Error {
                code: "server_error".into(),
                message: "controlplane not started".into(),
            };
        }
        session.namespace = ks;
        return CassandraReply::Ok;
    };
    match control.create(&ks).await {
        Ok(()) => {
            session.namespace = ks.clone();
            session.registry_accepted = true;
            CassandraReply::Ok
        }
        Err(message) => CassandraReply::Error {
            code: "server_error".into(),
            message,
        },
    }
}

/// Dispatch a normalized CQL verb (`SELECT`, `INSERT`, …) before IR → PlannerEngine.
pub async fn dispatch_async(
    session: &mut SessionState,
    verb: &str,
    args: &[&str],
) -> CassandraReply {
    let upper = verb.to_ascii_uppercase().replace('-', "_");
    if upper == "CREATE"
        && args
            .first()
            .map(|s| s.eq_ignore_ascii_case("KEYSPACE"))
            .unwrap_or(false)
    {
        return create_keyspace_via_control(session, args).await;
    }
    dispatch_inner(session, verb, args).await
}

/// Synchronous facade: completes immediately when no commit await is pending.
pub fn dispatch(session: &mut SessionState, verb: &str, args: &[&str]) -> CassandraReply {
    use std::future::Future;
    let mut future = Box::pin(dispatch_inner(session, verb, args));
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(&waker);
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(reply) => reply,
        std::task::Poll::Pending => CassandraReply::Error {
            code: "server_error".into(),
            message: "commit_requires_async".into(),
        },
    }
}

/// Execute one CQL string end to end (`021` T175).
///
/// A time-series statement (`CREATE TABLE` with a `ts` clustering column, the
/// `TS`-shaped DML, `CONSISTENCY`, `SELECT TYPOP(…)`, or an inexpressible
/// construct) is parsed and lowered here; every other statement keeps the
/// historical classify → `dispatch` path unchanged. The `TS` verb deliberately
/// does **not** travel through `classify_outcome`: the dialect advice matrix in
/// `compat` is unchanged by the time-series subset.
pub async fn dispatch_cql(session: &mut SessionState, cql: &str) -> CassandraReply {
    match crate::cql::classify_cql(cql) {
        None => CassandraReply::Error {
            code: "invalid".into(),
            message: format!("unsupported CQL: {cql}"),
        },
        Some((verb, _)) if verb.eq_ignore_ascii_case("TS") => {
            dispatch_timeseries(session, cql).await
        }
        Some((verb, args)) => {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            dispatch_async(session, &verb, &arg_refs).await
        }
    }
}

/// Parse and execute one time-series CQL statement (`FR-071`/`FR-074`).
async fn dispatch_timeseries(session: &mut SessionState, cql: &str) -> CassandraReply {
    let statement = match crate::cql::parse_timeseries(cql) {
        Ok(Some(statement)) => statement,
        Ok(None) => {
            return CassandraReply::Error {
                code: "invalid".into(),
                message: format!("not a time-series CQL statement: {cql}"),
            };
        }
        Err(refusal) => return crate::timeseries::refusal_reply(refusal),
    };

    if !matches!(statement, crate::cql::TimeseriesStatement::Consistency(_)) {
        if let Some(reply) = session.refuse_data_without_registry_accept() {
            return reply;
        }
    }

    if let crate::cql::TimeseriesStatement::Consistency(level) = statement {
        return match crate::timeseries::consistency_declaration(level) {
            Ok(declaration) => {
                session.consistency = Some(declaration);
                CassandraReply::Ok
            }
            Err(reply) => reply,
        };
    }

    if let crate::cql::TimeseriesStatement::CreateTable {
        table,
        columns,
        ttl_seconds,
    } = &statement
    {
        return create_timeseries_container(session, table, columns, *ttl_seconds);
    }

    let Some(timeseries) = session.timeseries.clone() else {
        return CassandraReply::Error {
            code: "server_error".into(),
            message: "timeseries engine not wired: 021 T180 shared handle missing".into(),
        };
    };
    crate::timeseries::execute_statement(
        &timeseries,
        &session.namespace.clone(),
        &statement,
        session.admin_granted,
    )
    .await
}

/// `CREATE TABLE` for a time-series table creates (or addresses) the one
/// `timeseries` container the other three surfaces share (`FR-116`).
fn create_timeseries_container(
    session: &SessionState,
    table: &str,
    columns: &[(String, String)],
    ttl_seconds: Option<i64>,
) -> CassandraReply {
    let _ = ttl_seconds; // the per-row TTL is written by `USING TTL`; a table default is a container option
    let schema = spacestorage_types::ContainerSchema {
        fields: columns
            .iter()
            .map(|(name, ty)| spacestorage_types::Field {
                name: name.clone(),
                domain: cql_domain(ty),
                nullable: true,
            })
            .collect(),
    };
    let mut catalog = session.catalog.write().expect("catalog");
    match catalog.create(
        &session.namespace,
        table,
        spacestorage_types::L3Model::TimeSeries,
        false,
        Some(schema),
        spacestorage_types::StorageModeChoice::Persistent,
    ) {
        Ok(_) | Err(spacestorage_types::TypeError::AlreadyExists) => CassandraReply::Ok,
        Err(error) => CassandraReply::Error {
            code: "server_error".into(),
            message: error.to_string(),
        },
    }
}

/// The schema domain a declared CQL type maps onto.
fn cql_domain(ty: &str) -> spacestorage_types::ValueDomain {
    use spacestorage_types::ValueDomain;
    match ty.trim().to_ascii_lowercase().as_str() {
        "timestamp" => ValueDomain::Timestamp,
        "double" | "float" | "decimal" => ValueDomain::Float64,
        "bigint" | "counter" => ValueDomain::Int64,
        "int" | "smallint" | "tinyint" => ValueDomain::Int32,
        "boolean" => ValueDomain::Bool,
        "blob" => ValueDomain::Bytes,
        _ => ValueDomain::Utf8,
    }
}

fn cassandra_data_verb_requires_registry(upper: &str) -> bool {
    matches!(
        upper,
        "CREATE"
            | "DROP"
            | "ALTER"
            | "PREPARE"
            | "EXECUTE"
            | "QUERY"
            | "INSERT"
            | "SELECT"
            | "UPDATE"
            | "DELETE"
    )
}

async fn dispatch_inner(session: &mut SessionState, verb: &str, args: &[&str]) -> CassandraReply {
    let upper = verb.to_ascii_uppercase().replace('-', "_");
    match classify_outcome(session.profile, ProtocolId::Cassandra, &upper) {
        ClassifyOutcome::Must => {}
        ClassifyOutcome::MustNot(err) => return refuse(&upper, err),
    }

    if cassandra_data_verb_requires_registry(&upper) {
        if let Some(reply) = session.refuse_data_without_registry_accept() {
            return reply;
        }
    }

    match upper.as_str() {
        "STARTUP" | "OPTIONS" | "REGISTER" | "BATCH" => CassandraReply::Ok,
        "USE" => {
            let ks = args
                .first()
                .map(|s| s.trim_matches('"').to_string())
                .unwrap_or_default();
            if !ks.is_empty() {
                if let Some(t) = &session.tenancy {
                    let login = session.principal.as_deref().unwrap_or("");
                    if let Err(err) = spacestorage_tenancy::session::refuse_keyspace_open_with_admin(
                        session.admin_granted,
                        login,
                        &session.bound_namespace,
                        &ks,
                    ) {
                        return tenancy_error_reply(&err);
                    }
                    if let Err(err) =
                        spacestorage_tenancy::session::ensure_namespace_registered(t, &ks)
                    {
                        return tenancy_error_reply(&err);
                    }
                    session.registry_accepted = true;
                }
                session.namespace = ks;
            }
            CassandraReply::Ok
        }
        "CREATE" => {
            let kind = args
                .first()
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_default();
            if kind == "KEYSPACE" {
                return CassandraReply::Error {
                    code: "server_error".into(),
                    message: "CREATE KEYSPACE requires async dispatch".into(),
                };
            }
            let table = if kind == "TABLE" {
                args.get(1).copied().unwrap_or("t")
            } else {
                args.first().copied().unwrap_or("t")
            };
            match session.ensure_table(table.trim_matches('"')).await {
                Ok(()) => CassandraReply::Ok,
                Err(e) => e,
            }
        }
        "DROP" => {
            let table = args
                .iter()
                .find(|a| a.to_ascii_uppercase() != "TABLE")
                .copied()
                .unwrap_or("t");
            match session
                .exec(LogicalRequest::TypeOp {
                    container: table.trim_matches('"').into(),
                    op: "drop".into(),
                })
                .await
            {
                Ok(_) => CassandraReply::Ok,
                Err(e) => e,
            }
        }
        "ALTER" => CassandraReply::Ok,
        "PREPARE" => {
            let cql = args.first().copied().unwrap_or("SELECT 1");
            if let Err(e) = session
                .limit_services
                .limits()
                .check_query_text(cql.len() as u64)
            {
                return CassandraReply::Error {
                    code: "limit_exceeded".into(),
                    message: e.to_string(),
                };
            }
            let id = format!("{:x}", {
                use std::collections::hash_map::DefaultHasher;
                use std::hash::{Hash, Hasher};
                let mut h = DefaultHasher::new();
                cql.hash(&mut h);
                h.finish()
            });
            session.prepared.insert(id.clone(), cql.to_string());
            CassandraReply::Prepared(id)
        }
        "EXECUTE" => {
            let id = args.first().copied().unwrap_or("");
            let cql = match session.prepared.get(id) {
                Some(s) => s.clone(),
                None => {
                    return CassandraReply::Error {
                        code: "unprepared".into(),
                        message: format!("unknown prepared id {id}"),
                    };
                }
            };
            // Re-dispatch prepared CQL through classify_cql path args.
            if let Some((verb, pargs)) = crate::cql::classify_cql(&cql) {
                let refs: Vec<&str> = pargs.iter().map(String::as_str).collect();
                // Prepared re-dispatch: stay on the sync poll facade so this
                // async fn stays non-recursive (Rust `async fn` sizing).
                return dispatch(session, &verb, &refs);
            }
            CassandraReply::Error {
                code: "invalid".into(),
                message: format!("cannot execute prepared: {cql}"),
            }
        }
        "QUERY" => {
            let table = args.first().copied().unwrap_or("t");
            let key = args.get(1).copied().unwrap_or("k");
            if let Err(e) = session.ensure_table(table).await {
                return e;
            }
            match session
                .exec(LogicalRequest::Point {
                    container: table.into(),
                    key: key.into(),
                })
                .await
            {
                Ok(r) => rows_from(r),
                Err(e) => e,
            }
        }
        "INSERT" => {
            let table = args.first().copied().unwrap_or("t");
            let key = args.get(1).copied().unwrap_or("k");
            let val = args.get(2).copied().unwrap_or("");
            let limits = session.limit_services.limits();
            if let Err(e) = limits.check_key(key.len() as u64) {
                return CassandraReply::Error {
                    code: "limit_exceeded".into(),
                    message: e.to_string(),
                };
            }
            if let Err(e) = limits.check_value(val.len() as u64) {
                return CassandraReply::Error {
                    code: "limit_exceeded".into(),
                    message: e.to_string(),
                };
            }
            if let Err(e) = session.ensure_table(table).await {
                return e;
            }
            match session
                .exec(LogicalRequest::Object {
                    container: table.into(),
                    key: key.into(),
                    bytes: val.as_bytes().to_vec(),
                })
                .await
            {
                Ok(_) => CassandraReply::Ok,
                Err(e) => e,
            }
        }
        "SELECT" => {
            let table = args.first().copied().unwrap_or("t");
            let key = args.get(1).copied();
            if let Err(e) = session.ensure_table(table).await {
                return e;
            }
            let req = if let Some(k) = key {
                LogicalRequest::Point {
                    container: table.into(),
                    key: k.into(),
                }
            } else {
                LogicalRequest::Scan {
                    container: table.into(),
                    filter: None,
                }
            };
            match session.exec(req).await {
                Ok(r) => rows_from(r),
                Err(e) => e,
            }
        }
        "UPDATE" => {
            let table = args.first().copied().unwrap_or("t");
            let key = args.get(1).copied().unwrap_or("k");
            let val = args.get(2).copied().unwrap_or("");
            if let Err(e) = session.ensure_table(table).await {
                return e;
            }
            match session
                .exec(LogicalRequest::Object {
                    container: table.into(),
                    key: key.into(),
                    bytes: val.as_bytes().to_vec(),
                })
                .await
            {
                Ok(_) => CassandraReply::Ok,
                Err(e) => e,
            }
        }
        "DELETE" => {
            let table = args.first().copied().unwrap_or("t");
            let key = args.get(1).copied().unwrap_or("k");
            if let Err(e) = session.ensure_table(table).await {
                return e;
            }
            match session
                .exec(LogicalRequest::Mutate {
                    container: table.into(),
                    op: "delete".into(),
                    sql: key.into(),
                })
                .await
            {
                Ok(_) => CassandraReply::Ok,
                Err(e) => e,
            }
        }
        other => refuse(
            other,
            CompatError::CompatMustNot {
                protocol: ProtocolId::Cassandra.as_str().into(),
                verb: other.into(),
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn must_crud_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "t"]),
            CassandraReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "INSERT", &["t", "1", "a"]),
            CassandraReply::Ok
        ));
        match dispatch(&mut s, "SELECT", &["t", "1"]) {
            CassandraReply::Rows(r) => assert_eq!(r[0].1, "a"),
            other => panic!("{other:?}"),
        }
        let eng = PlannerEngine::new(Arc::clone(&s.catalog));
        // Force a planner record with same catalog.
        let _ = eng.execute_blocking(
            "demo",
            "t",
            "cassandra",
            LogicalRequest::Point {
                container: "t".into(),
                key: "1".into(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        );
        assert_eq!(eng.records_snapshot().last().unwrap().engine, "planner");
    }

    #[test]
    fn update_delete_alter_must_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "t"]),
            CassandraReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "UPDATE", &["t", "1", "b"]),
            CassandraReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "DELETE", &["t", "1"]),
            CassandraReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "ALTER", &["t"]),
            CassandraReply::Ok
        ));
    }

    #[test]
    fn cdc_must_not() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        match dispatch(&mut s, "CDC", &[]) {
            CassandraReply::Error { code, .. } => assert_eq!(code, "compat_must_not"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn lwt_must_not() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        match dispatch(&mut s, "LWT", &[]) {
            CassandraReply::Error { code, .. } => assert_eq!(code, "compat_must_not"),
            other => panic!("expected refuse, got {other:?}"),
        }
    }

    #[test]
    fn use_and_create_keyspace_tenancy_gates() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::{NamespaceControl, Tenancy};
        use std::sync::Arc;

        struct RegistryCreate(Arc<Tenancy>);

        #[async_trait::async_trait]
        impl NamespaceControl for RegistryCreate {
            async fn exists(&self, _name: &str) -> Result<bool, String> {
                Ok(true)
            }

            async fn create(&self, name: &str) -> Result<(), String> {
                self.0
                    .registry
                    .lock()
                    .create(Verb::CLUSTER_ADMIN.bits(), name)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }

            async fn drop_namespace(&self, _name: &str) -> Result<(), String> {
                Ok(())
            }

            async fn rename(&self, _name: &str, _new_name: &str) -> Result<(), String> {
                Ok(())
            }
        }

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "demo")
            .unwrap();
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "other")
            .unwrap();
        let control: Arc<dyn NamespaceControl> = Arc::new(RegistryCreate(Arc::clone(&tenancy)));

        let mut s = SessionState {
            catalog: Arc::clone(&cat),
            namespace: "demo".into(),
            bound_namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            prepared: Default::default(),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(Arc::clone(&tenancy)),
            namespace_control: Some(Arc::clone(&control)),
            connection_quota: None,
            principal: Some("demo".into()),
            principal_id: None,
            credential_generation: None,
            registry_accepted: true,
            timeseries: None,
            admin_granted: false,
            consistency: None,
            commit: None,
        };
        match dispatch(&mut s, "USE", &["other"]) {
            CassandraReply::Error { message, .. } => {
                assert!(message.contains("AccessDenied"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        // A tenant whose login is literally `admin` is not privileged: only
        // the authenticated `cluster_admin` grant opens another keyspace.
        s.principal = Some("admin".into());
        match dispatch(&mut s, "USE", &["other"]) {
            CassandraReply::Error { message, .. } => {
                assert!(message.contains("AccessDenied"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        match rt.block_on(dispatch_async(&mut s, "CREATE", &["KEYSPACE", "brandnew"])) {
            CassandraReply::Error { message, .. } => {
                assert!(message.contains("NotClusterAdmin"), "{message}");
            }
            other => panic!("{other:?}"),
        }

        s.principal = Some("admin".into());
        s.admin_granted = true;
        assert!(matches!(
            dispatch(&mut s, "USE", &["other"]),
            CassandraReply::Ok
        ));
        assert_eq!(s.namespace, "other");

        s.admin_granted = false;
        s.principal = Some("demo".into());
        s.namespace = "demo".into();
        match rt.block_on(dispatch_async(&mut s, "CREATE", &["KEYSPACE", "brandnew"])) {
            CassandraReply::Error { message, .. } => {
                assert!(message.contains("NotClusterAdmin"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        s.admin_granted = true;
        s.principal = Some("admin".into());
        assert!(matches!(
            rt.block_on(dispatch_async(&mut s, "CREATE", &["KEYSPACE", "brandnew"])),
            CassandraReply::Ok
        ));
        assert!(tenancy.registry.lock().get_by_name("brandnew").is_some());
    }

    #[test]
    fn data_cql_refuses_unregistered_namespace_without_recheck() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;
        use std::sync::Arc;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "other")
            .unwrap();

        let mut s = SessionState {
            catalog: cat,
            namespace: "ghost".into(),
            bound_namespace: "ghost".into(),
            profile: DialectProfile::HandlersComplete,
            prepared: Default::default(),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(tenancy),
            namespace_control: None,
            connection_quota: None,
            principal: Some("admin".into()),
            principal_id: None,
            credential_generation: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            consistency: None,
            commit: None,
        };
        match dispatch(&mut s, "SELECT", &["t"]) {
            CassandraReply::Error { message, .. } => {
                assert!(message.contains("NamespaceNotFound"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!s.registry_accepted);
    }

    #[test]
    fn presented_keyspace_accepts_once_when_registered() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;
        use std::sync::Arc;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();

        let mut s = SessionState {
            catalog: cat,
            namespace: "demo".into(),
            bound_namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            prepared: Default::default(),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(tenancy),
            namespace_control: None,
            connection_quota: None,
            principal: Some("demo".into()),
            principal_id: None,
            credential_generation: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            consistency: None,
            commit: None,
        };
        s.try_registry_accept_presented_keyspace("missing");
        assert!(!s.registry_accepted);
        s.try_registry_accept_presented_keyspace("acme");
        assert!(s.registry_accepted);
        assert_eq!(s.namespace, "acme");
    }

    #[test]
    fn use_accepts_registry_once_for_later_select() {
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
            catalog: Arc::clone(&cat),
            namespace: "ghost".into(),
            bound_namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            prepared: Default::default(),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: Some(Arc::clone(&tenancy)),
            namespace_control: None,
            connection_quota: None,
            principal: Some("admin".into()),
            principal_id: None,
            credential_generation: None,
            registry_accepted: false,
            timeseries: None,
            admin_granted: false,
            consistency: None,
            commit: None,
        };
        assert!(matches!(
            dispatch(&mut s, "USE", &["demo"]),
            CassandraReply::Ok
        ));
        assert!(s.registry_accepted);
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "t"]),
            CassandraReply::Ok
        ));
    }

    #[test]
    fn prepare_execute_must() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "t"]),
            CassandraReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "INSERT", &["t", "1", "a"]),
            CassandraReply::Ok
        ));
        let prep = dispatch(&mut s, "PREPARE", &["SELECT v FROM t WHERE id='1'"]);
        let id = match prep {
            CassandraReply::Prepared(id) => id,
            other => panic!("prepare: {other:?}"),
        };
        match dispatch(&mut s, "EXECUTE", &[&id]) {
            CassandraReply::Rows(r) => assert_eq!(r[0].1, "a"),
            other => panic!("execute: {other:?}"),
        }
    }

    // ---- 021 Phase 10: the CQL time-series subset on the session ----

    /// A capability that records which op reached it, so a test can prove a
    /// refusal happened *before* the engine was touched.
    struct FakeOps {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeOps {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, op: &str) {
            self.calls.lock().unwrap().push(op.to_string());
        }
    }

    impl spacestorage_query::TimeseriesCapability for FakeOps {
        fn supports(&self, _type_name: &str, _op: &str) -> bool {
            true
        }

        fn dispatch(
            &self,
            _namespace: &str,
            container: &str,
            _type_name: &str,
            op: &str,
            _args: &str,
        ) -> Result<QueryResult, spacestorage_query::ExecError> {
            self.record(op);
            Ok(QueryResult {
                tag: format!("read:{op}:{container}"),
                ..Default::default()
            })
        }
    }

    #[async_trait::async_trait]
    impl spacestorage_query::TimeseriesOps for FakeOps {
        async fn delete_series(
            &self,
            _namespace: &str,
            container: &str,
            _args: &str,
        ) -> Result<QueryResult, spacestorage_query::ExecError> {
            self.record("delete_series");
            Ok(QueryResult {
                tag: format!("delete_series:{container}"),
                ..Default::default()
            })
        }
    }

    fn timeseries_session(ops: Option<Arc<FakeOps>>, admin: bool) -> SessionState {
        let mut catalog = ContainerCatalog::complete_product();
        catalog
            .create(
                "demo",
                "metrics",
                spacestorage_types::L3Model::TimeSeries,
                false,
                Some(spacestorage_types::ContainerSchema {
                    fields: vec![
                        spacestorage_types::Field {
                            name: "ts".into(),
                            domain: spacestorage_types::ValueDomain::Timestamp,
                            nullable: false,
                        },
                        spacestorage_types::Field {
                            name: "value".into(),
                            domain: spacestorage_types::ValueDomain::Float64,
                            nullable: false,
                        },
                    ],
                }),
                spacestorage_types::StorageModeChoice::Persistent,
            )
            .expect("timeseries container");
        let mut session = SessionState::demo(Arc::new(RwLock::new(catalog)));
        session.timeseries = ops.map(|ops| ops as SharedTimeseriesOps);
        session.admin_granted = admin;
        session
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn t166_consistency_declaration_maps_and_serial_is_refused() {
        let mut s = timeseries_session(None, false);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            rt.block_on(dispatch_cql(&mut s, "CONSISTENCY LOCAL_QUORUM")),
            CassandraReply::Ok
        ));
        let declared = s.consistency.expect("declared level");
        assert_eq!(declared.level, "QUORUM");
        assert_eq!(declared.required_acks, 1); // one live replica

        match rt.block_on(dispatch_cql(&mut s, "CONSISTENCY SERIAL")) {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "dialect_unsupported");
                assert!(message.contains("dialect=cassandra"), "{message}");
                assert!(message.contains("SERIAL"), "{message}");
            }
            other => panic!("SERIAL must be refused, got {other:?}"),
        }
        // A refused declaration does not overwrite the accepted one.
        assert_eq!(s.consistency.map(|c| c.level), Some("QUORUM"));
    }

    #[test]
    fn t168_delete_needs_the_admin_right_before_touching_the_engine() {
        let ops = Arc::new(FakeOps::new());
        let mut s = timeseries_session(Some(Arc::clone(&ops)), false);
        let delete = r#"DELETE FROM metrics WHERE series = '{"__name__":"cpu"}' AND ts <= 5"#;
        match block_on(dispatch_cql(&mut s, delete)) {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "admin_right_missing");
                assert!(message.contains("operation=delete_series"), "{message}");
                assert!(message.contains("right=container_admin"), "{message}");
            }
            other => panic!("no admin right must refuse, got {other:?}"),
        }
        assert!(ops.calls().is_empty(), "engine touched without the right");

        s.admin_granted = true;
        assert!(matches!(
            block_on(dispatch_cql(&mut s, delete)),
            CassandraReply::Payload(_)
        ));
        assert_eq!(ops.calls(), vec!["delete_series".to_string()]);
    }

    #[test]
    fn t171_typop_statement_reaches_the_engine_and_unknown_ops_are_refused() {
        let ops = Arc::new(FakeOps::new());
        let mut s = timeseries_session(Some(Arc::clone(&ops)), true);
        let read = r#"SELECT TYPOP('metrics', 'range', '{"matchers":[]}')"#;
        assert!(matches!(
            block_on(dispatch_cql(&mut s, read)),
            CassandraReply::Payload(_)
        ));
        assert_eq!(ops.calls(), vec!["range".to_string()]);

        let unknown = r#"SELECT TYPOP('metrics', 'teleport', '{}')"#;
        match block_on(dispatch_cql(&mut s, unknown)) {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "dialect_unsupported");
                assert!(message.contains("dialect=cassandra"), "{message}");
                assert!(message.contains("teleport"), "{message}");
            }
            other => panic!("unknown op must refuse, got {other:?}"),
        }
        assert_eq!(ops.calls(), vec!["range".to_string()], "engine touched");
    }

    #[test]
    fn t167_inexpressible_constructs_are_named_dialect_refusals() {
        let ops = Arc::new(FakeOps::new());
        let mut s = timeseries_session(Some(Arc::clone(&ops)), true);
        for (cql, element) in [
            (
                "CREATE MATERIALIZED VIEW mv AS SELECT * FROM metrics",
                "materialized view",
            ),
            ("CREATE INDEX ON metrics (host)", "secondary index"),
            ("CREATE TRIGGER trg ON metrics", "trigger"),
            (
                "BEGIN BATCH INSERT INTO a (series, ts, value) VALUES ('{}', 1, 1.0); \
              INSERT INTO b (series, ts, value) VALUES ('{}', 1, 1.0); APPLY BATCH",
                "cross-container BATCH",
            ),
        ] {
            match block_on(dispatch_cql(&mut s, cql)) {
                CassandraReply::Error { code, message } => {
                    assert_eq!(code, "dialect_unsupported", "{cql}");
                    assert!(message.contains("dialect=cassandra"), "{cql}: {message}");
                    assert!(
                        message.contains(element),
                        "{cql}: expected {element} in {message}"
                    );
                }
                other => panic!("{cql} must refuse, got {other:?}"),
            }
        }
        assert!(ops.calls().is_empty());
    }

    #[test]
    fn single_container_batch_keeps_the_must_path() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let batch = "BEGIN BATCH INSERT INTO t (id, v) VALUES ('1', 'a'); APPLY BATCH";
        assert!(matches!(
            block_on(dispatch_cql(&mut s, batch)),
            CassandraReply::Ok
        ));
    }

    #[test]
    fn timeseries_statement_without_a_wired_engine_names_the_missing_handle() {
        let mut s = timeseries_session(None, true);
        let insert =
            r#"INSERT INTO metrics (series, ts, value) VALUES ('{"__name__":"cpu"}', 1, 2.0)"#;
        match block_on(dispatch_cql(&mut s, insert)) {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "server_error");
                assert!(message.contains("not wired"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }
}
