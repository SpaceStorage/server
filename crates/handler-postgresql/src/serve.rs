//! Async PostgreSQL `Handler::serve` (Constitution II) — simple + extended.

use crate::NamespaceControl;
use crate::auth::{
    ScramExchange, UserStore, begin_scram, finish_scram, refuse_database_open_with_admin,
};
use crate::cancel_registry;
use crate::sql::{
    ExecResult, NamespaceCommand, SharedCatalog, SqlSessionSettings, drop_session_portals,
    execute_sql, execute_sql_vector_async, parse_namespace_command,
};
use std::time::Duration;

use crate::wire::{
    FEATURE_NOT_SUPPORTED, FrontendMessage, PG_PROTOCOL_LIMIT_MSG, try_read_message_limited,
    try_read_startup_limited, write_auth_ok,
    write_auth_sasl, write_auth_sasl_continue, write_auth_sasl_final, write_backend_key_data,
    write_bind_complete, write_command_complete, write_data_row, write_error, write_no_data,
    write_parameter_status, write_parse_complete, write_ready, write_row_description, write_ssl_no,
};
use bytes::{BufMut, BytesMut};
use spacestorage_compat::{DialectProfile, LimitServices, PrincipalHold};
use spacestorage_query::CancelToken;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

struct PgSession {
    namespace: String,
    login: String,
    principal_id: Option<uuid::Uuid>,
    credential_generation: Option<u64>,
    statements: HashMap<String, String>,
    portals: HashMap<String, String>,
    /// Stable session id for txn/portal registry (BackendKeyData.pid based).
    session_id: String,
    cancel: CancelToken,
    backend_pid: i32,
    backend_key: i32,
    /// Held after SCRAM success until disconnect (FR-011 principal cap).
    principal_hold: Option<PrincipalHold>,
    connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    /// `030` T061: session-local `SET LOCAL spacestorage.*` settings.
    settings: SqlSessionSettings,
    /// Explicit authenticated cluster-admin grant (`031` FR-017).
    admin_granted: bool,
}

impl Default for PgSession {
    fn default() -> Self {
        let cancel = CancelToken::new();
        let (pid, key) = cancel_registry::register(cancel.clone());
        Self {
            namespace: "default".into(),
            login: String::new(),
            principal_id: None,
            credential_generation: None,
            statements: HashMap::new(),
            portals: HashMap::new(),
            session_id: format!("pg-{pid}"),
            cancel,
            backend_pid: pid,
            backend_key: key,
            principal_hold: None,
            connection_quota: None,
            settings: SqlSessionSettings::default(),
            admin_granted: false,
        }
    }
}

impl Drop for PgSession {
    fn drop(&mut self) {
        self.cancel.cancel();
        cancel_registry::unregister(self.backend_pid, self.backend_key);
        drop_session_portals(&self.session_id);
    }
}

enum StartupAuth {
    Negotiating,
    WaitSaslInitial {
        namespace: String,
    },
    WaitSaslFinal {
        namespace: String,
        exch: ScramExchange,
    },
    Done,
}

fn postgresql_session_still_valid(users: &UserStore, session: &PgSession) -> bool {
    if !users.is_production() {
        return users.principal_still_enabled(&session.login);
    }
    match (session.principal_id, session.credential_generation) {
        (Some(id), Some(generation)) => users.principal_session_still_valid(id, generation),
        _ => false,
    }
}

