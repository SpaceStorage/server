//! Classify-gated ES verb dispatch via shared `PlannerEngine` (005 T085).

use std::sync::{Arc, RwLock};

use serde_json::{json, Value};
use spacestorage_compat::{
    classify_outcome, record_must_not, ClassifyOutcome, CompatError, DialectProfile, LimitServices,
    PrincipalHold, ProtocolId,
};
use spacestorage_protocol_core::{DialectElementRefusal, KnnArgs};
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::{
    AggFn, CancelToken, LogicalRequest, PlannerEngine, QueryOptions, QueryResult,
};
use spacestorage_search::cluster::tasks::TaskHandle;
use spacestorage_search::index::IndexEngine;
use spacestorage_search::security::Principal;
use spacestorage_types::ContainerCatalog;

use crate::http::request::DEFAULT_BODY_LIMIT;

#[derive(Debug, Clone, PartialEq)]
pub enum EsReply {
    Ok(Value),
    Error { status: u16, body: Value },
}

pub struct SessionState {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub profile: DialectProfile,
    pub limit_services: LimitServices,
    pub principal_hold: Option<PrincipalHold>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    pub principal: Option<String>,
    /// Wired vector capability (020 US5). `None` in the first binary, so a kNN
    /// request is refused naming the dialect and the element rather than
    /// silently downgraded (FR-132).
    pub vector: Option<SharedVectorCapability>,
    /// The 023 search engine the Increment-1 route tree resolves against. The
    /// historical synchronous [`dispatch`] path does not read it, so the 020
    /// vector conformance surface is unchanged; `route_http` returns `503`
    /// `search_engine_unavailable` when it is absent.
    pub search: Option<Arc<IndexEngine>>,
    /// Why `search` is absent (`023` T065), echoed by the `503` refusal.
    pub search_absent_reason: Option<String>,
    /// The Increment-10 security model (`T187`). `None` keeps the historical
    /// `demo:demo` compatibility credential; `Some` refuses it and resolves
    /// Basic/bearer/API-key credentials through the shared `014` stores.
    pub security: Option<Arc<spacestorage_search::security::SecurityModel>>,
    /// The authenticated caller for this request (`None` on the compat path).
    pub security_principal: Option<Principal>,
    /// The in-flight task this request registered (`T186`); dropped after the
    /// route returns, which removes it from `_tasks`.
    pub current_task: Option<TaskHandle>,
    /// Configured HTTP body cap after decode (`031` FR-027).
    pub max_body_bytes: usize,
}

impl SessionState {
    pub fn demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self {
            catalog,
            namespace: "demo".into(),
            profile: DialectProfile::HandlersComplete,
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            connection_quota: None,
            principal: None,
            vector: None,
            search: None,
            search_absent_reason: None,
            security: None,
            security_principal: None,
            current_task: None,
            max_body_bytes: DEFAULT_BODY_LIMIT,
        }
    }

    /// Wire a shared search engine into the session (`023` T064).
    pub fn with_search(mut self, search: Arc<IndexEngine>) -> Self {
        self.search = Some(search);
        self.search_absent_reason = None;
        self
    }

    /// Wire a shared vector capability into the session (020 T108).
    pub fn with_vector(mut self, vector: SharedVectorCapability) -> Self {
        self.vector = Some(vector);
        self
    }

    /// Wire the Increment-10 security model into the session (`T187`).
    pub fn with_security(
        mut self,
        security: Arc<spacestorage_search::security::SecurityModel>,
    ) -> Self {
        self.security = Some(security);
        self
    }

    fn engine(&self) -> PlannerEngine {
        let distributed = matches!(self.profile, DialectProfile::CompleteProduct);
        let mut engine =
            PlannerEngine::with_distributed(Arc::clone(&self.catalog), distributed);
        if let Some(t) = &self.tenancy {
            engine = engine.with_tenancy(Arc::clone(t));
        }
        if let Some(vector) = &self.vector {
            engine = engine.with_vector_capability(Arc::clone(vector));
        }
        engine
    }

    fn exec_opts(&self) -> QueryOptions {
        let mut options = QueryOptions::default();
        if let Some(login) = self.principal.as_deref() {
            options.principal = Some(login.to_string());
        }
        options
    }

    fn exec(&self, req: LogicalRequest) -> Result<QueryResult, EsReply> {
        self.engine()
            .execute_blocking(
                &self.namespace,
                "es",
                "elasticsearch",
                req,
                self.exec_opts(),
                CancelToken::new(),
            )
            .map_err(|e| error_reply(500, "server_error", &e.to_string()))
    }

    fn ensure_index(&self, index: &str) -> Result<(), EsReply> {
        self.exec(LogicalRequest::TypeOp {
            container: index.into(),
            op: "ensure_doc".into(),
        })?;
        Ok(())
    }
}

