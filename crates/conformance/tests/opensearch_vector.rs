//! `023` Phase 6 (T129–T140): the `knn_vector`/`dense_vector` projection over
//! the `020` vector engine.
//!
//! Every case boots a fresh [`OsLab`] and drives the real HTTP router into the
//! real [`spacestorage_search::index::IndexEngine`]. The oracle in this file is
//! plain arithmetic over the same vectors (no second ANN implementation): it
//! only checks that the dialect reports the documented projection of the
//! metric, not an invented number.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};

use support::os_live::{OsLab, Reply};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn create(lab: &OsLab, index: &str, properties: Value) -> Reply {
    lab.json(
        "PUT",
        &format!("/{index}"),
        &json!({
            "settings": { "number_of_replicas": 0 },
            "mappings": { "properties": properties }
        }),
    )
    .await
}

async fn put_doc(lab: &OsLab, index: &str, id: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}/_doc/{id}?refresh=true"), &body)
        .await
}

async fn search(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("POST", &format!("/{index}/_search"), &body).await
}

fn hits(reply: &Reply) -> Vec<Value> {
    reply.json()["hits"]["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("hits.hits missing: {}", reply.text()))
        .clone()
}

fn ids(reply: &Reply) -> Vec<String> {
    hits(reply)
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id").to_string())
        .collect()
}

fn score_of(reply: &Reply, id: &str) -> f32 {
    hits(reply)
        .iter()
        .find(|hit| hit["_id"] == id)
        .and_then(|hit| hit["_score"].as_f64())
        .unwrap_or_else(|| panic!("hit [{id}] missing: {}", reply.text())) as f32
}

fn assert_close(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-3,
        "{what}: actual [{actual}] expected [{expected}]"
    );
}

fn knn(field: &str, vector: Value, k: u32) -> Value {
    json!({ "field": field, "vector": vector, "k": k })
}

fn l2(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y) * (x - y))
        .sum::<f32>()
        .sqrt()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (na * nb)
}

fn projected_l2(distance: f32) -> f32 {
    (1.0 / (1.0 + distance.max(0.0))).clamp(0.0, 1.0)
}

fn projected_cosine(similarity: f32) -> f32 {
    ((1.0 + similarity) / 2.0).clamp(0.0, 1.0)
}

fn l2_index() -> Value {
    json!({
        "kind": { "type": "keyword" },
        "embedding": {
            "type": "knn_vector",
            "dimension": 2,
            "method": { "name": "flat", "space_type": "l2" }
        }
    })
}

const L2_DOCS: [(&str, [f32; 2], &str); 4] = [
    ("d1", [0.0, 0.0], "a"),
    ("d2", [1.0, 0.0], "b"),
    ("d3", [0.0, 2.0], "a"),
    ("d4", [3.0, 0.0], "b"),
];

async fn boot_l2(lab: &OsLab) -> Reply {
    let created = create(lab, "vec", l2_index()).await;
    assert_eq!(created.status, 200, "{}", created.text());
    for (id, vector, kind) in L2_DOCS {
        let reply = put_doc(
            lab,
            "vec",
            id,
            json!({ "kind": kind, "embedding": vector }),
        )
        .await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }
    created
}

// ---------------------------------------------------------------------------
// T129/T130 — mapping, section round-trip, field caps
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_vector_mapping_dense_and_knn() {
    let lab = OsLab::boot().await;
    let created = create(
        &lab,
        "vec",
        json!({
            "embedding": {
                "type": "knn_vector",
                "dimension": 2,
                "method": { "name": "hnsw", "engine": "lucene", "space_type": "l2" }
            },
            "dense": {
                "type": "dense_vector",
                "dims": 3,
                "similarity": "cosine"
            }
        }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());

    let mapping = lab.request("GET", "/vec/_mapping").await;
    let body = mapping.json();
    let properties = &body["vec"]["mappings"]["properties"];
    assert_eq!(properties["embedding"]["type"], "knn_vector");
    assert_eq!(properties["embedding"]["dimension"], 2);
    assert_eq!(properties["embedding"]["similarity"], "l2");
    // The `dense_vector` spelling is kept, and its dimension round-trips.
    assert_eq!(properties["dense"]["type"], "dense_vector");
    assert_eq!(properties["dense"]["dimension"], 3);

    // The raw vector is in `_source` verbatim (it is not the storage location).
    let reply = put_doc(
        &lab,
        "vec",
        "d1",
        json!({ "embedding": [0.0, 0.0], "dense": [1.0, 0.0, 0.0] }),
    )
    .await;
    assert_eq!(reply.status, 201, "{}", reply.text());
    let got = lab.request("GET", "/vec/_doc/d1").await;
    assert_eq!(got.json()["_source"]["embedding"], json!([0.0, 0.0]));
    assert_eq!(got.json()["_source"]["dense"], json!([1.0, 0.0, 0.0]));

    // `_field_caps` reports the vector capability rather than a generic type.
    let caps = lab.request("GET", "/vec/_field_caps").await;
    let caps = caps.json();
    let embedding = &caps["fields"]["embedding"]["knn_vector"];
    assert_eq!(embedding["dimension"], 2);
    assert_eq!(embedding["space_type"], "l2");
    assert_eq!(embedding["searchable"], true);
    assert_eq!(caps["fields"]["dense"]["knn_vector"]["dimension"], 3);

    // A vector field cannot be a sort key: the documented ordering is `_score`.
    let refused = search(
        &lab,
        "vec",
        json!({ "query": { "match_all": {} }, "sort": ["embedding"] }),
    )
    .await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.error_reason().contains("knn_vector field"),
        "{}",
        refused.error_reason()
    );
}

