//! Command classification (classify-before-execute), handshake replies, and
//! the closed refusal lists (`contracts/commands.md`, `contracts/refusals.md`).
//!
//! The handler only classifies and lowers; nothing here evaluates a predicate,
//! sorts a row, or runs an aggregation loop (plan.md Query).

use std::sync::{Arc, RwLock};

use bson::{Bson, Document, doc};
use spacestorage_compat::LimitServices;
use spacestorage_query::document_scan::{self, IndexDef};
use spacestorage_query::{CancelToken, PlannerEngine, QueryOptions};
use spacestorage_types::{ContainerCatalog, ContainerId, L3Model, StorageModeChoice};

use spacestorage_commit::CommitService;

use crate::auth::DatabaseScope;
use crate::commit_path::{self, single_node_view};
use crate::cursor::{CursorMap, FallbackKvContinuation};
use crate::error::{BSON_OBJECT_TOO_LARGE, MongoError};
use crate::lower;
use crate::update;
use crate::wire::MAX_WRITE_BATCH_SIZE;

fn catalog_sync_refused() -> MongoError {
    MongoError::new(2, "commit_requires_async")
}

/// Commands that run without an authenticated principal and without a user
/// database (`contracts/commands.md` Handshake + Authentication).
pub const EXEMPT_COMMANDS: &[&str] = &[
    "hello",
    "isMaster",
    "ismaster",
    "buildInfo",
    "ping",
    "saslStart",
    "saslContinue",
];

/// Replica-set, sharding, transaction, change-stream, JS, user/role, view and
/// oplog command names refused by name with code 115 (`contracts/refusals.md`).
pub const REFUSED_COMMANDS: &[&str] = &[
    // Replica set and oplog.
    "replSetInitiate",
    "replSetReconfig",
    "replSetGetStatus",
    "replSetGetConfig",
    "replSetStepDown",
    "replSetFreeze",
    "replSetMaintenance",
    "replSetSyncFrom",
    "getCmdLineOpts",
    "appendOplogNote",
    // Sharding and mongos.
    "addShard",
    "removeShard",
    "enableSharding",
    "shardCollection",
    "split",
    "splitChunk",
    "splitVector",
    "moveChunk",
    "movePrimary",
    "mergeChunks",
    "refineCollectionShardKey",
    "balancerStart",
    "balancerStop",
    "flushRouterConfig",
    "listShards",
    "checkShardingIndex",
    "getShardMap",
    "getShardVersion",
    "setShardVersion",
    // Transactions and retryable writes.
    "startTransaction",
    "commitTransaction",
    "abortTransaction",
    // Change streams (the stage and the tailable flags are refused too).
    "watch",
    // Server-side JavaScript.
    "$where",
    "mapReduce",
    "eval",
    "$function",
    "$accumulator",
    // Views and MongoDB-native create options.
    "collMod",
    // Users and roles.
    "createUser",
    "updateUser",
    "dropUser",
    "dropAllUsersFromDatabase",
    "grantRolesToUser",
    "revokeRolesFromUser",
    "usersInfo",
    "createRole",
    "updateRole",
    "dropRole",
    "dropAllRolesFromDatabase",
    "grantPrivilegesToRole",
    "revokePrivilegesFromRole",
    "grantRolesToRole",
    "revokeRolesFromRole",
    "rolesInfo",
    "invalidateUserCache",
    // GridFS has no command set; these names are not collections.
    "filemd5",
];

/// Request fields refused by name wherever they appear (`contracts/refusals.md`
/// Transactions, `plan.md` Request-field tolerance).
pub const REFUSED_FIELDS: &[&str] = &[
    "lsid",
    "txnNumber",
    "autocommit",
    "startTransaction",
    "commitTransaction",
    "abortTransaction",
    "$clusterTime",
    "clusterTime",
    "gossipClusterTime",
    "signature",
    "operationTime",
];

/// Fields the command itself defines and therefore honors, never refuses.
pub const HONORED_FIELDS: &[&str] = &[
    "$db",
    "maxTimeMS",
    "writeConcern",
    "readConcern",
    "$readPreference",
    "comment",
    "client",
    "helloOk",
    "apiVersion",
    "apiStrict",
    "apiDeprecationErrors",
    "$audit",
];

/// Per-command database scope (`plan.md` Auth table).
pub fn database_scope(command: &str) -> DatabaseScope {
    match command {
        "hello" | "isMaster" | "ismaster" | "buildInfo" | "ping" => DatabaseScope::Exempt,
        "saslStart" | "saslContinue" => DatabaseScope::AuthSource,
        "listDatabases" => DatabaseScope::Cluster,
        "renameCollection" | "getLog" => DatabaseScope::Admin,
        _ => DatabaseScope::Db,
    }
}

/// `getLog` is the one documented exception in the command refusal list
/// (`contracts/refusals.md`): `startupWarnings` answers with an honest empty
/// log and nothing fabricated, every other name is still refused by name.
pub fn get_log_reply(log_name: &str) -> Document {
    if log_name == "startupWarnings" {
        doc! { "ok": 1.0f64, "log": Bson::Array(Vec::new()) }
    } else {
        MongoError::not_supported("getLog").into_document()
    }
}

/// The database a command names on the wire (`$db`), if any.
pub fn command_database(doc: &Document) -> Option<&str> {
    doc.get_str("$db").ok()
}

/// A named refusal for any request field on the closed list. Evaluated before
/// the command runs; an ignored field in the same message never suppresses it.
pub fn refused_field(doc: &Document) -> Option<&'static str> {
    REFUSED_FIELDS
        .iter()
        .find(|field| doc.contains_key(**field))
        .copied()
}

/// The closed refusal for a command name, if the name is on the list.
pub fn refused_command(name: &str) -> Option<&'static str> {
    REFUSED_COMMANDS.iter().find(|c| **c == name).copied()
}

/// Refuse a command that is neither implemented nor exempt nor on a named list.
pub fn unknown_command(name: &str) -> MongoError {
    MongoError::not_supported(name)
}

/// Effective document cap: `min(limits.max_value, limits.max_query_text)`.
pub fn document_cap(limits: &LimitServices) -> u64 {
    let l = limits.limits();
    l.max_value.min(l.max_query_text)
}

/// `hello` / `isMaster` standalone reply (`contracts/wire.md`).
pub fn hello_reply(doc: &Document, limits: &LimitServices) -> Document {
    let l = limits.limits();
    let max_bson = l.max_value.min(l.max_query_text);
    let mut reply = doc! {
        "ok": 1.0f64,
        "ismaster": true,
        "isWritablePrimary": true,
        "minWireVersion": 6i32,
        "maxWireVersion": 17i32,
        "maxBsonObjectSize": max_bson as i32,
        "maxMessageSizeBytes": l.max_query_text as i32,
        "maxWriteBatchSize": crate::wire::MAX_WRITE_BATCH_SIZE as i32,
        "readOnly": false,
        "localTime": bson::DateTime::now(),
    };
    // Only when the client asked. Never a fabricated directory of mechanisms.
    if doc.contains_key("saslSupportedMechs") {
        reply.insert(
            "saslSupportedMechs",
            Bson::Array(vec![Bson::String(crate::auth::SCRAM_SHA_256.into())]),
        );
    }
    reply
}

/// `buildInfo`: a stable product string, no replica or shard fields.
pub fn build_info_reply() -> Document {
    doc! {
        "ok": 1.0f64,
        "version": "spacestorage-mongodb-0.1.0",
        "gitVersion": "",
        "modules": Bson::Array(Vec::new()),
        "allocator": "system",
        "javascriptEngine": "none",
        "bits": 64i32,
        "debug": false,
    }
}

/// `ping` reply.
pub fn ping_reply() -> Document {
    doc! { "ok": 1.0f64 }
}

/// Canonical `_id` → catalog key (data-model §3).
///
/// A UTF-8 string `_id` with no U+0000 that does not start with `mdb1:` is the
/// key itself. Every other value is `mdb1:` plus lowercase hex of the canonical
/// BSON value (type byte + payload). Encoding and decoding are inverses, so a
/// `get` by `_id` uses the catalog `String` slot without scanning.
pub fn catalog_key_from_id(id: &Bson) -> String {
    if let Bson::String(text) = id {
        if !text.contains('\0') && !text.starts_with("mdb1:") {
            return text.clone();
        }
    }
    format!("mdb1:{}", hex_lower(&canonical_value_bytes(id)))
}

/// The inverse of [`catalog_key_from_id`].
pub fn id_from_catalog_key(key: &str) -> Option<Bson> {
    let Some(rest) = key.strip_prefix("mdb1:") else {
        return Some(Bson::String(key.to_string()));
    };
    let raw = hex_decode(rest)?;
    value_from_canonical_bytes(&raw)
}

/// Type byte + payload of a BSON value, without its element name.
fn canonical_value_bytes(value: &Bson) -> Vec<u8> {
    let mut doc = Document::new();
    doc.insert("v", value.clone());
    let bytes = doc.to_vec().unwrap_or_default();
    // 4-byte length, 1-byte type, "v\0", payload, 1-byte terminator.
    if bytes.len() < 4 + 1 + 2 + 1 {
        return Vec::new();
    }
    let type_byte = bytes[4];
    let mut out = vec![type_byte];
    out.extend_from_slice(&bytes[4 + 1 + 2..bytes.len() - 1]);
    out
}

fn value_from_canonical_bytes(raw: &[u8]) -> Option<Bson> {
    if raw.len() < 2 {
        return None;
    }
    let type_byte = raw[0];
    let payload = &raw[1..];
    let total = 4 + 1 + 1 + payload.len() + 1;
    let mut doc = Vec::with_capacity(total);
    doc.extend_from_slice(&(total as i32).to_le_bytes());
    doc.push(type_byte);
    doc.push(0); // empty element name
    doc.extend_from_slice(payload);
    doc.push(0);
    let parsed = Document::from_reader(&doc[..]).ok()?;
    parsed.get("").cloned()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// `saslStart` reply body (conversation id, server-first payload).
pub fn sasl_start_reply(conversation_id: i32, payload: &[u8]) -> Document {
    doc! {
        "ok": 1.0f64,
        "conversationId": conversation_id,
        "done": false,
        "payload": Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: payload.to_vec(),
        }),
    }
}

/// `saslContinue` reply body.
pub fn sasl_continue_reply(payload: &[u8], done: bool) -> Document {
    doc! {
        "ok": 1.0f64,
        "conversationId": 1i32,
        "done": done,
        "payload": Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: payload.to_vec(),
        }),
    }
}


// ---------------------------------------------------------------------------
// Data commands (US2): insert / find / update / delete / bulkWrite
// ---------------------------------------------------------------------------

/// A shared catalog handle owned by the handler.
pub type SharedCatalog = Arc<RwLock<ContainerCatalog>>;

/// The advertised batch cap, refused by name with code 10334.
pub fn batch_limit_error() -> MongoError {
    MongoError::new(
        BSON_OBJECT_TOO_LARGE,
        format!("limit_exceeded:batch:maxWriteBatchSize={MAX_WRITE_BATCH_SIZE}"),
    )
}

// ---------------------------------------------------------------------------
// Write/read concern (US7)
// ---------------------------------------------------------------------------

/// The effective write concern reported in a write acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteConcernReport {
    pub quorum: String,
    pub effective_w: i32,
    pub clamped: bool,
    pub provenance: &'static str,
}

impl WriteConcernReport {
    fn default_clamped(eligible_durable: u64) -> Self {
        let effective = 2u64.min(eligible_durable.max(1));
        let quorum = if effective <= 1 {
            "ONE".into()
        } else {
            "TWO".into()
        };
        Self {
            quorum,
            effective_w: effective as i32,
            clamped: effective < 2,
            provenance: "customDefault",
        }
    }
}

/// Map the client `writeConcern.w` onto the product quorum field from the
/// committed replica view, refusing an unsatisfiable value before any write.
pub fn write_concern_report(
    body: &Document,
    view: &spacestorage_commit::ReplicaView,
) -> Result<WriteConcernReport, MongoError> {
    let eligible = view.eligible_durable() as u64;
    let concern = match body.get("writeConcern") {
        None => return Ok(WriteConcernReport::default_clamped(eligible)),
        Some(Bson::Document(concern)) => concern,
        Some(_) => return Err(MongoError::operator("writeConcern")),
    };
    let Some(w) = concern.get("w") else {
        return Ok(WriteConcernReport::default_clamped(eligible));
    };
    let numeric = match w {
        Bson::Int32(value) => Some(*value as i64),
        Bson::Int64(value) => Some(*value),
        Bson::Double(value) if value.fract() == 0.0 => Some(*value as i64),
        _ => None,
    };
    let (quorum, ack, label): (&str, u64, String) = if let Some(number) = numeric {
        if number == 0 {
            return Err(MongoError::not_supported("w0"));
        }
        if number > 0 && (number as u64) > eligible {
            return Err(MongoError::quorum_unsatisfiable(&number.to_string()));
        }
        let n = number as u64;
        match n {
            1 => ("ONE", 1, "1".into()),
            2 => ("TWO", 2, "2".into()),
            n if n == eligible && eligible > 0 => ("ALL", n, n.to_string()),
            n => (
                "ACKS",
                n,
                n.to_string(),
            ),
        }
    } else if let Bson::String(text) = w {
        match text.as_str() {
            "0" => return Err(MongoError::not_supported("w0")),
            "1" => ("ONE", 1, text.clone()),
            "2" => ("TWO", 2, text.clone()),
            "majority" => {
                let majority = eligible / 2 + 1;
                if majority > eligible {
                    return Err(MongoError::quorum_unsatisfiable("majority"));
                }
                ("QUORUM", majority, text.clone())
            }
            "all" => {
                if eligible == 0 {
                    return Err(MongoError::quorum_unsatisfiable("all"));
                }
                ("ALL", eligible, text.clone())
            }
            other => return Err(MongoError::not_supported(other)),
        }
    } else {
        return Err(MongoError::operator("w"));
    };
    if ack > eligible {
        return Err(MongoError::quorum_unsatisfiable(&label));
    }
    let quorum_label = if quorum == "ACKS" {
        format!("ACKS({ack})")
    } else {
        quorum.into()
    };
    Ok(WriteConcernReport {
        quorum: quorum_label,
        effective_w: ack as i32,
        clamped: false,
        provenance: "clientSupplied",
    })
}

