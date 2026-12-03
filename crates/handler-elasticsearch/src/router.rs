//! Map HTTP routes to classify-gated work (`T060`, `T061`–`T063b`).
//!
//! Two surfaces live here:
//!
//! * [`route`] — the historical synchronous `SessionState` entry point kept for
//!   the 020 vector conformance tests (`_knn_search` and legacy CRUD). It is
//!   unchanged so `dispatch`/`EsReply` stay byte-for-byte compatible.
//! * [`route_http`] — the Increment-1 prefix-tree router. It resolves the
//!   023 route table (`contracts/http-surface-increment1.md` §2) against the
//!   search engine, gates every verb through `classify_outcome`, refuses
//!   documented-but-unimplemented routes with a named matrix row, and returns a
//!   [`RouteReply`] the connection loop frames.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};
use spacestorage_compat::{
    classify_outcome, record_must_not, ClassifyOutcome, DialectProfile, ProtocolId,
};
use spacestorage_protocol_core::{parse_http_request_line, split_target};
use spacestorage_search::security::{Action, AuditDomain, AuditOutcome, Privilege};

use crate::dispatch::{dispatch, EsReply, SessionState};
use crate::http::errors::HttpError;
use crate::http::request::ParsedRequest;
use crate::http::response::{Body, Response};

pub use crate::routes::{RouteContext, RouteReply};

// ---------------------------------------------------------------------------
// Legacy synchronous surface (020 vector tests + dispatch compatibility)
// ---------------------------------------------------------------------------

pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: std::collections::HashMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Parse a complete HTTP/1.x request from `buf`. Returns `(request, consumed)`.
    pub fn parse(buf: &[u8]) -> Result<(Self, usize), ParseNeed> {
        let header_end = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(ParseNeed::Headers)?;
        let header_section = &buf[..header_end];
        let body_start = header_end + 4;

        let header_str = std::str::from_utf8(header_section).map_err(|_| ParseNeed::Invalid)?;
        let mut lines = header_str.split("\r\n");
        let request_line = lines.next().ok_or(ParseNeed::Invalid)?;
        let rl = parse_http_request_line(request_line).ok_or(ParseNeed::Invalid)?;
        let (path, query) = split_target(&rl.target);

        let mut headers = std::collections::HashMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_length: usize = headers
            .get("content-length")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let total = body_start + content_length;
        if buf.len() < total {
            return Err(ParseNeed::Body);
        }

        let body = buf[body_start..total].to_vec();
        Ok((
            Self {
                method: rl.method,
                path: path.to_string(),
                query: query.map(str::to_string),
                headers,
                body,
            },
            total,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseNeed {
    Headers,
    Body,
    Invalid,
}

pub fn route(session: &mut SessionState, req: &HttpRequest) -> EsReply {
    if req.method.eq_ignore_ascii_case("GET") && req.path == "/" {
        return EsReply::Ok(json!({
            "name": "SpaceStorage",
            "cluster_name": "spacestorage",
            "cluster_uuid": "demo",
            "version": {
                "number": "8.15.0",
                "build_flavor": "default",
                "build_type": "docker",
                "lucene_version": "9.11.0"
            },
            "tagline": "You Know, for Search"
        }));
    }

    if !req.body.is_empty() {
        if let Err(e) = session
            .limit_services
            .limits()
            .check_query_text(req.body.len() as u64)
        {
            return EsReply::Error {
                status: 413,
                body: json!({
                    "error": { "type": "limit_exceeded", "reason": e.to_string() },
                    "status": 413
                }),
            };
        }
    }

    let segments: Vec<&str> = req
        .path
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match (req.method.to_ascii_uppercase().as_str(), segments.as_slice()) {
        ("PUT", [index]) => dispatch(session, "CREATE_INDEX", &[index]),
        ("PUT" | "POST", [index, "_doc", id]) => {
            let body = String::from_utf8_lossy(&req.body);
            dispatch(session, "INDEX", &[index, id, body.as_ref()])
        }
        ("GET", [index, "_doc", id]) => dispatch(session, "GET", &[index, id]),
        ("DELETE", [index, "_doc", id]) => dispatch(session, "DELETE", &[index, id]),
        ("GET", ["_cat"]) => dispatch(session, "CAT", &[]),
        ("GET", ["_cat", "indices"]) => dispatch(session, "LIST", &[]),
        ("POST", [index, "_search"]) => {
            let (verb, needle) = classify_search(&req.body, req.query.as_deref());
            dispatch(session, &verb, &[index, needle.as_str()])
        }
        ("GET", [index, "_search"]) => {
            let (verb, needle) = classify_search(&req.body, req.query.as_deref());
            dispatch(session, &verb, &[index, needle.as_str()])
        }
        ("POST", [index, "_knn_search"]) | ("GET", [index, "_knn_search"]) => {
            let body = std::str::from_utf8(&req.body).unwrap_or("{}");
            dispatch(session, "KNN_SEARCH", &[index, body])
        }
        ("PUT", ["_ilm", ..]) | ("POST", ["_ilm", ..]) => dispatch(session, "ILM", &[]),
        ("PUT", ["_ingest", ..]) | ("POST", ["_ingest", ..]) => dispatch(session, "INGEST", &[]),
        ("PUT", ["_ml", ..]) | ("POST", ["_ml", ..]) | ("PUT", ["_xpack", "ml", ..])
        | ("POST", ["_xpack", "ml", ..]) => dispatch(session, "ML", &[]),
        ("PUT", ["_ccr", ..]) | ("POST", ["_ccr", ..]) => dispatch(session, "CCR", &[]),
        _ => EsReply::Error {
            status: 404,
            body: json!({
                "error": {
                    "type": "index_not_found_exception",
                    "reason": "unsupported route"
                },
                "status": 404
            }),
        },
    }
}

pub(crate) fn classify_search(body: &[u8], query: Option<&str>) -> (String, String) {
    if !body.is_empty() {
        let v = match serde_json::from_slice::<Value>(body) {
            Ok(v) => v,
            Err(_) => return must_not_search_verb(),
        };

        // A top-level `knn` clause is the vector `knn` op (020 US5; FR-130).
        if v.get("knn").is_some() {
            return (
                "KNN_SEARCH".into(),
                std::str::from_utf8(body).unwrap_or("{}").to_string(),
            );
        }

        if v.get("query").is_some() && classify_query(&v).is_none() {
            return must_not_search_verb();
        }
        if let Some(out) = classify_aggs(&v) {
            return out;
        }
        if let Some(out) = classify_query(&v) {
            return out;
        }
        return must_not_search_verb();
    }

    if let Some(q) = query {
        for part in q.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                if k == "q" {
                    return ("SEARCH_QUERY_STRING".into(), v.to_string());
                }
            }
        }
    }

    must_not_search_verb()
}

fn must_not_search_verb() -> (String, String) {
    ("SCRIPT".into(), String::new())
}

fn closed_agg_verb(kind: &str) -> Option<&'static str> {
    match kind {
        "terms" => Some("AGG_TERMS"),
        "min" => Some("AGG_MIN"),
        "max" => Some("AGG_MAX"),
        "sum" => Some("AGG_SUM"),
        "avg" => Some("AGG_AVG"),
        "histogram" => Some("AGG_HISTOGRAM"),
        "value_count" => Some("AGG_VALUE_COUNT"),
        _ => None,
    }
}

/// Closed MUST aggregations → verb + field; forbidden/unknown → MustNot matrix verbs.
fn classify_aggs(v: &Value) -> Option<(String, String)> {
    let aggs = v.get("aggs").or_else(|| v.get("aggregations"))?.as_object()?;
    let mut first_closed: Option<(String, String)> = None;
    for (_name, body) in aggs {
        let obj = body.as_object()?;
        for (kind, spec) in obj {
            let Some(verb) = closed_agg_verb(kind) else {
                return Some(must_not_search_verb());
            };
            if first_closed.is_none() {
                let field = spec
                    .get("field")
                    .and_then(|f| f.as_str())
                    .unwrap_or("id")
                    .to_string();
                first_closed = Some((verb.into(), field));
            }
        }
    }
    first_closed
}

fn classify_query(v: &Value) -> Option<(String, String)> {
    let query = v.get("query")?;
    if query.is_null() {
        return None;
    }
    let obj = query.as_object()?;
    if obj.is_empty() {
        return None;
    }
    if obj.len() != 1 {
        return None;
    }
    let (kind, inner) = obj.iter().next()?;
    match kind.as_str() {
        "match" => extract_match_needle(v).map(|n| ("SEARCH_MATCH".into(), n)),
        "term" => extract_term_needle(v).map(|n| ("SEARCH_TERM".into(), n)),
        "query_string" => extract_query_string_needle(inner),
        "range" => extract_range_needle(inner),
        "bool" => classify_bool_query(inner),
        "script" => None,
        // Every other single-clause query is resolved by the typed AST, which
        // owns the documented `parsing_exception` with the JSON pointer. The
        // matrix gate must not pre-empt that with a generic refusal: `match_all`,
        // `terms`, `ids`, `exists`, `match_phrase` and `constant_score` are all
        // Must in Inc-1 (`contracts/http-surface-increment1.md` §3).
        _ => Some(("SEARCH".into(), String::new())),
    }
}

fn extract_query_string_needle(inner: &Value) -> Option<(String, String)> {
    inner
        .get("query")
        .and_then(|q| q.as_str())
        .map(|s| ("SEARCH_QUERY_STRING".into(), s.to_string()))
        .or_else(|| inner.as_str().map(|s| ("SEARCH_QUERY_STRING".into(), s.to_string())))
}

fn extract_range_needle(inner: &Value) -> Option<(String, String)> {
    let field = inner.as_object()?.keys().next()?.clone();
    Some(("SEARCH_RANGE".into(), field))
}

fn classify_bool_query(inner: &Value) -> Option<(String, String)> {
    let obj = inner.as_object()?;
    for (clause, val) in obj {
        match clause.as_str() {
            "must" | "should" | "filter" | "must_not" => {
                if let Some(arr) = val.as_array() {
                    for item in arr {
                        if classify_query_fragment(item).is_none() {
                            return None;
                        }
                    }
                } else if classify_query_fragment(val).is_none() {
                    return None;
                }
            }
            // A documented bool parameter, validated by the typed AST.
            "minimum_should_match" | "boost" => {}
            _ => return None,
        }
    }
    Some(("SEARCH_BOOL".into(), String::new()))
}

fn classify_query_fragment(q: &Value) -> Option<()> {
    let obj = q.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let (kind, inner) = obj.iter().next()?;
    match kind.as_str() {
        "match" | "term" | "query_string" | "range" => Some(()),
        "bool" => classify_bool_query(inner).map(|_| ()),
        "script" => None,
        // Any other Inc-1 clause (`match_phrase`, `constant_score`, `terms`,
        // `ids`, `exists`) is validated by the typed AST, not the matrix gate.
        _ => Some(()),
    }
}

fn extract_match_needle(v: &Value) -> Option<String> {
    let m = v.get("query")?.get("match")?.as_object()?;
    for val in m.values() {
        if let Some(s) = val.as_str() {
            return Some(s.to_string());
        }
        if let Some(q) = val.get("query").and_then(|x| x.as_str()) {
            return Some(q.to_string());
        }
    }
    None
}