#[tokio::test]
async fn os_vector_dims_mismatch_refused() {
    let lab = OsLab::boot().await;
    let created = create(&lab, "vec", l2_index()).await;
    assert_eq!(created.status, 200, "{}", created.text());

    // Too few components.
    let short = put_doc(&lab, "vec", "d1", json!({ "embedding": [1.0] })).await;
    assert_eq!(short.status, 400, "{}", short.text());
    let reason = short.error_reason();
    assert!(reason.contains("dimension"), "{reason}");
    assert!(reason.contains("2"), "{reason}");

    // A knn query vector is checked against the same declaration.
    let query = search(&lab, "vec", json!({ "knn": knn("embedding", json!([1.0]), 1) })).await;
    assert_eq!(query.status, 400, "{}", query.text());
    assert!(query.error_reason().contains("dimension"), "{}", query.error_reason());

    // A field that is not a `knn_vector` is refused by name.
    let not_vector = search(&lab, "vec", json!({ "knn": knn("kind", json!([0.0, 0.0]), 1) })).await;
    assert_eq!(not_vector.status, 400, "{}", not_vector.text());
    assert!(
        not_vector.error_reason().contains("not a knn_vector field"),
        "{}",
        not_vector.error_reason()
    );
}

// ---------------------------------------------------------------------------
// T131/T132 — single-clause k-NN, projection and ordering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_vector_knn_search_single_clause() {
    let lab = OsLab::boot().await;
    boot_l2(&lab).await;

    let reply = search(&lab, "vec", json!({ "knn": knn("embedding", json!([0.0, 0.0]), 2) })).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(ids(&reply), vec!["d1", "d2"]);
    assert_eq!(reply.json()["hits"]["total"]["value"], 2);
    assert_close(score_of(&reply, "d1"), projected_l2(l2(&[0.0, 0.0], &[0.0, 0.0])), "d1");
    assert_close(score_of(&reply, "d2"), projected_l2(l2(&[0.0, 0.0], &[1.0, 0.0])), "d2");

    // `size` overrides the default page, but never the `k` candidate bound.
    let widened = search(
        &lab,
        "vec",
        json!({ "size": 4, "knn": knn("embedding", json!([0.0, 0.0]), 4) }),
    )
    .await;
    assert_eq!(ids(&widened), vec!["d1", "d2", "d3", "d4"]);
    assert_close(score_of(&widened, "d3"), projected_l2(2.0), "d3");
    assert_close(score_of(&widened, "d4"), projected_l2(3.0), "d4");

    // `k` above the documented bound is refused by name.
    let refused = search(
        &lab,
        "vec",
        json!({ "knn": knn("embedding", json!([0.0, 0.0]), 10_001) }),
    )
    .await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(refused.error_reason().contains("documented bound"), "{}", refused.error_reason());
}