/// `j: true` requires a durability ack. A memory-mode container has none.
pub fn journal_guard(
    catalog: &SharedCatalog,
    database: &str,
    name: &str,
    body: &Document,
) -> Result<(), MongoError> {
    let required = body
        .get_document("writeConcern")
        .ok()
        .and_then(|concern| concern.get_bool("j").ok())
        .unwrap_or(false);
    if !required {
        return Ok(());
    }
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    match cat.describe(database, name).map(|container| container.mode) {
        Ok(StorageModeChoice::Memory) => Err(MongoError::quorum_unsatisfiable("j")),
        _ => Ok(()),
    }
}

/// Attach the reported `writeConcern` to a successful write acknowledgement.
pub fn with_write_concern(
    mut reply: Document,
    report: &WriteConcernReport,
    committed: Option<&spacestorage_commit::Committed>,
) -> Document {
    let mut concern = doc! {
        "w": report.effective_w,
        "wtimeout": 0i32,
        "provenance": report.provenance,
    };
    if report.clamped {
        concern.insert("clamped", true);
    }
    if let Some(ack) = committed {
        concern.insert("crashDurable", ack.crash_durable);
        concern.insert(
            "interim",
            spacestorage_commit::interim_label(ack.interim),
        );
        concern.insert(
            "spacestorageReport",
            spacestorage_commit::format_surface_report(ack),
        );
    }
    reply.insert("writeConcern", concern);
    reply
}

/// Only successful writes report the counted `effective w`; error replies must not.
fn finish_write_reply(
    reply: Document,
    report: &WriteConcernReport,
    committed: Option<&spacestorage_commit::Committed>,
    errors: &[Bson],
) -> Document {
    if errors.is_empty() {
        with_write_concern(reply, report, committed)
    } else {
        reply
    }
}

/// Apply the parsed write concern to the product query options.
fn apply_quorum(options: &mut QueryOptions, report: &WriteConcernReport) {
    options.quorum_write = spacestorage_query::options::Sourced::Query(report.quorum.clone());
    options.quorum_clamped = report.clamped;
}

// ---------------------------------------------------------------------------
// Canonical fallback for non-document containers (US7)
// ---------------------------------------------------------------------------

/// The `{_id, value}` wrapper for a non-document container row.
fn fallback_wrapper(key: &str, bytes: &[u8]) -> Document {
    doc! {
        "_id": key,
        "value": Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: bytes.to_vec(),
        }),
    }
}

/// Parse one fallback write body: exactly `_id` (string) and `value` (binary).
fn fallback_write(document: &Document) -> Result<(String, Vec<u8>), MongoError> {
    let Some(Bson::String(key)) = document.get("_id") else {
        return Err(MongoError::not_supported("_id"));
    };
    let Some(Bson::Binary(binary)) = document.get("value") else {
        return Err(MongoError::not_supported("value"));
    };
    if binary.subtype != bson::spec::BinarySubtype::Generic {
        return Err(MongoError::not_supported("value"));
    }
    if let Some(extra) = document
        .keys()
        .find(|field| field.as_str() != "_id" && field.as_str() != "value") {
        return Err(MongoError::not_supported(extra));
    }
    Ok((key.clone(), binary.bytes.clone()))
}

/// The single `_id` equality of a fallback predicate, if the filter is one.
fn fallback_id_filter(
    filter: &Document,
    model: L3Model,
) -> Result<Option<String>, MongoError> {
    match filter.get("_id") {
        None if filter.is_empty() => Ok(None),
        None => {
            let field = filter.keys().next().map(String::as_str).unwrap_or("filter");
            Err(fallback_refusal(field, model))
        }
        Some(Bson::String(key)) if filter.len() == 1 => Ok(Some(key.clone())),
        Some(other) => {
            let name = match other {
                Bson::Document(inner) => inner
                    .keys()
                    .next()
                    .map(String::as_str)
                    .unwrap_or("_id"),
                _ => "_id",
            };
            Err(fallback_refusal(name, model))
        }
    }
}

fn fallback_refusal(name: &str, model: L3Model) -> MongoError {
    MongoError::not_supported(&format!("{name}:{}", model.machine_name()))
}

fn fallback_kv_keys_page(
    cat: &ContainerCatalog,
    container: ContainerId,
    descending: bool,
    marker: Option<&str>,
    limit: usize,
) -> (Vec<String>, Option<String>) {
    if descending {
        cat.keys_page_desc(container, marker, limit, None)
            .unwrap_or_default()
    } else {
        cat.keys_page(container, marker, limit, None)
            .unwrap_or_default()
    }
}

fn fallback_kv_has_more(state: &FallbackKvContinuation) -> bool {
    state.limit_remaining != Some(0)
        && (state.marker.is_some() || state.pending_pos < state.pending_keys.len())
}

fn fallback_kv_take_batch(
    cat: &ContainerCatalog,
    state: &mut FallbackKvContinuation,
    batch_size: usize,
) -> Vec<Document> {
    let batch_size = batch_size.max(1);
    let mut out = Vec::new();
    while out.len() < batch_size {
        if state.limit_remaining == Some(0) {
            break;
        }
        if state.pending_pos < state.pending_keys.len() {
            let key = state.pending_keys[state.pending_pos].clone();
            state.pending_pos += 1;
            if let Ok(Some(bytes)) = cat.get(state.container, &key) {
                out.push(fallback_wrapper(&key, bytes));
                if let Some(rem) = state.limit_remaining.as_mut() {
                    *rem = rem.saturating_sub(1);
                }
            }
            continue;
        }
        if state.pending_pos > 0 {
            state.pending_keys.drain(0..state.pending_pos);
            state.pending_pos = 0;
        }
        if state.pending_keys.is_empty() && state.marker.is_none() && !out.is_empty() {
            break;
        }
        let fetch = batch_size.max(1);
        let (mut keys, marker) =
            fallback_kv_keys_page(cat, state.container, state.descending, state.marker.as_deref(), fetch);
        state.marker = marker;
        if state.skip_remaining > 0 {
            if keys.len() <= state.skip_remaining {
                state.skip_remaining -= keys.len();
                keys.clear();
            } else {
                keys.drain(0..state.skip_remaining);
                state.skip_remaining = 0;
            }
        }
        state.pending_keys = keys;
        state.pending_pos = 0;
        if state.pending_keys.is_empty() && state.marker.is_none() {
            break;
        }
    }
    if state.pending_pos > 0 {
        state.pending_keys.drain(0..state.pending_pos);
        state.pending_pos = 0;
    }
    out
}

fn fallback_kv_cursor_reply(
    database: &str,
    name: &str,
    rows: Vec<Document>,
    cursor_id: i64,
) -> Document {
    let namespace = format!("{database}.{name}");
    doc! {
        "ok": 1.0f64,
        "cursor": {
            "id": cursor_id,
            "ns": namespace,
            "firstBatch": Bson::Array(rows.into_iter().map(Bson::Document).collect::<Vec<_>>()),
        },
    }
}

/// `find` over a non-document container: one `{_id, value}` per catalog key,
/// with `_id` filter/sort, `skip`, `limit` and `_id`/`value` projection only.
fn fallback_find(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    database: &str,
    name: &str,
    model: L3Model,
    container: ContainerId,
    body: &Document,
    cursors: &mut CursorMap,
) -> Document {
    let batch_size = number_i64(body.get("batchSize")).unwrap_or(101).max(1) as usize;
    let filter = body.get_document("filter").cloned().unwrap_or_default();
    let id = match fallback_id_filter(&filter, model) {
        Ok(id) => id,
        Err(error) => return error.into_document(),
    };
    if let Ok(projection) = body.get_document("projection") {
        if let Some(field) = projection
            .keys()
            .find(|field| field.as_str() != "_id" && field.as_str() != "value")
        {
            return fallback_refusal(field, model).into_document();
        }
    }
    let mut descending = false;
    if let Ok(sort) = body.get_document("sort") {
        if let Some(field) = sort.keys().find(|field| field.as_str() != "_id") {
            return fallback_refusal(field, model).into_document();
        }
        if let Some(direction) = sort.get("_id") {
            match number_i64(Some(direction)) {
                Some(value) if value == 1 || value == -1 => descending = value < 0,
                _ => return fallback_refusal("_id", model).into_document(),
            }
        }
    }
    let skip = number_i64(body.get("skip")).unwrap_or(0).max(0) as usize;
    let limit = number_i64(body.get("limit")).unwrap_or(0).max(0) as usize;
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let mut documents = Vec::new();
    match id {
        Some(key) => {
            if cat.exists(container, &key).unwrap_or(false) {
                if skip == 0 {
                    if let Ok(Some(bytes)) = cat.get(container, &key) {
                        documents.push(fallback_wrapper(&key, bytes));
                    }
                }
            }
        }
        None => {
            let limit_remaining = if limit > 0 { Some(limit) } else { None };
            let mut state = FallbackKvContinuation {
                container,
                descending,
                skip_remaining: skip,
                limit_remaining,
                marker: None,
                pending_keys: Vec::new(),
                pending_pos: 0,
            };
            documents = fallback_kv_take_batch(&cat, &mut state, batch_size);
            let total: u64 = documents
                .iter()
                .map(|document| {
                    document
                        .to_vec()
                        .map(|bytes| bytes.len() as u64)
                        .unwrap_or(0)
                })
                .sum();
            if limits.limits().check_result(total).is_err() {
                return MongoError::limit_exceeded("result").into_document();
            }
            if fallback_kv_has_more(&state) {
                let id = cursors.insert_fallback_kv(database, name, state);
                return fallback_kv_cursor_reply(database, name, documents, id);
            }
            return cursor_reply(database, name, documents, batch_size, cursors);
        }
    }
    let total: u64 = documents
        .iter()
        .map(|document| document.to_vec().map(|bytes| bytes.len() as u64).unwrap_or(0))
        .sum();
    if limits.limits().check_result(total).is_err() {
        return MongoError::limit_exceeded("result").into_document();
    }
    cursor_reply(database, name, documents, batch_size, cursors)
}

/// Whether `update`'s `u` is the documented fallback `$set: {value: BinData}`.
fn fallback_update_bytes(
    update_doc: &Document,
    model: L3Model,
) -> Result<Vec<u8>, MongoError> {
    if update_doc.len() != 1 || !update_doc.contains_key("$set") {
        let name = update_doc.keys().next().map(String::as_str).unwrap_or("u");
        return Err(fallback_refusal(name, model));
    }
    let set = update_doc.get_document("$set").map_err(|_| {
        fallback_refusal("$set", model)
    })?;
    if set.len() != 1 || !set.contains_key("value") {
        let name = set.keys().next().map(String::as_str).unwrap_or("value");
        return Err(fallback_refusal(name, model));
    }
    match set.get("value") {
        Some(Bson::Binary(binary)) if binary.subtype == bson::spec::BinarySubtype::Generic => {
            Ok(binary.bytes.clone())
        }
        _ => Err(fallback_refusal("value", model)),
    }
}

fn exec_error(error: spacestorage_query::ExecError) -> MongoError {
    match error {
        spacestorage_query::ExecError::Timeout => MongoError::max_time_expired(),
        spacestorage_query::ExecError::NotSupported(name) => {
            MongoError::not_supported(&name)
        }
        other => MongoError::new(2, other.to_string()),
    }
}

fn collection(
    catalog: &SharedCatalog,
    database: &str,
    name: &str,
) -> Result<Option<(ContainerId, L3Model)>, MongoError> {
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    match cat.describe(database, name) {
        Ok(container) => Ok(Some((container.id, container.model))),
        Err(spacestorage_types::TypeError::NotFound) => Ok(None),
        Err(error) => Err(MongoError::new(2, error.to_string())),
    }
}

/// The document bytes with a generated `_id` when the client omitted one.
fn with_generated_id(document: &Document) -> Document {
    if document.contains_key("_id") {
        return document.clone();
    }
    let mut with_id = Document::new();
    with_id.insert("_id", Bson::ObjectId(bson::oid::ObjectId::new()));
    for (key, value) in document {
        with_id.insert(key.clone(), value.clone());
    }
    with_id
}

