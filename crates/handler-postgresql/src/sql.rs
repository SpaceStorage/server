//! PostgreSQL SQL — classify via `015`, execute via shared `PlannerEngine` (005).

use spacestorage_commit::{CommitService, QuorumLevel};
use spacestorage_compat::{ClassifyOutcome, DialectProfile, Limits, classify_pg_verb};
use spacestorage_query::{
    CancelToken, CursorPortal, LogicalRequest, PlannerEngine, QueryEngine, QueryOptions,
    QueryResult, Sourced, lower_sql,
};
use spacestorage_types::{ContainerCatalog, IdempotencyToken};
use std::sync::{Arc, RwLock};

use crate::wire::FEATURE_NOT_SUPPORTED;

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub tag: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Debug, Clone)]
pub struct ExecError {
    pub sqlstate: String,
    pub message: String,
}

pub type SharedCatalog = Arc<RwLock<ContainerCatalog>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NamespaceCommand {
    Create(String),
    Drop(String),
    Rename { name: String, new_name: String },
}

pub(crate) fn parse_namespace_command(sql: &str) -> Option<NamespaceCommand> {
    let parts: Vec<&str> = sql
        .trim()
        .trim_end_matches(';')
        .split_whitespace()
        .collect();
    match parts.as_slice() {
        [create, database, name]
            if create.eq_ignore_ascii_case("create")
                && database.eq_ignore_ascii_case("database") =>
        {
            Some(NamespaceCommand::Create((*name).trim_matches('"').into()))
        }
        [drop, database, name, ..]
            if drop.eq_ignore_ascii_case("drop") && database.eq_ignore_ascii_case("database") =>
        {
            Some(NamespaceCommand::Drop((*name).trim_matches('"').into()))
        }
        [alter, database, name, rename, to, new_name]
            if alter.eq_ignore_ascii_case("alter")
                && database.eq_ignore_ascii_case("database")
                && rename.eq_ignore_ascii_case("rename")
                && to.eq_ignore_ascii_case("to") =>
        {
            Some(NamespaceCommand::Rename {
                name: (*name).trim_matches('"').into(),
                new_name: (*new_name).trim_matches('"').into(),
            })
        }
        _ => None,
    }
}

fn first_verb(sql: &str) -> String {
    sql.trim_start()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(';')
        .to_ascii_uppercase()
}

fn refuse(outcome: ClassifyOutcome, verb: &str) -> ExecError {
    let (sqlstate, message) = match outcome {
        ClassifyOutcome::MustNot(e) => match e {
            spacestorage_compat::CompatError::BeginNotInProfile
            | spacestorage_compat::CompatError::CopyNotInProfile
            | spacestorage_compat::CompatError::CursorNotInProfile => (
                FEATURE_NOT_SUPPORTED.into(),
                format!("feature_not_supported: {verb}"),
            ),
            other => (
                FEATURE_NOT_SUPPORTED.into(),
                format!("feature_not_supported: {} ({})", verb, other.code()),
            ),
        },
        ClassifyOutcome::Must => (
            "XX000".into(),
            format!("internal: expected MustNot for {verb}"),
        ),
    };
    ExecError { sqlstate, message }
}

fn map_query_result(r: QueryResult) -> ExecResult {
    ExecResult {
        tag: r.tag,
        columns: r.columns,
        rows: r.rows,
    }
}

fn map_exec_err(e: spacestorage_query::ExecError) -> ExecError {
    let sqlstate = match e.code() {
        "not_supported" | "snapshot_unsupported" | "isolation" => FEATURE_NOT_SUPPORTED,
        "cancelled" => "57014", // query_canceled
        "retryable_txn" => "40001",
        "limit_exceeded" | "admission_rejected" => "54000",
        _ => "XX000",
    };
    ExecError {
        sqlstate: sqlstate.into(),
        message: e.to_string(),
    }
}

/// Session-local PostgreSQL settings carried across statements (`030` T061).
#[derive(Debug, Clone, Default)]
pub struct SqlSessionSettings {
    pub read_consistency: Option<QuorumLevel>,
    /// Session write quorum for the next DML (`030`); mirrors read_consistency.
    pub write_consistency: Option<QuorumLevel>,
    pub idempotency_key: Option<IdempotencyToken>,
    /// Explicit authenticated cluster-admin grant (`031` FR-017), never
    /// derived from the login string.
    pub cluster_admin: bool,
}

fn quorum_level_canonical(level: QuorumLevel) -> String {
    spacestorage_commit::level_label(level).to_ascii_uppercase()
}

