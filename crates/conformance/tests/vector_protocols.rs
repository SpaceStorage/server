#![cfg(feature = "complete-product")]
//! Four mandatory dialect protocol conformance (US5) (020 T095–T101; FR-130–FR-134).
//!
//! One nearest search agrees between the internal API and every wired dialect
//! surface (ES `_knn_search` / `_search {"knn": …}`, the Redis `SS.*` family,
//! the native pgvector-style PostgreSQL surface, and the generic
//! `TypeOp`/`VectorQuery` path the simple handlers lower onto), each dialect's
//! negative case is refused **naming the dialect and the element** with no silent
//! downgrade, and a collection created in one dialect is reachable through the
//! others with a consistent describe.
//!
//! Native pgvector-style PostgreSQL (T097) and the Cassandra negative case (T099)
//! are wired below; the four simple handlers' generic `TypeOp` emission (T106) is
//! exercised against the shared engine.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use support::vector_live::{brute_force_topk, FixturePoint, ProtocolLab};

use spacestorage_handler_elasticsearch::{route, EsReply, HttpRequest};
use spacestorage_handler_redis::{dispatch as redis_dispatch, RedisReply};
use spacestorage_protocol_core::{KnnArgs, VectorTypeOp};
use spacestorage_query::{CancelToken, LogicalRequest, PlannerEngine, QueryOptions};

/// The best-first ids of a canonical `vector_search/result` (`rows` = `[id, score]`).
fn typeop_ids(out: &spacestorage_query::QueryResult) -> Vec<String> {
    out.rows
        .iter()
        .filter_map(|r| r.first().and_then(|c| c.clone()))
        .collect()
}

/// A PostgreSQL array literal for a dense vector.
fn dense_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", parts.join(","))
}

fn fixture() -> Vec<FixturePoint> {
    vec![
        FixturePoint::new("a", vec![1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "a"})),
        FixturePoint::new("b", vec![0.9, 0.1, 0.0, 0.0]).with_payload(json!({"g": "b"})),
        FixturePoint::new("c", vec![0.0, 1.0, 0.0, 0.0]).with_payload(json!({"g": "c"})),
        FixturePoint::new("d", vec![0.0, 0.0, 1.0, 0.0]).with_payload(json!({"g": "d"})),
        FixturePoint::new("e", vec![-1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "e"})),
    ]
}

fn es_request(method: &str, path: &str, body: &Value) -> HttpRequest {
    HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        query: None,
        headers: HashMap::new(),
        body: serde_json::to_vec(body).expect("encode body"),
    }
}

