//! Async OP_MSG serve loop: signature peek, connection cap, per-connection
//! session state, and command dispatch (`contracts/wire.md`, data-model §1).

use std::io;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use spacestorage_commit::CommitService;
use std::task::{Context, Poll};

use bson::{Bson, Document};
use bytes::BytesMut;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{ProtocolFamily, default_timeout, peek_signature};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::sync::CancellationToken;

use crate::auth::{
    DatabaseScope, MongoDbAuth, ScramConversation, command_authorized, sasl_continue, sasl_start,
};
use crate::command;
use crate::commit_path;
use crate::rename::RenamePolicy;
use crate::cursor::CursorMap;
use crate::error::MongoError;
use crate::wire::{self, FrameError, OpMsg};

/// A connection: not a catalog row and not a transaction (data-model §1).
pub struct Session {
    pub login: Option<String>,
    pub auth_source: Option<String>,
    principal_id: Option<uuid::Uuid>,
    credential_generation: Option<u64>,
    pub conversation: Option<ScramConversation>,
    pub cursors: CursorMap,
    /// `j: true` waits for the durability hook, so the per-principal connection
    /// slot is held for the life of the authenticated connection.
    hold: Option<spacestorage_compat::PrincipalHold>,
}

impl Session {
    fn new() -> Self {
        Self {
            login: None,
            auth_source: None,
            principal_id: None,
            credential_generation: None,
            conversation: None,
            cursors: CursorMap::new(),
            hold: None,
        }
    }

    pub fn authenticated(&self) -> Option<&str> {
        self.login.as_deref()
    }
}

/// The complete-product MongoDB port handler.
pub struct MongoDbHandler {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub limits: LimitServices,
    pub auth: Arc<MongoDbAuth>,
    pub profile: DialectProfile,
    pub commit: Option<Arc<dyn CommitService>>,
    pub rename_policy: RenamePolicy,
    /// Server default command deadline when the client omits `maxTimeMS`
    /// (FR-MDB-045): 30 s unless a test seam overrides it.
    pub default_timeout: std::time::Duration,
    /// Awaited before each command (`031` FR-009).
    pub identity_refresh: Option<IdentityRefresh>,
    /// `031` FR-027: close an idle connection after handshake.
    pub idle_timeout: std::time::Duration,
}