fn write_error(error: &MongoError, index: usize) -> Bson {
    let mut doc = doc! {
        "index": index as i32,
        "code": error.code,
        "errmsg": error.errmsg.clone(),
        "codeName": error.code_name,
    };
    for (key, value) in &error.extra {
        doc.insert(key.clone(), value.clone());
    }
    Bson::Document(doc)
}

fn check_document(
    limits: &LimitServices,
    key: &str,
    bytes: &[u8],
) -> Result<(), MongoError> {
    if limits.limits().check_key(key.len() as u64).is_err() {
        return Err(MongoError::limit_exceeded("key"));
    }
    if bytes.len() as u64 > document_cap(limits) {
        return Err(MongoError::limit_exceeded("document"));
    }
    Ok(())
}

/// The sidecar and its live definitions, when the collection has indexes.
fn index_state(
    catalog: &ContainerCatalog,
    database: &str,
    name: &str,
) -> Option<(ContainerId, Vec<IndexDef>)> {
    let sidecar = document_scan::index_sidecar(catalog, database, name)?;
    let defs = document_scan::index_defs(catalog, database, name);
    (!defs.is_empty()).then_some((sidecar, defs))
}

fn index_entries(catalog: &ContainerCatalog, sidecar: ContainerId) -> Vec<String> {
    catalog.keys(sidecar).unwrap_or_default()
}

/// A unique index conflict for `document`, ignoring rows this document
/// already owns (an update of the same document is not a conflict).
fn unique_violation(
    entries: &[String],
    def: &IndexDef,
    document: &Document,
    own_document_key: &str,
) -> Option<MongoError> {
    let own_suffix = format!("/{}", hex_lower(own_document_key.as_bytes()));
    for order_key in document_scan::order_keys(def, document) {
        let prefix = format!("k/{}/{}/", def.id_hex(), order_key);
        if !entries
            .iter()
            .any(|entry| entry.starts_with(&prefix) && !entry.ends_with(&own_suffix))
        {
            continue;
        }
        let (field, _) = def.key.first()?;
        let value = document_scan::resolve_path(document, field)
            .cloned()
            .unwrap_or(Bson::Null);
        return Some(MongoError::duplicate_key(&def.name, field, value));
    }
    None
}

/// Write every index entry for one document through the commit path when wired.
async fn write_index_entries_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    database: &str,
    sidecar_name: &str,
    sidecar: ContainerId,
    defs: &[IndexDef],
    document_key: &str,
    document: &Document,
    quorum: &str,
) -> Result<(), MongoError> {
    let mut written: Vec<String> = Vec::new();
    for def in defs {
        for order_key in document_scan::order_keys(def, document) {
            let entry = document_scan::index_entry_key(def, &order_key, document_key);
            if written.iter().any(|existing| existing == &entry) {
                continue;
            }
            if let Some(service) = commit {
                commit_path::commit_bytes(
                    service,
                    database,
                    sidecar_name,
                    entry.as_bytes(),
                    Vec::new(),
                    quorum,
                )
                .await?;
                catalog
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .put_committed(sidecar, entry.as_bytes(), &[], false)
                    .map_err(|error| MongoError::new(2, error.to_string()))?;
            } else {
                return Err(catalog_sync_refused());
            }
            written.push(entry);
        }
    }
    Ok(())
}

async fn remove_index_entries_async(
    catalog: &SharedCatalog,
    commit: Option<&Arc<dyn CommitService>>,
    database: &str,
    sidecar_name: &str,
    sidecar: ContainerId,
    defs: &[IndexDef],
    document_key: &str,
    document: &Document,
    quorum: &str,
) -> Result<(), MongoError> {
    for def in defs {
        for order_key in document_scan::order_keys(def, document) {
            let entry = document_scan::index_entry_key(def, &order_key, document_key);
            if let Some(service) = commit {
                commit_path::commit_delete(
                    service,
                    database,
                    sidecar_name,
                    entry.as_bytes(),
                    quorum,
                )
                .await?;
                catalog
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .delete_applied(sidecar, &entry);
            }
        }
    }
    Ok(())
}

async fn replica_view_for_write(
    commit: Option<&Arc<dyn CommitService>>,
    database: &str,
    name: &str,
) -> Result<spacestorage_commit::ReplicaView, MongoError> {
    match commit {
        Some(service) => commit_path::replica_view_for(service, database, name).await,
        None => Ok(single_node_view()),
    }
}

/// One logical write: unique pre-check, durable commit, projection, indexes.
async fn commit_document_async(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    container: ContainerId,
    key: &str,
    previous: Option<&Document>,
    document: &Document,
    bytes: Vec<u8>,
    quorum: &str,
) -> Result<Option<spacestorage_commit::Committed>, MongoError> {
    {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        let state = index_state(&cat, database, name);
        if let Some((sidecar, defs)) = &state {
            let entries = index_entries(&cat, *sidecar);
            for def in defs.iter().filter(|def| def.unique) {
                if let Some(error) = unique_violation(&entries, def, document, key) {
                    return Err(error);
                }
            }
        }
    }
    let committed = if let Some(ref service) = commit {
        Some(
            commit_path::commit_bytes(service, database, name, key.as_bytes(), bytes.clone(), quorum)
                .await?,
        )
    } else {
        None
    };
    {
        let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        if let Some(ref service) = commit {
            let _ = service;
            cat.put_committed(container, key.as_bytes(), &bytes, false)
                .map_err(|e| MongoError::new(2, e.to_string()))?;
        } else {
            return Err(catalog_sync_refused());
        }
    }
    let sidecar_name = document_scan::index_sidecar_name(name);
    let state = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        index_state(&cat, database, name)
    };
    if let Some((sidecar, defs)) = state {
        if let Some(previous) = previous {
            remove_index_entries_async(
                catalog,
                commit.as_ref(),
                database,
                &sidecar_name,
                sidecar,
                &defs,
                key,
                previous,
                quorum,
            )
            .await?;
        }
        if let Err(error) = write_index_entries_async(
            catalog,
            commit.as_ref(),
            database,
            &sidecar_name,
            sidecar,
            &defs,
            key,
            document,
            quorum,
        )
        .await
        {
            if let Some(ref service) = commit {
                if commit_path::commit_delete(service, database, name, key.as_bytes(), quorum)
                    .await
                    .is_ok()
                {
                    let _ = catalog
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .delete_applied(container, key);
                }
            }
            return Err(error);
        }
    }
    Ok(committed)
}

async fn delete_document_async(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    container: ContainerId,
    key: &str,
    document: &Document,
    quorum: &str,
) -> Result<bool, MongoError> {
    if let Some(ref service) = commit {
        commit_path::commit_delete(service, database, name, key.as_bytes(), quorum).await?;
    }
    let sidecar_name = document_scan::index_sidecar_name(name);
    let (deleted, index_cleanup) = {
        let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        let deleted = if commit.is_some() {
            cat.delete_applied(container, key)
        } else {
            return Err(catalog_sync_refused());
        };
        let index_cleanup = if deleted {
            index_state(&cat, database, name)
        } else {
            None
        };
        (deleted, index_cleanup)
    };
    if let Some((sidecar, defs)) = index_cleanup {
        remove_index_entries_async(
            catalog,
            commit.as_ref(),
            database,
            &sidecar_name,
            sidecar,
            &defs,
            key,
            document,
            quorum,
        )
        .await?;
    }
    Ok(deleted)
}

/// One insert, including the implicit `_id_` guard. Returns the acknowledged
/// `_id` or the error plus the conflicting value.
async fn insert_one(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    source: &Document,
    quorum: &str,
) -> Result<(Bson, Option<spacestorage_commit::Committed>), (MongoError, Option<Bson>)> {
    // Non-document containers store the canonical `{_id, value}` fallback: the
    // catalog width for that model does not carry a BSON document.
    let fallback_container = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.describe(database, name)
            .ok()
            .filter(|container| container.model != L3Model::DocumentStore)
            .map(|container| container.id)
    };
    if let Some(container_id) = fallback_container {
        let (key, bytes) = fallback_write(source).map_err(|error| (error, None))?;
        check_document(limits, &key, &bytes).map_err(|error| (error, None))?;
        let committed = if let Some(ref service) = commit {
            let committed = commit_path::commit_bytes(
                service,
                database,
                name,
                key.as_bytes(),
                bytes.clone(),
                quorum,
            )
            .await
            .map_err(|e| (e, None))?;
            let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
            cat.put_committed(container_id, key.as_bytes(), &bytes, false)
                .map_err(|e| (MongoError::new(2, e.to_string()), None))?;
            Some(committed)
        } else {
            return Err((catalog_sync_refused(), None));
        };
        return Ok((Bson::String(key), committed));
    }
    let document = with_generated_id(source);
    let id = document.get("_id").cloned().unwrap_or(Bson::Null);
    let key = catalog_key_from_id(&id);
    let bytes = document
        .to_vec()
        .map_err(|e| (MongoError::new(2, e.to_string()), Some(id.clone())))?;
    check_document(limits, &key, &bytes).map_err(|e| (e, Some(id.clone())))?;
    let describe_result = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        match cat.describe(database, name) {
            Ok(container) => {
                if container.model != L3Model::DocumentStore {
                    return Err((
                        MongoError::not_supported(&format!(
                            "type:{}",
                            container.model.machine_name()
                        )),
                        Some(id),
                    ));
                }
                Ok(Some(container.id))
            }
            Err(spacestorage_types::TypeError::NotFound) => Ok(None),
            Err(error) => Err((MongoError::new(2, error.to_string()), Some(id.clone()))),
        }
    };
    let container = match describe_result {
        Ok(Some(id)) => id,
        Ok(None) => {
            if let Some(ref service) = commit {
                commit_path::create_committed_container(
                    service,
                    catalog,
                    database,
                    name,
                    L3Model::DocumentStore,
                )
                .await
                .map_err(|e| (e, Some(id.clone())))?
            } else {
                let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
                cat.create(
                    database,
                    name,
                    L3Model::DocumentStore,
                    false,
                    None,
                    StorageModeChoice::Persistent,
                )
                .map_err(|e| (MongoError::new(2, e.to_string()), Some(id.clone())))?
            }
        }
        Err(error) => return Err(error),
    };
    if catalog
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .exists(container, &key)
        .unwrap_or(false)
    {
        return Err((
            MongoError::duplicate_key("_id_", "_id", id.clone()),
            Some(id),
        ));
    }
    let committed = commit_document_async(
        catalog,
        commit,
        database,
        name,
        container,
        &key,
        None,
        &document,
        bytes,
        quorum,
    )
    .await
    .map_err(|e| (e, Some(id.clone())))?;
    Ok((id, committed))
}

/// `insert` command.
pub async fn insert(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    documents: &[Document],
    ordered: bool,
    body: &Document,
) -> Document {
    if documents.len() > MAX_WRITE_BATCH_SIZE {
        return batch_limit_error().into_document();
    }
    let view = match replica_view_for_write(commit.as_ref(), database, name).await {
        Ok(view) => view,
        Err(error) => return error.into_document(),
    };
    let report = match write_concern_report(body, &view) {
        Ok(report) => report,
        Err(error) => return error.into_document(),
    };
    if let Err(error) = journal_guard(catalog, database, name, body) {
        return error.into_document();
    }
    let mut inserted = 0i32;
    let mut inserted_ids = Vec::new();
    let mut errors = Vec::new();
    let mut last_committed = None;
    for (index, document) in documents.iter().enumerate() {
        match insert_one(
            catalog,
            limits,
            commit.clone(),
            database,
            name,
            document,
            &report.quorum,
        )
        .await
        {
            Ok((id, committed)) => {
                inserted += 1;
                inserted_ids.push(id);
                last_committed = committed;
            }
            Err((error, _)) => {
                errors.push(write_error(&error, index));
                if ordered {
                    break;
                }
            }
        }
    }
    let mut reply = doc! { "ok": 1.0f64, "n": inserted };
    if !inserted_ids.is_empty() {
        reply.insert("insertedIds", Bson::Array(inserted_ids));
    }
    if !errors.is_empty() {
        reply.insert("writeErrors", Bson::Array(errors.clone()));
    }
    finish_write_reply(reply, &report, last_committed.as_ref(), &errors)
}

fn query_options(
    body: &Document,
    default_timeout: std::time::Duration,
) -> Result<QueryOptions, MongoError> {
    let mut options = QueryOptions::default();
    if let Some(max_time) = number_i64(body.get("maxTimeMS")) {
        if max_time > 0 {
            options.timeout =
                spacestorage_query::options::Sourced::Query(std::time::Duration::from_millis(
                    max_time as u64,
                ));
        } else {
            // `maxTimeMS: 0` means "no client deadline"; the built-in 30 s
            // default still applies (FR-MDB-045).
            options.timeout = spacestorage_query::options::Sourced::BuiltIn(default_timeout);
        }
    } else {
        options.timeout = spacestorage_query::options::Sourced::BuiltIn(default_timeout);
    }
    match body.get("readConcern") {
        None => {}
        Some(Bson::Document(concern)) => match concern.get("level") {
            None => {}
            Some(Bson::String(level)) => match level.as_str() {
                "local" => {
                    options.quorum_read =
                        spacestorage_query::options::Sourced::Query("ONE".into());
                }
                "majority" => {
                    options.quorum_read =
                        spacestorage_query::options::Sourced::Query("QUORUM".into());
                }
                other => return Err(MongoError::not_supported(other)),
            },
            Some(_) => return Err(MongoError::operator("level")),
        },
        Some(_) => return Err(MongoError::operator("readConcern")),
    }
    Ok(options)
}