/// Parse `SET [LOCAL|SESSION] spacestorage.<name> = '<value>'`.
///
/// Returns `Ok(false)` for unrelated `SET` statements, which fall through to
/// the ordinary SQL path. Unknown read levels and malformed tokens are refused
/// by name with `0A000` and leave the previous setting untouched.
pub fn parse_set_setting(sql: &str, settings: &mut SqlSessionSettings) -> Result<bool, ExecError> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if !parts
        .first()
        .is_some_and(|verb| verb.eq_ignore_ascii_case("SET"))
    {
        return Ok(false);
    }
    let mut idx = 1;
    if parts.get(idx).is_some_and(|scope| {
        scope.eq_ignore_ascii_case("LOCAL") || scope.eq_ignore_ascii_case("SESSION")
    }) {
        idx += 1;
    }
    let Some(name) = parts.get(idx).copied() else {
        return Ok(false);
    };
    let lower = name.to_ascii_lowercase();
    let Some(setting) = lower.strip_prefix("spacestorage.") else {
        return Ok(false);
    };
    if !matches!(
        setting,
        "read_consistency" | "write_consistency" | "idempotency_key"
    ) {
        return Ok(false);
    }
    idx += 1;
    if parts
        .get(idx)
        .is_some_and(|sep| *sep == "=" || sep.eq_ignore_ascii_case("TO"))
    {
        idx += 1;
    }
    let raw_value = parts[idx.min(parts.len())..].join(" ");
    let value = raw_value.trim();
    let value = value
        .strip_prefix('\'')
        .and_then(|v| v.strip_suffix('\''))
        .unwrap_or(value)
        .replace("''", "'");
    match setting {
        "read_consistency" => {
            let Some(level) = QuorumLevel::parse(&value) else {
                return Err(ExecError {
                    sqlstate: FEATURE_NOT_SUPPORTED.into(),
                    message: format!("unknown_read_consistency:{value}"),
                });
            };
            settings.read_consistency = Some(level);
        }
        "write_consistency" => {
            let Some(level) = QuorumLevel::parse(&value) else {
                return Err(ExecError {
                    sqlstate: FEATURE_NOT_SUPPORTED.into(),
                    message: format!("unknown_write_consistency:{value}"),
                });
            };
            settings.write_consistency = Some(level);
        }
        "idempotency_key" => {
            let token = IdempotencyToken::parse_hex(&value).map_err(|_| ExecError {
                sqlstate: FEATURE_NOT_SUPPORTED.into(),
                message: format!("malformed_idempotency_key:{value}"),
            })?;
            settings.idempotency_key = Some(token);
        }
        _ => unreachable!("matched supported settings above"),
    }
    Ok(true)
}

fn build_options(settings: &SqlSessionSettings, principal: Option<&str>) -> QueryOptions {
    let mut options = QueryOptions::default();
    if let Some(level) = settings.read_consistency {
        options.quorum_read = Sourced::Session(quorum_level_canonical(level));
    }
    if let Some(level) = settings.write_consistency {
        options.quorum_write = Sourced::Session(quorum_level_canonical(level));
    }
    if let Some(token) = settings.idempotency_key {
        options.idempotency = Some(token);
    }
    if let Some(login) = principal {
        options.principal = Some(login.to_string());
    }
    options.cluster_admin = settings.cluster_admin;
    options
}

fn cursor_declare_forbidden(upper: &str) -> Option<&'static str> {
    if upper.contains("WITH HOLD") {
        return Some("WITH HOLD");
    }
    if upper.contains("INSENSITIVE") {
        return Some("INSENSITIVE");
    }
    if scrollable_cursor_declared(upper) {
        return Some("SCROLL");
    }
    None
}

/// True for `SCROLL` / holdable scroll forms, not for the MUST `NO SCROLL` prefix.
fn scrollable_cursor_declared(upper: &str) -> bool {
    let Some(pos) = upper.find("SCROLL") else {
        return false;
    };
    let before = upper[..pos].trim_end();
    !before.ends_with("NO")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchLimit {
    Count(usize),
    All,
}

/// Parse `DECLARE name [NO SCROLL] CURSOR [WITHOUT HOLD] FOR <query>`.
fn parse_declare(sql: &str) -> Result<(String, String), ExecError> {
    let upper = sql.to_ascii_uppercase();
    if let Some(kind) = cursor_declare_forbidden(&upper) {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: format!("feature_not_supported: {kind}"),
        });
    }
    let parts: Vec<&str> = sql.split_whitespace().collect();
    // DECLARE <name> …
    let name = parts.get(1).copied().unwrap_or("c").to_string();
    let for_pos = upper.find(" FOR ").ok_or_else(|| ExecError {
        sqlstate: FEATURE_NOT_SUPPORTED.into(),
        message: "DECLARE requires FOR <query>".into(),
    })?;
    let query = sql[for_pos + 5..].trim().to_string();
    Ok((name, query))
}

