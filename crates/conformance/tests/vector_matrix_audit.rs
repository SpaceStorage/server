#![cfg(feature = "complete-product")]
//! Consolidated vector conformance audit (020 Phase 13) — descriptor honesty
//! (T151), per-dialect agreement (T152), brute-force ground truth (T153), the
//! capability-matrix audit + artifact drift (T156), and the live-not-mock proof
//! (T158). FR-150–FR-153; SC-001/SC-002/SC-009/SC-010.

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use spacestorage_handler_elasticsearch::{route, EsReply, HttpRequest};
use spacestorage_handler_redis::{dispatch as redis_dispatch, RedisReply};
use spacestorage_protocol_core::{KnnArgs, VectorTypeOp};
use spacestorage_query::{CancelToken, LogicalRequest, PlannerEngine, QueryOptions};
use spacestorage_types::{AnnDescriptor, TypeCatalog};
use spacestorage_vector::capability::{
    descriptor_honesty_violations, render_json, render_markdown, write_artifacts,
    CAPABILITY_TABLE_JSON, CAPABILITY_TABLE_MD, OUT_OF_SCOPE_PROBES, VECTOR_CAPABILITY_TABLE,
};
use spacestorage_vector::filter::{Filter, FilterLeaf};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::observability::run_recall_gate;
use spacestorage_vector::{SearchRequest, SearchResult};
use support::vector_live::{brute_force_topk, EngineLab, FixturePoint, ProtocolLab};

fn ids(res: &SearchResult) -> Vec<String> {
    res.results.iter().map(|r| r.id.clone()).collect()
}

/// A well-separated 4-d fixture: `a`/`b` near `[1,0,0,0]` under cosine.
fn fixture() -> Vec<FixturePoint> {
    vec![
        FixturePoint::new("a", vec![1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "a"})),
        FixturePoint::new("b", vec![0.9, 0.1, 0.0, 0.0]).with_payload(json!({"g": "b"})),
        FixturePoint::new("c", vec![0.0, 1.0, 0.0, 0.0]).with_payload(json!({"g": "a"})),
        FixturePoint::new("d", vec![0.0, 0.0, 1.0, 0.0]).with_payload(json!({"g": "b"})),
        FixturePoint::new("e", vec![-1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "a"})),
    ]
}

// ---------------------------------------------------------------------------
// T151 — descriptor honesty (FR-153)
// ---------------------------------------------------------------------------

/// T151 (FR-153): every real complete-product descriptor is honest, and a
/// descriptor that overstates an operation, an ANN kind/op/param, or a standard
/// error fails the suite.
#[test]
fn descriptor_honesty_holds_for_real_catalog_and_rejects_overstatements() {
    let catalog = TypeCatalog::complete_product();
    for name in catalog.names() {
        let desc = catalog.get(&name).expect("registered descriptor");
        let violations = descriptor_honesty_violations(desc);
        assert!(violations.is_empty(), "{name} is dishonest: {violations:?}");
    }

    // Overstated top-level operation.
    let mut overstated = catalog.get("vector_collection").unwrap().clone();
    overstated.operations.push("listen");
    assert!(!descriptor_honesty_violations(&overstated).is_empty());

    // ANN op the kind does not have.
    let mut bad_ann = catalog.get("scann").unwrap().clone();
    bad_ann.ann = Some(AnnDescriptor {
        kind: "scann",
        operations: vec!["insert"],
        params: vec!["num_leaves"],
    });
    assert!(!descriptor_honesty_violations(&bad_ann).is_empty());

    // ANN descriptor on a non-ANN type.
    let mut alien = catalog.get("vector_collection").unwrap().clone();
    alien.ann = Some(AnnDescriptor {
        kind: "vector",
        operations: vec!["metric"],
        params: vec!["dims"],
    });
    assert!(!descriptor_honesty_violations(&alien).is_empty());
}