fn number_i64(value: Option<&Bson>) -> Option<i64> {
    match value {
        Some(Bson::Int32(v)) => Some(*v as i64),
        Some(Bson::Int64(v)) => Some(*v),
        Some(Bson::Double(v)) => Some(*v as i64),
        _ => None,
    }
}

/// Documents matching `filter`, with their catalog keys.
fn matching_rows(
    catalog: &SharedCatalog,
    database: &str,
    name: &str,
    filter: &Document,
    options: &QueryOptions,
) -> Result<Vec<(String, Document)>, MongoError> {
    let Some((container, model)) = collection(catalog, database, name)? else {
        return Ok(Vec::new());
    };
    if model != L3Model::DocumentStore {
        return Err(MongoError::not_supported(&format!(
            "type:{}",
            model.machine_name()
        )));
    }
    if let Some(value) = lower::id_equality(filter) {
        let key = catalog_key_from_id(value);
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        let Some(bytes) = cat
            .get(container, &key)
            .map_err(|e| MongoError::new(2, e.to_string()))?
        else {
            return Ok(Vec::new());
        };
        let document = Document::from_reader(bytes)
            .map_err(|e| MongoError::new(2, format!("document_decode:{e}")))?;
        // T068: the `_id` fast path applies the same TTL visibility as the
        // scan, so a stale row is never served by key.
        if document_scan::doc_hidden_by_ttl(
            &cat,
            database,
            name,
            &document,
            bson::DateTime::now().timestamp_millis(),
        ) {
            return Ok(Vec::new());
        }
        return Ok(vec![(key, document)]);
    }
    let plan = lower::find_plan(database, name, filter, None, None, None, None)?;
    let engine = PlannerEngine::new(Arc::clone(catalog));
    let rows = engine
        .execute_document_plan(
            database,
            "",
            "mongodb",
            plan,
            options.clone(),
            CancelToken::new(),
        )
        .map_err(exec_error)?;
    Ok(rows
        .into_iter()
        .map(|document| {
            let id = document.get("_id").cloned().unwrap_or(Bson::Null);
            (catalog_key_from_id(&id), document)
        })
        .collect())
}

fn cursor_reply(
    database: &str,
    name: &str,
    rows: Vec<Document>,
    batch_size: usize,
    cursors: &mut CursorMap,
) -> Document {
    let batch_size = batch_size.max(1);
    let namespace = format!("{database}.{name}");
    if rows.len() <= batch_size {
        return doc! {
            "ok": 1.0f64,
            "cursor": {
                "id": 0i64,
                "ns": namespace,
                "firstBatch": Bson::Array(rows.into_iter().map(Bson::Document).collect::<Vec<_>>()),
            },
        };
    }
    let first: Vec<Bson> = rows
        .iter()
        .take(batch_size)
        .cloned()
        .map(Bson::Document)
        .collect();
    let rest: Vec<Document> = rows.into_iter().skip(batch_size).collect();
    let id = cursors.insert(database, name, rest);
    doc! {
        "ok": 1.0f64,
        "cursor": {
            "id": id,
            "ns": namespace,
            "firstBatch": Bson::Array(first),
        },
    }
}

fn wants_quorum_read(options: &QueryOptions) -> bool {
    matches!(
        &options.quorum_read,
        spacestorage_query::options::Sourced::Query(level)
            if level.eq_ignore_ascii_case("quorum")
    )
}

/// `find` command.
pub async fn find(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    body: &Document,
    cursors: &mut CursorMap,
    default_timeout: std::time::Duration,
) -> Document {
    let batch_size = number_i64(body.get("batchSize")).unwrap_or(101).max(1) as usize;
    if let Some(field) = ["tailable", "awaitData"]
        .iter()
        .find(|field| body.contains_key(**field))
    {
        return MongoError::not_supported(field).into_document();
    }
    match collection(catalog, database, name) {
        Ok(Some((container, model))) if model != L3Model::DocumentStore => {
            return fallback_find(
                catalog, limits, database, name, model, container, body, cursors,
            );
        }
        Ok(_) => {}
        Err(error) => return error.into_document(),
    }
    if collection(catalog, database, name).ok().flatten().is_none() {
        return cursor_reply(database, name, Vec::new(), batch_size, cursors);
    }
    let filter = body
        .get_document("filter")
        .cloned()
        .unwrap_or_default();
    let sort = body.get_document("sort").ok();
    let projection = body.get_document("projection").ok();
    let skip = number_i64(body.get("skip"));
    let limit = number_i64(body.get("limit"));
    let options = match query_options(body, default_timeout) {
        Ok(options) => options,
        Err(error) => return error.into_document(),
    };
    if wants_quorum_read(&options) {
        if let (Some(service), Some(id)) = (&commit, lower::id_equality(&filter)) {
            let key = catalog_key_from_id(&id);
            use spacestorage_placement::QuorumLevel;
            match commit_path::read_point_bytes(
                service,
                database,
                name,
                key.as_bytes(),
                QuorumLevel::Quorum,
            )
            .await
            {
                Ok(Some(bytes)) => {
                    let document = match Document::from_reader(&bytes[..]) {
                        Ok(document) => document,
                        Err(error) => return MongoError::new(2, error.to_string()).into_document(),
                    };
                    return cursor_reply(database, name, vec![document], batch_size, cursors);
                }
                Ok(None) => {
                    return cursor_reply(database, name, Vec::new(), batch_size, cursors);
                }
                Err(error) => return error.into_document(),
            }
        }
    }
    let plan = match lower::find_plan(
        database,
        name,
        &filter,
        sort,
        skip,
        limit,
        projection,
    ) {
        Ok(plan) => plan,
        Err(error) => return error.into_document(),
    };
    let engine = PlannerEngine::new(Arc::clone(catalog));
    match engine.execute_document_find_page(
        database,
        "",
        "mongodb",
        plan.clone(),
        options.clone(),
        CancelToken::new(),
        batch_size,
        limits.limits().max_result,
    ) {
        Ok(Some(page)) => {
            // `Limits::check_result` never truncates: an oversize result is a
            // named refusal even when only the first batch was requested.
            if limits.limits().check_result(page.total_bytes).is_err() {
                return MongoError::limit_exceeded("result").into_document();
            }
            return lazy_cursor_reply(database, name, page, cursors);
        }
        Ok(None) => {
            // INV-006: a live find that cannot page must not fall back to
            // materializing the full matching set.
            return MongoError::not_supported("find_page_shape").into_document();
        }
        Err(error) => return exec_error(error).into_document(),
    }
}

fn lazy_cursor_reply(
    database: &str,
    name: &str,
    page: document_scan::FindFirstPage,
    cursors: &mut CursorMap,
) -> Document {
    let namespace = format!("{database}.{name}");
    let id = match page.continuation {
        Some(continuation) => cursors.insert_lazy(database, name, continuation),
        None => 0i64,
    };
    doc! {
        "ok": 1.0f64,
        "cursor": {
            "id": id,
            "ns": namespace,
            "firstBatch": Bson::Array(
                page.rows.into_iter().map(Bson::Document).collect::<Vec<_>>()
            ),
        },
    }
}

/// `update` command. Returns `(matched, modified, upserted)` counters plus
/// write errors.
pub async fn update(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    updates: &[Document],
    ordered: bool,
    body: &Document,
) -> Document {
    if updates.len() > MAX_WRITE_BATCH_SIZE {
        return batch_limit_error().into_document();
    }
    let view = match replica_view_for_write(commit.as_ref(), database, name).await {
        Ok(view) => view,
        Err(error) => return error.into_document(),
    };
    let report = match write_concern_report(body, &view) {
        Ok(report) => report,
        Err(error) => return error.into_document(),
    };
    if let Err(error) = journal_guard(catalog, database, name, body) {
        return error.into_document();
    }
    let mut options = QueryOptions::default();
    apply_quorum(&mut options, &report);
    let mut matched = 0i32;
    let mut modified = 0i32;
    let mut upserted = Vec::new();
    let mut errors = Vec::new();
    for (index, spec) in updates.iter().enumerate() {
        match update_spec(
            catalog,
            limits,
            commit.clone(),
            database,
            name,
            spec,
            index,
            &options,
            &report.quorum,
        )
        .await
        {
            Ok((n, m, up)) => {
                // An inserting upsert counts as one matched document in the
                // command reply (`n`), while `nModified` stays 0 (MongoDB).
                matched += if up.is_some() { 1 } else { n };
                modified += m;
                if let Some(id) = up {
                    upserted.push(doc! {"index": index as i32, "_id": id});
                }
            }
            Err(error) => {
                errors.push(write_error(&error, index));
                if ordered {
                    break;
                }
            }
        }
    }
    let mut reply = doc! {
        "ok": 1.0f64,
        "n": matched,
        "nModified": modified,
    };
    if !upserted.is_empty() {
        reply.insert(
            "upserted",
            Bson::Array(upserted.into_iter().map(Bson::Document).collect::<Vec<_>>()),
        );
    }
    if !errors.is_empty() {
        reply.insert("writeErrors", Bson::Array(errors.clone()));
    }
    finish_write_reply(reply, &report, None, &errors)
}

#[allow(clippy::type_complexity)]
async fn update_spec(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    spec: &Document,
    _index: usize,
    options: &QueryOptions,
    quorum: &str,
) -> Result<(i32, i32, Option<Bson>), MongoError> {
    let filter = spec.get_document("q").cloned().unwrap_or_default();
    let Some(update_doc) = spec.get_document("u").ok() else {
        return Err(MongoError::operator("update"));
    };
    if let Some((container, model)) = collection(catalog, database, name)? {
        if model != L3Model::DocumentStore {
            let upsert = spec.get_bool("upsert").unwrap_or(false);
            return fallback_update_spec(
                catalog,
                limits,
                commit.clone(),
                database,
                name,
                container,
                model,
                &filter,
                update_doc,
                upsert,
                quorum,
            )
            .await;
        }
    }
    update::validate_update(update_doc)?;
    let multi = spec.get_bool("multi").unwrap_or(false);
    let upsert = spec.get_bool("upsert").unwrap_or(false);
    if multi && update::is_replacement(update_doc) {
        return Err(MongoError::operator("multi"));
    }
    let mut rows = matching_rows(catalog, database, name, &filter, options)?;
    if !multi {
        rows.truncate(1);
    }
    if rows.is_empty() {
        if !upsert {
            return Ok((0, 0, None));
        }
        let id =
            upsert_document(catalog, limits, commit.clone(), database, name, &filter, update_doc, quorum)
                .await?;
        return Ok((0, 0, Some(id)));
    }
    let Some((container, _)) = collection(catalog, database, name)? else {
        return Ok((0, 0, None));
    };
    let mut modified = 0i32;
    for (key, document) in &rows {
        let mut updated = document.clone();
        update::apply_update(&mut updated, update_doc)?;
        let bytes = updated
            .to_vec()
            .map_err(|e| MongoError::new(2, e.to_string()))?;
        check_document(limits, key, &bytes)?;
        let changed = bytes
            != document
                .to_vec()
                .map_err(|e| MongoError::new(2, e.to_string()))?;
        commit_document_async(
            catalog,
            commit.clone(),
            database,
            name,
            container,
            key,
            Some(document),
            &updated,
            bytes,
            quorum,
        )
        .await?;
        if changed {
            modified += 1;
        }
    }
    Ok((rows.len() as i32, modified, None))
}

async fn upsert_document(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    filter: &Document,
    update_doc: &Document,
    quorum: &str,
) -> Result<Bson, MongoError> {
    let mut document = if update::is_replacement(update_doc) {
        let mut replacement = update_doc.clone();
        if let Some(id) = lower::id_equality(filter) {
            if !replacement.contains_key("_id") {
                let mut with_id = Document::new();
                with_id.insert("_id", id.clone());
                for (key, value) in replacement {
                    with_id.insert(key, value);
                }
                replacement = with_id;
            }
        }
        replacement
    } else {
        let mut base = update::upsert_base(filter);
        update::apply_update(&mut base, update_doc)?;
        base
    };
    if !document.contains_key("_id") {
        document = with_generated_id(&document);
    }
    let key = document.get("_id").cloned().unwrap_or(Bson::Null);
    insert_one(
        catalog,
        limits,
        commit,
        database,
        name,
        &document,
        quorum,
    )
    .await
    .map_err(|(error, _)| error)?;
    Ok(key)
}

/// `delete` command.
pub async fn delete(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    deletes: &[Document],
    ordered: bool,
    body: &Document,
) -> Document {
    if deletes.len() > MAX_WRITE_BATCH_SIZE {
        return batch_limit_error().into_document();
    }
    let view = match replica_view_for_write(commit.as_ref(), database, name).await {
        Ok(view) => view,
        Err(error) => return error.into_document(),
    };
    let report = match write_concern_report(body, &view) {
        Ok(report) => report,
        Err(error) => return error.into_document(),
    };
    if let Err(error) = journal_guard(catalog, database, name, body) {
        return error.into_document();
    }
    let mut options = QueryOptions::default();
    apply_quorum(&mut options, &report);
    let mut deleted = 0i32;
    let mut errors = Vec::new();
    for (index, spec) in deletes.iter().enumerate() {
        match delete_spec(
            catalog,
            commit.clone(),
            database,
            name,
            spec,
            &options,
            &report.quorum,
        )
        .await
        {
            Ok(n) => deleted += n,
            Err(error) => {
                errors.push(write_error(&error, index));
                if ordered {
                    break;
                }
            }
        }
    }
    let mut reply = doc! { "ok": 1.0f64, "n": deleted };
    if !errors.is_empty() {
        reply.insert("writeErrors", Bson::Array(errors.clone()));
    }
    finish_write_reply(reply, &report, None, &errors)
}