/// Serve one PostgreSQL client connection (wire 3.0 + SCRAM-SHA-256, auto-commit dialect).
pub async fn serve<S>(
    mut stream: S,
    cancel: CancellationToken,
    catalog: SharedCatalog,
    profile: DialectProfile,
    users: Arc<UserStore>,
    limit_services: LimitServices,
    namespace_control: Arc<dyn NamespaceControl>,
    tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    vector: Option<spacestorage_query::capability::SharedVectorCapability>,
    commit: Option<Arc<dyn spacestorage_commit::CommitService>>,
    max_message_bytes: u64,
    idle_timeout: Duration,
    identity_refresh: Option<crate::IdentityRefresh>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let peeked = match spacestorage_protocol_core::peek_signature(
        &mut stream,
        spacestorage_protocol_core::ProtocolFamily::Postgresql,
        spacestorage_protocol_core::default_timeout(),
    )
    .await
    {
        Ok(buf) => buf,
        Err((_err, _refusal)) => {
            let mut out = BytesMut::new();
            write_error(&mut out, "08P01", "protocol mismatch");
            let _ = stream.write_all(&out).await;
            return;
        }
    };

    let mut buf = BytesMut::from(peeked.as_slice());
    let mut read_buf = vec![0u8; 8192];
    let mut auth = StartupAuth::Negotiating;
    let mut session = PgSession::default();
    let mut startup_idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut startup_idle_sleep = Box::pin(tokio::time::sleep_until(startup_idle_deadline));

    while !matches!(auth, StartupAuth::Done) {
        let mut reset_startup_idle = false;
        // Drain peeked / previously read bytes before blocking on the socket.
        loop {
            let progressed = match &auth {
                StartupAuth::Negotiating => {
                    match try_read_startup_limited(&mut buf, max_message_bytes) {
                        Ok(None) => break,
                        Err(e) => {
                            let mut out = BytesMut::new();
                            write_error(&mut out, "08P01", &e.to_string());
                            let _ = stream.write_all(&out).await;
                            return;
                        }
                        Ok(Some(msg)) => match msg {
                            FrontendMessage::SslRequest | FrontendMessage::GssRequest => {
                                let mut out = BytesMut::new();
                                write_ssl_no(&mut out);
                                if stream.write_all(&out).await.is_err() {
                                    return;
                                }
                                true
                            }
                            FrontendMessage::CancelRequest { pid, key } => {
                                // Separate connection: cancel matching in-flight exec and exit.
                                let _ = cancel_registry::cancel(pid, key);
                                return;
                            }
                            FrontendMessage::Startup { params } => {
                                let mut ns = "default".to_string();
                                for (k, v) in &params {
                                    if k.eq_ignore_ascii_case("database") {
                                        ns = v.clone();
                                    }
                                }
                                let mut out = BytesMut::new();
                                write_auth_sasl(&mut out);
                                if stream.write_all(&out).await.is_err() {
                                    return;
                                }
                                auth = StartupAuth::WaitSaslInitial { namespace: ns };
                                true
                            }
                            _ => true,
                        },
                    }
                }
                StartupAuth::WaitSaslInitial { namespace } => {
                    match try_read_message_limited(&mut buf, max_message_bytes) {
                        Ok(None) => break,
                        Err(crate::wire::WireError::Protocol(msg))
                            if msg == PG_PROTOCOL_LIMIT_MSG =>
                        {
                            let mut out = BytesMut::new();
                            write_error(&mut out, "54000", PG_PROTOCOL_LIMIT_MSG);
                            let _ = stream.write_all(&out).await;
                            return;
                        }
                        Err(_) => return,
                        Ok(Some(FrontendMessage::PasswordMsg(raw))) => {
                        if let Some(refresh) = identity_refresh.as_ref() {
                            refresh().await;
                        }
                        let Some((mech, data)) = parse_sasl_initial(&raw) else {
                            return;
                        };
                        if mech != "SCRAM-SHA-256" {
                            let mut out = BytesMut::new();
                            write_error(&mut out, "28000", "only SCRAM-SHA-256");
                            let _ = stream.write_all(&out).await;
                            return;
                        }
                        let client_first = match std::str::from_utf8(&data) {
                            Ok(s) => s,
                            Err(_) => return,
                        };
                        match begin_scram(&users, client_first) {
                            Ok((exch, server_first)) => {
                                let mut out = BytesMut::new();
                                write_auth_sasl_continue(&mut out, &server_first);
                                if stream.write_all(&out).await.is_err() {
                                    return;
                                }
                                auth = StartupAuth::WaitSaslFinal {
                                    namespace: namespace.clone(),
                                    exch,
                                };
                            }
                            Err(e) => {
                                let mut out = BytesMut::new();
                                write_error(&mut out, "28P01", &e);
                                let _ = stream.write_all(&out).await;
                                return;
                            }
                        }
                        true
                        }
                        Ok(Some(_)) => return,
                    }
                }
                StartupAuth::WaitSaslFinal { .. } => {
                    match try_read_message_limited(&mut buf, max_message_bytes) {
                        Ok(None) => break,
                        Err(crate::wire::WireError::Protocol(msg))
                            if msg == PG_PROTOCOL_LIMIT_MSG =>
                        {
                            let mut out = BytesMut::new();
                            write_error(&mut out, "54000", PG_PROTOCOL_LIMIT_MSG);
                            let _ = stream.write_all(&out).await;
                            return;
                        }
                        Err(_) => return,
                        Ok(Some(FrontendMessage::PasswordMsg(raw))) => {
                            if let Some(refresh) = identity_refresh.as_ref() {
                                refresh().await;
                            }
                            let StartupAuth::WaitSaslFinal { namespace, exch } =
                                std::mem::replace(&mut auth, StartupAuth::Negotiating)
                            else {
                                return;
                            };
                            let client_final = match std::str::from_utf8(&raw) {
                                Ok(s) => s,
                                Err(_) => return,
                            };
                            match finish_scram(&exch, client_final) {
                                Ok(server_final) => {
                                    let admin_granted = users.is_cluster_admin(&exch.username);
                                    if let Err((code, msg)) = refuse_database_open_with_admin(
                                        admin_granted,
                                        &exch.username,
                                        users.namespace_of(&exch.username).as_deref(),
                                        &namespace,
                                    ) {
                                        let mut out = BytesMut::new();
                                        write_error(&mut out, &code, &msg);
                                        let _ = stream.write_all(&out).await;
                                        return;
                                    }
                                    match namespace_control.exists(&namespace).await {
                                        Ok(true) => {}
                                        Ok(false) => {
                                            let mut out = BytesMut::new();
                                            write_error(
                                                &mut out,
                                                "3D000",
                                                &format!("NamespaceNotFound{{name={namespace}}}"),
                                            );
                                            let _ = stream.write_all(&out).await;
                                            return;
                                        }
                                        Err(message) => {
                                            let mut out = BytesMut::new();
                                            write_error(&mut out, "55000", &message);
                                            let _ = stream.write_all(&out).await;
                                            return;
                                        }
                                    }
                                    // FR-011: principal connection cap after AUTH — reject without waiting.
                                    match limit_services.try_hold_principal(&exch.username) {
                                        Ok(hold) => session.principal_hold = Some(hold),
                                        Err(e) => {
                                            let mut out = BytesMut::new();
                                            write_error(&mut out, "53300", &e.to_string());
                                            let _ = stream.write_all(&out).await;
                                            return;
                                        }
                                    }
                                    if let Some(tenancy) = &tenancy {
                                        match tenancy.admit_connection(&namespace) {
                                            Ok(hold) => session.connection_quota = hold,
                                            Err(error) => {
                                                let mut out = BytesMut::new();
                                                write_error(&mut out, "53300", &error.to_string());
                                                let _ = stream.write_all(&out).await;
                                                return;
                                            }
                                        }
                                    }
                                    session.namespace = namespace;
                                    session.login = exch.username.clone();
                                    if let Some((id, generation)) =
                                        users.principal_session(&exch.username)
                                    {
                                        session.principal_id = Some(id);
                                        session.credential_generation = Some(generation);
                                    }
                                    session.admin_granted = admin_granted;
                                    session.settings.cluster_admin = admin_granted;
                                    let mut out = BytesMut::new();
                                    write_auth_sasl_final(&mut out, &server_final);
                                    write_auth_ok(&mut out);
                                    write_parameter_status(
                                        &mut out,
                                        "server_version",
                                        "16.4 (SpaceStorage)",
                                    );
                                    write_parameter_status(&mut out, "client_encoding", "UTF8");
                                    write_backend_key_data(
                                        &mut out,
                                        session.backend_pid,
                                        session.backend_key,
                                    );
                                    write_ready(&mut out, b'I');
                                    if stream.write_all(&out).await.is_err() {
                                        return;
                                    }
                                    auth = StartupAuth::Done;
                                }
                                Err(e) => {
                                    let mut out = BytesMut::new();
                                    write_error(&mut out, "28P01", &e);
                                    let _ = stream.write_all(&out).await;
                                    return;
                                }
                            }
                            true
                        }
                        Ok(Some(_)) => return,
                    }
                }
                StartupAuth::Done => break,
            };
            if progressed {
                reset_startup_idle = true;
            }
            if !progressed {
                break;
            }
            if matches!(auth, StartupAuth::Done) {
                break;
            }
        }
        if reset_startup_idle {
            startup_idle_deadline = tokio::time::Instant::now() + idle_timeout;
            startup_idle_sleep.as_mut().reset(startup_idle_deadline);
        }
        if matches!(auth, StartupAuth::Done) {
            break;
        }

        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = startup_idle_sleep.as_mut() => return,
            r = stream.read(&mut read_buf) => {
                match r {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        buf.extend_from_slice(&read_buf[..n]);
                        if buf.len() as u64 > max_message_bytes.saturating_add(16) {
                            let mut out = BytesMut::new();
                            write_error(&mut out, "08P01", "protocol limit exceeded");
                            let _ = stream.write_all(&out).await;
                            return;
                        }
                    }
                }
            }
        }
    }

    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut idle_sleep = Box::pin(tokio::time::sleep_until(idle_deadline));

    // Message loop — drain buffer before each blocking read.
    loop {
        loop {
            match try_read_message_limited(&mut buf, max_message_bytes) {
                Ok(None) => break,
                Err(crate::wire::WireError::Protocol(msg)) if msg == PG_PROTOCOL_LIMIT_MSG => {
                    let mut out = BytesMut::new();
                    write_error(&mut out, "54000", PG_PROTOCOL_LIMIT_MSG);
                    write_ready(&mut out, b'I');
                    let _ = stream.write_all(&out).await;
                    return;
                }
                Err(e) => {
                    let mut out = BytesMut::new();
                    write_error(&mut out, "08P01", &e.to_string());
                    write_ready(&mut out, b'I');
                    let _ = stream.write_all(&out).await;
                    return;
                }
                Ok(Some(msg)) => {
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    idle_sleep.as_mut().reset(idle_deadline);
                    if let Some(refresh) = identity_refresh.as_ref() {
                        refresh().await;
                    }
                    if !session.login.is_empty()
                        && !postgresql_session_still_valid(&users, &session)
                    {
                        let mut out = BytesMut::new();
                        write_error(&mut out, "28000", "principal disabled");
                        let _ = stream.write_all(&out).await;
                        return;
                    }
                    if handle_msg(
                        &mut stream,
                        &catalog,
                        profile,
                        &mut session,
                        &limit_services,
                        &namespace_control,
                        tenancy.as_ref(),
                        vector.as_ref(),
                        commit.as_ref(),
                        msg,
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                }
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => {
                session.cancel.cancel();
                break;
            }
            _ = &mut idle_sleep => {
                session.cancel.cancel();
                break;
            }
            r = stream.read(&mut read_buf) => {
                match r {
                    Ok(0) | Err(_) => {
                        // Client disconnect stops in-flight work (FR-009).
                        session.cancel.cancel();
                        break;
                    }
                    Ok(n) => {
                        buf.extend_from_slice(&read_buf[..n]);
                        if buf.len() as u64 > max_message_bytes.saturating_add(16) {
                            let mut out = BytesMut::new();
                            write_error(&mut out, "08P01", "protocol limit exceeded");
                            let _ = stream.write_all(&out).await;
                            session.cancel.cancel();
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn parse_sasl_initial(raw: &[u8]) -> Option<(String, Vec<u8>)> {
    let end = raw.iter().position(|&b| b == 0)?;
    let mech = std::str::from_utf8(&raw[..end]).ok()?.to_string();
    if raw.len() < end + 1 + 4 {
        return None;
    }
    let len = i32::from_be_bytes(raw[end + 1..end + 5].try_into().ok()?) as usize;
    let data = raw.get(end + 5..end + 5 + len)?.to_vec();
    Some((mech, data))
}

async fn handle_msg<S>(
    stream: &mut S,
    catalog: &SharedCatalog,
    profile: DialectProfile,
    session: &mut PgSession,
    limit_services: &LimitServices,
    namespace_control: &Arc<dyn NamespaceControl>,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    vector: Option<&spacestorage_query::capability::SharedVectorCapability>,
    commit: Option<&Arc<dyn spacestorage_commit::CommitService>>,
    msg: FrontendMessage,
) -> Result<(), ()>
where
    S: AsyncWrite + Unpin,
{
    let limits = limit_services.limits();
    let mut out = BytesMut::new();
    match msg {
        FrontendMessage::Terminate => return Err(()),
        FrontendMessage::Query(sql) => {
            // Simple query may contain multiple statements separated by ;
            for stmt in split_statements(&sql) {
                if render_namespace_command(
                    &mut out,
                    namespace_control.as_ref(),
                    session.admin_granted,
                    &stmt,
                )
                .await
                {
                    continue;
                }
                render_exec(
                    &mut out,
                    catalog,
                    profile,
                    &session.namespace,
                    &session.session_id,
                    &session.cancel,
                    &stmt,
                    &limits,
                    tenancy,
                    vector,
                    Some(&session.login),
                    commit,
                    &mut session.settings,
                )
                .await;
            }
            write_ready(&mut out, b'I');
        }
        FrontendMessage::Parse { name, query, .. } => {
            if let Err(e) = limits.check_query_text(query.len() as u64) {
                write_error(&mut out, "54000", &e.to_string());
                write_ready(&mut out, b'I');
            } else {
                session.statements.insert(name, query);
                write_parse_complete(&mut out);
            }
        }
        FrontendMessage::Bind {
            portal,
            statement,
            params,
        } => {
            // FR-011: bound values against max_value (configured Limits).
            let mut over = None;
            for p in &params {
                if let Some(b) = p {
                    if let Err(e) = limits.check_value(b.len() as u64) {
                        over = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = over {
                write_error(&mut out, "54000", &e.to_string());
                write_ready(&mut out, b'I');
            } else {
                let sql = session
                    .statements
                    .get(&statement)
                    .cloned()
                    .unwrap_or_default();
                session.portals.insert(portal, bind_params(&sql, &params));
                write_bind_complete(&mut out);
            }
        }
        FrontendMessage::Describe { typ, name } => {
            let sql = if typ == b'S' {
                session.statements.get(&name).cloned()
            } else {
                session.portals.get(&name).cloned()
            };
            match sql {
                Some(s) if first_verb(&s) == "SELECT" => {
                    // Minimal row description after a dry describe — unknown cols → NoData for DML
                    write_row_description(&mut out, &["?column?"]);
                }
                _ => write_no_data(&mut out),
            }
        }
        FrontendMessage::Execute { portal, .. } => {
            let sql = session.portals.get(&portal).cloned().unwrap_or_default();
            if !sql.is_empty() {
                if render_namespace_command(
                    &mut out,
                    namespace_control.as_ref(),
                    session.admin_granted,
                    &sql,
                )
                .await
                {
                    if stream.write_all(&out).await.is_err() {
                        return Err(());
                    }
                    return Ok(());
                }
                render_exec(
                    &mut out,
                    catalog,
                    profile,
                    &session.namespace,
                    &session.session_id,
                    &session.cancel,
                    &sql,
                    &limits,
                    tenancy,
                    vector,
                    Some(&session.login),
                    commit,
                    &mut session.settings,
                )
                .await;
            }
        }
        FrontendMessage::Sync => {
            write_ready(&mut out, b'I');
        }
        FrontendMessage::Close { typ, name } => {
            if typ == b'S' {
                session.statements.remove(&name);
            } else {
                session.portals.remove(&name);
            }
            out.put_u8(b'3'); // CloseComplete
            out.put_i32(4);
        }
        FrontendMessage::Flush | FrontendMessage::PasswordMsg(_) | FrontendMessage::Other(_) => {}
        FrontendMessage::Startup { .. }
        | FrontendMessage::SslRequest
        | FrontendMessage::GssRequest
        | FrontendMessage::CancelRequest { .. } => {}
    }
    if stream.write_all(&out).await.is_err() {
        return Err(());
    }
    Ok(())
}

async fn render_namespace_command(
    out: &mut BytesMut,
    control: &dyn NamespaceControl,
    admin_granted: bool,
    sql: &str,
) -> bool {
    let Some(command) = parse_namespace_command(sql) else {
        return false;
    };
    if !admin_granted {
        write_error(out, "42501", "NotClusterAdmin");
        return true;
    }
    let (result, tag) = match command {
        NamespaceCommand::Create(name) => (control.create(&name).await, "CREATE DATABASE"),
        NamespaceCommand::Drop(name) => (control.drop_namespace(&name).await, "DROP DATABASE"),
        NamespaceCommand::Rename { name, new_name } => {
            (control.rename(&name, &new_name).await, "ALTER DATABASE")
        }
    };
    match result {
        Ok(()) => write_command_complete(out, tag),
        Err(message) => write_error(out, "55000", &message),
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn render_exec(
    out: &mut BytesMut,
    catalog: &SharedCatalog,
    profile: DialectProfile,
    namespace: &str,
    session_id: &str,
    cancel: &CancelToken,
    sql: &str,
    limits: &spacestorage_compat::Limits,
    tenancy: Option<&Arc<spacestorage_tenancy::Tenancy>>,
    vector: Option<&spacestorage_query::capability::SharedVectorCapability>,
    principal: Option<&str>,
    commit: Option<&Arc<dyn spacestorage_commit::CommitService>>,
    settings: &mut SqlSessionSettings,
) {
    match execute_sql_vector_async(
        profile,
        catalog,
        namespace,
        session_id,
        sql,
        cancel.clone(),
        limits,
        tenancy,
        principal,
        vector,
        commit,
        settings,
    )
    .await
    {
        Ok(res) => write_result(out, &res),
        Err(e) => write_error(out, &e.sqlstate, &e.message),
    }
}

fn write_result(out: &mut BytesMut, res: &ExecResult) {
    if !res.columns.is_empty() {
        let cols: Vec<&str> = res.columns.iter().map(|s| s.as_str()).collect();
        write_row_description(out, &cols);
        for row in &res.rows {
            let vals: Vec<Option<&str>> = row.iter().map(|c| c.as_deref()).collect();
            write_data_row(out, &vals);
        }
    }
    write_command_complete(out, &res.tag);
}

fn split_statements(sql: &str) -> Vec<String> {
    sql.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn first_verb(sql: &str) -> String {
    sql.trim_start()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}

fn bind_params(sql: &str, params: &[Option<Vec<u8>>]) -> String {
    let mut out = sql.to_string();
    for (i, p) in params.iter().enumerate() {
        let ph = format!("${}", i + 1);
        let lit = match p {
            None => "NULL".to_string(),
            Some(b) => match std::str::from_utf8(b) {
                Ok(s) => format!("'{}'", s.replace('\'', "''")),
                Err(_) => format!("'{}'", String::from_utf8_lossy(b).replace('\'', "''")),
            },
        };
        out = out.replacen(&ph, &lit, 1);
    }
    out
}

/// Sync helper for unit tests — prefer [`serve`].
pub fn exec_sql_sync(
    catalog: &SharedCatalog,
    namespace: &str,
    sql: &str,
) -> Result<(), (String, String)> {
    execute_sql(DialectProfile::FirstBinary, catalog, namespace, sql)
        .map(|_| ())
        .map_err(|e| (e.sqlstate, e.message))
}

#[allow(dead_code)]
fn _feature_const() -> &'static str {
    FEATURE_NOT_SUPPORTED
}