// ---------------------------------------------------------------------------
// T152 — per-dialect positives + negatives agree (FR-151/FR-132; SC-009)
// ---------------------------------------------------------------------------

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
                        RedisReply::Bulk(Some(b)) => Some(String::from_utf8_lossy(&b).into_owned()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect(),
        other => panic!("expected Redis array reply, got {other:?}"),
    }
}

fn dense_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    format!("[{}]", parts.join(","))
}

/// T152 (FR-151/FR-132; SC-009): the four mandatory dialects each have a positive
/// round-trip that agrees on the id set (and with the internal API), and each has
/// a negative case refused **naming the dialect and the element**.
#[test]
fn four_mandatory_dialects_agree_and_each_refuses_with_a_named_element() {
    let lab = ProtocolLab::boot();
    lab.create_collection(4, "cosine");
    let pts = fixture();
    lab.upsert(&pts);

    let query = [1.0_f32, 0.0, 0.0, 0.0];
    let k = 3;
    let internal = lab.search_ids(&query, k);
    assert_eq!(internal, brute_force_topk(&pts, &query, "cosine", k));

    // --- Positives ----------------------------------------------------------
    // Elasticsearch kNN.
    let mut es = lab.es_session();
    let es_ids = es_hit_ids(route(
        &mut es,
        &es_request(
            "POST",
            "/embeddings/_knn_search",
            &json!({"knn": {"field": "dense", "query_vector": query, "k": k}}),
        ),
    ));
    assert_eq!(es_ids, internal, "ES kNN agrees");

    // Redis SS.*.
    let mut rs = lab.redis_session();
    let redis_ids = redis_hit_ids(redis_dispatch(
        &mut rs,
        "SS.SEARCH",
        &["embeddings", "dense", &dense_literal(&query), "LIMIT", "3"],
    ));
    assert_eq!(redis_ids, internal, "Redis SS.SEARCH agrees");

    // Native pgvector-style PostgreSQL.
    let pg = lab.pg_handler();
    let ns = lab.namespace.clone();
    pg.exec_sql_vector(&ns, "audit-pg", "CREATE TABLE items (id text, embedding vector(4))")
        .expect("pg create");
    let tuples: Vec<String> = pts
        .iter()
        .map(|p| format!("('{}', '{}')", p.id, dense_literal(&p.vector)))
        .collect();
    pg.exec_sql_vector(
        &ns,
        "audit-pg",
        &format!("INSERT INTO items (id, embedding) VALUES {}", tuples.join(", ")),
    )
    .expect("pg insert");
    let sel = pg
        .exec_sql_vector(
            &ns,
            "audit-pg",
            &format!(
                "SELECT id FROM items ORDER BY embedding <-> '{}' LIMIT 3",
                dense_literal(&query)
            ),
        )
        .expect("pg select");
    let pg_ids: Vec<String> = sel
        .rows
        .iter()
        .filter_map(|r| r.first().and_then(|c| c.clone()))
        .collect();
    assert_eq!(pg_ids, internal, "pgvector `<->` agrees");

    // Generic TypeOp path.
    let engine =
        PlannerEngine::new(Arc::clone(&lab.catalog)).with_vector_capability(lab.capability());
    let op = VectorTypeOp::from_op("knn").expect("knn typed op");
    let args = KnnArgs::nearest("dense", query.to_vec(), k);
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
        .expect("generic dispatch");
    let envelope: Value =
        serde_json::from_slice(out.blob.as_ref().expect("blob")).expect("envelope");
    let generic_ids: Vec<String> = envelope["$d"]["results"]
        .as_array()
        .expect("results")
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(generic_ids, internal, "generic TypeOp agrees");

    // --- Negatives (named refusals) ----------------------------------------
    // ES: a `knn` clause without a `field`.
    match route(
        &mut es,
        &es_request(
            "POST",
            "/embeddings/_knn_search",
            &json!({"knn": {"query_vector": query, "k": 1}}),
        ),
    ) {
        EsReply::Error { body, .. } => {
            let reason = body["error"]["reason"].as_str().unwrap_or("");
            assert!(reason.contains("elasticsearch"), "{reason}");
            assert!(reason.contains("knn.field"), "{reason}");
        }
        other => panic!("ES must refuse, got {other:?}"),
    }

    // Redis: an unknown option.
    match redis_dispatch(&mut rs, "SS.SEARCH", &["embeddings", "dense", "[1,0,0,0]", "BOGUS"]) {
        RedisReply::Error(msg) => {
            assert!(msg.contains("redis"), "{msg}");
            assert!(msg.contains("BOGUS"), "{msg}");
        }
        other => panic!("Redis must refuse, got {other:?}"),
    }

    // PostgreSQL: an unknown index access method.
    let (_, msg) = pg
        .exec_sql_vector(&ns, "audit-pg", "CREATE INDEX bad ON items USING rtree (embedding)")
        .unwrap_err();
    assert!(msg.contains("postgresql"), "{msg}");
    assert!(msg.contains("rtree"), "{msg}");

    // Generic TypeOp: an unknown op.
    let err = engine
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
        .expect_err("unknown TypeOp must refuse");
    let msg = err.to_string();
    assert!(msg.contains("vector_collection"), "{msg}");
    assert!(msg.contains("teleport"), "{msg}");
}