/// Fallback `update`: only `{_id: <key>}` and `$set: {value: BinData}`.
async fn fallback_update_spec(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    container: ContainerId,
    model: L3Model,
    filter: &Document,
    update_doc: &Document,
    upsert: bool,
    quorum: &str,
) -> Result<(i32, i32, Option<Bson>), MongoError> {
    let Some(key) = fallback_id_filter(filter, model)? else {
        return Err(fallback_refusal("filter", model));
    };
    let bytes = fallback_update_bytes(update_doc, model)?;
    check_document(limits, &key, &bytes)?;
    let exists = catalog
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .exists(container, &key)
        .unwrap_or(false);
    if !exists && !upsert {
        return Ok((0, 0, None));
    }
    if let Some(ref service) = commit {
        commit_path::commit_bytes(service, database, name, key.as_bytes(), bytes.clone(), quorum)
            .await?;
        let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        cat.put_committed(container, key.as_bytes(), &bytes, false)
            .map_err(|error| MongoError::new(2, error.to_string()))?;
    } else {
        return Err(catalog_sync_refused());
    }
    if exists {
        Ok((1, 1, None))
    } else {
        Ok((0, 0, Some(Bson::String(key))))
    }
}

async fn delete_spec(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    spec: &Document,
    options: &QueryOptions,
    quorum: &str,
) -> Result<i32, MongoError> {
    let filter = spec.get_document("q").cloned().unwrap_or_default();
    let limit = number_i64(spec.get("limit")).unwrap_or(0);
    let Some((container, model)) = collection(catalog, database, name)? else {
        return Ok(0);
    };
    if model != L3Model::DocumentStore {
        let Some(key) = fallback_id_filter(&filter, model)? else {
            return Err(fallback_refusal("filter", model));
        };
        if let Some(ref service) = commit {
            commit_path::commit_delete(service, database, name, key.as_bytes(), quorum).await?;
            let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
            let deleted = cat.delete_applied(container, &key);
            return Ok(if deleted { 1 } else { 0 });
        }
        return Err(catalog_sync_refused());
    }
    let mut rows = matching_rows(catalog, database, name, &filter, options)?;
    if limit == 1 {
        rows.truncate(1);
    }
    let mut deleted = 0i32;
    for (key, document) in rows {
        if delete_document_async(
            catalog,
            commit.clone(),
            database,
            name,
            container,
            &key,
            &document,
            quorum,
        )
        .await?
        {
            deleted += 1;
        }
    }
    Ok(deleted)
}

fn documents_result_bytes(rows: &[Document]) -> u64 {
    rows.iter()
        .map(|row| row.to_vec().map(|bytes| bytes.len() as u64).unwrap_or(0))
        .sum()
}

/// `getMore`: the next batch of a live connection-local cursor. A cursor that
/// belongs to another namespace is an authorization failure (data-model §6).
pub fn get_more(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    database: &str,
    name: &str,
    body: &Document,
    cursors: &mut CursorMap,
) -> Document {
    let id = number_i64(body.get("getMore")).unwrap_or(0);
    let batch = number_i64(body.get("batchSize")).unwrap_or(101).max(1);
    let Some(cursor) = cursors.get(id) else {
        return MongoError::cursor_not_found(id).into_document();
    };
    if cursor.namespace != database || cursor.collection != name {
        return MongoError::unauthorized(database).into_document();
    }
    if cursor.fallback_kv.is_some() {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        let Some(state) = cursors
            .get_mut(id)
            .and_then(|cursor| cursor.fallback_kv.as_mut())
        else {
            return MongoError::cursor_not_found(id).into_document();
        };
        let mut trial = state.clone();
        let rows = fallback_kv_take_batch(&cat, &mut trial, batch as usize);
        if limits
            .limits()
            .check_result(documents_result_bytes(&rows))
            .is_err()
        {
            return MongoError::limit_exceeded("result").into_document();
        }
        *state = trial;
        let has_more = fallback_kv_has_more(state);
        if !has_more {
            cursors.remove(id);
        }
        return doc! {
            "ok": 1.0f64,
            "cursor": {
                "id": if has_more { id } else { 0i64 },
                "ns": format!("{database}.{name}"),
                "nextBatch": Bson::Array(
                    rows.into_iter().map(Bson::Document).collect::<Vec<_>>()
                ),
            },
        };
    }
    let is_lazy = cursor.lazy.is_some();
    if is_lazy {
        let result = match cursors.get_mut(id).and_then(|cursor| cursor.lazy.as_mut()) {
            Some(continuation) => {
                let mut trial = continuation.clone();
                document_scan::continue_find_page(&mut trial, catalog, batch as usize)
                    .map(|(rows, has_more)| (rows, has_more, trial))
            }
            None => Err(spacestorage_query::ExecError::Msg("cursor_state".into())),
        };
        return match result {
            Ok((rows, has_more, trial)) => {
                if limits
                    .limits()
                    .check_result(documents_result_bytes(&rows))
                    .is_err()
                {
                    return MongoError::limit_exceeded("result").into_document();
                }
                if let Some(continuation) = cursors.get_mut(id).and_then(|c| c.lazy.as_mut()) {
                    *continuation = trial;
                }
                if !has_more {
                    cursors.remove(id);
                }
                doc! {
                    "ok": 1.0f64,
                    "cursor": {
                        "id": if has_more { id } else { 0i64 },
                        "ns": format!("{database}.{name}"),
                        "nextBatch": Bson::Array(
                            rows.into_iter().map(Bson::Document).collect::<Vec<_>>()
                        ),
                    },
                }
            }
            Err(error) => {
                cursors.remove(id);
                exec_error(error).into_document()
            }
        };
    }
    if let Some(cursor) = cursors.get(id) {
        let end = (cursor.pos + batch as usize).min(cursor.rows.len());
        if limits
            .limits()
            .check_result(documents_result_bytes(&cursor.rows[cursor.pos..end]))
            .is_err()
        {
            return MongoError::limit_exceeded("result").into_document();
        }
    }
    match cursors.take(id, batch as usize) {
        Ok((rows, exhausted)) => doc! {
            "ok": 1.0f64,
            "cursor": {
                "id": if exhausted { 0i64 } else { id },
                "ns": format!("{database}.{name}"),
                "nextBatch": Bson::Array(
                    rows.into_iter().map(Bson::Document).collect::<Vec<_>>()
                ),
            },
        },
        Err(error) => error.into_document(),
    }
}

/// `killCursors`: drop the named ids that belong to this connection and
/// namespace. An unknown id is `{ok: 1}` and is not listed in `cursorsKilled`.
pub fn kill_cursors(
    database: &str,
    name: &str,
    body: &Document,
    cursors: &mut CursorMap,
) -> Document {
    let requested: Vec<i64> = body
        .get_array("cursors")
        .map(|items| items.iter().filter_map(|v| number_i64(Some(v))).collect())
        .unwrap_or_default();
    let owned: Vec<i64> = requested
        .iter()
        .copied()
        .filter(|id| {
            cursors
                .get(*id)
                .map(|cursor| cursor.namespace == database && cursor.collection == name)
                .unwrap_or(false)
        })
        .collect();
    let killed = cursors.kill(&owned);
    let not_found: Vec<Bson> = requested
        .iter()
        .filter(|id| !killed.contains(id))
        .map(|id| Bson::Int64(*id))
        .collect();
    doc! {
        "ok": 1.0f64,
        "cursorsKilled": Bson::Array(killed.into_iter().map(Bson::Int64).collect()),
        "cursorsNotFound": Bson::Array(not_found),
        "cursorsAlive": Bson::Array(Vec::<Bson>::new()),
        "cursorsUnknown": Bson::Array(Vec::<Bson>::new()),
    }
}