fn extract_term_needle(v: &Value) -> Option<String> {
    let t = v.get("query")?.get("term")?.as_object()?;
    for val in t.values() {
        if let Some(s) = val.as_str() {
            return Some(s.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Query parameters
// ---------------------------------------------------------------------------

/// Parsed query string for one request. Repeated keys are preserved; the last
/// value wins for a scalar lookup.
#[derive(Debug, Clone, Default)]
pub struct QueryParams {
    pairs: Vec<(String, String)>,
}

/// Parameters every route honours (`contracts/http-surface-increment1.md` §1.6).
const GLOBAL_PARAMS: [&str; 4] = ["pretty", "human", "error_trace", "filter_path"];

impl QueryParams {
    pub fn parse(raw: Option<&str>) -> Result<Self, HttpError> {
        let pairs = match raw {
            Some(raw) => crate::http::request::parse_query(raw)?,
            None => Vec::new(),
        };
        Ok(Self { pairs })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.pairs
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn all(&self, name: &str) -> Vec<&str> {
        self.pairs
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.pairs.iter().any(|(key, _)| key == name)
    }

    pub fn pretty(&self) -> bool {
        self.bool_value("pretty").unwrap_or(false)
    }

    pub fn error_trace(&self) -> bool {
        self.bool_value("error_trace").unwrap_or(false)
    }

    pub fn filter_path(&self) -> Option<String> {
        let values = self.all("filter_path");
        if values.is_empty() {
            None
        } else {
            Some(values.join(","))
        }
    }

    fn bool_value(&self, name: &str) -> Option<bool> {
        match self.get(name) {
            None => None,
            Some("") | Some("true") | Some("1") => Some(true),
            Some("false") | Some("0") => Some(false),
            Some(_) => None,
        }
    }

    /// Boolean parameter: `""` is `true` (`contracts/http-surface-increment1.md`
    /// §1.6); anything else must be `true`/`false`.
    pub fn boolean(&self, name: &str) -> Result<Option<bool>, HttpError> {
        let Some(raw) = self.get(name) else {
            return Ok(None);
        };
        match raw {
            "" | "true" | "1" => Ok(Some(true)),
            "false" | "0" => Ok(Some(false)),
            other => Err(HttpError::unsupported_operation(format!(
                "parameter [{name}] accepts true|false, got [{other}]"
            ))),
        }
    }

    pub fn u64_param(&self, name: &str) -> Result<Option<u64>, HttpError> {
        let Some(raw) = self.get(name) else {
            return Ok(None);
        };
        raw.parse().map(Some).map_err(|_| {
            HttpError::unsupported_operation(format!(
                "parameter [{name}] must be an unsigned integer, got [{raw}]"
            ))
        })
    }

    pub fn u32_param(&self, name: &str) -> Result<Option<u32>, HttpError> {
        Ok(self
            .u64_param(name)?
            .map(|value| value.min(u64::from(u32::MAX)) as u32))
    }

    /// Refuse an unknown parameter by name instead of ignoring it.
    pub fn ensure_known(&self, allowed: &[&str]) -> Result<(), HttpError> {
        for (name, _) in &self.pairs {
            let known = GLOBAL_PARAMS.contains(&name.as_str())
                || allowed.contains(&name.as_str());
            if !known {
                return Err(HttpError::unsupported_operation(format!(
                    "parameter [{name}] is not implemented in this build; it is refused rather \
                     than ignored"
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Prefix-tree route table (`contracts/http-surface-increment1.md` §2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Info,
    Cat,
    CatIndices,
    CatShards,
    CatNodes,
    CatHealth,
    CatAliases,
    CatTemplates,
    CatCount,
    CatSegments,
    CatAllocation,
    CatFielddata,
    CatMaster,
    CatNodeAttrs,
    CatPendingTasks,
    CatPlugins,
    CatRecovery,
    CatRepositories,
    CatSnapshots,
    CatThreadPool,
    ClusterHealth,
    ClusterState,
    ClusterStats,
    ClusterReroute,
    ClusterAllocationExplain,
    ClusterSettingsGet,
    ClusterSettingsPut,
    Nodes,
    NodesStats,
    NodesHotThreads,
    NodesPlugins,
    InfoNodes,
    TaskList,
    TaskGet,
    TaskCancel,
    Plugins,
    SecurityRoles,
    SecurityRoleGet,
    SecurityRoleMappings,
    SecurityUsers,
    SecurityAccount,
    SecurityAudit,
    CreateIndex,
    GetIndex,
    DeleteIndex,
    MappingGet,
    MappingPut,
    MappingFieldGet,
    IndexDoc,
    CreateDoc,
    GetDoc,
    DeleteDoc,
    UpdateDoc,
    Mget,
    Bulk,
    Search,
    SearchScroll,
    PitOpen,
    PitClose,
    Count,
    Msearch,
    FieldCaps,
    ValidateQuery,
    SearchShards,
    CacheClear,
    Refresh,
    RefreshAll,
    Flush,
    FlushAll,
    DeleteByQuery,
    UpdateByQuery,
    Analyze,
    Aliases,
    AliasGet,
    AliasPut,
    AliasDelete,
    SettingsGet,
    SettingsPut,
    OpenIndex,
    CloseIndex,
    ForceMerge,
    Stats,
    Segments,
    Recovery,
    ResolveIndex,
    IndexTemplatePut,
    IndexTemplateGet,
    IndexTemplateDelete,
    IndexTemplateSimulate,
    IndexTemplateSimulateIndex,
    ComponentTemplatePut,
    ComponentTemplateGet,
    ComponentTemplateDelete,
    SnapshotRepositories,
    SnapshotRepositoryPut,
    SnapshotRepositoryGet,
    SnapshotRepositoryDelete,
    SnapshotRepositoryVerify,
    SnapshotCreate,
    SnapshotGet,
    SnapshotAll,
    SnapshotDelete,
    SnapshotRestore,
    DataStreamCreate,
    DataStreamGet,
    DataStreamDelete,
    DataStreamRollover,
    DataStreamStats,
    Rollover,
    IsmPolicyPut,
    IsmPolicyGet,
    IsmPolicyDelete,
    IsmAdd,
    IsmRemove,
    IsmExplain,
    IsmRetry,
    IlmPolicyPut,
    IlmPolicyGet,
    IlmPolicyDelete,
    IlmExplain,
    IlmStatus,
    IlmStart,
    IlmStop,
    IngestPipelineList,
    IngestPipelineGet,
    IngestPipelinePut,
    IngestPipelineDelete,
    IngestPipelineSimulate,
    NodesIngest,
    ScriptGet,
    ScriptPut,
    ScriptDelete,
    ScriptExecute,
    Sql,
    SqlExplain,
    SqlClose,
    Ppl,
    PplExplain,
    Reindex,
    SearchPipelineList,
    SearchPipelineGet,
    SearchPipelinePut,
    SearchPipelineDelete,
    TransformList,
    TransformGet,
    TransformPut,
    TransformDelete,
    TransformStart,
    TransformStop,
    TransformExplain,
    TransformStats,
    TransformStatsAll,
    RemoteInfo,
    Clusters,
}

impl Route {
    fn verb(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Cat => "CAT",
            Self::CatIndices => "CAT/INDICES",
            Self::CatShards => "CAT/SHARDS",
            Self::CatNodes => "CAT/NODES",
            Self::CatHealth => "CAT/HEALTH",
            Self::CatAliases => "CAT/ALIASES",
            Self::CatTemplates => "CAT/TEMPLATES",
            Self::CatCount => "CAT/COUNT",
            Self::CatSegments => "CAT/SEGMENTS",
            Self::CatAllocation => "CAT/ALLOCATION",
            Self::CatFielddata => "CAT/FIELDDATA",
            Self::CatMaster => "CAT/MASTER",
            Self::CatNodeAttrs => "CAT/NODEATTRS",
            Self::CatPendingTasks => "CAT/PENDING_TASKS",
            Self::CatPlugins => "CAT/PLUGINS",
            Self::CatRecovery => "CAT/RECOVERY",
            Self::CatRepositories => "CAT/REPOSITORIES",
            Self::CatSnapshots => "CAT/SNAPSHOTS",
            Self::CatThreadPool => "CAT/THREAD_POOL",
            Self::ClusterHealth => "CLUSTER/HEALTH",
            Self::ClusterState => "CLUSTER/STATE",
            Self::ClusterStats => "CLUSTER/STATS",
            Self::ClusterReroute => "CLUSTER/REROUTE",
            Self::ClusterAllocationExplain => "CLUSTER/ALLOCATION/EXPLAIN",
            Self::ClusterSettingsGet | Self::ClusterSettingsPut => "CLUSTER/SETTINGS",
            Self::Nodes | Self::NodesStats | Self::InfoNodes | Self::NodesHotThreads => "NODES",
            Self::TaskList | Self::TaskGet | Self::TaskCancel => "TASKS",
            Self::Plugins => "PLUGINS",
            Self::SecurityRoles
            | Self::SecurityRoleGet
            | Self::SecurityRoleMappings
            | Self::SecurityUsers
            | Self::SecurityAccount
            | Self::SecurityAudit => "SECURITY",
            Self::CreateIndex => "CREATE_INDEX",
            Self::GetIndex => "GET_INDEX",
            Self::DeleteIndex => "DELETE_INDEX",
            Self::MappingGet | Self::MappingFieldGet => "GET_MAPPING",
            Self::MappingPut => "PUT_MAPPING",
            Self::IndexDoc => "INDEX",
            Self::CreateDoc => "CREATE_DOC",
            Self::GetDoc => "GET",
            Self::DeleteDoc => "DELETE",
            Self::UpdateDoc => "UPDATE",
            Self::Mget => "MGET",
            Self::Bulk => "BULK",
            Self::Search => "SEARCH",
            Self::SearchScroll => "SCROLL",
            Self::PitOpen | Self::PitClose => "PIT",
            Self::Count => "COUNT",
            Self::ValidateQuery => "VALIDATE/QUERY",
            Self::SearchShards => "SEARCH/SHARDS",
            Self::CacheClear => "CACHE/CLEAR",
            Self::NodesPlugins => "NODES/PLUGINS",
            Self::Msearch => "MSEARCH",
            Self::FieldCaps => "FIELD_CAPS",
            Self::Refresh => "REFRESH",
            Self::RefreshAll => "REFRESH_ALL",
            Self::Flush => "FLUSH",
            Self::FlushAll => "FLUSH_ALL",
            Self::DeleteByQuery => "DELETE_BY_QUERY",
            Self::UpdateByQuery => "UPDATE_BY_QUERY",
            Self::Analyze => "ANALYZE",
            Self::Aliases | Self::AliasPut | Self::AliasDelete | Self::AliasGet => "ALIAS",
            Self::SettingsGet | Self::SettingsPut => "SETTINGS",
            Self::OpenIndex => "OPEN_INDEX",
            Self::CloseIndex => "CLOSE_INDEX",
            Self::ForceMerge => "FORCE_MERGE",
            Self::Stats => "STATS",
            Self::Segments => "SEGMENTS",
            Self::Recovery => "RECOVERY",
            Self::ResolveIndex => "RESOLVE_INDEX",
            Self::IndexTemplatePut
            | Self::IndexTemplateGet
            | Self::IndexTemplateDelete
            | Self::IndexTemplateSimulate
            | Self::IndexTemplateSimulateIndex => "INDEX_TEMPLATE",
            Self::ComponentTemplatePut | Self::ComponentTemplateGet | Self::ComponentTemplateDelete => {
                "COMPONENT_TEMPLATE"
            }
            Self::SnapshotRepositories
            | Self::SnapshotRepositoryPut
            | Self::SnapshotRepositoryGet
            | Self::SnapshotRepositoryDelete
            | Self::SnapshotRepositoryVerify
            | Self::SnapshotCreate
            | Self::SnapshotGet
            | Self::SnapshotAll
            | Self::SnapshotDelete
            | Self::SnapshotRestore => "SNAPSHOT",
            Self::DataStreamCreate
            | Self::DataStreamGet
            | Self::DataStreamDelete
            | Self::DataStreamStats => "DATA_STREAM",
            Self::DataStreamRollover | Self::Rollover => "ROLLOVER",
            Self::IsmPolicyPut
            | Self::IsmPolicyGet
            | Self::IsmPolicyDelete
            | Self::IsmAdd
            | Self::IsmRemove
            | Self::IsmExplain
            | Self::IsmRetry => "ISM",
            Self::IlmPolicyPut
            | Self::IlmPolicyGet
            | Self::IlmPolicyDelete
            | Self::IlmExplain
            | Self::IlmStatus
            | Self::IlmStart
            | Self::IlmStop => "ILM",
            Self::IngestPipelineList
            | Self::IngestPipelineGet
            | Self::IngestPipelinePut
            | Self::IngestPipelineDelete
            | Self::IngestPipelineSimulate => "INGEST",
            Self::NodesIngest => "NODES",
            Self::ScriptGet | Self::ScriptPut | Self::ScriptDelete | Self::ScriptExecute => {
                "SCRIPT"
            }
            Self::Sql | Self::SqlExplain | Self::SqlClose => "SQL",
            Self::Ppl | Self::PplExplain => "PPL",
            Self::Reindex => "REINDEX",
            Self::SearchPipelineList
            | Self::SearchPipelineGet
            | Self::SearchPipelinePut
            | Self::SearchPipelineDelete => "SEARCH_PIPELINE",
            Self::TransformList
            | Self::TransformGet
            | Self::TransformPut
            | Self::TransformDelete
            | Self::TransformStart
            | Self::TransformStop
            | Self::TransformExplain
            | Self::TransformStats
            | Self::TransformStatsAll => "TRANSFORM",
            Self::RemoteInfo | Self::Clusters => "FEDERATION",
        }
    }

    /// The compatibility-matrix verb a route is gated by. Search-context
    /// routes extend `SEARCH`; they are not a separate documented profile verb.
    fn gate_verb(self) -> &'static str {
        match self {
            Self::SearchScroll | Self::PitOpen | Self::PitClose => "SEARCH",
            Self::ClusterReroute => "CLUSTER/SETTINGS",
            Self::ClusterAllocationExplain => "CLUSTER/STATE",
            other => other.verb(),
        }
    }

    /// The privilege this route needs (`T187`; `FR-OS-1402/1409`). The
    /// classifier lives next to the route table so a new route cannot be added
    /// without deciding its class.
    fn security_privilege(self) -> Privilege {
        match self {
            Self::Info
            | Self::Cat
            | Self::CatIndices
            | Self::CatShards
            | Self::CatNodes
            | Self::CatHealth
            | Self::CatAliases
            | Self::CatTemplates
            | Self::CatCount
            | Self::CatSegments
            | Self::CatAllocation
            | Self::CatFielddata
            | Self::CatMaster
            | Self::CatNodeAttrs
            | Self::CatPendingTasks
            | Self::CatPlugins
            | Self::CatRecovery
            | Self::CatRepositories
            | Self::CatSnapshots
            | Self::CatThreadPool
            | Self::ClusterHealth
            | Self::ClusterState
            | Self::ClusterStats
            | Self::ClusterAllocationExplain
            | Self::ClusterSettingsGet
            | Self::Nodes
            | Self::NodesStats
            | Self::NodesHotThreads
            | Self::NodesPlugins
            | Self::InfoNodes
            | Self::TaskList
            | Self::TaskGet
            | Self::Plugins
            | Self::PitClose
            | Self::RemoteInfo
            | Self::Clusters => Privilege::ClusterMonitor,
            Self::ClusterSettingsPut | Self::TaskCancel | Self::ClusterReroute => {
                Privilege::ClusterAdmin
            }
            Self::CreateIndex => Privilege::IndicesCreate,
            Self::DeleteIndex => Privilege::IndicesDelete,
            Self::MappingGet
            | Self::GetIndex
            | Self::GetDoc
            | Self::Mget
            | Self::Search
            | Self::SearchScroll
            | Self::PitOpen
            | Self::Count
            | Self::Msearch
            | Self::FieldCaps
            | Self::ValidateQuery
            | Self::SearchShards
            | Self::Analyze
            | Self::AliasGet
            | Self::Aliases
            | Self::SettingsGet
            | Self::Stats
            | Self::Segments
            | Self::Recovery
            | Self::ResolveIndex
            | Self::IndexTemplateGet
            | Self::ComponentTemplateGet
            | Self::Sql
            | Self::SqlExplain
            | Self::SqlClose
            | Self::Ppl
            | Self::PplExplain
            | Self::SearchPipelineList
            | Self::SearchPipelineGet
            | Self::TransformList
            | Self::TransformGet
            | Self::TransformExplain
            | Self::TransformStats
            | Self::TransformStatsAll => Privilege::IndicesRead,
            Self::IndexDoc
            | Self::CreateDoc
            | Self::DeleteDoc
            | Self::UpdateDoc
            | Self::Bulk
            | Self::DeleteByQuery
            | Self::UpdateByQuery
            | Self::Refresh
            | Self::RefreshAll
            | Self::Flush
            | Self::FlushAll
            | Self::CacheClear
            | Self::Reindex => Privilege::IndicesWrite,
            Self::MappingPut
            | Self::MappingFieldGet
            | Self::SettingsPut
            | Self::OpenIndex
            | Self::CloseIndex
            | Self::ForceMerge
            | Self::AliasPut
            | Self::AliasDelete
            | Self::IndexTemplatePut
            | Self::IndexTemplateDelete
            | Self::IndexTemplateSimulate
            | Self::IndexTemplateSimulateIndex
            | Self::ComponentTemplatePut
            | Self::ComponentTemplateDelete
            | Self::DataStreamCreate
            | Self::DataStreamDelete
            | Self::DataStreamRollover
            | Self::Rollover
            | Self::IsmPolicyPut
            | Self::IsmPolicyDelete
            | Self::IsmAdd
            | Self::IsmRemove
            | Self::IsmRetry
            | Self::IlmPolicyPut
            | Self::IlmPolicyDelete
            | Self::IlmStart
            | Self::IlmStop
            | Self::IngestPipelinePut
            | Self::IngestPipelineDelete
            | Self::NodesIngest
            | Self::ScriptPut
            | Self::ScriptDelete
            | Self::ScriptExecute
            | Self::SearchPipelinePut
            | Self::SearchPipelineDelete
            | Self::TransformPut
            | Self::TransformDelete
            | Self::TransformStart
            | Self::TransformStop => Privilege::IndicesAdmin,
            Self::SnapshotRepositoryPut
            | Self::SnapshotRepositoryDelete
            | Self::SnapshotRepositoryVerify
            | Self::SnapshotCreate
            | Self::SnapshotDelete
            | Self::SnapshotRestore => Privilege::ClusterAdmin,
            Self::SnapshotRepositories
            | Self::SnapshotRepositoryGet
            | Self::SnapshotGet
            | Self::SnapshotAll
            | Self::DataStreamGet
            | Self::DataStreamStats
            | Self::IsmPolicyGet
            | Self::IsmExplain
            | Self::IlmPolicyGet
            | Self::IlmExplain
            | Self::IlmStatus
            | Self::IngestPipelineList
            | Self::IngestPipelineGet
            | Self::IngestPipelineSimulate
            | Self::ScriptGet => Privilege::IndicesRead,
            Self::SecurityRoles
            | Self::SecurityRoleGet
            | Self::SecurityRoleMappings
            | Self::SecurityUsers
            | Self::SecurityAccount => Privilege::SecurityRead,
            Self::SecurityAudit => Privilege::AuditRead,
        }
    }

    /// The audit domain a served request lands in (`T189`; fourteen domains).
    fn audit_domain(self) -> AuditDomain {
        match self {
            Self::Info
            | Self::ClusterHealth
            | Self::ClusterState
            | Self::ClusterStats
            | Self::ClusterReroute
            | Self::ClusterAllocationExplain
            | Self::ClusterSettingsGet
            | Self::ClusterSettingsPut => AuditDomain::Cluster,
            Self::Nodes
            | Self::NodesStats
            | Self::NodesHotThreads
            | Self::NodesPlugins
            | Self::InfoNodes => AuditDomain::Node,
            Self::TaskList | Self::TaskGet | Self::TaskCancel => AuditDomain::Task,
            Self::Cat
            | Self::CatIndices
            | Self::CatShards
            | Self::CatNodes
            | Self::CatHealth
            | Self::CatAliases
            | Self::CatTemplates
            | Self::CatCount
            | Self::CatSegments
            | Self::CatAllocation
            | Self::CatFielddata
            | Self::CatMaster
            | Self::CatNodeAttrs
            | Self::CatPendingTasks
            | Self::CatPlugins
            | Self::CatRecovery
            | Self::CatRepositories
            | Self::CatSnapshots
            | Self::CatThreadPool => AuditDomain::Cat,
            Self::SecurityRoles
            | Self::SecurityRoleGet
            | Self::SecurityRoleMappings
            | Self::SecurityUsers
            | Self::SecurityAccount
            | Self::SecurityAudit => AuditDomain::Security,
            Self::CreateIndex
            | Self::DeleteIndex
            | Self::MappingPut
            | Self::MappingGet
            | Self::MappingFieldGet
            | Self::GetIndex
            | Self::Aliases
            | Self::AliasGet
            | Self::AliasPut
            | Self::AliasDelete
            | Self::SettingsGet
            | Self::SettingsPut
            | Self::OpenIndex
            | Self::CloseIndex
            | Self::ForceMerge
            | Self::IndexTemplatePut
            | Self::IndexTemplateGet
            | Self::IndexTemplateDelete
            | Self::IndexTemplateSimulate
            | Self::IndexTemplateSimulateIndex
            | Self::ComponentTemplatePut
            | Self::ComponentTemplateGet
            | Self::ComponentTemplateDelete
            | Self::Stats
            | Self::Segments
            | Self::Recovery
            | Self::ResolveIndex
            | Self::Reindex => AuditDomain::Index,
            Self::IndexDoc
            | Self::CreateDoc
            | Self::GetDoc
            | Self::DeleteDoc
            | Self::UpdateDoc
            | Self::Mget
            | Self::Bulk
            | Self::DeleteByQuery
            | Self::UpdateByQuery
            | Self::Refresh
            | Self::RefreshAll
            | Self::Flush
            | Self::FlushAll
            | Self::CacheClear => AuditDomain::Document,
            Self::Search
            | Self::SearchScroll
            | Self::PitOpen
            | Self::PitClose
            | Self::Count
            | Self::Msearch
            | Self::FieldCaps
            | Self::ValidateQuery
            | Self::SearchShards
            | Self::Analyze
            | Self::Sql
            | Self::SqlExplain
            | Self::SqlClose
            | Self::Ppl
            | Self::PplExplain
            | Self::SearchPipelineList
            | Self::SearchPipelineGet
            | Self::SearchPipelinePut
            | Self::SearchPipelineDelete
            | Self::TransformList
            | Self::TransformGet
            | Self::TransformPut
            | Self::TransformDelete
            | Self::TransformStart
            | Self::TransformStop
            | Self::TransformExplain
            | Self::TransformStats
            | Self::TransformStatsAll => AuditDomain::Search,
            Self::IngestPipelineList
            | Self::IngestPipelineGet
            | Self::IngestPipelinePut
            | Self::IngestPipelineDelete
            | Self::IngestPipelineSimulate
            | Self::NodesIngest
            | Self::ScriptPut
            | Self::ScriptGet
            | Self::ScriptDelete
            | Self::ScriptExecute => AuditDomain::Ingest,
            Self::SnapshotRepositories
            | Self::SnapshotRepositoryPut
            | Self::SnapshotRepositoryGet
            | Self::SnapshotRepositoryDelete
            | Self::SnapshotRepositoryVerify
            | Self::SnapshotCreate
            | Self::SnapshotGet
            | Self::SnapshotAll
            | Self::SnapshotDelete
            | Self::SnapshotRestore => AuditDomain::Snapshot,
            Self::DataStreamCreate
            | Self::DataStreamGet
            | Self::DataStreamDelete
            | Self::DataStreamRollover
            | Self::DataStreamStats
            | Self::Rollover
            | Self::IsmPolicyPut
            | Self::IsmPolicyGet
            | Self::IsmPolicyDelete
            | Self::IsmAdd
            | Self::IsmRemove
            | Self::IsmExplain
            | Self::IsmRetry
            | Self::IlmPolicyPut
            | Self::IlmPolicyGet
            | Self::IlmPolicyDelete
            | Self::IlmExplain
            | Self::IlmStatus
            | Self::IlmStart
            | Self::IlmStop => AuditDomain::Lifecycle,
            Self::Plugins | Self::RemoteInfo | Self::Clusters => AuditDomain::Access,
        }
    }

    /// Whether the `{index}` capture scopes the privilege.
    fn index_scoped(self) -> bool {
        matches!(
            self.security_privilege(),
            Privilege::IndicesRead
                | Privilege::IndicesWrite
                | Privilege::IndicesCreate
                | Privilege::IndicesDelete
                | Privilege::IndicesAdmin
        )
    }

    /// Build the action for this route and its captured index expression.
    fn action(self, index: Option<String>) -> Action {
        let privilege = self.security_privilege();
        if self.index_scoped() {
            Action::index(privilege, index)
        } else {
            Action::cluster(privilege)
        }
    }
}

#[derive(Debug)]
struct RouteEntry {
    methods: &'static [&'static str],
    route: Route,
}

#[derive(Debug, Default)]
struct TrieNode {
    literal: BTreeMap<&'static str, TrieNode>,
    param: Option<Box<TrieNode>>,
    param_name: Option<&'static str>,
    entries: Vec<RouteEntry>,
}

impl TrieNode {
    fn insert(&mut self, pattern: &[&'static str], entry: RouteEntry) {
        match pattern.split_first() {
            None => self.entries.push(entry),
            Some((head, rest)) => {
                if let Some(name) = head.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                    let child = self.param.get_or_insert_with(|| {
                        Box::new(TrieNode {
                            param_name: Some(name),
                            ..TrieNode::default()
                        })
                    });
                    if child.param_name.is_none() {
                        child.param_name = Some(name);
                    }
                    child.as_mut().insert(rest, entry);
                } else {
                    self.literal.entry(*head).or_default().insert(rest, entry);
                }
            }
        }
    }

    fn collect(
        &self,
        segments: &[&str],
        captures: &mut BTreeMap<&'static str, String>,
        found: &mut Vec<(Route, BTreeMap<&'static str, String>)>,
        allow: &mut Vec<&'static str>,
    ) {
        match segments.split_first() {
            None => {
                for entry in &self.entries {
                    found.push((entry.route, captures.clone()));
                    allow.extend_from_slice(entry.methods);
                }
            }
            Some((head, rest)) => {
                // A literal segment takes precedence over a `{param}` sibling:
                // `GET /_reindex` is a wrong verb on a real route (405), not the
                // index route `GET /{index}`. The param branch is tried only
                // when the literal branch resolves no route at all.
                let before = found.len() + allow.len();
                if let Some(child) = self.literal.get(head) {
                    child.collect(rest, captures, found, allow);
                }
                if found.len() + allow.len() == before {
                    if let Some(child) = &self.param {
                        let name = child.param_name.expect("param name");
                        captures.insert(name, (*head).to_string());
                        child.collect(rest, captures, found, allow);
                        captures.remove(name);
                    }
                }
            }
        }
    }
}

static ROOT_TRIE: std::sync::OnceLock<TrieNode> = std::sync::OnceLock::new();

fn route_trie() -> &'static TrieNode {
    ROOT_TRIE.get_or_init(|| {
        let mut root = TrieNode::default();
        let mut add = |pattern: &[&'static str], methods: &'static [&'static str], route: Route| {
            root.insert(pattern, RouteEntry { methods, route });
        };
        add(&[], &["GET", "HEAD"], Route::Info);
        add(&["_cat"], &["GET", "HEAD"], Route::Cat);
        add(&["_cat", "indices"], &["GET"], Route::CatIndices);
        add(&["_cat", "indices", "{index}"], &["GET"], Route::CatIndices);
        add(&["_cat", "shards"], &["GET"], Route::CatShards);
        add(&["_cat", "shards", "{index}"], &["GET"], Route::CatShards);
        add(&["_cat", "nodes"], &["GET"], Route::CatNodes);
        add(&["_cat", "health"], &["GET"], Route::CatHealth);
        add(&["_cat", "aliases"], &["GET"], Route::CatAliases);
        add(&["_cat", "templates"], &["GET"], Route::CatTemplates);
        add(&["_cat", "templates", "{name}"], &["GET"], Route::CatTemplates);
        add(&["_cat", "count"], &["GET"], Route::CatCount);
        add(&["_cat", "count", "{index}"], &["GET"], Route::CatCount);
        add(&["_cat", "segments"], &["GET"], Route::CatSegments);
        add(&["_cat", "segments", "{index}"], &["GET"], Route::CatSegments);
        add(&["_cat", "allocation"], &["GET"], Route::CatAllocation);
        add(&["_cat", "allocation", "{node}"], &["GET"], Route::CatAllocation);
        add(&["_cat", "fielddata"], &["GET"], Route::CatFielddata);
        add(&["_cat", "fielddata", "{fields}"], &["GET"], Route::CatFielddata);
        add(&["_cat", "master"], &["GET"], Route::CatMaster);
        add(&["_cat", "nodeattrs"], &["GET"], Route::CatNodeAttrs);
        add(&["_cat", "pending_tasks"], &["GET"], Route::CatPendingTasks);
        add(&["_cat", "plugins"], &["GET"], Route::CatPlugins);
        add(&["_cat", "recovery"], &["GET"], Route::CatRecovery);
        add(&["_cat", "recovery", "{index}"], &["GET"], Route::CatRecovery);
        add(&["_cat", "repositories"], &["GET"], Route::CatRepositories);
        add(&["_cat", "snapshots"], &["GET"], Route::CatSnapshots);
        add(&["_cat", "snapshots", "{repository}"], &["GET"], Route::CatSnapshots);
        add(&["_cat", "thread_pool"], &["GET"], Route::CatThreadPool);
        add(
            &["_cat", "thread_pool", "{thread_pool_patterns}"],
            &["GET"],
            Route::CatThreadPool,
        );
        add(&["_cluster", "health"], &["GET"], Route::ClusterHealth);
        add(
            &["_cluster", "health", "{index}"],
            &["GET"],
            Route::ClusterHealth,
        );
        add(&["_cluster", "state"], &["GET"], Route::ClusterState);
        add(
            &["_cluster", "state", "{metric}"],
            &["GET"],
            Route::ClusterState,
        );
        add(
            &["_cluster", "state", "{metric}", "{index}"],
            &["GET"],
            Route::ClusterState,
        );
        add(&["_cluster", "stats"], &["GET"], Route::ClusterStats);
        add(&["_cluster", "reroute"], &["POST"], Route::ClusterReroute);
        add(
            &["_cluster", "allocation", "explain"],
            &["GET", "POST"],
            Route::ClusterAllocationExplain,
        );
        add(
            &["_cluster", "settings"],
            &["GET"],
            Route::ClusterSettingsGet,
        );
        add(
            &["_cluster", "settings"],
            &["PUT"],
            Route::ClusterSettingsPut,
        );
        add(&["_nodes"], &["GET"], Route::Nodes);
        add(&["_nodes", "info"], &["GET"], Route::InfoNodes);
        add(&["_nodes", "stats"], &["GET"], Route::NodesStats);
        add(&["_nodes", "plugins"], &["GET"], Route::NodesPlugins);
        add(&["_nodes", "{id}", "plugins"], &["GET"], Route::NodesPlugins);
        add(&["_nodes", "{id}", "stats"], &["GET"], Route::NodesStats);
        add(&["_nodes", "{id}"], &["GET"], Route::Nodes);
        add(
            &["_nodes", "hot_threads"],
            &["GET", "POST"],
            Route::NodesHotThreads,
        );
        add(&["_tasks"], &["GET"], Route::TaskList);
        add(&["_tasks", "{id}"], &["GET"], Route::TaskGet);
        add(
            &["_tasks", "{id}", "_cancel"],
            &["POST"],
            Route::TaskCancel,
        );
        add(&["_plugins"], &["GET"], Route::Plugins);
        // Increment 10 — read-only security pages backed by the native stores.
        add(
            &["_plugins", "_security", "api", "roles"],
            &["GET", "HEAD"],
            Route::SecurityRoles,
        );
        add(
            &["_plugins", "_security", "api", "roles", "{name}"],
            &["GET", "HEAD"],
            Route::SecurityRoleGet,
        );
        add(
            &["_plugins", "_security", "api", "rolesmapping"],
            &["GET", "HEAD"],
            Route::SecurityRoleMappings,
        );
        add(
            &["_plugins", "_security", "api", "internalusers"],
            &["GET", "HEAD"],
            Route::SecurityUsers,
        );
        add(
            &["_plugins", "_security", "api", "account"],
            &["GET", "HEAD"],
            Route::SecurityAccount,
        );
        add(
            &["_plugins", "_security", "api", "audit"],
            &["GET", "HEAD"],
            Route::SecurityAudit,
        );
        add(
            &["_plugins", "_security", "authinfo"],
            &["GET", "HEAD"],
            Route::SecurityAccount,
        );
        add(
            &["_security", "_authenticate"],
            &["GET", "HEAD"],
            Route::SecurityAccount,
        );
        add(&["_mget"], &["GET", "POST"], Route::Mget);
        add(&["_bulk"], &["POST", "PUT"], Route::Bulk);
        add(&["_search"], &["GET", "POST"], Route::Search);
        add(
            &["_search", "scroll"],
            &["GET", "POST", "DELETE"],
            Route::SearchScroll,
        );
        add(&["_pit"], &["POST"], Route::PitOpen);
        add(&["_pit"], &["DELETE"], Route::PitClose);
        add(&["{index}", "_pit"], &["POST"], Route::PitOpen);
        add(&["_msearch"], &["GET", "POST"], Route::Msearch);
        add(&["_search_shards"], &["GET"], Route::SearchShards);
        add(&["{index}", "_search_shards"], &["GET"], Route::SearchShards);
        add(&["_validate", "query"], &["GET", "POST"], Route::ValidateQuery);
        add(
            &["{index}", "_validate", "query"],
            &["GET", "POST"],
            Route::ValidateQuery,
        );
        add(&["_cache", "clear"], &["GET", "POST"], Route::CacheClear);
        add(
            &["{index}", "_cache", "clear"],
            &["GET", "POST"],
            Route::CacheClear,
        );
        add(&["_field_caps"], &["GET", "POST"], Route::FieldCaps);
        add(&["_field_capabilities"], &["GET", "POST"], Route::FieldCaps);
        add(&["_analyze"], &["GET", "POST"], Route::Analyze);

        add(&["{index}"], &["PUT"], Route::CreateIndex);
        add(&["{index}"], &["GET", "HEAD"], Route::GetIndex);
        add(&["{index}"], &["DELETE"], Route::DeleteIndex);
        add(&["{index}", "_mapping"], &["GET"], Route::MappingGet);
        add(&["{index}", "_mapping"], &["PUT", "POST"], Route::MappingPut);
        add(
            &["{index}", "_mapping", "field", "{field}"],
            &["GET"],
            Route::MappingFieldGet,
        );
        add(
            &["{index}", "_doc", "{id}"],
            &["PUT", "POST"],
            Route::IndexDoc,
        );
        add(&["{index}", "_doc"], &["POST"], Route::IndexDoc);
        add(
            &["{index}", "_create", "{id}"],
            &["PUT", "POST"],
            Route::CreateDoc,
        );
        add(
            &["{index}", "_doc", "{id}"],
            &["GET", "HEAD"],
            Route::GetDoc,
        );
        add(&["{index}", "_doc", "{id}"], &["DELETE"], Route::DeleteDoc);
        add(
            &["{index}", "_update", "{id}"],
            &["POST"],
            Route::UpdateDoc,
        );
        add(&["{index}", "_mget"], &["GET", "POST"], Route::Mget);
        add(&["{index}", "_bulk"], &["POST", "PUT"], Route::Bulk);
        add(&["{index}", "_search"], &["GET", "POST"], Route::Search);
        add(&["{index}", "_count"], &["GET", "POST"], Route::Count);
        add(&["{index}", "_msearch"], &["GET", "POST"], Route::Msearch);
        add(&["{index}", "_field_caps"], &["GET", "POST"], Route::FieldCaps);
        add(
            &["{index}", "_field_capabilities"],
            &["GET", "POST"],
            Route::FieldCaps,
        );
        add(&["{index}", "_analyze"], &["GET", "POST"], Route::Analyze);
        add(&["_refresh"], &["GET", "POST"], Route::RefreshAll);
        add(&["{index}", "_refresh"], &["GET", "POST"], Route::Refresh);
        add(&["_flush"], &["GET", "POST"], Route::FlushAll);
        add(&["{index}", "_flush"], &["GET", "POST"], Route::Flush);
        add(
            &["{index}", "_delete_by_query"],
            &["POST"],
            Route::DeleteByQuery,
        );
        add(
            &["{index}", "_update_by_query"],
            &["POST"],
            Route::UpdateByQuery,
        );
        add(&["_aliases"], &["GET", "POST"], Route::Aliases);
        add(&["_alias"], &["GET"], Route::AliasGet);
        add(&["_alias", "{name}"], &["GET"], Route::AliasGet);
        add(&["{index}", "_alias"], &["GET"], Route::AliasGet);
        add(&["{index}", "_alias", "{name}"], &["GET"], Route::AliasGet);
        add(
            &["{index}", "_alias", "{name}"],
            &["PUT", "POST"],
            Route::AliasPut,
        );
        add(
            &["{index}", "_alias", "{name}"],
            &["DELETE"],
            Route::AliasDelete,
        );
        add(&["_settings"], &["GET"], Route::SettingsGet);
        add(&["_settings"], &["PUT"], Route::SettingsPut);
        add(&["{index}", "_settings"], &["GET"], Route::SettingsGet);
        add(&["{index}", "_settings"], &["PUT"], Route::SettingsPut);
        add(&["_open"], &["POST"], Route::OpenIndex);
        add(&["{index}", "_open"], &["POST"], Route::OpenIndex);
        add(&["_close"], &["POST"], Route::CloseIndex);
        add(&["{index}", "_close"], &["POST"], Route::CloseIndex);
        add(&["_forcemerge"], &["POST"], Route::ForceMerge);
        add(&["{index}", "_forcemerge"], &["POST"], Route::ForceMerge);
        add(&["_stats"], &["GET"], Route::Stats);
        add(&["{index}", "_stats"], &["GET"], Route::Stats);
        add(&["_segments"], &["GET"], Route::Segments);
        add(&["{index}", "_segments"], &["GET"], Route::Segments);
        add(&["_recovery"], &["GET"], Route::Recovery);
        add(&["{index}", "_recovery"], &["GET"], Route::Recovery);
        add(
            &["_resolve", "index", "{index}"],
            &["GET"],
            Route::ResolveIndex,
        );
        add(&["_index_template"], &["GET"], Route::IndexTemplateGet);
        add(
            &["_index_template", "{name}"],
            &["GET"],
            Route::IndexTemplateGet,
        );
        add(
            &["_index_template", "{name}"],
            &["PUT", "POST"],
            Route::IndexTemplatePut,
        );
        add(
            &["_index_template", "{name}"],
            &["DELETE"],
            Route::IndexTemplateDelete,
        );
        add(
            &["_index_template", "_simulate"],
            &["POST"],
            Route::IndexTemplateSimulate,
        );
        add(
            &["_index_template", "{name}", "_simulate"],
            &["POST"],
            Route::IndexTemplateSimulate,
        );
        add(
            &["_index_template", "_simulate_index", "{index}"],
            &["POST"],
            Route::IndexTemplateSimulateIndex,
        );
        add(
            &["_component_template"],
            &["GET"],
            Route::ComponentTemplateGet,
        );
        add(
            &["_component_template", "{name}"],
            &["GET"],
            Route::ComponentTemplateGet,
        );
        add(
            &["_component_template", "{name}"],
            &["PUT", "POST"],
            Route::ComponentTemplatePut,
        );
        add(
            &["_component_template", "{name}"],
            &["DELETE"],
            Route::ComponentTemplateDelete,
        );
        add(&["_snapshot"], &["GET", "HEAD"], Route::SnapshotRepositories);
        add(
            &["_snapshot", "{repository}", "_verify"],
            &["POST"],
            Route::SnapshotRepositoryVerify,
        );
        add(
            &["_snapshot", "{repository}"],
            &["PUT", "POST"],
            Route::SnapshotRepositoryPut,
        );
        add(
            &["_snapshot", "{repository}"],
            &["GET", "HEAD"],
            Route::SnapshotRepositoryGet,
        );
        add(
            &["_snapshot", "{repository}"],
            &["DELETE"],
            Route::SnapshotRepositoryDelete,
        );
        add(
            &["_snapshot", "{repository}", "_all"],
            &["GET", "HEAD"],
            Route::SnapshotAll,
        );
        add(
            &["_snapshot", "{repository}", "{snapshot}"],
            &["PUT", "POST"],
            Route::SnapshotCreate,
        );
        add(
            &["_snapshot", "{repository}", "{snapshot}"],
            &["GET", "HEAD"],
            Route::SnapshotGet,
        );
        add(
            &["_snapshot", "{repository}", "{snapshot}"],
            &["DELETE"],
            Route::SnapshotDelete,
        );
        add(
            &["_snapshot", "{repository}", "{snapshot}", "_restore"],
            &["POST"],
            Route::SnapshotRestore,
        );
        // Increment 8 — data streams, rollover, ISM and ILM.
        add(&["_data_stream"], &["GET"], Route::DataStreamGet);
        add(&["_data_stream", "{name}"], &["GET"], Route::DataStreamGet);
        add(
            &["_data_stream", "{name}"],
            &["PUT", "POST"],
            Route::DataStreamCreate,
        );
        add(
            &["_data_stream", "{name}"],
            &["DELETE"],
            Route::DataStreamDelete,
        );
        add(
            &["_data_stream", "{name}", "_rollover"],
            &["POST"],
            Route::DataStreamRollover,
        );
        add(
            &["_data_stream", "_stats"],
            &["GET", "HEAD"],
            Route::DataStreamStats,
        );
        add(
            &["_data_stream", "{name}", "_stats"],
            &["GET", "HEAD"],
            Route::DataStreamStats,
        );
        add(&["{index}", "_rollover"], &["POST"], Route::Rollover);
        add(
            &["{index}", "_rollover", "{new_index}"],
            &["POST"],
            Route::Rollover,
        );
        add(
            &["_plugins", "_ism", "policies"],
            &["GET"],
            Route::IsmPolicyGet,
        );
        add(
            &["_plugins", "_ism", "policies", "{id}"],
            &["GET"],
            Route::IsmPolicyGet,
        );
        add(
            &["_plugins", "_ism", "policies", "{id}"],
            &["PUT", "POST"],
            Route::IsmPolicyPut,
        );
        add(
            &["_plugins", "_ism", "policies", "{id}"],
            &["DELETE"],
            Route::IsmPolicyDelete,
        );
        add(&["_plugins", "_ism", "add", "{index}"], &["POST"], Route::IsmAdd);
        add(
            &["_plugins", "_ism", "remove", "{index}"],
            &["POST"],
            Route::IsmRemove,
        );
        add(&["_plugins", "_ism", "explain"], &["GET"], Route::IsmExplain);
        add(
            &["_plugins", "_ism", "_retry"],
            &["POST"],
            Route::IsmRetry,
        );
        add(
            &["_plugins", "_ism", "_retry", "{index}"],
            &["POST"],
            Route::IsmRetry,
        );
        add(
            &["_plugins", "_ism", "explain", "{index}"],
            &["GET"],
            Route::IsmExplain,
        );
        add(&["_ilm", "policy"], &["GET"], Route::IlmPolicyGet);
        add(
            &["_ilm", "policy", "{name}"],
            &["GET"],
            Route::IlmPolicyGet,
        );
        add(
            &["_ilm", "policy", "{name}"],
            &["PUT", "POST"],
            Route::IlmPolicyPut,
        );
        add(
            &["_ilm", "policy", "{name}"],
            &["DELETE"],
            Route::IlmPolicyDelete,
        );
        add(&["_ilm", "explain"], &["GET"], Route::IlmExplain);
        add(
            &["{index}", "_ilm", "explain"],
            &["GET"],
            Route::IlmExplain,
        );
        add(&["_ilm", "status"], &["GET"], Route::IlmStatus);
        add(&["_ilm", "start"], &["POST"], Route::IlmStart);
        add(&["_ilm", "stop"], &["POST"], Route::IlmStop);
        // Increment 9 — ingest pipelines, stored scripts and SQL/PPL.
        add(&["_ingest", "pipeline"], &["GET"], Route::IngestPipelineList);
        add(
            &["_ingest", "pipeline", "{id}"],
            &["GET", "HEAD"],
            Route::IngestPipelineGet,
        );
        add(
            &["_ingest", "pipeline", "{id}"],
            &["PUT", "POST"],
            Route::IngestPipelinePut,
        );
        add(
            &["_ingest", "pipeline", "{id}"],
            &["DELETE"],
            Route::IngestPipelineDelete,
        );
        add(
            &["_ingest", "pipeline", "_simulate"],
            &["POST"],
            Route::IngestPipelineSimulate,
        );
        add(
            &["_ingest", "pipeline", "{id}", "_simulate"],
            &["POST"],
            Route::IngestPipelineSimulate,
        );
        add(&["_nodes", "ingest"], &["GET"], Route::NodesIngest);
        add(
            &["_scripts", "{id}"],
            &["GET", "HEAD"],
            Route::ScriptGet,
        );
        add(
            &["_scripts", "{id}"],
            &["PUT", "POST"],
            Route::ScriptPut,
        );
        add(&["_scripts", "{id}"], &["DELETE"], Route::ScriptDelete);
        add(
            &["_scripts", "painless", "_execute"],
            &["POST"],
            Route::ScriptExecute,
        );
        add(&["_plugins", "_sql"], &["POST"], Route::Sql);
        add(
            &["_plugins", "_sql", "_explain"],
            &["POST"],
            Route::SqlExplain,
        );
        add(&["_plugins", "_sql", "close"], &["POST"], Route::SqlClose);
        add(&["_plugins", "_ppl"], &["POST"], Route::Ppl);
        add(
            &["_plugins", "_ppl", "_explain"],
            &["POST"],
            Route::PplExplain,
        );
        add(&["_reindex"], &["POST"], Route::Reindex);
        // Increment 11 — search pipelines, transforms and federation reporting.
        add(
            &["_search", "pipeline"],
            &["GET"],
            Route::SearchPipelineList,
        );
        add(
            &["_search", "pipeline", "{id}"],
            &["GET", "HEAD"],
            Route::SearchPipelineGet,
        );
        add(
            &["_search", "pipeline", "{id}"],
            &["PUT", "POST"],
            Route::SearchPipelinePut,
        );
        add(
            &["_search", "pipeline", "{id}"],
            &["DELETE"],
            Route::SearchPipelineDelete,
        );
        add(&["_plugins", "_transform"], &["GET"], Route::TransformList);
        add(
            &["_plugins", "_transform", "_stats"],
            &["GET"],
            Route::TransformStatsAll,
        );
        add(
            &["_plugins", "_transform", "{id}"],
            &["GET", "HEAD"],
            Route::TransformGet,
        );
        add(
            &["_plugins", "_transform", "{id}"],
            &["PUT", "POST"],
            Route::TransformPut,
        );
        add(
            &["_plugins", "_transform", "{id}"],
            &["DELETE"],
            Route::TransformDelete,
        );
        add(
            &["_plugins", "_transform", "{id}", "_start"],
            &["POST"],
            Route::TransformStart,
        );
        add(
            &["_plugins", "_transform", "{id}", "_stop"],
            &["POST"],
            Route::TransformStop,
        );
        add(
            &["_plugins", "_transform", "{id}", "_explain"],
            &["GET", "HEAD"],
            Route::TransformExplain,
        );
        add(
            &["_plugins", "_transform", "{id}", "_stats"],
            &["GET", "HEAD"],
            Route::TransformStats,
        );
        add(&["_remote", "info"], &["GET"], Route::RemoteInfo);
        add(&["_clusters"], &["GET"], Route::Clusters);
        root
    })
}

/// The documented routes this build refuses **by name**, each with the matrix
/// row the refusal cites (`T245`; FR-OS-1811).
///
/// `(first, second, row)`: `second == None` matches any suffix, `first == "*"`
/// matches a per-index action such as `{index}/_clone/target`. The table is the
/// single source of citations, so a refusal cannot point at a row nobody
/// reviewed.
const REFUSALS: &[(&str, Option<&str>, &str)] = &[
    // Search templates: their own surface, not `_msearch` (`OS-D6-011` is
    // implemented, so it can never be cited here).
    ("_search", Some("template"), "OS-D6-057"),
    ("_render", Some("template"), "OS-D6-057"),
    ("_search_template", None, "OS-D6-057"),
    // Multi-search templates keep their own row, which names both spellings.
    ("_msearch_template", None, "OS-D6-053"),
    ("_msearch", Some("template"), "OS-D6-053"),
    // PIT opened through `_search/point_in_time`; `_pit` is the served form.
    ("_search", Some("point_in_time"), "OS-D6-059"),
    ("_rank_eval", None, "OS-D6-058"),
    // Clone/split/shrink need a second physical shard set this build has no
    // placement for; the refusal names the unmet precondition.
    ("_clone", None, "OS-D2-017"),
    ("_split", None, "OS-D2-017"),
    ("_shrink", None, "OS-D2-017"),
    ("*", Some("_clone"), "OS-D2-017"),
    ("*", Some("_split"), "OS-D2-017"),
    ("*", Some("_shrink"), "OS-D2-017"),
    // One process has no separate master election, so no pending-task queue.
    ("_cluster", Some("pending_tasks"), "OS-D13-016"),
    // Legacy templates are superseded by the composable API.
    ("_template", None, "OS-D2-009"),
    ("_slm", None, "OS-D13-003"),
];

/// The matrix row a path that no route serves cites, if it is a documented
/// endpoint this build refuses by name (`T245`).
///
/// `None` means the path is not a documented route, so it is a plain `404`.
/// Conformance walks this function to prove no refusal cites an `implemented`
/// row and that no documented endpoint is an unnamed `404`.
pub fn refusal_row(path: &str) -> Option<&'static str> {
    unsupported_row(&decode_segments(path).ok()?)
}

/// A documented route that exists in OpenSearch but not in Increment 1, with the
/// capability-matrix row the refusal cites (`FR-OS-1811`).
fn unsupported_row(segments: &[String]) -> Option<&'static str> {
    let first = segments.first().map(String::as_str)?;
    let second = segments.get(1).map(String::as_str);
    for (pattern_first, pattern_second, row) in REFUSALS {
        let first_matches = *pattern_first == "*" || *pattern_first == first;
        if !first_matches {
            continue;
        }
        match pattern_second {
            // A wildcard first segment needs a concrete second one.
            None if *pattern_first == "*" => continue,
            None => return Some(row),
            Some(expected) if second == Some(*expected) => return Some(row),
            Some(_) => continue,
        }
    }
    if first == "_cat" {
        // `GET /_cat` and the eighteen implemented tables are real routes;
        // every other `_cat` API is documented but absent (`OS-D1-014`).
        let supported = segments.len() == 1
            || matches!(
                second,
                Some(
                    "indices"
                        | "shards"
                        | "nodes"
                        | "health"
                        | "aliases"
                        | "templates"
                        | "count"
                        | "segments"
                        | "allocation"
                        | "fielddata"
                        | "master"
                        | "nodeattrs"
                        | "pending_tasks"
                        | "plugins"
                        | "recovery"
                        | "repositories"
                        | "snapshots"
                        | "thread_pool"
                )
            );
        if !supported {
            return Some("OS-D1-014");
        }
    }
    // `_pit`, `_search/scroll` and `_search/pipeline` are served by real routes
    // (`T239`, `T166`); the older `_scroll` alias is not a documented OpenSearch
    // route, so it stays a plain `404` instead of citing an implemented row.
    if first == "_termvectors"
        || first == "_mtermvectors"
        || second == Some("_termvectors")
        || second == Some("_mtermvectors")
    {
        return Some("OS-D5-003");
    }
    if first == "_plugins" && segments.len() > 1 {
        // SQL/PPL and the JVM plugin ZIP API are documented `_plugins/*` routes
        // with their own rows; the remaining plugin routes are `OS-D14-002`.
        if second == Some("_cross_cluster_search") {
            // The CCS plugin namespace is the documented `OS-D14-006` boundary:
            // federation is peer-only, so no plugin REST route is served.
            return Some("OS-D14-006");
        }
        if second == Some("_ism") {
            // Increment 8 serves the ISM policy registry and explain routes;
            // unmatched `_plugins/_ism/*` paths fall through to a plain 404.
            return None;
        }
        if second == Some("_sql") || second == Some("_ppl") {
            // Increment 9 serves the SQL/PPL endpoints; unmatched subpaths fall
            // through to a plain 404 instead of a stale refusal row.
            return None;
        }
        if second == Some("_transform") {
            // Increment 11 serves transform CRUD, `_start`/`_stop`, `_explain`
            // and `_stats`; an unmatched subpath is a plain 404.
            return None;
        }
        if second == Some("_security") {
            // Increment 10 serves the read-only pages backed by the native
            // stores; any other documented page is refused by name, including
            // a mutation under a read-only collection.
            let third = segments.get(2).map(String::as_str);
            let fourth = segments.get(3).map(String::as_str);
            let supported = match (third, fourth) {
                (Some("authinfo"), None) => true,
                (Some("api"), Some("roles")) => segments.len() <= 5,
                (Some("api"), Some("rolesmapping" | "internalusers" | "account" | "audit")) => {
                    segments.len() == 4
                }
                _ => false,
            };
            if supported {
                return None;
            }
            return Some("OS-D13-002");
        }
        if second == Some("_install") {
            return Some("OS-D14-001");
        }
        return Some("OS-D14-002");
    }
    if first == "_security" || first == "_opendistro" {
        // `_security/_authenticate` is the documented auth-info route and is
        // backed by the real principal; every other page is refused by name.
        if second == Some("_authenticate") {
            return None;
        }
        return Some("OS-D13-002");
    }
    None
}

/// A documented `_search` body capability the engine refuses, with the matrix
/// row the refusal cites. Both are refused by name, never silently ignored.
pub(crate) fn unsupported_search_row(body: &Value) -> Option<(&'static str, &'static str)> {
    // Body capabilities outside the Inc-1/2 query set, each refused by name
    // with the matrix row that records the refusal.
    for (key, row) in [
        ("suggest", "OS-D6-010"),
        ("profile", "OS-D6-047"),
        ("collapse", "OS-D6-044"),
        ("rescore", "OS-D6-045"),
        ("highlight", "OS-D6-046"),
        ("runtime_mappings", "OS-D6-048"),
    ] {
        if body.get(key).is_some() {
            return Some((key, row));
        }
    }
    let query = body.get("query")?.as_object()?;
    if query.len() == 1 {
        if query.contains_key("script") {
            return Some(("script", "OS-D6-009"));
        }
        if query.contains_key("script_score") {
            return Some(("script_score", "OS-D6-009"));
        }
    }
    None
}


fn must_not_route(segments: &[String]) -> Option<&'static str> {
    let first = segments.first().map(String::as_str)?;
    match first {
        "_ml" => Some("ML"),
        "_ccr" => Some("CCR"),
        "_xpack" if segments.get(1).map(String::as_str) == Some("ml") => Some("ML"),
        _ => None,
    }
}

pub(crate) fn gate(profile: DialectProfile, verb: &str) -> Result<(), HttpError> {
    match classify_outcome(profile, ProtocolId::Elasticsearch, verb) {
        ClassifyOutcome::Must => Ok(()),
        ClassifyOutcome::MustNot(error) => {
            record_must_not(ProtocolId::Elasticsearch.as_str(), verb);
            Err(HttpError::bad_request(error.to_string()))
        }
    }
}

/// Route one parsed request. The caller has already authenticated and decoded
/// the body; this function only resolves the route and runs it.
pub async fn route_http(session: &mut SessionState, req: &ParsedRequest) -> RouteReply {
    let params = match QueryParams::parse(req.query.as_deref()) {
        Ok(params) => params,
        Err(error) => return crate::routes::error_reply(error, &QueryParams::default()),
    };
    metrics::incr("requests");

    if !req.body.is_empty() {
        if let Err(_error) = session
            .limit_services
            .limits()
            .check_query_text(req.body.len() as u64)
        {
            return crate::routes::error_reply(
                HttpError::content_too_long(
                    req.body.len(),
                    session.limit_services.limits().max_query_text as usize,
                ),
                &params,
            );
        }
    }

    let segments = match decode_segments(&req.path) {
        Ok(segments) => segments,
        Err(error) => return crate::routes::error_reply(error, &params),
    };

    if let Some(verb) = must_not_route(&segments) {
        let error = match gate(session.profile, verb) {
            Ok(()) => HttpError::unsupported_operation(format!(
                "route [{verb}] is refused by the compatibility matrix"
            )),
            Err(error) => error,
        };
        return crate::routes::error_reply(error, &params);
    }
    // A documented plugin boundary is refused by name with its own row before
    // the generic `_plugins/*` refusal, so the reason says which surface is
    // absent (`FR-OS-1507`).
    if let Some(plugin) =
        spacestorage_search::federation::boundary::plugin_for_segments(&segments)
    {
        return crate::routes::error_reply(
            HttpError::from(spacestorage_search::federation::boundary::refusal(plugin)),
            &params,
        );
    }
    if let Some(row) = unsupported_row(&segments) {
        return crate::routes::error_reply(
            HttpError::unsupported_operation(format!(
                "route [{} {}] is not implemented in this build; see the capability matrix row {row}",
                req.method, req.path
            )),
            &params,
        );
    }

    let mut captures: BTreeMap<&'static str, String> = BTreeMap::new();
    let mut found = Vec::new();
    let mut allow = Vec::new();
    let segment_refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    route_trie().collect(&segment_refs, &mut captures, &mut found, &mut allow);

    let method = req.method.to_ascii_uppercase();
    let Some((route, captures)) = found
        .into_iter()
        .find(|(route, _)| method_allowed(*route, &method))
    else {
        if allow.is_empty() {
            return crate::routes::error_reply(
                HttpError::not_found(format!(
                    "no route for [{} {}]",
                    req.method, req.path
                )),
                &params,
            );
        }
        allow.sort_unstable();
        allow.dedup();
        return crate::routes::error_reply(HttpError::method_not_allowed(&allow), &params);
    };

    if let Err(error) = gate(session.profile, route.gate_verb()) {
        return crate::routes::error_reply(error, &params);
    }

    // Central authorization (`T187`; FR-OS-1409). Every route resolves here, so
    // no route can bypass the decision. With no identity store wired the
    // historical compatibility credential is the only caller and this is a
    // no-op; with a model wired a denial is a `403 security_exception` naming
    // the missing privilege.
    let index_capture = captures.get("index").cloned();
    if let (Some(model), Some(principal)) = (
        session.security.as_ref(),
        session.security_principal.as_ref(),
    ) {
        let action = route.action(index_capture.clone());
        if let Err(denial) = model.authorize(principal, &action) {
            return crate::routes::error_reply(HttpError::forbidden(denial.message()), &params);
        }
    }

    let result = {
        let engine = match session.search.clone() {
            Some(engine) => engine,
            None => {
                let reason = session
                    .search_absent_reason
                    .clone()
                    .unwrap_or_else(|| "no search engine is wired into this node".to_string());
                return crate::routes::error_reply(HttpError::engine_absent(reason), &params);
            }
        };
        // A task exists because this request is really running (`T186`); the
        // handle removes the row when the route returns.
        let task = engine.tasks().register(route.verb(), req.path.clone());
        let cancel = task.token().clone();
        session.current_task = Some(task);
        let context = RouteContext {
            session,
            engine,
            method: &method,
            query: &params,
            params: &captures,
            body: &req.body,
            cancel: Some(&cancel),
        };
        crate::routes::dispatch(route.into(), context).await
    };
    session.current_task = None;

    // One event per served route, in that route's audit domain (`T189`).
    if let Some(model) = session.security.as_ref() {
        let outcome = if result.is_ok() {
            AuditOutcome::Success
        } else {
            AuditOutcome::Failure
        };
        model.record_served(
            session.security_principal.as_ref(),
            route.audit_domain(),
            format!("{method} {}", route.verb()),
            index_capture,
            outcome,
        );
    }
    match result {
        Ok(reply) => reply,
        Err(error) => crate::routes::error_reply(error, &params),
    }
}

fn method_allowed(route: Route, method: &str) -> bool {
    // Mirrors `route_trie()` exactly: the trie decides which paths exist, this
    // function decides which verbs are accepted on them (`§2` route table).
    let methods: &[&str] = match route {
        Route::Info
        | Route::Cat
        | Route::CatIndices
        | Route::CatShards
        | Route::CatNodes
        | Route::CatHealth
        | Route::CatAliases
        | Route::CatTemplates
        | Route::CatCount
        | Route::CatSegments
        | Route::CatAllocation
        | Route::CatFielddata
        | Route::CatMaster
        | Route::CatNodeAttrs
        | Route::CatPendingTasks
        | Route::CatPlugins
        | Route::CatRecovery
        | Route::CatRepositories
        | Route::CatSnapshots
        | Route::CatThreadPool
        | Route::ClusterHealth
        | Route::ClusterState
        | Route::ClusterStats
        | Route::ClusterSettingsGet
        | Route::Nodes
        | Route::NodesStats
        | Route::NodesPlugins
        | Route::InfoNodes
        | Route::TaskList
        | Route::TaskGet
        | Route::Plugins
        | Route::SecurityRoles
        | Route::SecurityRoleGet
        | Route::SecurityRoleMappings
        | Route::SecurityUsers
        | Route::SecurityAccount
        | Route::SecurityAudit
        | Route::GetIndex
        | Route::MappingGet
        | Route::MappingFieldGet
        | Route::GetDoc => &["GET", "HEAD"],
        Route::ClusterReroute => &["POST"],
        Route::ClusterAllocationExplain => &["GET", "POST"],
        Route::ClusterSettingsPut => &["PUT"],
        Route::TaskCancel => &["POST"],
        Route::NodesHotThreads => &["GET", "POST"],
        Route::CreateIndex => &["PUT"],
        Route::DeleteIndex => &["DELETE"],
        Route::MappingPut => &["PUT", "POST"],
        Route::IndexDoc | Route::CreateDoc | Route::UpdateDoc => &["PUT", "POST"],
        Route::DeleteDoc => &["DELETE"],
        Route::Mget => &["GET", "POST"],
        Route::Bulk => &["POST", "PUT"],
        Route::Search
        | Route::Count
        | Route::Msearch
        | Route::FieldCaps
        | Route::ValidateQuery
        | Route::SearchShards
        | Route::CacheClear
        | Route::Refresh
        | Route::RefreshAll
        | Route::Flush
        | Route::FlushAll
        | Route::Analyze => &["GET", "POST"],
        Route::SearchScroll => &["GET", "POST", "DELETE"],
        Route::PitOpen => &["POST"],
        Route::PitClose => &["DELETE"],
        Route::DeleteByQuery | Route::UpdateByQuery => &["POST"],
        Route::Aliases => &["GET", "POST"],
        Route::AliasGet
        | Route::SettingsGet
        | Route::Stats
        | Route::Segments
        | Route::Recovery
        | Route::ResolveIndex
        | Route::IndexTemplateGet
        | Route::ComponentTemplateGet
        | Route::SnapshotRepositories
        | Route::SnapshotRepositoryGet
        | Route::SnapshotGet
        | Route::SnapshotAll => &["GET", "HEAD"],
        Route::AliasPut | Route::IndexTemplatePut | Route::ComponentTemplatePut => {
            &["PUT", "POST"]
        }
        Route::AliasDelete | Route::IndexTemplateDelete | Route::ComponentTemplateDelete => {
            &["DELETE"]
        }
        Route::SnapshotRepositoryPut | Route::SnapshotCreate => &["PUT", "POST"],
        Route::SnapshotRepositoryDelete | Route::SnapshotDelete => &["DELETE"],
        Route::SettingsPut => &["PUT"],
        Route::OpenIndex | Route::CloseIndex => &["POST"],
        Route::ForceMerge | Route::IndexTemplateSimulate | Route::IndexTemplateSimulateIndex => {
            &["POST"]
        }
        Route::SnapshotRestore | Route::SnapshotRepositoryVerify => &["POST"],
        Route::DataStreamGet
        | Route::DataStreamStats
        | Route::IsmPolicyGet
        | Route::IsmExplain
        | Route::IlmPolicyGet
        | Route::IlmExplain
        | Route::IlmStatus => &["GET", "HEAD"],
        Route::DataStreamCreate | Route::IsmPolicyPut | Route::IlmPolicyPut => &["PUT", "POST"],
        Route::DataStreamDelete | Route::IsmPolicyDelete | Route::IlmPolicyDelete => &["DELETE"],
        Route::DataStreamRollover
        | Route::Rollover
        | Route::IsmAdd
        | Route::IsmRemove
        | Route::IsmRetry
        | Route::IlmStart
        | Route::IlmStop => &["POST"],
        Route::IngestPipelineList | Route::NodesIngest => &["GET"],
        Route::IngestPipelineGet | Route::ScriptGet => &["GET", "HEAD"],
        Route::IngestPipelinePut | Route::ScriptPut => &["PUT", "POST"],
        Route::IngestPipelineDelete | Route::ScriptDelete => &["DELETE"],
        Route::IngestPipelineSimulate
        | Route::ScriptExecute
        | Route::Sql
        | Route::SqlExplain
        | Route::SqlClose
        | Route::Ppl
        | Route::PplExplain
        | Route::Reindex
        | Route::TransformStart
        | Route::TransformStop => &["POST"],
        Route::SearchPipelineList
        | Route::TransformList
        | Route::TransformStatsAll
        | Route::RemoteInfo
        | Route::Clusters => &["GET", "HEAD"],
        Route::SearchPipelineGet
        | Route::TransformGet
        | Route::TransformExplain
        | Route::TransformStats => &["GET", "HEAD"],
        Route::SearchPipelinePut | Route::TransformPut => &["PUT", "POST"],
        Route::SearchPipelineDelete | Route::TransformDelete => &["DELETE"],
    };
    methods.contains(&method)
}

fn decode_segments(path: &str) -> Result<Vec<String>, HttpError> {
    let mut segments = Vec::new();
    for raw in path.trim_start_matches('/').split('/') {
        if raw.is_empty() {
            continue;
        }
        segments.push(crate::http::request::percent_decode(raw)?);
    }
    Ok(segments)
}

// ---------------------------------------------------------------------------
// Response shaping
// ---------------------------------------------------------------------------

/// Apply `pretty`, `filter_path` and content type, producing the bytes the
/// connection loop frames.
pub fn finalize(reply: RouteReply, query: &QueryParams) -> Response {
    match reply.body {
        Body::Json(mut value) => {
            if let Some(patterns) = query.filter_path() {
                value = filter_paths(&value, &patterns);
            }
            let bytes = if query.pretty() {
                serde_json::to_vec_pretty(&value)
            } else {
                serde_json::to_vec(&value)
            }
            .unwrap_or_else(|_| b"{}".to_vec());
            Response {
                status: reply.status,
                body: bytes,
                content_type: crate::http::RESPONSE_CONTENT_TYPE,
                headers: reply.headers,
            }
        }
        Body::Text(text) => Response {
            status: reply.status,
            body: text.into_bytes(),
            content_type: crate::http::TEXT_CONTENT_TYPE,
            headers: reply.headers,
        },
    }
}

/// `filter_path` subset: `a.b`, `a.*`, and comma-separated patterns.
fn filter_paths(value: &Value, patterns: &str) -> Value {
    let mut out = Value::Null;
    for pattern in patterns.split(',') {
        let segments: Vec<&str> = pattern
            .trim()
            .split('.')
            .filter(|segment| !segment.is_empty())
            .collect();
        if segments.is_empty() {
            continue;
        }
        if let Some(picked) = pick(value, &segments) {
            merge(&mut out, picked);
        }
    }
    out
}

fn pick(value: &Value, segments: &[&str]) -> Option<Value> {
    let Some((head, rest)) = segments.split_first() else {
        return Some(value.clone());
    };
    match value {
        Value::Object(map) => {
            if *head == "*" {
                let mut out = Map::new();
                for (key, child) in map {
                    if let Some(picked) = pick(child, rest) {
                        out.insert(key.clone(), picked);
                    }
                }
                if out.is_empty() {
                    None
                } else {
                    Some(Value::Object(out))
                }
            } else {
                map.get(*head).and_then(|child| pick(child, rest)).map(|picked| {
                    let mut out = Map::new();
                    out.insert((*head).to_string(), picked);
                    Value::Object(out)
                })
            }
        }
        Value::Array(items) => {
            let picked: Vec<Value> = items.iter().filter_map(|item| pick(item, segments)).collect();
            if picked.is_empty() {
                None
            } else {
                Some(Value::Array(picked))
            }
        }
        _ => None,
    }
}

fn merge(dst: &mut Value, src: Value) {
    match (dst, src) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in right {
                merge(left.entry(key).or_insert(Value::Null), value);
            }
        }
        (Value::Array(left), Value::Array(right)) => left.extend(right),
        (slot, other) => *slot = other,
    }
}

/// A tiny in-process counter so the backpressure hook has a real number; it is
/// not a metric registry and never leaves the handler.
mod metrics {
    use std::sync::atomic::{AtomicU64, Ordering};

    static REQUESTS: AtomicU64 = AtomicU64::new(0);

    pub fn incr(_name: &str) {
        REQUESTS.fetch_add(1, Ordering::Relaxed);
    }
}

impl From<Route> for crate::routes::RouteId {
    fn from(route: Route) -> Self {
        match route {
            Route::Info => Self::Info,
            Route::Cat => Self::Cat,
            Route::CatIndices => Self::CatIndices,
            Route::CatShards => Self::CatShards,
            Route::CatNodes => Self::CatNodes,
            Route::CatHealth => Self::CatHealth,
            Route::CatAliases => Self::CatAliases,
            Route::CatTemplates => Self::CatTemplates,
            Route::CatCount => Self::CatCount,
            Route::CatSegments => Self::CatSegments,
            Route::CatAllocation => Self::CatAllocation,
            Route::CatFielddata => Self::CatFielddata,
            Route::CatMaster => Self::CatMaster,
            Route::CatNodeAttrs => Self::CatNodeAttrs,
            Route::CatPendingTasks => Self::CatPendingTasks,
            Route::CatPlugins => Self::CatPlugins,
            Route::CatRecovery => Self::CatRecovery,
            Route::CatRepositories => Self::CatRepositories,
            Route::CatSnapshots => Self::CatSnapshots,
            Route::CatThreadPool => Self::CatThreadPool,
            Route::ClusterHealth => Self::ClusterHealth,
            Route::ClusterState => Self::ClusterState,
            Route::ClusterStats => Self::ClusterStats,
            Route::ClusterReroute => Self::ClusterReroute,
            Route::ClusterAllocationExplain => Self::ClusterAllocationExplain,
            Route::ClusterSettingsGet => Self::ClusterSettingsGet,
            Route::ClusterSettingsPut => Self::ClusterSettingsPut,
            Route::Nodes => Self::Nodes,
            Route::NodesStats => Self::NodesStats,
            Route::NodesPlugins => Self::NodesPlugins,
            Route::NodesHotThreads => Self::NodesHotThreads,
            Route::InfoNodes => Self::Nodes,
            Route::TaskList => Self::TaskList,
            Route::TaskGet => Self::TaskGet,
            Route::TaskCancel => Self::TaskCancel,
            Route::Plugins => Self::Plugins,
            Route::SecurityRoles => Self::SecurityRoles,
            Route::SecurityRoleGet => Self::SecurityRoleGet,
            Route::SecurityRoleMappings => Self::SecurityRoleMappings,
            Route::SecurityUsers => Self::SecurityUsers,
            Route::SecurityAccount => Self::SecurityAccount,
            Route::SecurityAudit => Self::SecurityAudit,
            Route::CreateIndex => Self::CreateIndex,
            Route::GetIndex => Self::GetIndex,
            Route::DeleteIndex => Self::DeleteIndex,
            Route::MappingGet => Self::MappingGet,
            Route::MappingPut => Self::MappingPut,
            Route::MappingFieldGet => Self::MappingFieldGet,
            Route::IndexDoc => Self::IndexDoc,
            Route::CreateDoc => Self::CreateDoc,
            Route::GetDoc => Self::GetDoc,
            Route::DeleteDoc => Self::DeleteDoc,
            Route::UpdateDoc => Self::UpdateDoc,
            Route::Mget => Self::Mget,
            Route::Bulk => Self::Bulk,
            Route::Search => Self::Search,
            Route::SearchScroll => Self::SearchScroll,
            Route::PitOpen => Self::PitOpen,
            Route::PitClose => Self::PitClose,
            Route::Count => Self::Count,
            Route::Msearch => Self::Msearch,
            Route::FieldCaps => Self::FieldCaps,
            Route::ValidateQuery => Self::ValidateQuery,
            Route::SearchShards => Self::SearchShards,
            Route::CacheClear => Self::CacheClear,
            Route::Refresh => Self::Refresh,
            Route::RefreshAll => Self::RefreshAll,
            Route::Flush => Self::Flush,
            Route::FlushAll => Self::FlushAll,
            Route::DeleteByQuery => Self::DeleteByQuery,
            Route::UpdateByQuery => Self::UpdateByQuery,
            Route::Analyze => Self::Analyze,
            Route::Aliases => Self::Aliases,
            Route::AliasGet => Self::AliasGet,
            Route::AliasPut => Self::AliasPut,
            Route::AliasDelete => Self::AliasDelete,
            Route::SettingsGet => Self::SettingsGet,
            Route::SettingsPut => Self::SettingsPut,
            Route::OpenIndex => Self::OpenIndex,
            Route::CloseIndex => Self::CloseIndex,
            Route::ForceMerge => Self::ForceMerge,
            Route::Stats => Self::Stats,
            Route::Segments => Self::Segments,
            Route::Recovery => Self::Recovery,
            Route::ResolveIndex => Self::ResolveIndex,
            Route::IndexTemplatePut => Self::IndexTemplatePut,
            Route::IndexTemplateGet => Self::IndexTemplateGet,
            Route::IndexTemplateDelete => Self::IndexTemplateDelete,
            Route::IndexTemplateSimulate => Self::IndexTemplateSimulate,
            Route::IndexTemplateSimulateIndex => Self::IndexTemplateSimulateIndex,
            Route::ComponentTemplatePut => Self::ComponentTemplatePut,
            Route::ComponentTemplateGet => Self::ComponentTemplateGet,
            Route::ComponentTemplateDelete => Self::ComponentTemplateDelete,
            Route::SnapshotRepositories => Self::SnapshotRepositories,
            Route::SnapshotRepositoryPut => Self::SnapshotRepositoryPut,
            Route::SnapshotRepositoryVerify => Self::SnapshotRepositoryVerify,
            Route::SnapshotRepositoryGet => Self::SnapshotRepositoryGet,
            Route::SnapshotRepositoryDelete => Self::SnapshotRepositoryDelete,
            Route::SnapshotCreate => Self::SnapshotCreate,
            Route::SnapshotGet => Self::SnapshotGet,
            Route::SnapshotAll => Self::SnapshotAll,
            Route::SnapshotDelete => Self::SnapshotDelete,
            Route::SnapshotRestore => Self::SnapshotRestore,
            Route::DataStreamCreate => Self::DataStreamCreate,
            Route::DataStreamGet => Self::DataStreamGet,
            Route::DataStreamDelete => Self::DataStreamDelete,
            Route::DataStreamRollover => Self::DataStreamRollover,
            Route::DataStreamStats => Self::DataStreamStats,
            Route::Rollover => Self::Rollover,
            Route::IsmPolicyPut => Self::IsmPolicyPut,
            Route::IsmPolicyGet => Self::IsmPolicyGet,
            Route::IsmPolicyDelete => Self::IsmPolicyDelete,
            Route::IsmAdd => Self::IsmAdd,
            Route::IsmRemove => Self::IsmRemove,
            Route::IsmExplain => Self::IsmExplain,
            Route::IsmRetry => Self::IsmRetry,
            Route::IlmPolicyPut => Self::IlmPolicyPut,
            Route::IlmPolicyGet => Self::IlmPolicyGet,
            Route::IlmPolicyDelete => Self::IlmPolicyDelete,
            Route::IlmExplain => Self::IlmExplain,
            Route::IlmStatus => Self::IlmStatus,
            Route::IlmStart => Self::IlmStart,
            Route::IlmStop => Self::IlmStop,
            Route::IngestPipelineList => Self::IngestPipelineList,
            Route::IngestPipelineGet => Self::IngestPipelineGet,
            Route::IngestPipelinePut => Self::IngestPipelinePut,
            Route::IngestPipelineDelete => Self::IngestPipelineDelete,
            Route::IngestPipelineSimulate => Self::IngestSimulate,
            Route::NodesIngest => Self::NodesIngest,
            Route::ScriptGet => Self::ScriptGet,
            Route::ScriptPut => Self::ScriptPut,
            Route::ScriptDelete => Self::ScriptDelete,
            Route::ScriptExecute => Self::ScriptExecute,
            Route::Sql => Self::Sql,
            Route::SqlExplain => Self::SqlExplain,
            Route::SqlClose => Self::SqlClose,
            Route::Ppl => Self::Ppl,
            Route::PplExplain => Self::PplExplain,
            Route::Reindex => Self::Reindex,
            Route::SearchPipelineList => Self::SearchPipelineList,
            Route::SearchPipelineGet => Self::SearchPipelineGet,
            Route::SearchPipelinePut => Self::SearchPipelinePut,
            Route::SearchPipelineDelete => Self::SearchPipelineDelete,
            Route::TransformList => Self::TransformList,
            Route::TransformGet => Self::TransformGet,
            Route::TransformPut => Self::TransformPut,
            Route::TransformDelete => Self::TransformDelete,
            Route::TransformStart => Self::TransformStart,
            Route::TransformStop => Self::TransformStop,
            Route::TransformExplain => Self::TransformExplain,
            Route::TransformStats => Self::TransformStats,
            Route::TransformStatsAll => Self::TransformStatsAll,
            Route::RemoteInfo => Self::RemoteInfo,
            Route::Clusters => Self::Clusters,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, RwLock};
    use spacestorage_types::ContainerCatalog;

    fn sample_request(raw: &str) -> HttpRequest {
        let (req, _) = HttpRequest::parse(raw.as_bytes()).expect("parse");
        req
    }

    #[test]
    fn http_parse_and_route_crud() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);

        let create = sample_request(
            "PUT /docs HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(matches!(route(&mut s, &create), EsReply::Ok(_)));

        let index = sample_request(concat!(
            "PUT /docs/_doc/1 HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 17\r\n",
            "\r\n",
            r#"{"title":"hello"}"#
        ));
        assert!(matches!(route(&mut s, &index), EsReply::Ok(_)));

        let search = sample_request(concat!(
            "POST /docs/_search HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 37\r\n",
            "\r\n",
            r#"{"query":{"match":{"title":"hello"}}}"#
        ));
        match route(&mut s, &search) {
            EsReply::Ok(v) => assert!(v["hits"]["total"]["value"].as_u64().unwrap() >= 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn search_q_only_with_empty_body() {
        let (verb, needle) = classify_search(b"", Some("q=title:hello"));
        assert_eq!(verb, "SEARCH_QUERY_STRING");
        assert_eq!(needle, "title:hello");
    }

    #[test]
    fn search_body_classified_before_q_param() {
        let script_body = br#"{"query":{"script":{"script":"1"}}}"#;
        let (verb, _) = classify_search(script_body, Some("q=title:hello"));
        assert_eq!(verb, "SCRIPT");

        let match_body = br#"{"query":{"match":{"title":"hello"}}}"#;
        let (verb, _) = classify_search(match_body, Some("q=other"));
        assert_eq!(verb, "SEARCH_MATCH");
    }

    #[test]
    fn get_search_with_body_classifies_like_post() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);

        let create = sample_request(
            "PUT /docs HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(matches!(route(&mut s, &create), EsReply::Ok(_)));

        let index = sample_request(concat!(
            "PUT /docs/_doc/1 HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 17\r\n",
            "\r\n",
            r#"{"title":"hello"}"#
        ));
        assert!(matches!(route(&mut s, &index), EsReply::Ok(_)));

        let search = sample_request(concat!(
            "GET /docs/_search HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 37\r\n",
            "\r\n",
            r#"{"query":{"match":{"title":"hello"}}}"#
        ));
        match route(&mut s, &search) {
            EsReply::Ok(v) => assert!(v["hits"]["total"]["value"].as_u64().unwrap() >= 1),
            other => panic!("{other:?}"),
        }

        let bad = sample_request(concat!(
            "GET /docs/_search?q=title:hello HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 35\r\n",
            "\r\n",
            r#"{"query":{"script":{"script":"1"}}}"#
        ));
        match route(&mut s, &bad) {
            EsReply::Error { status, body } => {
                assert_eq!(status, 400);
                assert_eq!(
                    body["error"]["type"].as_str(),
                    Some("illegal_argument_exception")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn search_script_query_must_not() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let search = sample_request(concat!(
            "POST /docs/_search HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 35\r\n",
            "\r\n",
            r#"{"query":{"script":{"script":"1"}}}"#
        ));
        match route(&mut s, &search) {
            EsReply::Error { status, body } => {
                assert_eq!(status, 400);
                assert_eq!(
                    body["error"]["type"].as_str(),
                    Some("illegal_argument_exception")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn search_null_or_empty_query_must_not_even_with_terms_agg() {
        let bodies = [
            br#"{"query":null,"aggs":{"t":{"terms":{"field":"id"}}}}"#.as_slice(),
            br#"{"query":{},"aggs":{"t":{"terms":{"field":"id"}}}}"#.as_slice(),
        ];
        for body in bodies {
            let (verb, _) = classify_search(body, None);
            assert_eq!(verb, "SCRIPT", "body = {body:?}");
        }
    }

    #[test]
    fn search_match_with_terms_agg_classifies_as_must_agg() {
        let body = br#"{"query":{"match":{"title":"hello"}},"aggs":{"t":{"terms":{"field":"title"}}}}"#;
        let (verb, field) = classify_search(body, None);
        assert_eq!(verb, "AGG_TERMS");
        assert_eq!(field, "title");
    }

    #[test]
    fn search_terms_plus_forbidden_agg_must_not() {
        let mixed = br#"{"aggs":{"t":{"terms":{"field":"id"}},"h":{"date_histogram":{"field":"@timestamp"}}}}"#;
        let (verb, _) = classify_search(mixed, None);
        assert_eq!(verb, "SCRIPT");

        let terms_only = br#"{"aggs":{"t":{"terms":{"field":"id"}}}}"#;
        let (verb, field) = classify_search(terms_only, None);
        assert_eq!(verb, "AGG_TERMS");
        assert_eq!(field, "id");

        let terms_and_avg = br#"{"aggs":{"t":{"terms":{"field":"id"}},"a":{"avg":{"field":"n"}}}}"#;
        let (verb, _) = classify_search(terms_and_avg, None);
        assert_ne!(verb, "SCRIPT");
        assert!(matches!(
            verb.as_str(),
            "AGG_TERMS" | "AGG_MIN" | "AGG_MAX" | "AGG_SUM" | "AGG_AVG" | "AGG_HISTOGRAM"
                | "AGG_VALUE_COUNT"
        ));
    }

    #[test]
    fn search_date_histogram_agg_must_not() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let search = sample_request(concat!(
            "POST /docs/_search HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 56\r\n",
            "\r\n",
            r#"{"aggs":{"h":{"date_histogram":{"field":"@timestamp"}}}}"#
        ));
        match route(&mut s, &search) {
            EsReply::Error { status, .. } => assert_eq!(status, 400),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn ingest_route_must_not() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let req = sample_request(
            "PUT /_ingest/pipeline/p1 HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}",
        );
        match route(&mut s, &req) {
            EsReply::Error { status, .. } => assert_eq!(status, 400),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn delete_doc_cat_and_list_routes_dispatch() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);

        let create = sample_request(
            "PUT /docs HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(matches!(route(&mut s, &create), EsReply::Ok(_)));

        let index = sample_request(concat!(
            "PUT /docs/_doc/del-me HTTP/1.1\r\n",
            "Host: x\r\n",
            "Content-Length: 2\r\n",
            "\r\n",
            "{}"
        ));
        assert!(matches!(route(&mut s, &index), EsReply::Ok(_)));

        let delete = sample_request(
            "DELETE /docs/_doc/del-me HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        match route(&mut s, &delete) {
            EsReply::Ok(v) => assert_eq!(v["result"].as_str(), Some("deleted")),
            other => panic!("{other:?}"),
        }

        let cat_req = sample_request("GET /_cat HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n");
        match route(&mut s, &cat_req) {
            EsReply::Ok(v) => assert!(v.get("acknowledged").is_some()),
            other => panic!("{other:?}"),
        }

        let list_req = sample_request(
            "GET /_cat/indices HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        match route(&mut s, &list_req) {
            EsReply::Ok(v) => assert!(v.get("acknowledged").is_some()),
            other => panic!("{other:?}"),
        }

        let missing = sample_request(
            "GET /nope/_unknown/extra HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        );
        match route(&mut s, &missing) {
            EsReply::Error { body, .. } => {
                assert_eq!(
                    body["error"]["type"].as_str(),
                    Some("index_not_found_exception")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn query_parameters_are_validated_not_ignored() {
        let params = QueryParams::parse(Some("pretty&refresh=true&bogus=1")).unwrap();
        assert!(params.pretty());
        assert_eq!(params.boolean("refresh").unwrap(), Some(true));
        let error = params.ensure_known(&["refresh"]).expect_err("bogus");
        assert_eq!(error.status, 400);
        assert!(error.reason.contains("bogus"));
    }

    #[test]
    fn filter_path_selects_a_documented_subset() {
        let value = json!({
            "took": 1,
            "hits": {"total": {"value": 2}, "hits": [{"_id": "a"}, {"_id": "b"}]},
            "other": true
        });
        let filtered = filter_paths(&value, "hits.hits._id");
        assert_eq!(filtered["hits"]["hits"][1]["_id"], "b");
        assert!(filtered.get("took").is_none());
        let wildcard = filter_paths(&value, "hits.*");
        assert_eq!(wildcard["hits"]["total"]["value"], 2);
    }

    fn segments(path: &str) -> Vec<String> {
        path.trim_start_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn scroll_and_pit_routes_are_served() {
        fn resolve(path: &str, method: &str) -> Route {
            let segments = segments(path);
            let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
            let mut captures = BTreeMap::new();
            let mut found = Vec::new();
            let mut allow = Vec::new();
            route_trie().collect(&refs, &mut captures, &mut found, &mut allow);
            found
                .into_iter()
                .find(|(route, _)| method_allowed(*route, method))
                .map(|(route, _)| route)
                .unwrap_or_else(|| panic!("no route for [{method} {path}]"))
        }

        assert_eq!(resolve("_search/scroll", "GET"), Route::SearchScroll);
        assert_eq!(resolve("_search/scroll", "POST"), Route::SearchScroll);
        assert_eq!(resolve("_search/scroll", "DELETE"), Route::SearchScroll);
        assert_eq!(resolve("_pit", "POST"), Route::PitOpen);
        assert_eq!(resolve("idx/_pit", "POST"), Route::PitOpen);
        assert_eq!(resolve("_pit", "DELETE"), Route::PitClose);

        // The literal `_search/scroll` route is not shadowed by `{index}/_search`.
        assert_eq!(resolve("docs/_search", "POST"), Route::Search);
    }

    #[test]
    fn unsupported_and_must_not_routes_are_named() {
        let mappings = [
            ("_cat/ml", "OS-D1-014"),
            ("_cat/aliases_all", "OS-D1-014"),
            ("_template/x", "OS-D2-009"),
            ("_msearch/template", "OS-D6-053"),
            ("_msearch_template", "OS-D6-053"),
            ("_search_template", "OS-D6-057"),
            ("_search/template", "OS-D6-057"),
            ("_render/template", "OS-D6-057"),
            ("_search/point_in_time", "OS-D6-059"),
            ("_rank_eval", "OS-D6-058"),
            ("_clone", "OS-D2-017"),
            ("idx/_clone/target", "OS-D2-017"),
            ("idx/_split/target", "OS-D2-017"),
            ("idx/_shrink/target", "OS-D2-017"),
            ("_cluster/pending_tasks", "OS-D13-016"),
            ("_termvectors", "OS-D5-003"),
            ("idx/_termvectors/1", "OS-D5-003"),
            ("idx/_mtermvectors", "OS-D5-003"),
            ("_slm/policy", "OS-D13-003"),
            ("_plugins/_install", "OS-D14-001"),
            ("_plugins/_x", "OS-D14-002"),
            ("_plugins/_security/api/securityconfig", "OS-D13-002"),
            ("_security/_authorize", "OS-D13-002"),
            ("_opendistro/_security/roles", "OS-D13-002"),
        ];
        for (path, row) in mappings {
            assert_eq!(unsupported_row(&segments(path)), Some(row), "path = {path}");
        }

        // Supported routes never resolve to a refusal row.
        for path in [
            "_cat",
            "_cat/indices",
            "_cat/shards",
            "_cat/nodes",
            "_cat/health",
            "_cat/aliases",
            "_cat/templates",
            "_cat/count",
            "_cat/segments",
            "_cat/allocation",
            "_cat/fielddata",
            "_cat/master",
            "_cat/nodeattrs",
            "_cat/pending_tasks",
            "_cat/plugins",
            "_cat/recovery",
            "_cat/repositories",
            "_cat/snapshots",
            "_cat/thread_pool",
            "_cluster/health",
            "_cluster/state",
            "_cluster/state/metadata",
            "_cluster/stats",
            "_cluster/settings",
            "_nodes",
            "_nodes/stats",
            "_nodes/hot_threads",
            "_tasks",
            "_tasks/node:1",
            "_tasks/node:1/_cancel",
            "_plugins",
            "_plugins/_security/api/roles",
            "_plugins/_security/api/roles/all_access",
            "_plugins/_security/api/rolesmapping",
            "_plugins/_security/api/internalusers",
            "_plugins/_security/api/account",
            "_plugins/_security/api/audit",
            "_plugins/_security/authinfo",
            "_security/_authenticate",
            "_search",
            "_search/scroll",
            "_search/pipeline",
            "_search_shards",
            "idx/_search_shards",
            "_validate/query",
            "idx/_validate/query",
            "_cache/clear",
            "idx/_cache/clear",
            "_nodes/plugins",
            "_nodes/node-cat/plugins",
            "_snapshot",
            "_snapshot/primary/_verify",
            "_pit",
            "idx/_pit",
            "_scroll",
            "_msearch",
            "_field_caps",
            "_field_capabilities",
            "_field_caps_ok",
            "_alias",
            "idx/_alias",
            "_alias/current",
            "_index_template/x",
            "_index_template",
            "_component_template/x",
            "_aliases",
            "idx/_settings",
            "_settings",
            "idx/_close",
            "idx/_open",
            "idx/_forcemerge",
            "_forcemerge",
            "idx/_stats",
            "_stats",
            "idx/_segments",
            "_segments",
            "idx/_recovery",
            "_recovery",
            "_resolve/index/idx*",
            "_snapshot/primary",
            "_snapshot/primary/snap-1",
            "_snapshot/primary/_all",
            "_data_stream",
            "_data_stream/logs",
            "_data_stream/logs/_rollover",
            "_data_stream/_stats",
            "_data_stream/logs/_stats",
            "_plugins/_ism/policies",
            "_plugins/_ism/explain",
            "_plugins/_ism/_retry",
            "_plugins/_ism/_retry/logs",
            "_plugins/_sql",
            "_plugins/_sql/_explain",
            "_plugins/_sql/close",
            "_plugins/_ppl",
            "_plugins/_ppl/_explain",
            "_ingest/pipeline",
            "_ingest/pipeline/p1",
            "_ingest/pipeline/_simulate",
            "_nodes/ingest",
            "_scripts/s1",
            "_scripts/painless/_execute",
            "_reindex",
            "_ilm/policy",
            "_ilm/status",
            "_ilm/start",
            "_ilm/stop",
            "_search/pipeline",
            "_search/pipeline/pipe-1",
            "_plugins/_transform",
            "_plugins/_transform/t1",
            "_plugins/_transform/_stats",
            "_plugins/_transform/t1/_stats",
            "_remote/info",
            "_clusters",
        ] {
            assert_eq!(unsupported_row(&segments(path)), None, "path = {path}");
        }

        // The named plugin boundaries resolve to their own rows, never the
        // generic `_plugins/*` refusal.
        for (path, row) in [
            ("_plugins/_ml/models", "OS-D14-008"),
            ("_plugins/_alerting/monitors", "OS-D14-009"),
            ("_plugins/_anomaly_detection/detectors", "OS-D14-010"),
            ("_plugins/_notifications/configs", "OS-D14-011"),
            ("_plugins/_asynchronous_search", "OS-D14-012"),
            ("_plugins/_replication/follower", "OS-D14-013"),
        ] {
            assert_eq!(
                spacestorage_search::federation::boundary::row_for_segments(&segments(path)),
                Some(row),
                "path = {path}"
            );
        }

        assert_eq!(must_not_route(&segments("_ingest/pipeline/p1")), None);
        assert_eq!(must_not_route(&segments("_ml/anomaly")), Some("ML"));
        assert_eq!(must_not_route(&segments("_ccr/follow")), Some("CCR"));
    }

    #[test]
    fn unsupported_search_body_capabilities_are_named() {
        assert_eq!(
            unsupported_search_row(&json!({"query": {"script": {"script": "1"}}})),
            Some(("script", "OS-D6-009"))
        );
        assert_eq!(
            unsupported_search_row(&json!({"query": {"script_score": {"query": {"match_all": {}}}}})),
            Some(("script_score", "OS-D6-009"))
        );
        assert_eq!(
            unsupported_search_row(&json!({"suggest": {"s": {"text": "x"}}})),
            Some(("suggest", "OS-D6-010"))
        );
        for (body, expected) in [
            (json!({"profile": true}), ("profile", "OS-D6-047")),
            (json!({"collapse": {"field": "tag"}}), ("collapse", "OS-D6-044")),
            (json!({"rescore": {"query": {}}}), ("rescore", "OS-D6-045")),
            (json!({"highlight": {}}), ("highlight", "OS-D6-046")),
            (json!({"runtime_mappings": {}}), ("runtime_mappings", "OS-D6-048")),
        ] {
            assert_eq!(unsupported_search_row(&body), Some(expected), "{body}");
        }
        assert_eq!(
            unsupported_search_row(&json!({"query": {"match_all": {}}})),
            None
        );
    }
}