fn parse_fetch(sql: &str) -> Result<(String, FetchLimit), ExecError> {
    // FETCH [FORWARD] [n|ALL] FROM name | FETCH name
    let upper = sql.to_ascii_uppercase();
    if upper.contains("BACKWARD") {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: "feature_not_supported: FETCH BACKWARD".into(),
        });
    }
    if upper.contains(" PRIOR") || parts_has_token(&upper, "PRIOR") {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: "feature_not_supported: FETCH PRIOR".into(),
        });
    }
    if upper.contains("ABSOLUTE") {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: "feature_not_supported: FETCH ABSOLUTE".into(),
        });
    }
    let parts: Vec<&str> = sql.split_whitespace().collect();
    let mut limit = FetchLimit::Count(1);
    let mut name = String::from("c");
    if let Some(from_i) = parts.iter().position(|p| p.eq_ignore_ascii_case("FROM")) {
        name = parts.get(from_i + 1).copied().unwrap_or("c").to_string();
        for p in &parts[1..from_i] {
            if p.eq_ignore_ascii_case("ALL") {
                limit = FetchLimit::All;
            } else if let Ok(v) = p.parse::<usize>() {
                limit = FetchLimit::Count(v);
            }
        }
    } else if parts.len() >= 2 {
        name = parts[1].to_string();
    }
    Ok((name, limit))
}

fn parts_has_token(upper: &str, token: &str) -> bool {
    upper
        .split_whitespace()
        .any(|p| p.eq_ignore_ascii_case(token))
}

fn parse_close(sql: &str) -> String {
    sql.split_whitespace()
        .nth(1)
        .unwrap_or("c")
        .trim_end_matches(';')
        .to_string()
}

fn run_cursor(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    verb: &str,
    cancel: &CancelToken,
) -> Result<ExecResult, ExecError> {
    let upper = sql.to_ascii_uppercase();
    if let Some(kind) = cursor_declare_forbidden(&upper) {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: format!("feature_not_supported: {kind}"),
        });
    }

    let engine = PlannerEngine::with_distributed(
        Arc::clone(catalog),
        matches!(profile, DialectProfile::CompleteProduct),
    );
    let txn = engine.txns().get(session);
    let open = txn
        .as_ref()
        .map(|t| t.state == spacestorage_query::TxnState::Open)
        .unwrap_or(false);
    if !open {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: "feature_not_supported: cursor requires open transaction".into(),
        });
    }

    match verb {
        "DECLARE" => {
            let (name, query) = parse_declare(sql)?;
            cancel.check().map_err(map_exec_err)?;
            let req = lower_sql(profile, &query).map_err(map_exec_err)?;
            let result = engine
                .execute_blocking(
                    namespace,
                    session,
                    "postgresql",
                    req,
                    QueryOptions::default(),
                    cancel.clone(),
                )
                .map_err(map_exec_err)?;
            engine
                .txns()
                .with_mut(session, |t| {
                    t.portals.insert(
                        name.clone(),
                        CursorPortal {
                            name: name.clone(),
                            columns: result.columns.clone(),
                            rows: result.rows.clone(),
                            pos: 0,
                        },
                    );
                    Ok(())
                })
                .map_err(map_exec_err)?;
            Ok(ExecResult {
                tag: "DECLARE CURSOR".into(),
                columns: vec![],
                rows: vec![],
            })
        }
        "FETCH" => {
            let (name, limit) = parse_fetch(sql)?;
            let mut out_cols = Vec::new();
            let mut out_rows = Vec::new();
            engine
                .txns()
                .with_mut(session, |t| {
                    let portal = t.portals.get_mut(&name).ok_or_else(|| {
                        spacestorage_query::ExecError::Msg(format!("unknown_portal:{name}"))
                    })?;
                    out_cols = portal.columns.clone();
                    match limit {
                        FetchLimit::All => {
                            while portal.pos < portal.rows.len() {
                                out_rows.push(portal.rows[portal.pos].clone());
                                portal.pos += 1;
                            }
                        }
                        FetchLimit::Count(n) => {
                            for _ in 0..n {
                                if portal.pos >= portal.rows.len() {
                                    break;
                                }
                                out_rows.push(portal.rows[portal.pos].clone());
                                portal.pos += 1;
                            }
                        }
                    }
                    Ok(())
                })
                .map_err(map_exec_err)?;
            Ok(ExecResult {
                tag: format!("FETCH {}", out_rows.len()),
                columns: out_cols,
                rows: out_rows,
            })
        }
        "CLOSE" => {
            let name = parse_close(sql);
            engine
                .txns()
                .with_mut(session, |t| {
                    t.portals.remove(&name);
                    Ok(())
                })
                .map_err(map_exec_err)?;
            Ok(ExecResult {
                tag: "CLOSE CURSOR".into(),
                columns: vec![],
                rows: vec![],
            })
        }
        _ => Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: format!("feature_not_supported: {verb}"),
        }),
    }
}