// ---------------------------------------------------------------------------
// T153 — consolidated brute-force ground truth (FR-151; SC-002)
// ---------------------------------------------------------------------------

/// T153 (FR-151/SC-002): nearest (exact), filtered, and the recall gate are all
/// compared to brute-force ground truth with **0 mismatches / order divergence**.
#[tokio::test]
async fn nearest_filtered_and_recall_match_brute_force_with_zero_mismatches() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Hnsw)
        .await;
    let fixture = fixture();
    lab.upsert("embeddings", "dense", &fixture).await;
    lab.rebuild_index("embeddings").await;
    let query = [1.0_f32, 0.0, 0.0, 0.0];

    // nearest (exact) — 0 id-set/order mismatches.
    let exact = lab.search("embeddings", "dense", &query, 3, true).await;
    assert!(exact.exact);
    assert_eq!(
        ids(&exact),
        brute_force_topk(&fixture, &query, "cosine", 3),
        "nearest exact: 0 mismatches"
    );

    // filtered — compare against brute force over the filtered subset.
    let filter = Filter::leaf(FilterLeaf::match_value("g", "a"));
    let mut req = SearchRequest::nearest("dense", query.to_vec(), 3);
    req.filter = Some(filter);
    req.exact = true;
    let filtered = lab.search_req("embeddings", req).await.expect("filtered exact search");
    let subset: Vec<FixturePoint> = fixture
        .iter()
        .filter(|p| {
            p.payload
                .as_ref()
                .and_then(|v| v.get("g"))
                .and_then(|g| g.as_str())
                == Some("a")
        })
        .cloned()
        .collect();
    assert_eq!(subset.len(), 3);
    assert_eq!(
        ids(&filtered),
        brute_force_topk(&subset, &query, "cosine", 3),
        "filtered: 0 mismatches"
    );

    // recall gate — 100% on a separable fixture at every gated ef.
    let reports = run_recall_gate(
        &lab.engine,
        "vector",
        "embeddings",
        "dense",
        &[query.to_vec()],
        3,
        &[64, 128, 256],
        0.95,
    )
    .await
    .expect("recall gate must meet the threshold on a separable fixture");
    assert_eq!(reports.len(), 3, "one report per gated ef");
    for r in &reports {
        assert_eq!(r.recall, 1.0, "ef {}: expected exact recall on a separable fixture", r.ef);
    }
}