/// `bulkWrite` command (`MongoDB 5.0+` shape).
pub async fn bulk_write(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    operations: &[Document],
    ordered: bool,
    body: &Document,
) -> Document {
    if operations.len() > MAX_WRITE_BATCH_SIZE {
        return batch_limit_error().into_document();
    }
    let view = match replica_view_for_write(commit.as_ref(), database, name).await {
        Ok(view) => view,
        Err(error) => return error.into_document(),
    };
    let report = match write_concern_report(body, &view) {
        Ok(report) => report,
        Err(error) => return error.into_document(),
    };
    if let Err(error) = journal_guard(catalog, database, name, body) {
        return error.into_document();
    }
    let mut options = QueryOptions::default();
    apply_quorum(&mut options, &report);
    // An unsupported operation type refuses the whole batch before execution.
    for operation in operations {
        let Some((kind, _)) = operation.iter().next() else {
            return MongoError::operator("bulkWrite").into_document();
        };
        if !matches!(
            kind.as_str(),
            "insertOne" | "updateOne" | "updateMany" | "deleteOne" | "deleteMany"
        ) {
            return MongoError::not_supported(kind).into_document();
        }
    }
    let mut counters = BulkCounters::default();
    let mut errors = Vec::new();
    for (index, operation) in operations.iter().enumerate() {
        let (kind, argument) = operation.iter().next().expect("checked above");
        let Some(argument) = argument.as_document() else {
            errors.push(write_error(&MongoError::operator(kind), index));
            if ordered {
                break;
            }
            continue;
        };
        let result: Result<(), MongoError> = match kind.as_str() {
            "insertOne" => match argument.get_document("document") {
                Err(_) => Err(MongoError::operator("insertOne")),
                Ok(document) => match insert_one(
                    catalog,
                    limits,
                    commit.clone(),
                    database,
                    name,
                    document,
                    &report.quorum,
                )
                .await
                {
                    Ok((id, _committed)) => {
                        counters.inserted += 1;
                        counters.inserted_ids.push(id);
                        Ok(())
                    }
                    Err((error, _)) => Err(error),
                },
            },
            "updateOne" | "updateMany" => match bulk_update(
                catalog,
                limits,
                commit.clone(),
                database,
                name,
                argument,
                kind == "updateMany",
                &options,
                &report.quorum,
            )
            .await
            {
                Ok((matched, modified, upserted)) => {
                    counters.matched += matched;
                    counters.modified += modified;
                    if let Some(id) = upserted {
                        counters.upserted += 1;
                        counters.upserted_ids.push((index, id));
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            },
            "deleteOne" | "deleteMany" => match bulk_delete(
                catalog,
                commit.clone(),
                database,
                name,
                argument,
                kind == "deleteMany",
                &options,
                &report.quorum,
            )
            .await
            {
                Ok(deleted) => {
                    counters.deleted += deleted;
                    Ok(())
                }
                Err(error) => Err(error),
            },
            _ => unreachable!("checked above"),
        };
        if let Err(error) = result {
            errors.push(write_error(&error, index));
            if ordered {
                break;
            }
        }
    }
    let mut reply = doc! {
        "ok": 1.0f64,
        "nInserted": counters.inserted,
        "nMatched": counters.matched,
        "nModified": counters.modified,
        "nDeleted": counters.deleted,
        "nUpserted": counters.upserted,
    };
    if !counters.upserted_ids.is_empty() {
        reply.insert(
            "upserted",
            Bson::Array(
                counters
                    .upserted_ids
                    .into_iter()
                    .map(|(index, id)| Bson::Document(doc! {"index": index as i32, "_id": id}))
                    .collect(),
            ),
        );
    }
    if let Some(first) = counters.inserted_ids.first() {
        reply.insert("insertedId", first.clone());
    }
    if !errors.is_empty() {
        reply.insert("writeErrors", Bson::Array(errors.clone()));
    }
    finish_write_reply(reply, &report, None, &errors)
}

#[derive(Default)]
struct BulkCounters {
    inserted: i32,
    matched: i32,
    modified: i32,
    deleted: i32,
    upserted: i32,
    inserted_ids: Vec<Bson>,
    upserted_ids: Vec<(usize, Bson)>,
}

async fn bulk_update(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    argument: &Document,
    multi: bool,
    options: &QueryOptions,
    quorum: &str,
) -> Result<(i32, i32, Option<Bson>), MongoError> {
    let filter = argument.get_document("filter").cloned().unwrap_or_default();
    let update_doc = argument
        .get_document("update")
        .map_err(|_| MongoError::operator("update"))?;
    update::validate_update(update_doc)?;
    if multi && update::is_replacement(update_doc) {
        return Err(MongoError::operator("multi"));
    }
    let upsert = argument.get_bool("upsert").unwrap_or(false);
    let mut rows = matching_rows(catalog, database, name, &filter, options)?;
    if !multi {
        rows.truncate(1);
    }
    if rows.is_empty() {
        if !upsert {
            return Ok((0, 0, None));
        }
        let id = upsert_document(
            catalog,
            limits,
            commit.clone(),
            database,
            name,
            &filter,
            update_doc,
            quorum,
        )
        .await?;
        return Ok((0, 0, Some(id)));
    }
    let Some((container, _)) = collection(catalog, database, name)? else {
        return Ok((0, 0, None));
    };
    let mut modified = 0i32;
    for (key, document) in &rows {
        let mut updated = document.clone();
        update::apply_update(&mut updated, update_doc)?;
        let bytes = updated
            .to_vec()
            .map_err(|e| MongoError::new(2, e.to_string()))?;
        let changed = bytes
            != document
                .to_vec()
                .map_err(|e| MongoError::new(2, e.to_string()))?;
        commit_document_async(
            catalog,
            commit.clone(),
            database,
            name,
            container,
            key,
            Some(document),
            &updated,
            bytes,
            quorum,
        )
        .await?;
        if changed {
            modified += 1;
        }
    }
    Ok((rows.len() as i32, modified, None))
}

async fn bulk_delete(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    argument: &Document,
    multi: bool,
    options: &QueryOptions,
    quorum: &str,
) -> Result<i32, MongoError> {
    let filter = argument.get_document("filter").cloned().unwrap_or_default();
    let Some((container, _)) = collection(catalog, database, name)? else {
        return Ok(0);
    };
    let mut rows = matching_rows(catalog, database, name, &filter, options)?;
    if !multi {
        rows.truncate(1);
    }
    let mut deleted = 0i32;
    for (key, document) in rows {
        if delete_document_async(
            catalog,
            commit.clone(),
            database,
            name,
            container,
            &key,
            &document,
            quorum,
        )
        .await?
        {
            deleted += 1;
        }
    }
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// Indexes (US4): createIndexes / listIndexes / dropIndexes
// ---------------------------------------------------------------------------

/// One validated `createIndexes` specification.
struct IndexSpec {
    def: IndexDef,
}

fn index_direction(value: &Bson) -> Result<bool, MongoError> {
    match value {
        Bson::Int32(1) | Bson::Int64(1) => Ok(false),
        Bson::Int32(-1) | Bson::Int64(-1) => Ok(true),
        Bson::Double(v) if *v == 1.0 => Ok(false),
        Bson::Double(v) if *v == -1.0 => Ok(true),
        // A key value that names an index kind (`2dsphere`, `text`, `hashed`,
        // `wildcard`, …) is refused by that name before anything is written.
        Bson::String(name) => Err(MongoError::not_supported(name)),
        Bson::Int32(n) => Err(MongoError::not_supported(&n.to_string())),
        Bson::Int64(n) => Err(MongoError::not_supported(&n.to_string())),
        Bson::Double(n) => Err(MongoError::not_supported(&n.to_string())),
        other => Err(MongoError::not_supported(&format!("{other:?}"))),
    }
}

fn default_index_name(key: &[(String, bool)]) -> String {
    key.iter()
        .map(|(field, descending)| format!("{field}_{}", if *descending { -1 } else { 1 }))
        .collect::<Vec<_>>()
        .join("_")
}

fn parse_index_spec(spec: &Document) -> Result<IndexSpec, MongoError> {
    let key_document = spec
        .get_document("key")
        .map_err(|_| MongoError::operator("createIndexes"))?;
    if key_document.is_empty() {
        return Err(MongoError::operator("createIndexes"));
    }
    let mut key = Vec::new();
    for (field, direction) in key_document {
        key.push((field.clone(), index_direction(direction)?));
    }
    // Refused options are named before any definition row exists.
    for option in ["partialFilterExpression", "collation", "wildcardProjection"] {
        if spec.contains_key(option) {
            return Err(MongoError::not_supported(option));
        }
    }
    let expire_after_seconds = match spec.get("expireAfterSeconds") {
        None => None,
        Some(value) => {
            let seconds = number_i64(Some(value))
                .filter(|seconds| *seconds >= 0)
                .ok_or_else(|| MongoError::not_supported("expireAfterSeconds"))?;
            if key.len() != 1 {
                return Err(MongoError::not_supported("expireAfterSeconds"));
            }
            Some(seconds)
        }
    };
    let name = spec
        .get_str("name")
        .map(|name| name.to_string())
        .unwrap_or_else(|_| default_index_name(&key));
    Ok(IndexSpec {
        def: IndexDef {
            name,
            key,
            unique: spec.get_bool("unique").unwrap_or(false),
            expire_after_seconds,
        },
    })
}

fn index_definition_document(def: &IndexDef) -> Document {
    let mut key = Document::new();
    for (field, descending) in &def.key {
        key.insert(field.clone(), Bson::Int32(if *descending { -1 } else { 1 }));
    }
    let mut document = doc! {
        "name": def.name.clone(),
        "key": Bson::Document(key),
        "unique": def.unique,
    };
    if let Some(seconds) = def.expire_after_seconds {
        document.insert("expireAfterSeconds", Bson::Int64(seconds));
    }
    document
}

fn same_index(left: &IndexDef, right: &IndexDef) -> bool {
    left.key == right.key
        && left.unique == right.unique
        && left.expire_after_seconds == right.expire_after_seconds
}

/// `createIndexes`: validate the whole batch first, then create the sidecar,
/// write definitions and backfill entries through the commit path when wired.
pub async fn create_indexes(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    body: &Document,
    quorum: &str,
) -> Document {
    let Some((_, model)) = (match collection(catalog, database, name) {
        Ok(found) => found,
        Err(error) => return error.into_document(),
    }) else {
        return MongoError::namespace_not_found(&format!("{database}.{name}")).into_document();
    };
    if model != L3Model::DocumentStore {
        return MongoError::not_supported("createIndexes").into_document();
    }
    let Some(indexes) = body.get_array("indexes").ok() else {
        return MongoError::operator("indexes").into_document();
    };
    let mut specs = Vec::with_capacity(indexes.len());
    for item in indexes {
        let Some(spec) = item.as_document() else {
            return MongoError::operator("indexes").into_document();
        };
        match parse_index_spec(spec) {
            Ok(spec) => specs.push(spec),
            Err(error) => return error.into_document(),
        }
    }

    let (container, existing) = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        let Some(container) = cat.describe(database, name).ok().map(|c| c.id) else {
            return MongoError::namespace_not_found(&format!("{database}.{name}")).into_document();
        };
        let existing = document_scan::index_defs(&cat, database, name);
        (container, existing)
    };
    let num_before = existing.len() + 1;
    let mut pending = Vec::new();
    for spec in specs {
        if let Some(current) = existing.iter().find(|def| def.name == spec.def.name) {
            if same_index(current, &spec.def) {
                continue;
            }
            return MongoError::new(85, format!("index_already_exists:{}", spec.def.name))
                .into_document();
        }
        pending.push(spec);
    }
    if pending.is_empty() {
        return doc! {
            "ok": 1.0f64,
            "numIndexesBefore": num_before as i32,
            "numIndexesAfter": num_before as i32,
            "createdCollectionAutomatically": false,
            "note": "all indexes already exist",
        };
    }

    let sidecar_name = document_scan::index_sidecar_name(name);
    let sidecar = {
        let existing_sidecar = catalog
            .read()
            .unwrap_or_else(|e| e.into_inner());
        document_scan::index_sidecar(&existing_sidecar, database, name)
    };
    let sidecar = if let Some(id) = sidecar {
        id
    } else if let Some(ref service) = commit {
        match commit_path::create_committed_container(
            service,
            catalog,
            database,
            &sidecar_name,
            L3Model::KvStore,
        )
        .await
        {
            Ok(id) => id,
            Err(error) => return error.into_document(),
        }
    } else {
        return catalog_sync_refused().into_document();
    };

    // Backfill rows are read before the definition is written so a unique
    // constraint over existing duplicates fails without leaving an index.
    let documents: Vec<(String, Document)> = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        let mut documents = Vec::new();
        for key in cat.keys(container).unwrap_or_default() {
            let Ok(Some(raw)) = cat.get(container, &key) else {
                continue;
            };
            if let Ok(document) = Document::from_reader(raw) {
                documents.push((key, document));
            }
        }
        documents
    };
    for spec in &pending {
        if !spec.def.unique {
            continue;
        }
        let mut owners: Vec<(String, String)> = Vec::new();
        for (key, document) in &documents {
            for order_key in document_scan::order_keys(&spec.def, document) {
                if let Some((_, owner)) = owners.iter().find(|(existing, _)| existing == &order_key)
                {
                    if owner != key {
                        let (field, _) = spec.def.key.first().expect("non-empty key");
                        let value = document_scan::resolve_path(document, field)
                            .cloned()
                            .unwrap_or(Bson::Null);
                        return MongoError::duplicate_key(&spec.def.name, field, value)
                            .into_document();
                    }
                } else {
                    owners.push((order_key, key.clone()));
                }
            }
        }
    }

    for spec in &pending {
        let bytes = index_definition_document(&spec.def)
            .to_vec()
            .unwrap_or_default();
        let def_key = spec.def.def_key();
        if let Some(ref service) = commit {
            if let Err(error) = commit_path::commit_bytes(
                service,
                database,
                &sidecar_name,
                def_key.as_bytes(),
                bytes.clone(),
                quorum,
            )
            .await
            {
                return error.into_document();
            }
            if let Err(error) = catalog
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .put_committed(sidecar, def_key.as_bytes(), &bytes, false)
            {
                return MongoError::new(2, error.to_string()).into_document();
            }
        } else {
            return catalog_sync_refused().into_document();
        }
        for (key, document) in &documents {
            if let Err(error) = write_index_entries_async(
                catalog,
                commit.as_ref(),
                database,
                &sidecar_name,
                sidecar,
                std::slice::from_ref(&spec.def),
                key,
                document,
                quorum,
            )
            .await
            {
                return error.into_document();
            }
        }
    }
    let num_after = num_before + pending.len();
    doc! {
        "ok": 1.0f64,
        "numIndexesBefore": num_before as i32,
        "numIndexesAfter": num_after as i32,
        "createdCollectionAutomatically": false,
    }
}

/// `listIndexes`: the `__def/` rows plus the synthesized `_id_` index.
pub fn list_indexes(catalog: &SharedCatalog, database: &str, name: &str) -> Document {
    let Some((_, model)) = (match collection(catalog, database, name) {
        Ok(found) => found,
        Err(error) => return error.into_document(),
    }) else {
        return MongoError::namespace_not_found(&format!("{database}.{name}")).into_document();
    };
    if model != L3Model::DocumentStore {
        return MongoError::not_supported(&format!("type:{}", model.machine_name()))
            .into_document();
    }
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let mut batch = vec![Bson::Document(doc! {
        "v": 2i32,
        "key": {"_id": 1i32},
        "name": "_id_",
        "unique": true,
    })];
    for def in document_scan::index_defs(&cat, database, name) {
        batch.push(Bson::Document(index_definition_document(&def)));
    }
    doc! {
        "ok": 1.0f64,
        "cursor": {
            "id": 0i64,
            "ns": format!("{database}.{name}"),
            "firstBatch": Bson::Array(batch),
        },
    }
}

/// `dropIndexes`: one name, a list, or `*`. The implicit `_id_` is never
/// droppable.
pub async fn drop_indexes(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    body: &Document,
    quorum: &str,
) -> Document {
    let Some((_, model)) = (match collection(catalog, database, name) {
        Ok(found) => found,
        Err(error) => return error.into_document(),
    }) else {
        return MongoError::namespace_not_found(&format!("{database}.{name}")).into_document();
    };
    if model != L3Model::DocumentStore {
        return MongoError::not_supported(&format!("type:{}", model.machine_name()))
            .into_document();
    }
    let requested: Vec<String> = match body.get("index") {
        Some(Bson::String(index)) => vec![index.clone()],
        Some(Bson::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(|text| text.to_string()))
            .collect(),
        _ => return MongoError::operator("index").into_document(),
    };
    if requested.iter().any(|index| index == "_id_") {
        return MongoError::new(72, "cannot_drop:_id_").into_document();
    }
    let sidecar_name = document_scan::index_sidecar_name(name);
    let (num_before, sidecar, deletes) = {
        let cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        let defs = document_scan::index_defs(&cat, database, name);
        let num_before = defs.len() + 1;
        let drop_all = requested.iter().any(|index| index == "*");
        let chosen: Vec<IndexDef> = if drop_all {
            defs.clone()
        } else {
            let mut chosen = Vec::new();
            for index in &requested {
                match defs.iter().find(|def| &def.name == index) {
                    Some(def) => chosen.push(def.clone()),
                    None => {
                        return MongoError::new(27, format!("index_not_found:{index}"))
                            .into_document()
                    }
                }
            }
            chosen
        };
        let sidecar = document_scan::index_sidecar(&cat, database, name);
        let mut deletes: Vec<String> = Vec::new();
        if let Some(sidecar) = sidecar {
            for def in &chosen {
                deletes.push(def.def_key());
                let prefix = format!("k/{}/", def.id_hex());
                deletes.extend(
                    cat.keys(sidecar)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|entry| entry.starts_with(&prefix)),
                );
            }
        }
        (num_before, sidecar, deletes)
    };
    if let Some(sidecar) = sidecar {
        if let Some(ref service) = commit {
            for key in deletes {
                if let Err(error) = commit_path::commit_delete(
                    service,
                    database,
                    &sidecar_name,
                    key.as_bytes(),
                    quorum,
                )
                .await
                {
                    return error.into_document();
                }
                catalog
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .delete_applied(sidecar, &key);
            }
        } else {
            return catalog_sync_refused().into_document();
        }
    }
    doc! {
        "ok": 1.0f64,
        "nIndexesWas": num_before as i32,
    }
}