fn es_hit_ids(reply: EsReply) -> Vec<String> {
    match reply {
        EsReply::Ok(v) => v["hits"]["hits"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|h| h["_id"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        other => panic!("expected ES 200, got {other:?}"),
    }
}

fn redis_hit_ids(reply: RedisReply) -> Vec<String> {
    match reply {
        RedisReply::Array(entries) => entries
            .into_iter()
            .filter_map(|e| match e {
                RedisReply::Array(pair) => {
                    pair.into_iter().next().and_then(|id| match id {
                        RedisReply::Bulk(Some(b)) => {
                            Some(String::from_utf8_lossy(&b).into_owned())
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect(),
        other => panic!("expected Redis array reply, got {other:?}"),
    }
}

/// T095 (US5.1; SC-009): ES `_knn_search` and `_search {"knn": …}` follow the
/// `002` ES mapping and return the same id set as the internal API for the same
/// query.
#[test]
fn es_knn_routes_match_the_internal_api() {
    let lab = ProtocolLab::boot();
    lab.create_collection(4, "cosine");
    let pts = fixture();
    lab.upsert(&pts);

    let query = [1.0_f32, 0.0, 0.0, 0.0];
    let internal = lab.search_ids(&query, 3);
    assert_eq!(internal, brute_force_topk(&pts, &query, "cosine", 3));

    let mut session = lab.es_session();
    let mut body = json!({"knn": {"field": "dense", "query_vector": query, "k": 3}});
    let knn = es_hit_ids(route(&mut session, &es_request("POST", "/embeddings/_knn_search", &body)));
    assert_eq!(knn, internal, "`_knn_search` must agree with the internal API");

    // The `_search` form carries the same top-level `knn` clause.
    body = json!({"knn": {"field": "dense", "query_vector": query, "k": 3}});
    let search = es_hit_ids(route(
        &mut session,
        &es_request("POST", "/embeddings/_search", &body),
    ));
    assert_eq!(search, internal, "`_search {{\"knn\": …}}` must agree");
}

/// T096 (US5.2; SC-009): the Redis `SS.*` family create/upsert/search/delete
/// round-trips correctly through the real command surface.
#[test]
fn redis_ss_family_round_trips() {
    let lab = ProtocolLab::boot();
    let mut s = lab.redis_session();

    match redis_dispatch(
        &mut s,
        "SS.CREATE",
        &["embeddings", "dense", "3", "cosine"],
    ) {
        RedisReply::Ok => {}
        other => panic!("SS.CREATE: {other:?}"),
    }
    for (id, vec, payload) in [
        ("a", "[1,0,0]", r#"{"g":"a"}"#),
        ("b", "[0,1,0]", r#"{"g":"b"}"#),
        ("c", "[0,0,1]", r#"{"g":"c"}"#),
    ] {
        match redis_dispatch(&mut s, "SS.UPSERT", &["embeddings", id, vec, payload]) {
            RedisReply::Ok => {}
            other => panic!("SS.UPSERT {id}: {other:?}"),
        }
    }

    match redis_dispatch(&mut s, "SS.COUNT", &["embeddings"]) {
        RedisReply::Integer(3) => {}
        other => panic!("SS.COUNT: {other:?}"),
    }

    let hits = redis_hit_ids(redis_dispatch(
        &mut s,
        "SS.SEARCH",
        &["embeddings", "dense", "[1,0,0]", "LIMIT", "2"],
    ));
    assert_eq!(hits, vec!["a".to_string(), "b".to_string()]);

    match redis_dispatch(&mut s, "SS.GET", &["embeddings", "a"]) {
        RedisReply::Bulk(Some(bytes)) => {
            let v: Value = serde_json::from_slice(&bytes).expect("get json");
            assert_eq!(v["id"], "a");
            assert_eq!(v["payload"]["g"], "a");
        }
        other => panic!("SS.GET: {other:?}"),
    }

    match redis_dispatch(&mut s, "SS.DELETE", &["embeddings", "c"]) {
        RedisReply::Integer(1) => {}
        other => panic!("SS.DELETE: {other:?}"),
    }
    match redis_dispatch(&mut s, "SS.SEARCH", &["embeddings", "dense", "[0,0,1]", "LIMIT", "3"]) {
        RedisReply::Array(entries) => assert_eq!(entries.len(), 2, "c was deleted"),
        other => panic!("SS.SEARCH after delete: {other:?}"),
    }

    // SCROLL lists ids; INFO returns the canonical collection describe; DROP.
    match redis_dispatch(&mut s, "SS.SCROLL", &["embeddings", "LIMIT", "10"]) {
        RedisReply::Array(ids) => assert_eq!(ids.len(), 2),
        other => panic!("SS.SCROLL: {other:?}"),
    }
    match redis_dispatch(&mut s, "SS.INFO", &["embeddings"]) {
        RedisReply::Bulk(Some(bytes)) => {
            let v: Value = serde_json::from_slice(&bytes).expect("info json");
            assert_eq!(v["$type"], "vector_collection/collection");
            assert_eq!(v["$d"]["name"], "embeddings");
        }
        other => panic!("SS.INFO: {other:?}"),
    }
    match redis_dispatch(&mut s, "SS.DROP", &["embeddings"]) {
        RedisReply::Integer(1) => {}
        other => panic!("SS.DROP: {other:?}"),
    }
    match redis_dispatch(&mut s, "SS.COUNT", &["embeddings"]) {
        RedisReply::Error(_) => {}
        other => panic!("SS.COUNT after drop must refuse: {other:?}"),
    }
}

/// T098 (US5.3; FR-130): the generic `TypeOp` path — the typed lowering every
/// simple handler reuses (`protocol-core` `VectorTypeOp`/`KnnArgs`) — dispatches
/// to the engine and returns the canonical `vector_search/result` representation.
#[test]
fn generic_typeop_dispatch_returns_canonical_result() {
    let lab = ProtocolLab::boot();
    lab.create_collection(4, "cosine");
    let pts = fixture();
    lab.upsert(&pts);

    // The typed op the generic surfaces lower to.
    let op = VectorTypeOp::from_op("knn").expect("knn is a typed op");
    assert_eq!(op.engine_op(), Some("knn"));
    let args = KnnArgs::nearest("dense", vec![1.0, 0.0, 0.0, 0.0], 2);

    let engine =
        PlannerEngine::new(Arc::clone(&lab.catalog)).with_vector_capability(lab.capability());
    let out = engine
        .execute_blocking(
            &lab.namespace,
            "s",
            "generic",
            LogicalRequest::VectorQuery {
                container: lab.collection.clone(),
                op: op.as_str().to_string(),
                args: args.to_canonical_string(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .expect("generic vector dispatch");

    assert_eq!(out.tag, "vector_search/result");
    let envelope: Value =
        serde_json::from_slice(out.blob.as_ref().expect("canonical blob")).expect("envelope json");
    assert_eq!(envelope["$type"], "vector_search/result");
    let ids: Vec<String> = envelope["$d"]["results"]
        .as_array()
        .expect("results")
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(ids, lab.search_ids(&[1.0, 0.0, 0.0, 0.0], 2));
}

/// T099 (US5.4; FR-132): each wired dialect refuses an element with no wire form,
/// naming the dialect and the element, with no silent downgrade.
///
/// PostgreSQL and Cassandra are not wired yet (T104/T110) — their refusals are a
/// residual, and nothing here claims to cover them.
#[test]
fn dialect_negative_cases_refuse_naming_dialect_and_element() {
    let lab = ProtocolLab::boot();
    lab.create_collection(4, "cosine");
    lab.upsert(&fixture());

    // ES: a `knn` clause with no `field` cannot be expressed.
    let mut session = lab.es_session();
    let reply = route(
        &mut session,
        &es_request(
            "POST",
            "/embeddings/_knn_search",
            &json!({"knn": {"query_vector": [1.0, 0.0, 0.0, 0.0], "k": 1}}),
        ),
    );
    match reply {
        EsReply::Error { status, body } => {
            assert_eq!(status, 400);
            let reason = body["error"]["reason"].as_str().unwrap_or("");
            assert!(reason.contains("elasticsearch"), "{reason}");
            assert!(reason.contains("knn.field"), "{reason}");
        }
        other => panic!("ES must refuse, got {other:?}"),
    }

    // ES: a script filter has no vector wire form.
    let reply = route(
        &mut session,
        &es_request(
            "POST",
            "/embeddings/_knn_search",
            &json!({"knn": {
                "field": "dense", "query_vector": [1.0, 0.0, 0.0, 0.0], "k": 1,
                "filter": {"script": {"script": "1"}}
            }}),
        ),
    );
    match reply {
        EsReply::Error { body, .. } => {
            let reason = body["error"]["reason"].as_str().unwrap_or("");
            assert!(reason.contains("elasticsearch"), "{reason}");
            assert!(reason.contains("script"), "{reason}");
        }
        other => panic!("ES must refuse the script filter, got {other:?}"),
    }

    // Redis: an unknown option is refused naming `redis` and the option.
    let mut rs = lab.redis_session();
    match redis_dispatch(
        &mut rs,
        "SS.SEARCH",
        &["embeddings", "dense", "[1,0,0,0]", "BOGUSOPT"],
    ) {
        RedisReply::Error(msg) => {
            assert!(msg.contains("redis"), "{msg}");
            assert!(msg.contains("BOGUSOPT"), "{msg}");
        }
        other => panic!("Redis must refuse the option, got {other:?}"),
    }

    // Redis: a script filter has no vector wire form.
    match redis_dispatch(
        &mut rs,
        "SS.SEARCH",
        &[
            "embeddings",
            "dense",
            "[1,0,0,0]",
            "FILTER",
            r#"{"script": {"script": "1"}}"#,
        ],
    ) {
        RedisReply::Error(msg) => {
            assert!(msg.contains("redis"), "{msg}");
            assert!(msg.contains("script"), "{msg}");
        }
        other => panic!("Redis must refuse the script filter, got {other:?}"),
    }
}

/// T100 (US5.5; FR-133/SC-009): a collection created through one dialect is
/// reachable (searchable + countable + described) through the others, with a
/// consistent type name and config.
#[test]
fn collection_created_in_one_dialect_is_reachable_from_the_others() {
    let lab = ProtocolLab::boot();

    // Create + populate entirely through the Redis dialect.
    let mut rs = lab.redis_session();
    assert!(matches!(
        redis_dispatch(&mut rs, "SS.CREATE", &["embeddings", "dense", "3", "euclid"]),
        RedisReply::Ok
    ));
    for (id, vec) in [("a", "[0,0,0]"), ("b", "[5,5,5]"), ("c", "[10,10,10]")] {
        assert!(matches!(
            redis_dispatch(&mut rs, "SS.UPSERT", &["embeddings", id, vec]),
            RedisReply::Ok
        ));
    }

    // The internal API and the ES dialect both see it.
    let internal = lab.search_ids(&[0.0, 0.0, 0.0], 2);
    assert_eq!(internal, vec!["a".to_string(), "b".to_string()]);

    let mut es = lab.es_session();
    let es_ids = es_hit_ids(route(
        &mut es,
        &es_request(
            "POST",
            "/embeddings/_knn_search",
            &json!({"knn": {"field": "dense", "query_vector": [0.0, 0.0, 0.0], "k": 2}}),
        ),
    ));
    assert_eq!(es_ids, internal, "ES sees the Redis-created collection");

    // Redis still counts/describes it; the catalog agrees on the type name.
    assert!(matches!(
        redis_dispatch(&mut rs, "SS.COUNT", &["embeddings"]),
        RedisReply::Integer(3)
    ));
    let model = lab
        .catalog
        .read()
        .unwrap()
        .describe(&lab.namespace, &lab.collection)
        .expect("collection registered")
        .model
        .machine_name()
        .to_string();
    assert_eq!(model, "vector_collection");
}

/// T101 (FR-134): the vector surface stays out of the first-binary profile, so
/// the `017` Redis suite, `compat_wire_*`, `dialect_pg.rs`, and `first_binary.rs`
/// gates are unaffected by the vector suites (the gate command
/// `cargo test -p spacestorage-conformance --features complete-product` plus
/// `--features redis-dialect` for the `017` gate is run in CI).
#[test]
fn vector_surface_stays_out_of_first_binary() {
    use spacestorage_compat::DialectProfile;

    let lab = ProtocolLab::boot();

    // ES kNN is not a first-binary verb: the classification refuses it.
    let mut es = lab.es_session();
    es.profile = DialectProfile::FirstBinary;
    match route(
        &mut es,
        &es_request(
            "POST",
            "/embeddings/_knn_search",
            &json!({"knn": {"field": "dense", "query_vector": [1.0], "k": 1}}),
        ),
    ) {
        EsReply::Error { status, .. } => assert_eq!(status, 400),
        other => panic!("first-binary ES must refuse kNN, got {other:?}"),
    }

    // Redis `SS.*` is a complete-product-only command family.
    let mut rs = lab.redis_session();
    rs.profile = DialectProfile::FirstBinary;
    assert!(matches!(
        redis_dispatch(&mut rs, "SS.CREATE", &["embeddings", "dense", "3"]),
        RedisReply::Error(_)
    ));
}

/// T111 (FR-010; edge case): an unknown `TypeOp` (bare or typed `VectorQuery`)
/// is refused naming the type and the operation — never silently executed.
#[test]
fn unknown_vector_op_refused_naming_type_and_op() {
    let lab = ProtocolLab::boot();
    lab.create_collection(3, "cosine");

    let engine =
        PlannerEngine::new(Arc::clone(&lab.catalog)).with_vector_capability(lab.capability());

    let bare = engine
        .execute_blocking(
            &lab.namespace,
            "s",
            "generic",
            LogicalRequest::TypeOp {
                container: lab.collection.clone(),
                op: "teleport".into(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .expect_err("unknown bare TypeOp must refuse");
    let msg = bare.to_string();
    assert!(msg.contains("vector_collection"), "{msg}");
    assert!(msg.contains("teleport"), "{msg}");

    let typed = engine
        .execute_blocking(
            &lab.namespace,
            "s",
            "generic",
            LogicalRequest::VectorQuery {
                container: lab.collection.clone(),
                op: "teleport".into(),
                args: "{}".into(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
        .expect_err("unknown typed VectorQuery must refuse");
    let msg = typed.to_string();
    assert!(msg.contains("vector_collection"), "{msg}");
    assert!(msg.contains("teleport"), "{msg}");
}

/// T112 (FR-133): the collection describe path reports a consistent type name and
/// config whether read through the internal API, the generic capability, or the
/// Redis `SS.INFO` surface.
#[test]
fn cross_dialect_describe_is_consistent() {
    let lab = ProtocolLab::boot();
    lab.create_collection(3, "euclid");

    let internal = lab
        .engine
        .describe_collection(&lab.namespace, &lab.collection)
        .expect("internal describe");
    assert_eq!(internal.name, "embeddings");
    assert_eq!(internal.vectors.len(), 1);
    assert_eq!(internal.vectors[0].name, "dense");
    assert_eq!(internal.vectors[0].dimension, 3);
    assert_eq!(internal.vectors[0].metric, "euclid");

    // Generic capability describe returns the canonical collection envelope.
    let cap = lab.capability();
    use spacestorage_query::capability::VectorCapability;
    let out = cap
        .dispatch(
            &lab.namespace,
            &lab.collection,
            "vector_collection",
            "vector_describe",
            "{}",
        )
        .expect("capability describe");
    assert_eq!(out.tag, "vector_collection/collection");
    let generic: Value = serde_json::from_slice(out.blob.as_ref().unwrap()).expect("envelope");
    assert_eq!(generic["$type"], "vector_collection/collection");

    // The Redis dialect reports the very same name/config.
    let mut rs = lab.redis_session();
    let redis_info = match redis_dispatch(&mut rs, "SS.INFO", &["embeddings"]) {
        RedisReply::Bulk(Some(bytes)) => {
            serde_json::from_slice::<Value>(&bytes).expect("info envelope")
        }
        other => panic!("SS.INFO: {other:?}"),
    };

    assert_eq!(redis_info["$d"]["name"], generic["$d"]["name"]);
    assert_eq!(redis_info["$d"]["vectors"], generic["$d"]["vectors"]);
    assert_eq!(generic["$d"]["vectors"][0]["name"], "dense");
    assert_eq!(generic["$d"]["vectors"][0]["dimension"], 3);
    assert_eq!(generic["$d"]["vectors"][0]["metric"], "euclid");
}

/// T097 (US5.6; FR-131/SC-009): the native pgvector-style PostgreSQL surface —
/// `vector(d)`/`halfvec(d)`/`sparsevec(d)` — creates the same collection/points
/// and an operator query returns the same nearest id set as the internal API.
#[test]
fn pgvector_surface_matches_the_internal_api() {
    let lab = ProtocolLab::boot();
    let pg = lab.pg_handler();
    let ns = lab.namespace.clone();
    let pts = fixture();

    // `vector(d)` option-less default metric is euclid.
    pg.exec_sql_vector(
        &ns,
        "pg-t097-a",
        "CREATE TABLE items (id text, embedding vector(4))",
    )
    .expect("pgvector CREATE TABLE");
    let tuples: Vec<String> = pts
        .iter()
        .map(|p| format!("('{}', '{}')", p.id, dense_literal(&p.vector)))
        .collect();
    let insert = format!("INSERT INTO items (id, embedding) VALUES {}", tuples.join(", "));
    pg.exec_sql_vector(&ns, "pg-t097-a", &insert)
        .expect("pgvector INSERT");

    let query = [1.0_f32, 0.0, 0.0, 0.0];
    let expected = brute_force_topk(&pts, &query, "euclid", 3);
    let sel = pg
        .exec_sql_vector(
            &ns,
            "pg-t097-a",
            "SELECT id FROM items ORDER BY embedding <-> '[1,0,0,0]' LIMIT 3",
        )
        .expect("pgvector SELECT");
    let ids: Vec<String> = sel
        .rows
        .iter()
        .filter_map(|r| r.first().and_then(|c| c.clone()))
        .collect();
    assert_eq!(ids, expected, "pgvector `<->` must agree with the internal API");

    // The collection is visible/describable through the internal API with the
    // declared type + config (FR-133).
    let described = lab.engine.describe_collection(&ns, "items").expect("describe");
    assert_eq!(described.vectors[0].name, "embedding");
    assert_eq!(described.vectors[0].dimension, 4);
    assert_eq!(described.vectors[0].metric, "euclid");

    // `halfvec(d)` → float16, `sparsevec(d)` → sparse index.
    pg.exec_sql_vector(
        &ns,
        "pg-t097-b",
        "CREATE TABLE hv (id text, embedding halfvec(4))",
    )
    .expect("halfvec create");
    pg.exec_sql_vector(
        &ns,
        "pg-t097-c",
        "CREATE TABLE sv (id text, embedding sparsevec(4))",
    )
    .expect("sparsevec create");
    let hv = lab.engine.describe_collection(&ns, "hv").expect("hv describe");
    assert_eq!(hv.vectors[0].datatype, "float16");
    let sv = lab.engine.describe_collection(&ns, "sv").expect("sv describe");
    assert_eq!(sv.vectors[0].index, "sparse");
}

/// T097 (US5.6; FR-131): every pgvector operator maps to its metric and ordering —
/// `<->` euclid, `<=>` cosine, `<#>` dot, `<+>` manhattan.
#[test]
fn pgvector_operators_match_their_metrics() {
    let lab = ProtocolLab::boot();
    let pg = lab.pg_handler();
    let ns = lab.namespace.clone();
    let pts = fixture();
    let query = [1.0_f32, 0.0, 0.0, 0.0];
    let lit = dense_literal(&query);

    for (collection, metric, op) in [
        ("cos", "cosine", "<=>"),
        ("dotc", "dot", "<#>"),
        ("man", "manhattan", "<+>"),
    ] {
        // Non-L2 metrics are fixed on the named vector at creation (through the
        // shared capability), then queried through the PostgreSQL surface.
        lab.create_collection_named(collection, "embedding", 4, metric);
        lab.upsert_named(collection, "embedding", &pts);
        let expected = brute_force_topk(&pts, &query, metric, 3);
        let sql = format!(
            "SELECT id FROM {collection} ORDER BY embedding {op} '{lit}' LIMIT 3"
        );
        let sel = pg
            .exec_sql_vector(&ns, "pg-t097-ops", &sql)
            .unwrap_or_else(|e| panic!("{op} on {collection}: {e:?}"));
        let ids: Vec<String> = sel
            .rows
            .iter()
            .filter_map(|r| r.first().and_then(|c| c.clone()))
            .collect();
        assert_eq!(ids, expected, "operator {op} must order by {metric}");
    }
}

/// T097/T110 (FR-131/FR-132): pgvector index access methods are accepted for a
/// matching metric and refused — naming `postgresql` and the element — otherwise.
#[test]
fn pgvector_index_methods_and_refusals() {
    let lab = ProtocolLab::boot();
    let pg = lab.pg_handler();
    let ns = lab.namespace.clone();

    pg.exec_sql_vector(
        &ns,
        "pg-t097-idx",
        "CREATE TABLE items (id text, embedding vector(4))",
    )
    .expect("create items");
    pg.exec_sql_vector(
        &ns,
        "pg-t097-idx",
        "CREATE INDEX items_hnsw ON items USING hnsw (embedding vector_l2_ops)",
    )
    .expect("hnsw l2 index");

    // A dot-metric collection accepts `ivfflat ... vector_ip_ops`.
    lab.create_collection_named("dotc", "embedding", 4, "dot");
    pg.exec_sql_vector(
        &ns,
        "pg-t097-idx",
        "CREATE INDEX dotc_ivf ON dotc USING ivfflat (embedding vector_ip_ops)",
    )
    .expect("ivfflat ip index");

    // Unknown access method → refused naming the dialect and the method.
    let (_, msg) = pg
        .exec_sql_vector(
            &ns,
            "pg-t097-idx",
            "CREATE INDEX bad ON items USING rtree (embedding)",
        )
        .unwrap_err();
    assert!(msg.contains("postgresql"), "{msg}");
    assert!(msg.contains("rtree"), "{msg}");

    // Metric-contradicting ops class → refused naming the dialect and the element.
    let (_, msg) = pg
        .exec_sql_vector(
            &ns,
            "pg-t097-idx",
            "CREATE INDEX bad2 ON items USING hnsw (embedding vector_cosine_ops)",
        )
        .unwrap_err();
    assert!(msg.contains("postgresql"), "{msg}");
    assert!(msg.contains("vector_cosine_ops"), "{msg}");

    // A metric-contradicting operator on a query → refused, never silently
    // re-scored (the engine orders by the named vector's declared metric).
    let (_, msg) = pg
        .exec_sql_vector(
            &ns,
            "pg-t097-idx",
            "SELECT id FROM items ORDER BY embedding <#> '[1,0,0,0]' LIMIT 1",
        )
        .unwrap_err();
    assert!(msg.contains("postgresql"), "{msg}");
    assert!(msg.contains("<#>"), "{msg}");
}

/// T106 (US5.3; FR-130/FR-133): a vector `TypeOp` emitted from each simple handler
/// (S3/WebDAV/Cassandra/ClickHouse) is dispatched to the shared engine and returns
/// the canonical `vector_search/result`; an unknown op is refused naming the
/// dialect and the op.
#[test]
fn generic_typeop_emitted_from_simple_handlers_is_canonical() {
    let lab = ProtocolLab::boot();
    lab.create_collection(4, "cosine");
    lab.upsert(&fixture());

    let cap = lab.capability();
    let expected = lab.search_ids(&[1.0, 0.0, 0.0, 0.0], 3);
    let args = json!({
        "vector_name": "dense",
        "query": [1.0, 0.0, 0.0, 0.0],
        "limit": 3,
    })
    .to_string();

    let s3 = spacestorage_handler_s3::emit_vector_type_op(
        &lab.catalog,
        &lab.namespace,
        &cap,
        &lab.collection,
        "knn",
        &args,
    )
    .expect("s3 emission");
    assert_eq!(s3.tag, "vector_search/result");
    assert_eq!(typeop_ids(&s3), expected, "S3 TypeOp agrees");

    let dav = spacestorage_handler_webdav::emit_vector_type_op(
        &lab.catalog,
        &lab.namespace,
        &cap,
        &lab.collection,
        "knn",
        &args,
    )
    .expect("webdav emission");
    assert_eq!(typeop_ids(&dav), expected, "WebDAV TypeOp agrees");

    let cql = spacestorage_handler_cassandra::emit_vector_type_op(
        &lab.catalog,
        &lab.namespace,
        &cap,
        &lab.collection,
        "knn",
        &args,
    )
    .expect("cassandra emission");
    assert_eq!(typeop_ids(&cql), expected, "Cassandra TypeOp agrees");

    let ch = spacestorage_handler_clickhouse::emit_vector_type_op(
        &lab.catalog,
        &lab.namespace,
        &cap,
        &lab.collection,
        "knn",
        &args,
    )
    .expect("clickhouse emission");
    assert_eq!(typeop_ids(&ch), expected, "ClickHouse TypeOp agrees");

    // An unknown op is refused naming the dialect and the op — never executed.
    match spacestorage_handler_s3::emit_vector_type_op(
        &lab.catalog,
        &lab.namespace,
        &cap,
        &lab.collection,
        "teleport",
        &args,
    ) {
        Err(spacestorage_handler_s3::S3Reply::Error { message, .. }) => {
            assert!(message.contains("s3"), "{message}");
            assert!(message.contains("teleport"), "{message}");
        }
        other => panic!("S3 must refuse the unknown op, got {other:?}"),
    }
}

/// T110 (FR-132): the Cassandra surface refuses an element with no CQL wire form,
/// naming `cassandra` and the element.
#[test]
fn cassandra_typeop_refuses_element_without_wire_form() {
    let lab = ProtocolLab::boot();
    lab.create_collection(4, "cosine");
    lab.upsert(&fixture());
    let cap = lab.capability();

    let args = json!({
        "vector_name": "dense",
        "query": [1.0, 0.0, 0.0, 0.0],
        "limit": 1,
        "filter": {"script": {"script": "1"}},
    })
    .to_string();
    match spacestorage_handler_cassandra::emit_vector_type_op(
        &lab.catalog,
        &lab.namespace,
        &cap,
        &lab.collection,
        "knn",
        &args,
    ) {
        Err(spacestorage_handler_cassandra::CassandraReply::Error { message, .. }) => {
            assert!(message.contains("cassandra"), "{message}");
            assert!(message.contains("script"), "{message}");
        }
        other => panic!("Cassandra must refuse the script filter, got {other:?}"),
    }
}