// ---------------------------------------------------------------------------
// T156 — capability-matrix audit + artifact drift (SC-010)
// ---------------------------------------------------------------------------

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// T156 (SC-010): the committed artifacts are byte-identical to a fresh render.
/// Set `SPACESTORAGE_REGEN_ARTIFACTS=1` to regenerate them here, then the read
/// back is still asserted equal.
#[test]
fn capability_table_artifacts_match_the_generator() {
    let root = workspace_root();
    if std::env::var("SPACESTORAGE_REGEN_ARTIFACTS").is_ok() {
        write_artifacts(&root).expect("regenerate artifacts");
    }
    let md = std::fs::read_to_string(root.join(CAPABILITY_TABLE_MD))
        .expect("committed markdown artifact (regen with SPACESTORAGE_REGEN_ARTIFACTS=1)");
    let json = std::fs::read_to_string(root.join(CAPABILITY_TABLE_JSON))
        .expect("committed json artifact (regen with SPACESTORAGE_REGEN_ARTIFACTS=1)");
    assert_eq!(
        md,
        render_markdown(VECTOR_CAPABILITY_TABLE),
        "artifact markdown drifted from the generator"
    );
    assert_eq!(
        json,
        render_json(VECTOR_CAPABILITY_TABLE),
        "artifact json drifted from the generator"
    );
}

/// T156 (SC-010): every Supported row links an existing dedicated test module;
/// every Out-of-scope row links a probe in the generated JSON.
#[test]
fn capability_matrix_links_every_row_to_a_test_module_or_probe() {
    let root = workspace_root();
    let json = std::fs::read_to_string(root.join(CAPABILITY_TABLE_JSON)).expect("json artifact");
    let parsed: Value = serde_json::from_str(&json).expect("valid json");
    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");

    let rows = parsed["rows"].as_array().expect("rows");
    let mut supported = 0usize;
    let mut oos = 0usize;
    for row in rows {
        match row["status"].as_str().expect("status") {
            "supported" => {
                supported += 1;
                assert!(row["probe"].is_null(), "Supported row must not carry a probe: {row}");
                let module = row["conformance_ref"].as_str().expect("conformance_ref");
                let path = tests_dir.join(format!("{module}.rs"));
                assert!(
                    path.exists(),
                    "Supported row {:?} links missing module {module}",
                    row["capability"]
                );
                let src = std::fs::read_to_string(&path).expect("module source");
                assert!(
                    src.contains("#[test]") || src.contains("#[tokio::test]"),
                    "module {module} carries no test case",
                );
            }
            "out_of_scope_for_now" => {
                oos += 1;
                let slug = row["probe"].as_str().expect("Out-of-scope row must carry a probe");
                assert!(
                    OUT_OF_SCOPE_PROBES.iter().any(|p| p.slug == slug),
                    "no probe registered for slug {slug}",
                );
            }
            other => panic!("unexpected status {other}"),
        }
    }
    assert_eq!(oos, 10, "the Out-of-scope set is exactly ten rows");
    assert!(supported >= 40, "the Supported set must be fully listed: {supported}");
    assert_eq!(supported + oos, rows.len());
}

// ---------------------------------------------------------------------------
// T158 — mandatory cases are live, not mock-only (FR-150)
// ---------------------------------------------------------------------------

/// T158 (FR-150): a mandatory vector case runs on the real in-process engine
/// (bounded blocking pool), not a mock — the search records a real worker thread
/// and returns real stored data.
#[tokio::test]
async fn mandatory_case_runs_live_on_a_real_engine_not_a_mock() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 3, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "embeddings",
        "dense",
        &[
            FixturePoint::new("a", vec![1.0, 0.0, 0.0]),
            FixturePoint::new("b", vec![0.0, 1.0, 0.0]),
        ],
    )
    .await;
    assert_eq!(lab.point_count("embeddings").await, 2, "the real store holds the points");

    let res = lab.search("embeddings", "dense", &[1.0, 0.0, 0.0], 1, false).await;
    assert_eq!(res.results.len(), 1);
    assert_eq!(res.results[0].id, "a", "the real engine returns the real nearest point");
    assert!(
        lab.engine.last_search_thread().is_some(),
        "the search must have run on the real engine's bounded blocking pool"
    );
}