/// `create`: the documented `type` string (default `document_store`) and the
/// reserved `__mdb.` namespace. Existing names are `NamespaceExists` (48).
///
/// MongoDB-native create options (views, capped/time-series objects, clustered
/// collections, schema validation) are refused by name before any catalog call
/// (`contracts/refusals.md`). A model that requires a schema cannot be created
/// through this command, which has no schema field: `schema_required`.
pub const REFUSED_CREATE_OPTIONS: &[&str] = &[
    "viewOn",
    "pipeline",
    "capped",
    "timeseries",
    "clusteredIndex",
    "validator",
    "validationLevel",
    "validationAction",
];

pub async fn create_collection(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    body: &Document,
) -> Document {
    if database.starts_with("__mdb.") || name.starts_with("__mdb.") {
        return MongoError::invalid_namespace(name).into_document();
    }
    if let Some(option) = REFUSED_CREATE_OPTIONS
        .iter()
        .find(|option| body.contains_key(**option))
    {
        return MongoError::not_supported(option).into_document();
    }
    let model = match body.get("type") {
        None => L3Model::DocumentStore,
        Some(Bson::String(text)) => match L3Model::parse(text) {
            Some(model) => model,
            None => return MongoError::not_supported(text).into_document(),
        },
        Some(_) => return MongoError::operator("type").into_document(),
    };
    if model.schema_required() {
        return MongoError::schema_required(model.machine_name()).into_document();
    }
    {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        if cat.describe(database, name).is_ok() {
            return MongoError::namespace_exists(&format!("{database}.{name}")).into_document();
        }
    }
    if let Some(ref service) = commit {
        match commit_path::create_committed_container(service, catalog, database, name, model).await
        {
            Ok(_) => doc! { "ok": 1.0f64 },
            Err(error) => error.into_document(),
        }
    } else {
        let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        match cat.create(
            database,
            name,
            model,
            false,
            None,
            StorageModeChoice::Persistent,
        ) {
            Ok(_) => doc! { "ok": 1.0f64 },
            Err(error) => MongoError::new(2, error.to_string()).into_document(),
        }
    }
}

// ---------------------------------------------------------------------------
// Catalog lifecycle, scoped listing and stats (US6)
// ---------------------------------------------------------------------------

/// `listDatabases`: only namespaces the principal may use. `namespaces` is the
/// authenticated binding, so this never enumerates the whole catalog
/// (MDB-CAT-001, FR-MDB-080). Internal `__mdb.*` containers are not databases.
pub fn list_databases(catalog: &SharedCatalog, namespaces: &[String], name_only: bool) -> Document {
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let mut databases: Vec<(String, bool)> = Vec::new();
    for container in cat.list() {
        let database = container.namespace.as_str();
        if !namespaces.iter().any(|allowed| allowed == database) {
            continue;
        }
        if container.name.as_str().starts_with("__mdb.") {
            continue;
        }
        match databases.iter_mut().find(|(name, _)| name == database) {
            Some((_, empty)) => *empty = false,
            None => databases.push((database.to_string(), false)),
        }
    }
    databases.sort_by(|left, right| left.0.cmp(&right.0));
    let entries: Vec<Bson> = databases
        .into_iter()
        .map(|(name, empty)| {
            let mut entry = doc! { "name": name };
            if !name_only {
                entry.insert("empty", empty);
            }
            Bson::Document(entry)
        })
        .collect();
    doc! {
        "ok": 1.0f64,
        "databases": Bson::Array(entries),
        "totalSize": 0i64,
    }
}

/// `listCollections`: containers in `$db`, excluding the `__mdb.` internals.
pub fn list_collections(catalog: &SharedCatalog, database: &str, name_only: bool) -> Document {
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let mut containers: Vec<&spacestorage_types::Container> = cat
        .list()
        .filter(|container| container.namespace.as_str() == database)
        .filter(|container| !container.name.as_str().starts_with("__mdb."))
        .collect();
    containers.sort_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
    let batch: Vec<Bson> = containers
        .into_iter()
        .map(|container| {
            let mut entry = doc! {
                "name": container.name.as_str(),
                "type": "collection",
            };
            if !name_only {
                entry.insert("options", Bson::Document(Document::new()));
                entry.insert(
                    "info",
                    Bson::Document(doc! { "readOnly": false }),
                );
            }
            Bson::Document(entry)
        })
        .collect();
    doc! {
        "ok": 1.0f64,
        "cursor": {
            "id": 0i64,
            "ns": format!("{database}.$cmd.listCollections"),
            "firstBatch": Bson::Array(batch),
        },
    }
}

/// `drop`: the collection and its `__mdb.idx.*` sibling. A missing name is a
/// no-op success (FR-MDB-035).
pub async fn drop_collection(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
) -> Document {
    let indexes_was = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        match cat.describe(database, name) {
            Ok(_) => 1 + document_scan::index_defs(&cat, database, name).len(),
            Err(spacestorage_types::TypeError::NotFound) => return doc! { "ok": 1.0f64 },
            Err(error) => return MongoError::new(2, error.to_string()).into_document(),
        }
    };
    let sidecar = document_scan::index_sidecar_name(name);
    if let Some(ref service) = commit {
        if catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .describe(database, &sidecar)
            .is_ok()
        {
            if let Err(error) =
                commit_path::drop_committed_container(service, catalog, database, &sidecar).await
            {
                return error.into_document();
            }
        }
        if let Err(error) =
            commit_path::drop_committed_container(service, catalog, database, name).await
        {
            return error.into_document();
        }
    } else {
        let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        let _ = cat.drop_container(database, &sidecar);
        let _ = cat.drop_container(database, name);
    }
    doc! {
        "ok": 1.0f64,
        "ns": format!("{database}.{name}"),
        "nIndexesWas": indexes_was as i32,
    }
}

/// `dropDatabase`: drop the visible containers of `$db` and their sidecars.
/// `droppedCollections` lists exactly the user collections removed.
pub async fn drop_database(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    database: &str,
) -> Document {
    let all: Vec<String> = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.list()
            .filter(|container| container.namespace.as_str() == database)
            .map(|container| container.name.as_str().to_string())
            .collect()
    };
    let mut dropped: Vec<String> = all
        .iter()
        .filter(|name| !name.starts_with("__mdb."))
        .cloned()
        .collect();
    dropped.sort();
    if let Some(ref service) = commit {
        for name in &all {
            if let Err(error) =
                commit_path::drop_committed_container(service, catalog, database, name).await
            {
                return error.into_document();
            }
        }
    } else {
        let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
        for name in all {
            let _ = cat.drop_container(database, &name);
        }
    }
    doc! {
        "ok": 1.0f64,
        "dropped": database,
        "droppedCollections": Bson::Array(
            dropped.into_iter().map(Bson::String).collect(),
        ),
    }
}

/// `renameCollection` (already authorized on both sides by the handler). Same
/// namespace only; the index sibling follows; `dropTarget` replaces the target.
pub async fn rename_collection(
    catalog: &SharedCatalog,
    commit: Option<Arc<dyn CommitService>>,
    policy: crate::rename::RenamePolicy,
    source_namespace: &str,
    source: &str,
    target_namespace: &str,
    target: &str,
    drop_target: bool,
) -> Document {
    let use_committed = match policy.use_committed_inventory() {
        Ok(v) => v,
        Err(code) => return MongoError::new(2, code).into_document(),
    };
    let commit = if use_committed {
        let Some(service) = commit else {
            return MongoError::new(2, "committed_rename_requires_commit_service")
                .into_document();
        };
        Some(service)
    } else {
        None
    };
    if source_namespace != target_namespace {
        return MongoError::not_supported("renameCollection").into_document();
    }
    let source_model = {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        if cat.describe(source_namespace, source).is_err() {
            return MongoError::namespace_not_found(&format!("{source_namespace}.{source}"))
                .into_document();
        }
        if cat.describe(target_namespace, target).is_ok() && !drop_target {
            return MongoError::namespace_exists(&format!("{target_namespace}.{target}"))
                .into_document();
        }
        cat.describe(source_namespace, source)
            .map(|c| c.model)
            .expect("checked above")
    };
    if let Some(ref service) = commit {
        let old_sidecar = document_scan::index_sidecar_name(source);
        let new_sidecar = document_scan::index_sidecar_name(target);
        let allow_local_fallback = policy.allow_local_catalog_fallback();
        let main_rows = match commit_path::inventory_committed_rows(
            service,
            catalog,
            source_namespace,
            source,
            allow_local_fallback,
        )
        .await
        {
            Ok(rows) => rows,
            Err(error) => return error.into_document(),
        };
        // INV-004: sidecar presence comes from replica-visible inventory, not
        // the coordinator's local catalog. A missing local sidecar row must
        // not skip acknowledged index entries that replicas still hold.
        let sidecar_rows = match commit_path::inventory_committed_rows(
            service,
            catalog,
            source_namespace,
            &old_sidecar,
            allow_local_fallback,
        )
        .await
        {
            Ok(rows) => Some(rows),
            Err(error) if error.code == crate::error::NAMESPACE_NOT_FOUND => None,
            Err(error) => return error.into_document(),
        };
        let had_sidecar = sidecar_rows.is_some();
        if drop_target {
            if catalog
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .describe(target_namespace, target)
                .is_ok()
            {
                let target_sidecar = document_scan::index_sidecar_name(target);
                if let Err(error) = commit_path::drop_committed_container(
                    service,
                    catalog,
                    target_namespace,
                    &target_sidecar,
                )
                .await
                {
                    return error.into_document();
                }
                if let Err(error) = commit_path::drop_committed_container(
                    service,
                    catalog,
                    target_namespace,
                    target,
                )
                .await
                {
                    return error.into_document();
                }
            }
        }
        if let Err(error) = commit_path::create_committed_container(
            service,
            catalog,
            target_namespace,
            target,
            source_model,
        )
        .await
        {
            return error.into_document();
        }
        if had_sidecar {
            if let Err(error) = commit_path::create_committed_container(
                service,
                catalog,
                target_namespace,
                &new_sidecar,
                L3Model::KvStore,
            )
            .await
            {
                return error.into_document();
            }
        }
        let new_id = spacestorage_types::container_id_for(target_namespace, target);
        if let Err(error) = commit_path::recommit_and_project_rows(
            service,
            catalog,
            target_namespace,
            target,
            new_id,
            &main_rows,
        )
        .await
        {
            return error.into_document();
        }
        if let Some(rows) = sidecar_rows.as_ref() {
            let sidecar_id =
                spacestorage_types::container_id_for(target_namespace, &new_sidecar);
            if let Err(error) = commit_path::recommit_and_project_rows(
                service,
                catalog,
                target_namespace,
                &new_sidecar,
                sidecar_id,
                rows,
            )
            .await
            {
                return error.into_document();
            }
        }
        if had_sidecar {
            if let Err(error) = commit_path::drop_committed_container(
                service,
                catalog,
                source_namespace,
                &old_sidecar,
            )
            .await
            {
                return error.into_document();
            }
        }
        if let Err(error) =
            commit_path::drop_committed_container(service, catalog, source_namespace, source).await
        {
            return error.into_document();
        }
        return doc! { "ok": 1.0f64 };
    }
    let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
    if cat.describe(target_namespace, target).is_ok() {
        if !drop_target {
            return MongoError::namespace_exists(&format!("{target_namespace}.{target}"))
                .into_document();
        }
        let _ = cat.drop_container(
            target_namespace,
            &document_scan::index_sidecar_name(target),
        );
        let _ = cat.drop_container(target_namespace, target);
    }
    if let Err(error) = cat.rename_container(source_namespace, source, target) {
        return MongoError::new(2, error.to_string()).into_document();
    }
    let old_sidecar = document_scan::index_sidecar_name(source);
    let new_sidecar = document_scan::index_sidecar_name(target);
    if cat.describe(source_namespace, &old_sidecar).is_ok() {
        let _ = cat.rename_container(source_namespace, &old_sidecar, &new_sidecar);
    }
    doc! { "ok": 1.0f64 }
}

/// `collStats`: count, logical size, storage size and index count from the
/// container itself. No shard, replica-set or capped fields (FR-MDB-081).
pub fn coll_stats(catalog: &SharedCatalog, database: &str, name: &str) -> Document {
    let Some((id, _)) = (match collection(catalog, database, name) {
        Ok(found) => found,
        Err(error) => return error.into_document(),
    }) else {
        return MongoError::namespace_not_found(&format!("{database}.{name}")).into_document();
    };
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let (size, count) = cat.logical_usage(id);
    let nindexes = 1 + document_scan::index_defs(&cat, database, name).len();
    let avg = if count > 0 {
        size as f64 / count as f64
    } else {
        0.0
    };
    doc! {
        "ok": 1.0f64,
        "ns": format!("{database}.{name}"),
        "count": count as i64,
        "size": size as i64,
        "storageSize": size as i64,
        "avgObjSize": avg,
        "nindexes": nindexes as i32,
    }
}