const DEFAULT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Awaited cluster-identity refresh installed by the node adapter.
pub type IdentityRefresh = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl MongoDbHandler {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>, auth: Arc<MongoDbAuth>) -> Self {
        Self {
            catalog,
            limits: LimitServices::built_in(),
            auth,
            profile: DialectProfile::CompleteProduct,
            commit: None,
            rename_policy: RenamePolicy::default(),
            default_timeout: std::time::Duration::from_secs(30),
            identity_refresh: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }

    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        auth: Arc<MongoDbAuth>,
        limits: LimitServices,
    ) -> Self {
        Self {
            catalog,
            limits,
            auth,
            profile: DialectProfile::CompleteProduct,
            commit: None,
            rename_policy: RenamePolicy::default(),
            default_timeout: std::time::Duration::from_secs(30),
            identity_refresh: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }

    pub fn with_rename_policy(mut self, policy: RenamePolicy) -> Self {
        self.rename_policy = policy;
        self
    }

    /// Wire the node's neutral commit service (`030` phase 8).
    pub fn with_commit(mut self, commit: Arc<dyn CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    /// Test seam for the built-in 30 s default (T053); production uses
    /// [`Self::new`].
    pub fn with_default_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    pub fn with_profile(mut self, profile: DialectProfile) -> Self {
        self.profile = profile;
        self
    }

    /// One accepted connection.
    pub async fn serve<S>(&self, stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let peeked = match peek_signature(
            &mut reader,
            ProtocolFamily::MongoDb,
            default_timeout(),
        )
        .await
        {
            Ok(buf) => buf,
            Err((_, refusal)) => {
                let _ = writer.write_all(&refusal.body).await;
                let _ = writer.shutdown().await;
                return;
            }
        };
        let mut conn = PeekedReader {
            pending: peeked,
            pos: 0,
            inner: reader,
        };

        // Entrypoint connection cap (FR-MDB-100). Nothing is served over it.
        let entrypoint = match self
            .limits
            .counters()
            .try_accept_entrypoint("mongodb", &self.limits.limits())
        {
            Ok(_) => EntrypointGuard::new(self),
            Err(_) => {
                let err = MongoError::connection_limit("connections_entrypoint");
                let body = err.into_document();
                let _ = writer.write_all(&wire::encode_reply(0, 0, &body)).await;
                let _ = writer.shutdown().await;
                return;
            }
        };

        let mut session = Session::new();
        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        let max_message = self.limits.limits().max_query_text;
        let max_buf = max_message.saturating_add(wire::HEADER_LEN as u64);
        let mut buf = BytesMut::new();
        if conn.pos < conn.pending.len() {
            buf.extend_from_slice(&conn.pending[conn.pos..]);
            conn.pos = conn.pending.len();
        }
        let mut read_buf = [0u8; 8192];
        'conn: loop {
            if cancel.is_cancelled() {
                break;
            }
            loop {
                let decoded = match wire::try_decode_buffered_op_msg(&mut buf, max_message) {
                    Ok(result) => result,
                    Err(FrameError::Io(_)) => break 'conn,
                    Err(_) => break 'conn,
                };
                let Some(read) = decoded else {
                    break;
                };
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                let msg = match read {
                    Ok(msg) => msg,
                    Err(FrameError::Oversize { .. }) => {
                        let err = MongoError::limit_exceeded("query_text");
                        let _ = writer
                            .write_all(&wire::encode_reply(0, 0, &err.into_document()))
                            .await;
                        break 'conn;
                    }
                    Err(FrameError::Io(_)) => break 'conn,
                    Err(FrameError::RefusedOpcode(name)) => {
                        let err = MongoError::not_supported_with_code(
                            crate::error::PROTOCOL_ERROR,
                            name,
                        );
                        let _ = writer
                            .write_all(&wire::encode_reply(0, 0, &err.into_document()))
                            .await;
                        break 'conn;
                    }
                    Err(_) => {
                        let err = MongoError::protocol_mismatch();
                        let _ = writer
                            .write_all(&wire::encode_reply(0, 0, &err.into_document()))
                            .await;
                        break 'conn;
                    }
                };
                let request_id = msg.header.request_id;
                if let Some(refresh) = self.identity_refresh.as_ref() {
                    refresh().await;
                }
                let (reply, close) = self.dispatch(&mut session, &msg).await;
                let _ = writer
                    .write_all(&wire::encode_reply(request_id, request_id, &reply))
                    .await;
                if close {
                    break 'conn;
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep_until(idle_deadline) => break,
                n = conn.read(&mut read_buf) => {
                    match n {
                        Ok(0) => break,
                        Err(_) => break,
                        Ok(n) => {
                            if buf.len().saturating_add(n) as u64 > max_buf {
                                let err = MongoError::limit_exceeded("query_text");
                                let _ = writer
                                    .write_all(&wire::encode_reply(0, 0, &err.into_document()))
                                    .await;
                                break;
                            }
                            buf.extend_from_slice(&read_buf[..n]);
                        }
                    }
                }
            }
        }
        drop(entrypoint);
        drop(session);
        let _ = writer.shutdown().await;
    }

    /// Classify before execute (research R10). Returns `(reply, close)`.
    async fn dispatch(&self, session: &mut Session, msg: &OpMsg) -> (Document, bool) {
        let op = msg.command_name().unwrap_or("unknown").to_string();
        let namespace = command::command_database(&msg.body).unwrap_or("admin").to_string();
        let started = std::time::Instant::now();
        let (reply, close) = self.dispatch_inner(session, msg).await;
        record_command(&namespace, &op, started.elapsed(), &reply);
        (reply, close)
    }

    /// The classifier/dispatcher proper.
    async fn dispatch_inner(&self, session: &mut Session, msg: &OpMsg) -> (Document, bool) {
        if let Some(flag) = wire::refused_flag(msg.flags) {
            return (MongoError::protocol(flag).into_document(), true);
        }
        let Some(name) = msg.command_name() else {
            return (MongoError::command_not_found().into_document(), false);
        };
        // A named refusal fires even when an ignored field is present too.
        if let Some(field) = command::refused_field(&msg.body) {
            return (MongoError::not_supported(field).into_document(), false);
        }
        if let Some(refused) = command::refused_command(name) {
            return (MongoError::not_supported(refused).into_document(), false);
        }
        let scope = command::database_scope(name);
        let database = command::command_database(&msg.body).unwrap_or("admin");
        // `031` FR-009: a principal disabled after SASL must not keep using
        // this connection. `listDatabases` and `getLog` previously trusted the
        // session login without re-reading the projected store.
        if let Some(login) = session.login.as_deref() {
            let live = match (session.principal_id, session.credential_generation) {
                (Some(id), Some(generation)) => spacestorage_authz::session_still_valid(
                    self.auth.principals(),
                    id,
                    generation,
                )
                .is_some(),
                // Production sessions must carry the id captured at SASL.
                _ if self.auth.projected_bindings_handle().is_some() => false,
                // Lab bootstrap sessions have no cluster principal id.
                _ => self.auth.record(login).is_some(),
            };
            if !live {
                session.login = None;
                session.auth_source = None;
                session.principal_id = None;
                session.credential_generation = None;
                return (MongoError::unauthorized(database).into_document(), false);
            }
        }
        match scope {
            DatabaseScope::Exempt => (self.exempt_command(name, session, msg), false),
            DatabaseScope::AuthSource => (self.auth_command(name, session, msg), false),
            DatabaseScope::Cluster => {
                // Cluster-scoped: authorization derives from the command
                // arguments, not `$db` (FR-MDB-022/080). `list_databases`
                // filters by the binding itself.
                let Some(login) = session.login.clone() else {
                    return (MongoError::unauthorized(database).into_document(), false);
                };
                (
                    self.data_command(name, &login, database, session, msg)
                        .await,
                    false,
                )
            }
            DatabaseScope::Admin => {
                // `renameCollection` authorizes both sides inside the helper.
                let Some(login) = session.login.clone() else {
                    return (MongoError::unauthorized(database).into_document(), false);
                };
                match name {
                    // `getLog` is the documented exception (contracts/refusals.md):
                    // `startupWarnings` is an honest empty log, other names refuse.
                    "getLog" => {
                        let log_name = msg.body.get_str("getLog").unwrap_or_default();
                        (command::get_log_reply(log_name), false)
                    }
                    _ => (
                        self.rename_command(&login, msg).await,
                        false,
                    ),
                }
            }
            DatabaseScope::Db => {
                let Some(login) = session.login.clone() else {
                    return (MongoError::unauthorized(database).into_document(), false);
                };
                // The namespace-resolution check sits beside the classifier so a
                // new command cannot skip it (plan.md Auth).
                if !command_authorized(&self.auth, &login, database) {
                    return (MongoError::unauthorized(database).into_document(), false);
                }
                (
                    self.data_command(name, &login, database, session, msg)
                        .await,
                    false,
                )
            }
        }
    }

    fn exempt_command(&self, name: &str, session: &mut Session, msg: &OpMsg) -> Document {
        match name {
            "hello" | "isMaster" | "ismaster" => command::hello_reply(&msg.body, &self.limits),
            "buildInfo" => command::build_info_reply(),
            "ping" => command::ping_reply(),
            "saslStart" => self.sasl_start(session, msg),
            "saslContinue" => self.sasl_continue(session, msg),
            _ => MongoError::not_supported(name).into_document(),
        }
    }

    fn sasl_start(&self, session: &mut Session, msg: &OpMsg) -> Document {
        let mechanism = msg.body.get_str("mechanism").unwrap_or("");
        let payload = payload_bytes(&msg.body);
        let auth_source = command::command_database(&msg.body).unwrap_or("admin");
        let nonce = bson::oid::ObjectId::new().to_hex();
        match sasl_start(&self.auth, mechanism, payload, auth_source, &nonce) {
            Ok((conv, server_first)) => {
                session.conversation = Some(conv);
                command::sasl_start_reply(1, server_first.as_bytes())
            }
            Err(e) => e.into_document(),
        }
    }

    fn sasl_continue(&self, session: &mut Session, msg: &OpMsg) -> Document {
        let Some(conv) = session.conversation.clone() else {
            return MongoError::authentication_failed().into_document();
        };
        let payload = payload_bytes(&msg.body);
        let proof = match sasl_continue(&conv, payload) {
            Ok(p) => p,
            Err(e) => return e.into_document(),
        };
        let record = self.auth.record(&proof.login);
        let admin_granted = record
            .as_ref()
            .map(|r| r.cluster_admin)
            .unwrap_or(false);
        // 1. Product tenant admission (tenancy helper, shared with other ports).
        if spacestorage_tenancy::admit_tenant_login_with_admin(
            admin_granted,
            &proof.login,
            Some(&proof.auth_source),
        )
        .is_err()
        {
            return MongoError::authentication_failed().into_document();
        }
        // 2. The handler's own namespace-resolution check. This protocol
        //    requires a concrete binding even for the product `admin`
        //    (FR-MDB-023).
        if !self.auth.has_binding(&proof.login)
            || !self.auth.authorizes(&proof.login, &proof.auth_source)
        {
            return MongoError::authentication_failed().into_document();
        }
        let principal_id = record
            .as_ref()
            .map(|r| r.id.to_string())
            .unwrap_or_else(|| proof.login.clone());
        // RFC 5802 server-final-message; a bare base64 signature is a client
        // failure even though the exchange succeeded here (T105).
        let server_final = proof.server_final();
        match self.limits.try_hold_principal(&principal_id) {
            Ok(hold) => {
                session.hold = Some(hold);
                session.conversation = None;
                session.login = Some(proof.login);
                session.auth_source = Some(proof.auth_source);
                if let Some(record) = record.as_ref() {
                    session.principal_id = Some(record.id);
                    session.credential_generation = Some(record.credential_generation);
                }
                command::sasl_continue_reply(server_final.as_bytes(), true)
            }
            Err(_) => MongoError::connection_limit("connections_principal").into_document(),
        }
    }

    fn auth_command(&self, name: &str, session: &mut Session, msg: &OpMsg) -> Document {
        match name {
            "saslStart" => self.sasl_start(session, msg),
            "saslContinue" => self.sasl_continue(session, msg),
            _ => MongoError::not_supported(name).into_document(),
        }
    }

    /// `renameCollection`: `admin`-scoped, both source and target authorized
    /// before any catalog mutation (FR-MDB-081).
    async fn rename_command(&self, login: &str, msg: &OpMsg) -> Document {
        let body = &msg.body;
        let Ok(source) = body.get_str("renameCollection") else {
            return MongoError::operator("renameCollection").into_document();
        };
        let Ok(target) = body.get_str("to") else {
            return MongoError::operator("to").into_document();
        };
        let Some((source_namespace, source_name)) = source.split_once('.') else {
            return MongoError::invalid_namespace(source).into_document();
        };
        let Some((target_namespace, target_name)) = target.split_once('.') else {
            return MongoError::invalid_namespace(target).into_document();
        };
        if !self.auth.authorizes(login, source_namespace) {
            return MongoError::unauthorized(source_namespace).into_document();
        }
        if !self.auth.authorizes(login, target_namespace) {
            return MongoError::unauthorized(target_namespace).into_document();
        }
        command::rename_collection(
            &self.catalog,
            self.commit.clone(),
            self.rename_policy,
            source_namespace,
            source_name,
            target_namespace,
            target_name,
            body.get_bool("dropTarget").unwrap_or(false),
        )
        .await
    }

    /// Data commands. The handler extracts the request documents (kind-1
    /// sequence or same-named body array) and delegates to `command`, which
    /// lowers to IR or reads the catalog. Existence semantics stated without a
    /// container (`update`/`delete` on a missing collection) are handled there
    /// (FR-MDB-035).
    async fn data_command(
        &self,
        name: &str,
        login: &str,
        database: &str,
        session: &mut Session,
        msg: &OpMsg,
    ) -> Document {
        // An oplog surface is not a collection (`contracts/refusals.md`): a
        // principal bound to `local` must not get a silent empty-cursor success
        // from `find` / `aggregate` / their `explain` (FR-MDB-090/103, T110).
        if database == "local" {
            let collection = match name {
                "find" | "aggregate" => msg.body.get_str(name).ok(),
                "explain" => msg
                    .body
                    .get_document("explain")
                    .ok()
                    .and_then(|inner| inner.get_str("find").or_else(|_| inner.get_str("aggregate")).ok()),
                _ => None,
            };
            if collection == Some("oplog.rs") {
                return MongoError::not_supported("oplog").into_document();
            }
        }
        match name {
            "insert" => {
                let collection = msg.body.get_str("insert").unwrap_or_default();
                let documents = request_documents(msg, "documents");
                command::insert(
                    &self.catalog,
                    &self.limits,
                    self.commit.clone(),
                    database,
                    collection,
                    &documents,
                    request_ordered(msg),
                    &msg.body,
                )
                .await
            }
            "find" => {
                let collection = msg.body.get_str("find").unwrap_or_default();
                command::find(
                    &self.catalog,
                    &self.limits,
                    self.commit.clone(),
                    database,
                    collection,
                    &msg.body,
                    &mut session.cursors,
                    self.default_timeout,
                )
                .await
            }
            "aggregate" => {
                let collection = msg.body.get_str("aggregate").unwrap_or_default();
                command::aggregate(
                    &self.catalog,
                    &self.limits,
                    self.commit.clone(),
                    database,
                    collection,
                    &msg.body,
                    &mut session.cursors,
                    self.default_timeout,
                )
                .await
            }
            "explain" => match msg.body.get_document("explain") {
                Ok(inner) => command::explain(&self.catalog, database, inner),
                Err(_) => MongoError::operator("explain").into_document(),
            },
            "create" => {
                let collection = msg.body.get_str("create").unwrap_or_default();
                command::create_collection(
                    &self.catalog,
                    self.commit.clone(),
                    database,
                    collection,
                    &msg.body,
                )
                .await
            }
            "drop" => {
                let collection = msg.body.get_str("drop").unwrap_or_default();
                command::drop_collection(
                    &self.catalog,
                    self.commit.clone(),
                    database,
                    collection,
                )
                .await
            }
            "dropDatabase" => {
                command::drop_database(&self.catalog, self.commit.clone(), database).await
            }
            "listCollections" => command::list_collections(
                &self.catalog,
                database,
                msg.body.get_bool("nameOnly").unwrap_or(false),
            ),
            "listDatabases" => {
                let namespaces = self.auth.namespaces_for_login(login);
                command::list_databases(
                    &self.catalog,
                    &namespaces,
                    msg.body.get_bool("nameOnly").unwrap_or(false),
                )
            }
            "collStats" => {
                let collection = msg.body.get_str("collStats").unwrap_or_default();
                command::coll_stats(&self.catalog, database, collection)
            }
            "dbStats" => command::db_stats(&self.catalog, database),
            "createIndexes" => {
                let collection = msg.body.get_str("createIndexes").unwrap_or_default();
                let view = match &self.commit {
                    Some(service) => {
                        match commit_path::replica_view_for(service, database, collection).await {
                            Ok(view) => view,
                            Err(error) => return error.into_document(),
                        }
                    }
                    None => commit_path::single_node_view(),
                };
                let report = match command::write_concern_report(&msg.body, &view) {
                    Ok(report) => report,
                    Err(error) => return error.into_document(),
                };
                command::create_indexes(
                    &self.catalog,
                    self.commit.clone(),
                    database,
                    collection,
                    &msg.body,
                    &report.quorum,
                )
                .await
            }
            "listIndexes" => {
                let collection = msg.body.get_str("listIndexes").unwrap_or_default();
                command::list_indexes(&self.catalog, database, collection)
            }
            "dropIndexes" => {
                let collection = msg.body.get_str("dropIndexes").unwrap_or_default();
                let view = match &self.commit {
                    Some(service) => {
                        match commit_path::replica_view_for(service, database, collection).await {
                            Ok(view) => view,
                            Err(error) => return error.into_document(),
                        }
                    }
                    None => commit_path::single_node_view(),
                };
                let report = match command::write_concern_report(&msg.body, &view) {
                    Ok(report) => report,
                    Err(error) => return error.into_document(),
                };
                command::drop_indexes(
                    &self.catalog,
                    self.commit.clone(),
                    database,
                    collection,
                    &msg.body,
                    &report.quorum,
                )
                .await
            }
            "update" => {
                let collection = msg.body.get_str("update").unwrap_or_default();
                let updates = request_documents(msg, "updates");
                command::update(
                    &self.catalog,
                    &self.limits,
                    self.commit.clone(),
                    database,
                    collection,
                    &updates,
                    request_ordered(msg),
                    &msg.body,
                )
                .await
            }
            "delete" => {
                let collection = msg.body.get_str("delete").unwrap_or_default();
                let deletes = request_documents(msg, "deletes");
                command::delete(
                    &self.catalog,
                    self.commit.clone(),
                    database,
                    collection,
                    &deletes,
                    request_ordered(msg),
                    &msg.body,
                )
                .await
            }
            "bulkWrite" => {
                let collection = msg.body.get_str("bulkWrite").unwrap_or_default();
                let operations = request_documents(msg, "ops");
                command::bulk_write(
                    &self.catalog,
                    &self.limits,
                    self.commit.clone(),
                    database,
                    collection,
                    &operations,
                    request_ordered(msg),
                    &msg.body,
                )
                .await
            }
            "getMore" => {
                let collection = msg.body.get_str("collection").unwrap_or_default();
                command::get_more(
                    &self.catalog,
                    &self.limits,
                    database,
                    collection,
                    &msg.body,
                    &mut session.cursors,
                )
            }
            "killCursors" => {
                let collection = msg.body.get_str("killCursors").unwrap_or_default();
                command::kill_cursors(database, collection, &msg.body, &mut session.cursors)
            }
            _ => MongoError::not_supported(name).into_document(),
        }
    }
}

/// Request documents for a write command: the kind-1 sequence when the client
/// sent one, otherwise the same-named array in the kind-0 body.
fn request_documents(msg: &OpMsg, name: &str) -> Vec<Document> {
    if let Some(documents) = msg.sequence(name) {
        return documents.to_vec();
    }
    match msg.body.get(name) {
        Some(Bson::Array(items)) => items
            .iter()
            .filter_map(|value| value.as_document().cloned())
            .collect(),
        _ => Vec::new(),
    }
}

/// `ordered` defaults to `true` (contracts/commands.md).
fn request_ordered(msg: &OpMsg) -> bool {
    msg.body.get_bool("ordered").unwrap_or(true)
}

fn payload_bytes(doc: &Document) -> &[u8] {
    match doc.get("payload") {
        Some(Bson::Binary(b)) => &b.bytes,
        Some(Bson::String(s)) => s.as_bytes(),
        _ => &[],
    }
}

/// Release the entrypoint slot when the connection ends.
struct EntrypointGuard<'a> {
    limit_services: &'a LimitServices,
}