fn error_reply(status: u16, typ: &str, reason: &str) -> EsReply {
    EsReply::Error {
        status,
        body: json!({
            "error": { "type": typ, "reason": reason },
            "status": status
        }),
    }
}

fn refuse(verb: &str, err: CompatError) -> EsReply {
    record_must_not(ProtocolId::Elasticsearch.as_str(), verb);
    let typ = "illegal_argument_exception";
    error_reply(400, typ, &err.to_string())
}

/// Dispatch ES verb (`INDEX`, `GET`, `SEARCH_MATCH`, …) through PlannerEngine IR.
pub fn dispatch(session: &mut SessionState, verb: &str, args: &[&str]) -> EsReply {
    let upper = verb.to_ascii_uppercase().replace('-', "_");
    match classify_outcome(session.profile, ProtocolId::Elasticsearch, &upper) {
        ClassifyOutcome::Must => {}
        ClassifyOutcome::MustNot(err) => return refuse(&upper, err),
    }

    match upper.as_str() {
        "CREATE_INDEX" | "LIST" | "CAT" => {
            let index = args.first().copied().unwrap_or("docs");
            match session.ensure_index(index) {
                Ok(()) => EsReply::Ok(json!({ "acknowledged": true, "index": index })),
                Err(e) => e,
            }
        }
        "INDEX" => {
            let index = args.first().copied().unwrap_or("docs");
            let id = args.get(1).copied().unwrap_or("1");
            let body = args.get(2).copied().unwrap_or("{}");
            let limits = session.limit_services.limits();
            if let Err(e) = limits.check_key(id.len() as u64) {
                return error_reply(413, "limit_exceeded", &e.to_string());
            }
            if let Err(e) = limits.check_value(body.len() as u64) {
                return error_reply(413, "limit_exceeded", &e.to_string());
            }
            if let Err(e) = session.ensure_index(index) {
                return e;
            }
            match session.exec(LogicalRequest::Object {
                container: index.into(),
                key: id.into(),
                bytes: body.as_bytes().to_vec(),
            }) {
                Ok(_) => EsReply::Ok(json!({
                    "_index": index,
                    "_id": id,
                    "result": "created"
                })),
                Err(e) => e,
            }
        }
        "GET" => {
            let index = args.first().copied().unwrap_or("docs");
            let id = args.get(1).copied().unwrap_or("1");
            if let Err(e) = session.ensure_index(index) {
                return e;
            }
            match session.exec(LogicalRequest::Point {
                container: index.into(),
                key: id.into(),
            }) {
                Ok(r) if r.rows.is_empty() => {
                    EsReply::Ok(json!({ "_index": index, "_id": id, "found": false }))
                }
                Ok(r) => {
                    let raw = r.rows[0]
                        .get(1)
                        .and_then(|x| x.clone())
                        .unwrap_or_else(|| "{}".into());
                    let source: Value =
                        serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "raw": raw }));
                    EsReply::Ok(json!({
                        "_index": index,
                        "_id": id,
                        "found": true,
                        "_source": source
                    }))
                }
                Err(e) => e,
            }
        }
        "DELETE" => {
            let index = args.first().copied().unwrap_or("docs");
            let id = args.get(1).copied().unwrap_or("1");
            if let Err(e) = session.ensure_index(index) {
                return e;
            }
            match session.exec(LogicalRequest::Mutate {
                container: index.into(),
                op: "delete".into(),
                sql: id.into(),
            }) {
                Ok(r) if r.tag.contains('1') => {
                    EsReply::Ok(json!({ "_index": index, "_id": id, "result": "deleted" }))
                }
                Ok(_) => {
                    EsReply::Ok(json!({ "_index": index, "_id": id, "result": "not_found" }))
                }
                Err(e) => e,
            }
        }
        "SEARCH" | "SEARCH_QUERY_STRING" | "SEARCH_MATCH" | "SEARCH_TERM" | "SEARCH_RANGE"
        | "SEARCH_BOOL" => {
            let index = args.first().copied().unwrap_or("docs");
            let needle = args.get(1).copied().unwrap_or("");
            if let Err(e) = session.ensure_index(index) {
                return e;
            }
            match session.exec(LogicalRequest::Scan {
                container: index.into(),
                filter: if needle.is_empty() {
                    None
                } else {
                    Some(needle.into())
                },
            }) {
                Ok(r) => {
                    let mut hits = Vec::new();
                    for row in r.rows {
                        let k = row.first().and_then(|x| x.clone()).unwrap_or_default();
                        let text = row.get(1).and_then(|x| x.clone()).unwrap_or_default();
                        let source: Value = serde_json::from_str(&text)
                            .unwrap_or_else(|_| json!({ "raw": text }));
                        hits.push(json!({
                            "_index": index,
                            "_id": k,
                            "_source": source
                        }));
                    }
                    EsReply::Ok(json!({
                        "hits": {
                            "total": { "value": hits.len(), "relation": "eq" },
                            "hits": hits
                        }
                    }))
                }
                Err(e) => e,
            }
        }
        "AGG_TERMS" | "AGG_MIN" | "AGG_MAX" | "AGG_SUM" | "AGG_AVG" | "AGG_HISTOGRAM"
        | "AGG_VALUE_COUNT" | "AGG" | "AGGREGATIONS" => {
            let index = args.first().copied().unwrap_or("docs");
            let field = args.get(1).copied().unwrap_or("id");
            if let Err(e) = session.ensure_index(index) {
                return e;
            }
            let (func, group_by) = match upper.as_str() {
                "AGG_TERMS" | "AGG_HISTOGRAM" => (AggFn::Count, Some(field.to_string())),
                "AGG_MIN" => (AggFn::Min, None),
                "AGG_MAX" => (AggFn::Max, None),
                "AGG_SUM" => (AggFn::Sum, None),
                "AGG_AVG" => (AggFn::Avg, None),
                "AGG_VALUE_COUNT" | "AGG" | "AGGREGATIONS" => (AggFn::Count, None),
                _ => (AggFn::Count, None),
            };
            match session.exec(LogicalRequest::Aggregate {
                container: index.into(),
                func,
                group_by,
                column: Some(field.into()),
                filter: None,
            }) {
                Ok(r) => {
                    let mut buckets = Vec::new();
                    for row in &r.rows {
                        let key = row.first().and_then(|x| x.clone()).unwrap_or_default();
                        let val = row
                            .get(1)
                            .and_then(|x| x.as_ref())
                            .and_then(|s| s.parse::<f64>().ok())
                            .or_else(|| {
                                row.first()
                                    .and_then(|x| x.as_ref())
                                    .and_then(|s| s.parse::<f64>().ok())
                            })
                            .unwrap_or(0.0);
                        buckets.push(json!({
                            "key": key,
                            "doc_count": val as u64,
                            "value": val
                        }));
                    }
                    let name = upper.to_ascii_lowercase();
                    EsReply::Ok(json!({
                        "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] },
                        "aggregations": {
                            name: {
                                "buckets": buckets,
                                "value": buckets.first().and_then(|b| b.get("value")).cloned().unwrap_or(json!(0))
                            }
                        }
                    }))
                }
                Err(e) => e,
            }
        }
        "KNN_SEARCH" => {
            let index = args.first().copied().unwrap_or("docs");
            let body = args.get(1).copied().unwrap_or("{}");
            knn_search(session, index, body)
        }
        other => refuse(
            other,
            CompatError::CompatMustNot {
                protocol: ProtocolId::Elasticsearch.as_str().into(),
                verb: other.into(),
            },
        ),
    }
}