/// Execute one SQL statement through the shared `PlannerEngine` (005).
pub fn execute_sql(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<ExecResult, ExecError> {
    execute_sql_session(profile, catalog, namespace, "default", sql)
}

pub fn execute_sql_session(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
) -> Result<ExecResult, ExecError> {
    execute_sql_cancel(
        profile,
        catalog,
        namespace,
        session,
        sql,
        CancelToken::new(),
        &Limits::default(),
    )
}

/// Sync session helper used by the node handler and any commit-aware sync test
/// surface (`030` T061). A persistent write with a commit service is refused by
/// the sync wrapper; production serve awaits the async sibling.
pub(crate) fn execute_sql_session_with_commit(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    commit: Option<&Arc<dyn CommitService>>,
) -> Result<ExecResult, ExecError> {
    let mut settings = SqlSessionSettings::default();
    execute_sql_cancel_tenancy_sync(
        profile,
        catalog,
        namespace,
        session,
        sql,
        CancelToken::new(),
        &Limits::default(),
        None,
        None,
        commit,
        &mut settings,
    )
}

pub fn execute_sql_cancel(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
) -> Result<ExecResult, ExecError> {
    execute_sql_cancel_tenancy(
        profile, catalog, namespace, session, sql, cancel, limits, None, None,
    )
}

enum SqlStep {
    Immediate(ExecResult),
    Execute {
        verb: String,
        request: LogicalRequest,
        options: QueryOptions,
    },
}

#[allow(clippy::too_many_arguments)]
fn prepare_sql_step(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: &CancelToken,
    limits: &Limits,
    principal: Option<&str>,
    settings: &mut SqlSessionSettings,
) -> Result<SqlStep, ExecError> {
    let sql = sql.trim().trim_end_matches(';');
    if sql.is_empty() {
        return Ok(SqlStep::Immediate(ExecResult {
            tag: "EMPTY".into(),
            columns: vec![],
            rows: vec![],
        }));
    }

    cancel.check().map_err(map_exec_err)?;

    let verb = first_verb(sql);
    if matches!(verb.as_str(), "LISTEN" | "NOTIFY") {
        return Err(ExecError {
            sqlstate: FEATURE_NOT_SUPPORTED.into(),
            message: format!("feature_not_supported: {verb}"),
        });
    }

    let outcome = classify_pg_verb(profile, &verb);
    if !outcome.is_must() {
        return Err(refuse(outcome, &verb));
    }

    if matches!(verb.as_str(), "DECLARE" | "FETCH" | "CLOSE") {
        return run_cursor(profile, catalog, namespace, session, sql, &verb, cancel)
            .map(SqlStep::Immediate);
    }

    // Query text size gate (FR-011) — effective configured Limits, named limit_exceeded.
    if let Err(e) = limits.check_query_text(sql.len() as u64) {
        return Err(ExecError {
            sqlstate: "54000".into(),
            message: e.to_string(),
        });
    }

    if parse_set_setting(sql, settings)? {
        return Ok(SqlStep::Immediate(ExecResult {
            tag: "SET".into(),
            columns: vec![],
            rows: vec![],
        }));
    }

    let req = lower_sql(profile, sql).map_err(|e| ExecError {
        sqlstate: FEATURE_NOT_SUPPORTED.into(),
        message: e.to_string(),
    })?;
    let options = build_options(settings, principal);
    Ok(SqlStep::Execute {
        verb,
        request: req,
        options,
    })
}

fn gate_result(r: QueryResult, limits: &Limits) -> Result<ExecResult, ExecError> {
    let bytes: u64 = r
        .rows
        .iter()
        .flat_map(|row| row.iter())
        .map(|c| c.as_ref().map(|s| s.len() as u64).unwrap_or(0))
        .sum();
    if let Err(e) = limits.check_result(bytes) {
        return Err(ExecError {
            sqlstate: "54000".into(),
            message: e.to_string(),
        });
    }
    Ok(map_query_result(r))
}

fn consume_idempotency_token(verb: &str, settings: &mut SqlSessionSettings) {
    if matches!(verb, "INSERT" | "UPDATE" | "DELETE") {
        settings.idempotency_key = None;
    }
}

/// Synchronous sibling kept for unit tests (`030` T061). With a commit service
/// present, a persistent write is refused by `PlannerEngine::execute_blocking`
/// as `commit_requires_async` before any durable hook runs.
#[allow(clippy::too_many_arguments)]
pub fn execute_sql_cancel_tenancy_sync(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    principal: Option<&str>,
    commit: Option<&Arc<dyn CommitService>>,
    settings: &mut SqlSessionSettings,
) -> Result<ExecResult, ExecError> {
    let (verb, request, options) = match prepare_sql_step(
        profile, catalog, namespace, session, sql, &cancel, limits, principal, settings,
    )? {
        SqlStep::Immediate(result) => return Ok(result),
        SqlStep::Execute {
            verb,
            request,
            options,
        } => (verb, request, options),
    };
    let distributed = matches!(profile, DialectProfile::CompleteProduct);
    let mut engine = PlannerEngine::with_distributed(Arc::clone(catalog), distributed);
    if let Some(t) = tenancy {
        engine = engine.with_tenancy(Arc::clone(t));
    }
    if let Some(commit) = commit {
        engine = engine.with_commit(Arc::clone(commit));
    }
    match engine.execute_blocking(namespace, session, "postgresql", request, options, cancel) {
        Ok(r) => {
            let result = gate_result(r, limits)?;
            consume_idempotency_token(&verb, settings);
            Ok(result)
        }
        Err(e) => Err(map_exec_err(e)),
    }
}

/// Async production sibling carrying the commit service (`030` T061/T062).
#[allow(clippy::too_many_arguments)]
pub async fn execute_sql_cancel_tenancy_async(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    principal: Option<&str>,
    commit: Option<&Arc<dyn CommitService>>,
    settings: &mut SqlSessionSettings,
) -> Result<ExecResult, ExecError> {
    let (verb, request, options) = match prepare_sql_step(
        profile, catalog, namespace, session, sql, &cancel, limits, principal, settings,
    )? {
        SqlStep::Immediate(result) => return Ok(result),
        SqlStep::Execute {
            verb,
            request,
            options,
        } => (verb, request, options),
    };
    let distributed = matches!(profile, DialectProfile::CompleteProduct);
    let mut engine = PlannerEngine::with_distributed(Arc::clone(catalog), distributed);
    if let Some(t) = tenancy {
        engine = engine.with_tenancy(Arc::clone(t));
    }
    if let Some(commit) = commit {
        engine = engine.with_commit(Arc::clone(commit));
    }
    match engine
        .execute(namespace, session, "postgresql", request, options, cancel)
        .await
    {
        Ok(r) => {
            let result = gate_result(r, limits)?;
            consume_idempotency_token(&verb, settings);
            Ok(result)
        }
        Err(e) => Err(map_exec_err(e)),
    }
}

pub fn execute_sql_cancel_tenancy(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
    tenancy: Option<&std::sync::Arc<spacestorage_tenancy::Tenancy>>,
    principal: Option<&str>,
) -> Result<ExecResult, ExecError> {
    let mut settings = SqlSessionSettings::default();
    execute_sql_cancel_tenancy_sync(
        profile,
        catalog,
        namespace,
        session,
        sql,
        cancel,
        limits,
        tenancy,
        principal,
        None,
        &mut settings,
    )
}

/// Execute one SQL statement through the native pgvector surface when a vector
/// capability is wired and the statement is a pgvector DDL/DML/SELECT; otherwise
/// fall through to the ordinary SQL path (020 T104; FR-131/FR-134).
#[allow(clippy::too_many_arguments)]
pub fn execute_sql_vector(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    principal: Option<&str>,
    vector: Option<&spacestorage_query::capability::SharedVectorCapability>,
) -> Result<ExecResult, ExecError> {
    let mut settings = SqlSessionSettings::default();
    execute_sql_vector_sync(
        profile,
        catalog,
        namespace,
        session,
        sql,
        cancel,
        limits,
        tenancy,
        principal,
        vector,
        None,
        &mut settings,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_sql_vector_sync(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    principal: Option<&str>,
    vector: Option<&spacestorage_query::capability::SharedVectorCapability>,
    commit: Option<&Arc<dyn CommitService>>,
    settings: &mut SqlSessionSettings,
) -> Result<ExecResult, ExecError> {
    if let Some(result) = try_vector_statement(catalog, namespace, sql, limits, vector) {
        return result;
    }
    execute_sql_cancel_tenancy_sync(
        profile, catalog, namespace, session, sql, cancel, limits, tenancy, principal, commit,
        settings,
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_sql_vector_async(
    profile: DialectProfile,
    catalog: &SharedCatalog,
    namespace: &str,
    session: &str,
    sql: &str,
    cancel: CancelToken,
    limits: &Limits,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    principal: Option<&str>,
    vector: Option<&spacestorage_query::capability::SharedVectorCapability>,
    commit: Option<&Arc<dyn CommitService>>,
    settings: &mut SqlSessionSettings,
) -> Result<ExecResult, ExecError> {
    if let Some(result) = try_vector_statement(catalog, namespace, sql, limits, vector) {
        return result;
    }
    execute_sql_cancel_tenancy_async(
        profile, catalog, namespace, session, sql, cancel, limits, tenancy, principal, commit,
        settings,
    )
    .await
}

fn try_vector_statement(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
    limits: &Limits,
    vector: Option<&spacestorage_query::capability::SharedVectorCapability>,
) -> Option<Result<ExecResult, ExecError>> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let cap = vector?;
    if trimmed.is_empty() || limits.check_query_text(trimmed.len() as u64).is_err() {
        return None;
    }
    crate::vector::execute_vector_statement(catalog, namespace, trimmed, cap)
}

/// Drop all portals for a session (disconnect / force cancel).
pub fn drop_session_portals(session: &str) {
    let engine =
        PlannerEngine::with_distributed(Arc::new(RwLock::new(ContainerCatalog::new())), true);
    let _ = engine.txns().with_mut(session, |t| {
        t.clear_portals();
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_copy_are_0a000() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::FirstBinary;
        for sql in ["BEGIN", "COMMIT", "ROLLBACK", "COPY t FROM STDIN"] {
            let e = execute_sql(p, &cat, "ns", sql).unwrap_err();
            assert_eq!(e.sqlstate, FEATURE_NOT_SUPPORTED);
        }
    }

    #[test]
    fn crud_autocommit() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::FirstBinary;
        execute_sql(p, &cat, "ns", "CREATE TABLE t (id text, v text)").unwrap();
        execute_sql(p, &cat, "ns", "INSERT INTO t VALUES ('1', 'a')").unwrap();
        let sel = execute_sql(p, &cat, "ns", "SELECT * FROM t").unwrap();
        assert_eq!(sel.rows.len(), 1);
        execute_sql(p, &cat, "ns", "UPDATE t SET v = 'b' WHERE id = '1'").unwrap();
        let sel = execute_sql(p, &cat, "ns", "SELECT * FROM t WHERE id = '1'").unwrap();
        assert_eq!(sel.rows[0][1].as_deref(), Some("b"));
        execute_sql(p, &cat, "ns", "DELETE FROM t WHERE id = '1'").unwrap();
        execute_sql(p, &cat, "ns", "DROP TABLE t").unwrap();
    }

    #[test]
    fn complete_product_begin_commit() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::CompleteProduct;
        execute_sql_session(p, &cat, "ns", "s1", "BEGIN").unwrap();
        execute_sql_session(p, &cat, "ns", "s1", "CREATE TABLE t (id text, v text)").unwrap();
        execute_sql_session(p, &cat, "ns", "s1", "INSERT INTO t VALUES ('1', 'a')").unwrap();
        execute_sql_session(p, &cat, "ns", "s1", "COMMIT").unwrap();
        let sel = execute_sql(p, &cat, "ns", "SELECT * FROM t").unwrap();
        assert_eq!(sel.rows.len(), 1);
    }

    #[test]
    fn serializable_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::CompleteProduct;
        let e = execute_sql(p, &cat, "ns", "BEGIN ISOLATION LEVEL SERIALIZABLE").unwrap_err();
        assert_eq!(e.sqlstate, FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn declare_fetch_close_in_txn() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::CompleteProduct;
        let s = "cursor-t063";
        execute_sql_session(p, &cat, "ns", s, "BEGIN").unwrap();
        execute_sql_session(p, &cat, "ns", s, "CREATE TABLE t (id text, v text)").unwrap();
        execute_sql_session(p, &cat, "ns", s, "INSERT INTO t VALUES ('1', 'a')").unwrap();
        // COMMIT buffered insert so DECLARE SELECT sees rows (autocommit-style inside txn buffer).
        execute_sql_session(p, &cat, "ns", s, "COMMIT").unwrap();
        execute_sql_session(p, &cat, "ns", s, "BEGIN").unwrap();
        execute_sql_session(p, &cat, "ns", s, "DECLARE c CURSOR FOR SELECT * FROM t").unwrap();
        let fetched = execute_sql_session(p, &cat, "ns", s, "FETCH 1 FROM c").unwrap();
        assert_eq!(fetched.rows.len(), 1);
        execute_sql_session(p, &cat, "ns", s, "CLOSE c").unwrap();
        execute_sql_session(p, &cat, "ns", s, "COMMIT").unwrap();
    }

    #[test]
    fn with_hold_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::CompleteProduct;
        let s = "hold-t063";
        execute_sql_session(p, &cat, "ns", s, "BEGIN").unwrap();
        let e = execute_sql_session(p, &cat, "ns", s, "DECLARE c CURSOR WITH HOLD FOR SELECT 1")
            .unwrap_err();
        assert_eq!(e.sqlstate, FEATURE_NOT_SUPPORTED);
        execute_sql_session(p, &cat, "ns", s, "ROLLBACK").unwrap();
    }

    #[test]
    fn no_scroll_declare_and_fetch_count_all() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::CompleteProduct;
        let s = "no-scroll-t085";
        execute_sql_session(p, &cat, "ns", s, "BEGIN").unwrap();
        execute_sql_session(p, &cat, "ns", s, "CREATE TABLE t (id text, v text)").unwrap();
        execute_sql_session(p, &cat, "ns", s, "INSERT INTO t VALUES ('1', 'a')").unwrap();
        execute_sql_session(p, &cat, "ns", s, "INSERT INTO t VALUES ('2', 'b')").unwrap();
        execute_sql_session(p, &cat, "ns", s, "INSERT INTO t VALUES ('3', 'c')").unwrap();
        execute_sql_session(p, &cat, "ns", s, "COMMIT").unwrap();
        execute_sql_session(p, &cat, "ns", s, "BEGIN").unwrap();
        execute_sql_session(
            p,
            &cat,
            "ns",
            s,
            "DECLARE c NO SCROLL CURSOR FOR SELECT * FROM t ORDER BY id",
        )
        .unwrap();
        let two = execute_sql_session(p, &cat, "ns", s, "FETCH FORWARD 2 FROM c").unwrap();
        assert_eq!(two.rows.len(), 2);
        let rest = execute_sql_session(p, &cat, "ns", s, "FETCH ALL FROM c").unwrap();
        assert_eq!(rest.rows.len(), 1);
        execute_sql_session(p, &cat, "ns", s, "CLOSE c").unwrap();
        execute_sql_session(p, &cat, "ns", s, "COMMIT").unwrap();
    }

    #[test]
    fn cursor_forbidden_variants_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::CompleteProduct;
        let s = "cursor-forbidden-t085";
        execute_sql_session(p, &cat, "ns", s, "BEGIN").unwrap();
        for sql in [
            "DECLARE c INSENSITIVE CURSOR FOR SELECT 1",
            "DECLARE c SCROLL CURSOR FOR SELECT 1",
        ] {
            let e = execute_sql_session(p, &cat, "ns", s, sql).unwrap_err();
            assert_eq!(e.sqlstate, FEATURE_NOT_SUPPORTED, "{sql}");
        }
        execute_sql_session(p, &cat, "ns", s, "DECLARE c NO SCROLL CURSOR FOR SELECT 1").unwrap();
        for sql in [
            "FETCH PRIOR FROM c",
            "FETCH ABSOLUTE 1 FROM c",
            "FETCH BACKWARD FROM c",
        ] {
            let e = execute_sql_session(p, &cat, "ns", s, sql).unwrap_err();
            assert_eq!(e.sqlstate, FEATURE_NOT_SUPPORTED, "{sql}");
        }
        execute_sql_session(p, &cat, "ns", s, "ROLLBACK").unwrap();
    }

    #[test]
    fn snapshot_kv_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        {
            use spacestorage_types::{L3Model, StorageModeChoice};
            let mut g = cat.write().unwrap();
            g.create(
                "ns",
                "kv",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Memory,
            )
            .unwrap();
        }
        let p = DialectProfile::CompleteProduct;
        let s = "snap-t062";
        execute_sql_session(p, &cat, "ns", s, "BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
        let e = execute_sql_session(p, &cat, "ns", s, "SELECT * FROM kv").unwrap_err();
        assert!(
            e.message.contains("snapshot_unsupported") || e.sqlstate == FEATURE_NOT_SUPPORTED,
            "{}",
            e.message
        );
        assert!(
            e.message.contains("K/V") || e.message.contains("READ COMMITTED"),
            "{}",
            e.message
        );
        execute_sql_session(p, &cat, "ns", s, "ROLLBACK").unwrap();
    }

    #[test]
    fn cancel_token_aborts() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let p = DialectProfile::FirstBinary;
        let tok = CancelToken::new();
        tok.cancel();
        let e = execute_sql_cancel(p, &cat, "ns", "c", "SELECT 1", tok, &Limits::default())
            .unwrap_err();
        assert_eq!(e.sqlstate, "57014");
    }

    #[test]
    fn parses_database_registry_operations() {
        assert_eq!(
            parse_namespace_command("CREATE DATABASE acme"),
            Some(NamespaceCommand::Create("acme".into()))
        );
        assert_eq!(
            parse_namespace_command("DROP DATABASE acme"),
            Some(NamespaceCommand::Drop("acme".into()))
        );
        assert_eq!(
            parse_namespace_command("ALTER DATABASE acme RENAME TO contoso"),
            Some(NamespaceCommand::Rename {
                name: "acme".into(),
                new_name: "contoso".into(),
            })
        );
    }

    #[test]
    fn sql_settings_land_in_query_options() {
        use spacestorage_commit::QuorumLevel;
        let mut settings = SqlSessionSettings::default();
        assert!(
            parse_set_setting(
                "SET LOCAL spacestorage.read_consistency = 'quorum'",
                &mut settings
            )
            .unwrap()
        );
        assert_eq!(settings.read_consistency, Some(QuorumLevel::Quorum));
        assert!(
            parse_set_setting(
                "SET LOCAL spacestorage.idempotency_key = '00112233445566778899aabbccddeeff'",
                &mut settings
            )
            .unwrap()
        );
        let expected =
            spacestorage_types::IdempotencyToken::parse_hex("00112233445566778899aabbccddeeff")
                .unwrap();
        assert_eq!(settings.idempotency_key, Some(expected));
        let options = build_options(&settings, Some("demo"));
        assert_eq!(options.quorum_read.value(), "QUORUM");
        assert_eq!(options.idempotency, Some(expected));
        assert_eq!(options.principal.as_deref(), Some("demo"));
        assert!(!parse_set_setting("SET search_path = public", &mut settings).unwrap());
    }

    #[test]
    fn unknown_read_consistency_and_malformed_token_are_refused_by_name() {
        let mut settings = SqlSessionSettings::default();
        let err = parse_set_setting(
            "SET LOCAL spacestorage.read_consistency = 'bogus'",
            &mut settings,
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, FEATURE_NOT_SUPPORTED);
        assert!(
            err.message.contains("unknown_read_consistency:bogus"),
            "{}",
            err.message
        );
        assert_eq!(settings.read_consistency, None);

        let err = parse_set_setting(
            "SET LOCAL spacestorage.idempotency_key = 'xyz'",
            &mut settings,
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, FEATURE_NOT_SUPPORTED);
        assert!(
            err.message.contains("malformed_idempotency_key:xyz"),
            "{}",
            err.message
        );
        assert_eq!(settings.idempotency_key, None);
    }

    struct SyncRefusalCommit {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl spacestorage_commit::CommitService for SyncRefusalCommit {
        async fn commit(
            &self,
            _req: spacestorage_commit::CommitRequest,
        ) -> Result<spacestorage_commit::Committed, spacestorage_commit::CommitError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn read_point(
            &self,
            _req: spacestorage_commit::ReadRequest,
        ) -> Result<spacestorage_commit::ReadResult, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<spacestorage_commit::ReplicaView, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn create_container(
            &self,
            _def: spacestorage_types::ContainerDefinitionRecord,
        ) -> Result<spacestorage_types::ContainerId, spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), spacestorage_commit::CommitError> {
            Err(spacestorage_commit::CommitError::ContainerNotFound)
        }
    }

    #[test]
    fn sync_wrapper_refuses_persistent_write_when_commit_is_present() {
        use spacestorage_types::{ContainerSchema, Field, L3Model, StorageModeChoice, ValueDomain};
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        cat.write()
            .unwrap()
            .create(
                "ns",
                "t",
                L3Model::RelationalTable,
                false,
                Some(ContainerSchema {
                    fields: vec![
                        Field {
                            name: "id".into(),
                            domain: ValueDomain::Utf8,
                            nullable: false,
                        },
                        Field {
                            name: "v".into(),
                            domain: ValueDomain::Utf8,
                            nullable: true,
                        },
                    ],
                }),
                StorageModeChoice::Persistent,
            )
            .unwrap();
        let commit = Arc::new(SyncRefusalCommit {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let commit_service: Arc<dyn spacestorage_commit::CommitService> = commit.clone();
        let mut settings = SqlSessionSettings::default();
        let err = execute_sql_cancel_tenancy_sync(
            DialectProfile::CompleteProduct,
            &cat,
            "ns",
            "t060-sync",
            "INSERT INTO t VALUES ('1', 'a')",
            CancelToken::new(),
            &Limits::default(),
            None,
            None,
            Some(&commit_service),
            &mut settings,
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, FEATURE_NOT_SUPPORTED, "{}", err.message);
        assert!(
            err.message.contains("commit_requires_async"),
            "{}",
            err.message
        );
        assert_eq!(
            commit.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the synchronous wrapper must refuse before committing"
        );
    }
}