/// `dbStats`: the sum of `collStats` over the visible collections. A database
/// that holds no container at all is `NamespaceNotFound` (26); a database with
/// only internal containers returns zero counters.
pub fn db_stats(catalog: &SharedCatalog, database: &str) -> Document {
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let mut exists = false;
    let mut collections = 0i32;
    let mut objects = 0i64;
    let mut data = 0u64;
    let mut indexes = 0i32;
    for container in cat.list() {
        if container.namespace.as_str() != database {
            continue;
        }
        exists = true;
        if container.name.as_str().starts_with("__mdb.") {
            continue;
        }
        collections += 1;
        let (size, count) = cat.logical_usage(container.id);
        data += size;
        objects += count as i64;
        indexes += 1 + document_scan::index_defs(&cat, database, container.name.as_str()).len()
            as i32;
    }
    if !exists {
        return MongoError::namespace_not_found(database).into_document();
    }
    let avg = if objects > 0 {
        data as f64 / objects as f64
    } else {
        0.0
    };
    doc! {
        "ok": 1.0f64,
        "db": database,
        "collections": collections,
        "views": 0i32,
        "objects": objects,
        "avgObjSize": avg,
        "dataSize": data as i64,
        "storageSize": data as i64,
        "indexes": indexes,
        "indexSize": 0i64,
        "scaleFactor": 1i32,
    }
}

// ---------------------------------------------------------------------------
// Aggregation (US5) and explain
// ---------------------------------------------------------------------------

/// `aggregate`: lower the closed pipeline, execute it through the document
/// executor, and return the materialized result as a cursor.
pub async fn aggregate(
    catalog: &SharedCatalog,
    limits: &LimitServices,
    _commit: Option<Arc<dyn CommitService>>,
    database: &str,
    name: &str,
    body: &Document,
    cursors: &mut CursorMap,
    default_timeout: std::time::Duration,
) -> Document {
    let batch_size = body
        .get_document("cursor")
        .ok()
        .and_then(|cursor| number_i64(cursor.get("batchSize")))
        .unwrap_or(101)
        .max(1) as usize;
    if let Some(field) = ["tailable", "awaitData"]
        .iter()
        .find(|field| body.contains_key(**field))
    {
        return MongoError::not_supported(field).into_document();
    }
    match collection(catalog, database, name) {
        Ok(None) => return cursor_reply(database, name, Vec::new(), batch_size, cursors),
        Ok(Some((_, model))) if model != L3Model::DocumentStore => {
            let stage = body
                .get_array("pipeline")
                .ok()
                .and_then(|items| items.first())
                .and_then(|item| item.as_document())
                .and_then(|stage| stage.keys().next().cloned())
                .unwrap_or_else(|| "aggregate".to_string());
            return MongoError::not_supported(&format!("{stage}:{}", model.machine_name()))
                .into_document();
        }
        Ok(Some(_)) => {}
        Err(error) => return error.into_document(),
    }
    let pipeline: Vec<Document> = match body.get("pipeline") {
        None => Vec::new(),
        Some(Bson::Array(items)) => {
            let mut stages = Vec::with_capacity(items.len());
            for item in items {
                let Some(stage) = item.as_document() else {
                    return MongoError::operator("pipeline").into_document();
                };
                stages.push(stage.clone());
            }
            stages
        }
        Some(_) => return MongoError::operator("pipeline").into_document(),
    };
    let plan = match lower::aggregate_plan(catalog, database, name, &pipeline) {
        Ok(plan) => plan,
        Err(error) => return error.into_document(),
    };
    let engine = PlannerEngine::new(Arc::clone(catalog));
    let rows = match engine.execute_document_plan(
        database,
        "",
        "mongodb",
        plan,
        match query_options(body, default_timeout) {
            Ok(options) => options,
            Err(error) => return error.into_document(),
        },
        CancelToken::new(),
    ) {
        Ok(rows) => rows,
        Err(error) => return exec_error(error).into_document(),
    };
    let total: u64 = rows
        .iter()
        .map(|row| row.to_vec().map(|b| b.len() as u64).unwrap_or(0))
        .sum();
    if limits.limits().check_result(total).is_err() {
        return MongoError::limit_exceeded("result").into_document();
    }
    cursor_reply(database, name, rows, batch_size, cursors)
}

/// `explain` for `find` and `aggregate`: honest access path, no replica or
/// shard fields.
pub fn explain(catalog: &SharedCatalog, database: &str, inner: &Document) -> Document {
    let (namespace, plan) = if let Ok(collection) = inner.get_str("find") {
        let filter = inner.get_document("filter").cloned().unwrap_or_default();
        let plan = lower::find_plan(
            database,
            collection,
            &filter,
            inner.get_document("sort").ok(),
            None,
            None,
            inner.get_document("projection").ok(),
        );
        (format!("{database}.{collection}"), plan)
    } else if let Ok(collection) = inner.get_str("aggregate") {
        let pipeline: Vec<Document> = inner
            .get_array("pipeline")
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_document().cloned())
                    .collect()
            })
            .unwrap_or_default();
        (
            format!("{database}.{collection}"),
            lower::aggregate_plan(catalog, database, collection, &pipeline),
        )
    } else {
        return MongoError::not_supported("explain").into_document();
    };
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) => return error.into_document(),
    };
    let winning = match document_scan::plan_index_choice(&plan, catalog) {
        Some(index) => doc! { "stage": "IXSCAN", "indexName": index },
        None => doc! { "stage": "COLLSCAN", "direction": "forward" },
    };
    doc! {
        "ok": 1.0f64,
        "queryPlanner": {
            "namespace": namespace,
            "indexFilterSet": false,
            "parsedQuery": Bson::Document(Document::new()),
            "winningPlan": Bson::Document(winning),
            "rejectedPlans": Bson::Array(Vec::new()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};

    #[test]
    fn fallback_kv_pages_without_loading_every_key() {
        let mut cat = ContainerCatalog::complete_product();
        let id = cat
            .create("demo", "kv", L3Model::KvStore, false, None, StorageModeChoice::Memory)
            .unwrap();
        for index in 0..12 {
            let key = format!("k{index:04}");
            cat.put(id, &key, vec![b'v'; 3]).unwrap();
        }
        let mut state = FallbackKvContinuation {
            container: id,
            descending: false,
            skip_remaining: 0,
            limit_remaining: None,
            marker: None,
            pending_keys: Vec::new(),
            pending_pos: 0,
        };
        let mut all_keys = Vec::new();
        for _ in 0..20 {
            let batch = fallback_kv_take_batch(&cat, &mut state, 5);
            if batch.is_empty() {
                break;
            }
            all_keys.extend(
                batch
                    .iter()
                    .map(|document| document.get_str("_id").unwrap().to_string()),
            );
            if !fallback_kv_has_more(&state) {
                break;
            }
        }
        assert_eq!(all_keys.len(), 12, "keys: {all_keys:?}");
        let expected: Vec<String> = (0..12).map(|i| format!("k{i:04}")).collect();
        assert_eq!(all_keys, expected);
    }

    #[tokio::test]
    async fn fallback_find_pages_on_kv_container() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::complete_product()));
        let id = {
            let mut cat = catalog.write().unwrap();
            cat.create("demo", "kv", L3Model::KvStore, false, None, StorageModeChoice::Memory)
                .unwrap()
        };
        for index in 0..12 {
            let key = format!("k{index:04}");
            catalog
                .write()
                .unwrap()
                .put(id, &key, vec![b'v'])
                .unwrap();
        }
        let mut cursors = CursorMap::new();
        let body = doc! { "find": "kv", "filter": {}, "batchSize": 5i32 };
        let first = find(
            &catalog,
            &LimitServices::built_in(),
            None,
            "demo",
            "kv",
            &body,
            &mut cursors,
            std::time::Duration::from_secs(30),
        )
        .await;
        assert_eq!(first.get_f64("ok").unwrap(), 1.0);
        let cursor = first.get_document("cursor").unwrap();
        assert_eq!(cursor.get_array("firstBatch").unwrap().len(), 5);
        let mut id = cursor.get_i64("id").unwrap();
        assert_ne!(id, 0);
        let mut total = 5usize;
        while id != 0 {
            let more = get_more(
                &catalog,
                &LimitServices::built_in(),
                "demo",
                "kv",
                &doc! { "getMore": id, "collection": "kv", "batchSize": 5i32 },
                &mut cursors,
            );
            assert_eq!(more.get_f64("ok").unwrap(), 1.0);
            let cursor = more.get_document("cursor").unwrap();
            total += cursor.get_array("nextBatch").unwrap().len();
            id = cursor.get_i64("id").unwrap();
        }
        assert_eq!(total, 12);
    }

    #[test]
    fn hello_is_a_standalone_with_live_limits() {
        let limits = LimitServices::with_fixed(
            std::sync::Arc::new(spacestorage_compat::SessionCounters::new()),
            spacestorage_compat::Limits {
                max_value: 4 * 1024 * 1024,
                max_query_text: 1024 * 1024,
                ..Default::default()
            },
        );
        let reply = hello_reply(&doc! { "hello": 1, "$db": "admin" }, &limits);
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        assert!(reply.get_bool("isWritablePrimary").unwrap());
        assert!(reply.get_bool("ismaster").unwrap());
        assert_eq!(reply.get_i32("maxBsonObjectSize").unwrap(), 1024 * 1024);
        assert_eq!(reply.get_i32("maxMessageSizeBytes").unwrap(), 1024 * 1024);
        assert_eq!(reply.get_i32("maxWriteBatchSize").unwrap(), 1000);
        for absent in [
            "setName",
            "hosts",
            "passives",
            "arbiters",
            "msg",
            "compression",
            "$clusterTime",
            "operationTime",
            "logicalSessionTimeoutMinutes",
        ] {
            assert!(!reply.contains_key(absent), "{absent} must be absent");
        }
        assert!(!reply.contains_key("saslSupportedMechs"));
    }

    #[test]
    fn sasl_supported_mechs_only_on_request() {
        let limits = LimitServices::built_in();
        let asked = hello_reply(
            &doc! { "hello": 1, "saslSupportedMechs": "admin.user" },
            &limits,
        );
        let mechs = asked.get_array("saslSupportedMechs").unwrap();
        assert_eq!(mechs, &vec![Bson::String("SCRAM-SHA-256".into())]);
    }

    #[test]
    fn build_info_has_no_topology_claims() {
        let reply = build_info_reply();
        assert_eq!(reply.get_array("modules").unwrap().len(), 0);
        for absent in ["setName", "hosts", "msg", "shardName"] {
            assert!(!reply.contains_key(absent));
        }
    }

    #[test]
    fn write_concern_report_from_replica_view() {
        use spacestorage_commit::{PinnedReplica, ReplicaView};
        use uuid::Uuid;

        let view = ReplicaView::new(
            [
                PinnedReplica {
                    node_id: Uuid::nil(),
                    durable_eligible: true,
                },
                PinnedReplica {
                    node_id: Uuid::nil(),
                    durable_eligible: true,
                },
                PinnedReplica {
                    node_id: Uuid::nil(),
                    durable_eligible: true,
                },
            ],
            StorageModeChoice::Persistent,
        );
        let report = write_concern_report(
            &doc! { "writeConcern": { "w": "majority" } },
            &view,
        )
        .expect("majority");
        assert_eq!(report.effective_w, 2);
        let too_many = write_concern_report(&doc! { "writeConcern": { "w": 4i32 } }, &view)
            .expect_err("w above eligible");
        assert_eq!(too_many.errmsg, "quorum_unsatisfiable:4");
    }

    #[test]
    fn refused_fields_include_session_fields() {
        assert_eq!(
            refused_field(&doc! { "insert": "c", "lsid": { "id": 1 } }),
            Some("lsid")
        );
        assert_eq!(
            refused_field(&doc! { "insert": "c", "txnNumber": 1i64 }),
            Some("txnNumber")
        );
    }

    #[test]
    fn scopes_follow_the_spec_table() {
        assert_eq!(database_scope("hello"), DatabaseScope::Exempt);
        assert_eq!(database_scope("saslContinue"), DatabaseScope::AuthSource);
        assert_eq!(database_scope("listDatabases"), DatabaseScope::Cluster);
        assert_eq!(database_scope("renameCollection"), DatabaseScope::Admin);
        // `getLog` is admin-scoped so an unauthenticated call is `unauthorized:admin`.
        assert_eq!(database_scope("getLog"), DatabaseScope::Admin);
        assert_eq!(database_scope("find"), DatabaseScope::Db);
    }

    #[test]
    fn refused_command_list_names_replica_and_users() {
        assert_eq!(refused_command("replSetInitiate"), Some("replSetInitiate"));
        assert_eq!(refused_command("createUser"), Some("createUser"));
        assert_eq!(refused_command("find"), None);
        // `getLog` is the documented exception, not a blanket refusal (T109).
        assert_eq!(refused_command("getLog"), None);
    }

    #[test]
    fn get_log_is_an_honest_empty_log_or_a_named_refusal() {
        let startup = get_log_reply("startupWarnings");
        assert_eq!(startup.get_f64("ok").unwrap(), 1.0);
        assert!(startup.get_array("log").unwrap().is_empty());
        let other = get_log_reply("global");
        assert_eq!(other.get_f64("ok").unwrap_or(0.0), 0.0);
        assert_eq!(other.get_str("errmsg").unwrap(), "not_supported:getLog");
    }
}