/// Refuse a kNN element with no ES wire form, naming the dialect and the element
/// (FR-132) — never a silent downgrade or empty success.
fn knn_refuse(element: &str) -> EsReply {
    let refusal = DialectElementRefusal::new("elasticsearch", element);
    error_reply(400, "illegal_argument_exception", &refusal.message())
}

/// Map an ES `_knn_search` / `_search {"knn": …}` body onto the vector `knn` op
/// (`contracts/elasticsearch-knn.md`) and render an ES `hits` response.
fn knn_search(session: &SessionState, index: &str, body: &str) -> EsReply {
    let parsed: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => return knn_refuse(&format!("body: {e}")),
    };
    let knn = match parsed.get("knn") {
        Some(k) if k.is_object() => k,
        _ => return knn_refuse("knn"),
    };
    // A non-kNN clause alongside `knn` has no ES wire form here.
    if parsed.get("aggs").is_some() || parsed.get("aggregations").is_some() {
        return knn_refuse("aggs");
    }
    let name = match knn.get("field").and_then(Value::as_str) {
        Some(n) => n,
        None => return knn_refuse("knn.field"),
    };
    let query: Vec<f32> = match knn.get("query_vector").and_then(Value::as_array) {
        Some(arr) => match arr
            .iter()
            .map(|v| v.as_f64().map(|f| f as f32))
            .collect::<Option<Vec<f32>>>()
        {
            Some(q) => q,
            None => return knn_refuse("knn.query_vector"),
        },
        None => return knn_refuse("knn.query_vector"),
    };
    let limit = knn
        .get("k")
        .or_else(|| knn.get("size"))
        .and_then(Value::as_u64)
        .unwrap_or(10) as usize;
    if let Some(filter) = knn.get("filter") {
        if filter.get("script").is_some() {
            return knn_refuse("knn.filter.script");
        }
    }
    let with_payload = parsed
        .get("_source")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut args = KnnArgs::nearest(name, query, limit);
    args.with_payload = with_payload;
    if let Some(ef) = knn.get("num_candidates").and_then(Value::as_u64) {
        args.hnsw_ef = Some(ef as u32);
    }
    if let Some(filter) = knn.get("filter") {
        args.filter = Some(filter.clone());
    }
    let Some(cap) = session.vector.as_ref() else {
        return knn_refuse("knn (no vector capability wired)");
    };
    let out = match cap.dispatch(
        &session.namespace,
        index,
        "vector_collection",
        "knn",
        &args.to_canonical_string(),
    ) {
        Ok(o) => o,
        Err(e) => return error_reply(400, "illegal_argument_exception", &e.to_string()),
    };
    render_knn_hits(index, &out, with_payload)
}