impl<'a> EntrypointGuard<'a> {
    fn new(handler: &'a MongoDbHandler) -> Self {
        Self {
            limit_services: &handler.limits,
        }
    }
}

impl Drop for EntrypointGuard<'_> {
    fn drop(&mut self) {
        self.limit_services.counters().release_entrypoint("mongodb");
    }
}

/// Bytes consumed by `peek_signature`, replayed to the framing layer.
struct PeekedReader<R> {
    pending: Vec<u8>,
    pos: usize,
    inner: R,
}

impl<R: AsyncRead + Unpin> AsyncRead for PeekedReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.pending.len() {
            let remaining = &this.pending[this.pos..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            this.pos += n;
            if this.pos >= this.pending.len() {
                this.pending.clear();
                this.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

/// Seconds histogram buckets, matching the shared observability catalog.
pub const COMMAND_SECONDS_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

/// One labelled counter series (`026` T098).
#[derive(Debug, Clone)]
pub struct MongodbCounterSeries {
    pub name: &'static str,
    pub labels: Vec<(&'static str, String)>,
    pub value: u64,
}

/// One labelled histogram series (`026` T098).
#[derive(Debug, Clone)]
pub struct MongodbHistogramSeries {
    pub name: &'static str,
    pub labels: Vec<(&'static str, String)>,
    pub buckets: Vec<u64>,
    pub sum: f64,
    pub count: u64,
}

#[derive(Debug, Clone, Default)]
struct Histogram {
    buckets: [u64; COMMAND_SECONDS_BUCKETS.len()],
    sum: f64,
    count: u64,
}

impl Histogram {
    fn observe(&mut self, seconds: f64) {
        for (index, bound) in COMMAND_SECONDS_BUCKETS.iter().enumerate() {
            if seconds <= *bound {
                self.buckets[index] += 1;
            }
        }
        self.sum += seconds;
        self.count += 1;
    }
}

#[derive(Debug, Default)]
struct MongoMetrics {
    commands: std::collections::HashMap<(String, String), u64>,
    refusals: std::collections::HashMap<(String, String, String), u64>,
    seconds: std::collections::HashMap<(String, String), Histogram>,
    ttl_deletes: std::collections::HashMap<String, u64>,
}

static MONGODB_METRICS: std::sync::Mutex<Option<MongoMetrics>> = std::sync::Mutex::new(None);

fn with_metrics<R>(f: impl FnOnce(&mut MongoMetrics) -> R) -> R {
    let mut guard = MONGODB_METRICS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(MongoMetrics::default))
}

/// Record one dispatched command: count, duration, and a refusal reason when
/// the reply is `ok: 0` (`plan.md` Observability).
pub fn record_command(
    namespace: &str,
    op: &str,
    elapsed: std::time::Duration,
    reply: &Document,
) {
    let namespace = namespace.to_string();
    let op = op.to_string();
    let refusal = (reply.get_f64("ok").unwrap_or(1.0) != 1.0).then(|| {
        reply
            .get_str("errmsg")
            .unwrap_or("error")
            .split(':')
            .next()
            .unwrap_or("error")
            .to_string()
    });
    with_metrics(|metrics| {
        *metrics
            .commands
            .entry((namespace.clone(), op.clone()))
            .or_insert(0) += 1;
        metrics
            .seconds
            .entry((namespace.clone(), op.clone()))
            .or_default()
            .observe(elapsed.as_secs_f64());
        if let Some(reason) = refusal {
            *metrics
                .refusals
                .entry((namespace, op, reason))
                .or_insert(0) += 1;
        }
    });
}

/// Record documents physically removed by one MongoDB TTL sweep.
pub fn record_ttl_deletes(namespace: &str, removed: u64) {
    if removed == 0 {
        return;
    }
    with_metrics(|metrics| {
        *metrics
            .ttl_deletes
            .entry(namespace.to_string())
            .or_insert(0) += removed;
    });
}

/// A stable snapshot for the node's `/metrics` scrape. Series stay absent
/// until they have been recorded; nothing is zero-filled.
pub fn metrics_snapshot() -> (
    Vec<MongodbCounterSeries>,
    Vec<MongodbHistogramSeries>,
) {
    with_metrics(|metrics| {
        let mut counters: Vec<MongodbCounterSeries> = metrics
            .commands
            .iter()
            .map(|((namespace, op), value)| MongodbCounterSeries {
                name: "spacestorage_mongodb_commands_total",
                labels: vec![("namespace", namespace.clone()), ("op", op.clone())],
                value: *value,
            })
            .collect();
        counters.extend(metrics.refusals.iter().map(
            |((namespace, op, reason), value)| MongodbCounterSeries {
                name: "spacestorage_mongodb_refusals_total",
                labels: vec![
                    ("namespace", namespace.clone()),
                    ("op", op.clone()),
                    ("reason", reason.clone()),
                ],
                value: *value,
            },
        ));
        counters.extend(
            metrics
                .ttl_deletes
                .iter()
                .map(|(namespace, value)| MongodbCounterSeries {
                    name: "spacestorage_mongodb_ttl_deletes_total",
                    labels: vec![("namespace", namespace.clone())],
                    value: *value,
                }),
        );
        counters.sort_by(|left, right| {
            (left.name, &left.labels, left.value).cmp(&(right.name, &right.labels, right.value))
        });
        let histograms: Vec<MongodbHistogramSeries> = metrics
            .seconds
            .iter()
            .map(|((namespace, op), histogram)| MongodbHistogramSeries {
                name: "spacestorage_mongodb_command_seconds",
                labels: vec![("namespace", namespace.clone()), ("op", op.clone())],
                buckets: histogram.buckets.to_vec(),
                sum: histogram.sum,
                count: histogram.count,
            })
            .collect();
        (counters, histograms)
    })
}

/// Handshake-only smoke test: `ping` without authentication.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_metrics_are_labelled_and_absent_until_recorded() {
        // Use a namespace unique to this test so the global registry's other
        // series (from other tests in the same process) do not interfere.
        let namespace = "metrics_unit_ns";
        let before = metrics_snapshot().0;
        assert!(!before.iter().any(|series| series.labels
            .iter()
            .any(|(key, value)| *key == "namespace" && value == namespace)));
        record_command(
            namespace,
            "find",
            std::time::Duration::from_millis(2),
            &bson::doc! { "ok": 1.0f64 },
        );
        record_command(
            namespace,
            "aggregate",
            std::time::Duration::from_millis(1),
            &bson::doc! { "ok": 0.0f64, "errmsg": "not_supported:$changeStream" },
        );
        record_ttl_deletes(namespace, 3);
        let (counters, histograms) = metrics_snapshot();
        assert!(counters.iter().any(|series| {
            series.name == "spacestorage_mongodb_commands_total"
                && series.labels.contains(&("namespace", namespace.to_string()))
                && series.labels.contains(&("op", "find".to_string()))
                && series.value == 1
        }));
        assert!(counters.iter().any(|series| {
            series.name == "spacestorage_mongodb_refusals_total"
                && series
                    .labels
                    .contains(&("reason", "not_supported".to_string()))
                && series.value == 1
        }));
        assert!(counters.iter().any(|series| {
            series.name == "spacestorage_mongodb_ttl_deletes_total" && series.value == 3
        }));
        let observed: u64 = histograms
            .iter()
            .filter(|series| {
                series.name == "spacestorage_mongodb_command_seconds"
                    && series
                        .labels
                        .contains(&("namespace", namespace.to_string()))
            })
            .map(|series| series.count)
            .sum();
        assert_eq!(observed, 2);
        assert!(histograms.iter().all(|series| {
            series.buckets.len() == COMMAND_SECONDS_BUCKETS.len()
                && series.buckets.windows(2).all(|pair| pair[0] <= pair[1])
        }));
    }

    #[tokio::test]
    async fn ping_over_a_loopback_socket() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let auth = Arc::new(MongoDbAuth::bootstrap("demo", "demo", &["demo"]));
        let handler = Arc::new(MongoDbHandler::new(catalog, auth));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let h = Arc::clone(&handler);
        let c = cancel.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let h = Arc::clone(&h);
                let c = c.clone();
                tokio::spawn(async move { h.serve(stream, c).await });
            }
        });

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut body = bson::doc! { "ping": 1, "$db": "admin" }.to_vec().unwrap();
        let mut frame = Vec::new();
        let len = 16 + 4 + 1 + body.len();
        frame.extend_from_slice(&(len as i32).to_le_bytes());
        frame.extend_from_slice(&1i32.to_le_bytes());
        frame.extend_from_slice(&0i32.to_le_bytes());
        frame.extend_from_slice(&2013i32.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.push(0);
        frame.append(&mut body);
        stream.write_all(&frame).await.unwrap();
        let mut header = [0u8; 16];
        tokio::io::AsyncReadExt::read_exact(&mut stream, &mut header)
            .await
            .unwrap();
        let msg_len = i32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let mut rest = vec![0u8; msg_len - 16];
        tokio::io::AsyncReadExt::read_exact(&mut stream, &mut rest)
            .await
            .unwrap();
        let reply = Document::from_reader(&rest[5..]).unwrap();
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        cancel.cancel();
    }
}