#[tokio::test]
async fn os_vector_filtered_ann_exact_set() {
    let lab = OsLab::boot().await;
    let created = create(
        &lab,
        "vec",
        json!({
            "kind": { "type": "keyword" },
            "embedding": {
                "type": "knn_vector",
                "dimension": 2,
                "method": { "name": "hnsw", "space_type": "l2" }
            }
        }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());
    for (id, vector, kind) in L2_DOCS {
        let reply = put_doc(&lab, "vec", id, json!({ "kind": kind, "embedding": vector })).await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    let filtered = search(
        &lab,
        "vec",
        json!({
            "knn": {
                "field": "embedding",
                "vector": [0.0, 0.0],
                "k": 5,
                "filter": { "term": { "kind": "a" } }
            }
        }),
    )
    .await;
    assert_eq!(filtered.status, 200, "{}", filtered.text());

    // The oracle: every `kind: a` document, ordered by the projected L2 score.
    let mut expected: Vec<(String, f32)> = L2_DOCS
        .iter()
        .filter(|(_, _, kind)| *kind == "a")
        .map(|(id, vector, _)| {
            (id.to_string(), projected_l2(l2(&[0.0, 0.0], vector)))
        })
        .collect();
    expected.sort_by(|left, right| right.1.partial_cmp(&left.1).expect("score"));

    let actual: Vec<(String, f32)> = ids(&filtered)
        .into_iter()
        .map(|id| (id.clone(), score_of(&filtered, &id)))
        .collect();
    assert_eq!(
        actual.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        expected.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>()
    );
    for ((actual_id, actual_score), (_, expected_score)) in actual.iter().zip(&expected) {
        assert_close(*actual_score, *expected_score, actual_id);
    }
    // A filter that matches nothing answers nothing (never the unfiltered set).
    let empty = search(
        &lab,
        "vec",
        json!({ "knn": {
            "field": "embedding", "vector": [0.0, 0.0], "k": 5,
            "filter": { "term": { "kind": "missing" } }
        }}),
    )
    .await;
    assert_eq!(empty.status, 200, "{}", empty.text());
    assert_eq!(empty.json()["hits"]["total"]["value"], 0);
}

#[tokio::test]
async fn os_vector_score_monotonic() {
    let lab = OsLab::boot().await;
    let created = create(
        &lab,
        "vec",
        json!({
            "embedding": {
                "type": "knn_vector",
                "dimension": 2,
                "similarity": "cosine",
                "method": { "name": "flat" }
            }
        }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());
    let vectors: [(&str, [f32; 2]); 4] = [
        ("a", [1.0, 0.0]),
        ("b", [0.0, 1.0]),
        ("c", [1.0, 1.0]),
        ("d", [-1.0, 0.0]),
    ];
    for (id, vector) in vectors {
        let reply = put_doc(&lab, "vec", id, json!({ "embedding": vector })).await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    let query = [1.0f32, 0.0];
    let reply = search(
        &lab,
        "vec",
        json!({ "size": 4, "knn": knn("embedding", json!(query), 4) }),
    )
    .await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let mut expected: Vec<(String, f32)> = vectors
        .iter()
        .map(|(id, vector)| {
            (id.to_string(), projected_cosine(cosine(&query, vector)))
        })
        .collect();
    expected.sort_by(|left, right| right.1.partial_cmp(&left.1).expect("score"));

    assert_eq!(
        ids(&reply),
        expected.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        "the projected score must not change the engine's ordering"
    );
    let mut previous = f32::INFINITY;
    for (id, expected_score) in &expected {
        let actual = score_of(&reply, id);
        assert!((0.0..=1.0).contains(&actual), "{id} score [{actual}] outside [0,1]");
        assert_close(actual, *expected_score, id);
        assert!(actual <= previous + 1e-6, "{id}: {actual} > {previous}");
        previous = actual;
    }
}

// ---------------------------------------------------------------------------
// T135/T136 — hybrid and multi-clause arithmetic
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_vector_hybrid_arithmetic() {
    let lab = OsLab::boot().await;
    boot_l2(&lab).await;

    let knn_only = search(&lab, "vec", json!({ "size": 4, "knn": knn("embedding", json!([0.0, 0.0]), 2) })).await;
    let lexical_only = search(&lab, "vec", json!({ "size": 4, "query": { "term": { "kind": "b" } } })).await;
    let hybrid = search(
        &lab,
        "vec",
        json!({
            "size": 4,
            "knn": knn("embedding", json!([0.0, 0.0]), 2),
            "query": { "term": { "kind": "b" } }
        }),
    )
    .await;
    for (name, reply) in [
        ("knn", &knn_only),
        ("lexical", &lexical_only),
        ("hybrid", &hybrid),
    ] {
        assert_eq!(reply.status, 200, "{name}: {}", reply.text());
    }

    // Each document scores the sum of the clauses it satisfies, and a `bool`
    // disjunction keeps a document that only one side matched.
    let d2 = score_of(&hybrid, "d2");
    assert_close(
        d2,
        score_of(&knn_only, "d2") + score_of(&lexical_only, "d2"),
        "d2 knn + lexical",
    );
    let d4 = score_of(&hybrid, "d4");
    assert_close(d4, score_of(&lexical_only, "d4"), "d4 lexical only");
    let d1 = score_of(&hybrid, "d1");
    assert_close(d1, score_of(&knn_only, "d1"), "d1 knn only");
    // A pure knn request must not add the default `match_all` (+1) to every hit.
    assert_close(score_of(&knn_only, "d1"), 1.0, "d1 knn score");
}

#[tokio::test]
async fn os_vector_multi_clause_knn() {
    let lab = OsLab::boot().await;
    boot_l2(&lab).await;

    let first = search(&lab, "vec", json!({ "size": 4, "knn": knn("embedding", json!([0.0, 0.0]), 2) })).await;
    let second = search(&lab, "vec", json!({ "size": 4, "knn": knn("embedding", json!([3.0, 0.0]), 2) })).await;
    let combined = search(
        &lab,
        "vec",
        json!({
            "size": 4,
            "knn": [
                knn("embedding", json!([0.0, 0.0]), 2),
                knn("embedding", json!([3.0, 0.0]), 2)
            ]
        }),
    )
    .await;
    for (name, reply) in [("first", &first), ("second", &second), ("combined", &combined)] {
        assert_eq!(reply.status, 200, "{name}: {}", reply.text());
    }
    assert_eq!(ids(&combined), vec!["d1", "d4", "d2"]);
    assert_close(score_of(&combined, "d1"), score_of(&first, "d1"), "d1");
    assert_close(score_of(&combined, "d4"), score_of(&second, "d4"), "d4");
    assert_close(
        score_of(&combined, "d2"),
        score_of(&first, "d2") + score_of(&second, "d2"),
        "d2 both clauses",
    );
}

#[tokio::test]
async fn os_vector_engine_ordering_unchanged() {
    let lab = OsLab::boot().await;
    boot_l2(&lab).await;
    let created = create(
        &lab,
        "cos",
        json!({
            "embedding": {
                "type": "knn_vector",
                "dimension": 2,
                "similarity": "cosine",
                "method": { "name": "flat" }
            }
        }),
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.text());
    for (id, vector) in [("a", [1.0f32, 0.0]), ("b", [0.0, 1.0]), ("c", [3.0, 1.0])] {
        let reply = put_doc(&lab, "cos", id, json!({ "embedding": vector })).await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    // L2: the engine's native order is ascending distance; the projected score
    // is descending, and both agree on the document order.
    let query = [0.0f32, 0.0];
    let l2_reply = search(&lab, "vec", json!({ "size": 4, "knn": knn("embedding", json!(query), 4) })).await;
    let mut native: Vec<(String, f32)> = L2_DOCS
        .iter()
        .map(|(id, vector, _)| (id.to_string(), l2(&query, vector)))
        .collect();
    native.sort_by(|left, right| left.1.partial_cmp(&right.1).expect("distance"));
    assert_eq!(
        ids(&l2_reply),
        native.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        "l2 native order"
    );

    let cos_query = [1.0f32, 0.0];
    let cos_reply = search(&lab, "cos", json!({ "size": 3, "knn": knn("embedding", json!(cos_query), 3) })).await;
    let mut native: Vec<(String, f32)> = [("a", [1.0f32, 0.0]), ("b", [0.0, 1.0]), ("c", [3.0, 1.0])]
        .iter()
        .map(|(id, vector)| (id.to_string(), cosine(&cos_query, vector)))
        .collect();
    native.sort_by(|left, right| right.1.partial_cmp(&left.1).expect("similarity"));
    assert_eq!(
        ids(&cos_reply),
        native.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        "cosine native order"
    );

    // The `_knn_search` route is the `020` legacy synchronous surface, not part
    // of this HTTP route table; the shipped vector suite keeps it green.
    let legacy = lab
        .json(
            "POST",
            "/vec/_search",
            &json!({ "knn": { "field": "embedding", "vector": [0.0, 0.0], "k": 2 } }),
        )
        .await;
    assert_eq!(ids(&legacy), vec!["d1", "d2"], "{}", legacy.text());
}

// ---------------------------------------------------------------------------
// T140 — capability probe for the unsupported space type
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_vector_unsupported_space_type_probe() {
    let lab = OsLab::boot().await;
    let reply = create(
        &lab,
        "vec",
        json!({
            "embedding": {
                "type": "knn_vector",
                "dimension": 2,
                "method": { "name": "hnsw", "space_type": "hamming" }
            }
        }),
    )
    .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    let reason = reply.error_reason();
    assert!(reason.contains("hamming"), "{reason}");
    assert!(reason.contains("OS-D8-002"), "{reason}");

    // The same row answers for a method that has no native equivalent.
    let ivf = create(
        &lab,
        "vec-ivf",
        json!({
            "embedding": {
                "type": "knn_vector",
                "dimension": 2,
                "method": { "name": "ivf", "space_type": "l2" }
            }
        }),
    )
    .await;
    assert_eq!(ivf.status, 400, "{}", ivf.text());
    assert!(ivf.error_reason().contains("OS-D8-002"), "{}", ivf.error_reason());
}