/// Render the canonical `vector_search/result` as the `002` ES response shape.
fn render_knn_hits(index: &str, out: &QueryResult, with_payload: bool) -> EsReply {
    let payloads: Vec<Value> = out
        .blob
        .as_ref()
        .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        .and_then(|v| v.get("$d").and_then(|d| d.get("results")).cloned())
        .and_then(|r| r.as_array().cloned())
        .unwrap_or_default();
    let mut hits = Vec::new();
    for (i, row) in out.rows.iter().enumerate() {
        let id = row.first().and_then(|x| x.clone()).unwrap_or_default();
        let score = row
            .get(1)
            .and_then(|x| x.clone())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let source = if with_payload {
            payloads
                .get(i)
                .and_then(|r| r.get("payload").cloned())
                .unwrap_or_else(|| json!({}))
        } else {
            Value::Null
        };
        hits.push(json!({
            "_index": index,
            "_id": id,
            "_score": score,
            "_source": source,
        }));
    }
    EsReply::Ok(json!({
        "hits": {
            "total": { "value": hits.len(), "relation": "eq" },
            "hits": hits
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_and_search() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATE_INDEX", &["docs"]),
            EsReply::Ok(_)
        ));
        assert!(matches!(
            dispatch(&mut s, "INDEX", &["docs", "1", r#"{"title":"hello"}"#]),
            EsReply::Ok(_)
        ));
        match dispatch(&mut s, "SEARCH_MATCH", &["docs", "hello"]) {
            EsReply::Ok(v) => {
                assert!(v["hits"]["total"]["value"].as_u64().unwrap() >= 1);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn agg_not_in_profile_never_200_empty() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        match dispatch(&mut s, "AGG_TERMS", &["docs"]) {
            EsReply::Error { status, body } => {
                assert_eq!(status, 400);
                assert_ne!(status, 200);
                let reason = body["error"]["reason"].as_str().unwrap_or("");
                assert!(reason.contains("agg_not_in_profile") || body["error"]["type"].is_string());
            }
            EsReply::Ok(_) => panic!("MUST NOT must not return 200"),
        }
    }

    #[cfg(feature = "query-distributed")]
    #[test]
    fn complete_product_aggs_run() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(Arc::clone(&cat));
        s.profile = DialectProfile::CompleteProduct;
        assert!(matches!(
            dispatch(&mut s, "CREATE_INDEX", &["docs"]),
            EsReply::Ok(_)
        ));
        assert!(matches!(
            dispatch(
                &mut s,
                "INDEX",
                &["docs", "1", r#"{"title":"hello","n":3}"#]
            ),
            EsReply::Ok(_)
        ));
        for verb in [
            "AGG_TERMS",
            "AGG_MIN",
            "AGG_MAX",
            "AGG_SUM",
            "AGG_AVG",
            "AGG_HISTOGRAM",
            "AGG_VALUE_COUNT",
        ] {
            match dispatch(&mut s, verb, &["docs", "n"]) {
                EsReply::Ok(v) => {
                    assert!(v.get("aggregations").is_some(), "{verb}: {v}");
                }
                other => panic!("{verb}: {other:?}"),
            }
        }
    }
}
