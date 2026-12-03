//! `023` Phase 11 (T195–T206): search pipelines, transforms and federation over
//! the live HTTP surface.
//!
//! Every case boots real [`OsLab`] endpoints and drives the real router into the
//! real engine. The cross-cluster cases add a second endpoint that speaks the
//! real internode frame protocol, so a federated page is the peer's own answer,
//! never a fixture.

#![cfg(feature = "opensearch")]

mod support;

use std::sync::Arc;

use serde_json::{json, Value};

use support::os_live::{spawn_peer_endpoint, OsLab, Reply};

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

fn total(reply: &Reply) -> u64 {
    reply.json()["hits"]["total"]["value"]
        .as_u64()
        .unwrap_or_else(|| panic!("hits.total.value missing: {}", reply.text()))
}

async fn count(lab: &OsLab, index: &str) -> u64 {
    let reply = lab
        .json("POST", &format!("/{index}/_search"), &json!({"size": 0}))
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    total(&reply)
}

fn score_of(reply: &Reply, id: &str) -> f32 {
    hits(reply)
        .iter()
        .find(|hit| hit["_id"].as_str() == Some(id))
        .and_then(|hit| hit["_score"].as_f64())
        .unwrap_or_else(|| panic!("hit [{id}] missing: {}", reply.text())) as f32
}

/// Min-max normalize one phase's scores and combine two phases arithmetically.
fn expected_combined(lexical: &Reply, knn: &Reply) -> Vec<(String, f64)> {
    let mut present: Vec<(String, f64)> = Vec::new();
    let mut push = |reply: &Reply| {
        let values: Vec<(String, f64)> = hits(reply)
            .iter()
            .map(|hit| {
                (
                    hit["_id"].as_str().expect("_id").to_string(),
                    hit["_score"].as_f64().expect("score"),
                )
            })
            .collect();
        let (min, max) = values.iter().fold(
            (f64::INFINITY, f64::NEG_INFINITY),
            |(min, max), (_, score)| (min.min(*score), max.max(*score)),
        );
        let span = max - min;
        for (id, score) in values {
            let normalized = if span.abs() <= f64::EPSILON {
                1.0
            } else {
                (score - min) / span
            };
            match present.iter_mut().find(|(known, _)| *known == id) {
                Some((_, slot)) => *slot += normalized,
                None => present.push((id, normalized)),
            }
        }
    };
    push(lexical);
    push(knn);
    for (_, score) in present.iter_mut() {
        *score /= 2.0;
    }
    present.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.0.cmp(&right.0))
    });
    present
}

fn assert_close(actual: f32, expected: f64) {
    assert!(
        (f64::from(actual) - expected).abs() < 1e-5,
        "score [{actual}] != expected [{expected}]"
    );
}

// ---------------------------------------------------------------------------
// Search pipelines
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_search_pipeline_crud_and_apply() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pipe", json!({ "title": { "type": "keyword" } })).await.status,
        200
    );
    for (id, title) in [("a", "keep"), ("b", "keep"), ("c", "drop")] {
        assert_eq!(put_doc(&lab, "pipe", id, json!({"title": title})).await.status, 201);
    }

    let pipeline = json!({
        "description": "keep only [keep]",
        "request_processors": [
            { "filter_query": { "query": { "term": { "title": "keep" } } } }
        ],
        "response_processors": [
            { "rename_field": { "field": "title", "target_field": "label" } }
        ]
    });
    let put = lab.json("PUT", "/_search/pipeline/keep", &pipeline).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["acknowledged"], true);

    let get = lab.request("GET", "/_search/pipeline/keep").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(get.json()["description"], "keep only [keep]");

    let list = lab.request("GET", "/_search/pipeline").await;
    assert_eq!(list.status, 200, "{}", list.text());
    assert!(list.json()["keep"].is_object(), "{}", list.text());

    let reply = lab
        .json(
            "POST",
            "/pipe/_search?search_pipeline=keep",
            &json!({"query": {"match_all": {}}}),
        )
        .await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(total(&reply), 2, "{}", reply.text());
    let first = &hits(&reply)[0];
    assert_eq!(first["_source"]["label"], "keep", "{}", reply.text());
    assert!(first["_source"].get("title").is_none());

    let delete = lab.request("DELETE", "/_search/pipeline/keep").await;
    assert_eq!(delete.status, 200, "{}", delete.text());
    assert_eq!(delete.json()["acknowledged"], true);
    let missing = lab.request("GET", "/_search/pipeline/keep").await;
    assert_eq!(missing.status, 404, "{}", missing.text());
    assert!(missing.error_reason().contains("keep"), "{}", missing.text());
}

#[tokio::test]
async fn os_search_pipeline_processors_are_named() {
    let lab = OsLab::boot().await;

    let unknown = lab
        .json(
            "PUT",
            "/_search/pipeline/bad",
            &json!({
                "request_processors": [ { "warp_speed": { "factor": 2 } } ]
            }),
        )
        .await;
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert!(
        unknown.error_reason().contains("[unknown_processor]"),
        "{}",
        unknown.text()
    );
    assert!(unknown.error_reason().contains("warp_speed"));

    let wrong = lab
        .json(
            "PUT",
            "/_search/pipeline/wrong",
            &json!({
                "request_processors": [
                    { "collapse": { "field": "title" } }
                ]
            }),
        )
        .await;
    assert_eq!(wrong.status, 400, "{}", wrong.text());
    assert!(
        wrong.error_reason().contains("[wrong_phase]"),
        "{}",
        wrong.text()
    );
    assert!(wrong.error_reason().contains("collapse"));
}

#[tokio::test]
async fn os_search_pipeline_normalization_matches_hybrid() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(
            &lab,
            "hybrid",
            json!({
                "title": { "type": "text" },
                "embedding": {
                    "type": "knn_vector",
                    "dimension": 2,
                    "method": { "name": "flat", "space_type": "l2" }
                }
            }),
        )
        .await
        .status,
        200
    );
    let docs = [
        ("d1", "alpha alpha", [0.0f32, 0.0]),
        ("d2", "alpha beta", [1.0, 0.0]),
        ("d3", "beta gamma", [0.0, 2.0]),
        ("d4", "gamma delta", [3.0, 0.0]),
    ];
    for (id, title, vector) in docs {
        let body = json!({ "title": title, "embedding": vector });
        assert_eq!(put_doc(&lab, "hybrid", id, body).await.status, 201);
    }

    let pipeline = json!({
        "phase_results_processors": [
            {
                "normalization-processor": {
                    "normalization": { "technique": "min_max" },
                    "combination": {
                        "technique": "arithmetic_mean",
                        "parameters": { "weights": [1.0, 1.0] }
                    }
                }
            }
        ]
    });
    assert_eq!(
        lab.json("PUT", "/_search/pipeline/norm", &pipeline)
            .await
            .status,
        200
    );

    let lexical_body = json!({
        "query": { "match": { "title": "alpha" } },
        "size": 10
    });
    let knn_body = json!({
        "knn": { "field": "embedding", "vector": [0.0, 0.0], "k": 10 },
        "size": 10
    });
    let lexical = lab
        .json("POST", "/hybrid/_search", &lexical_body)
        .await;
    assert_eq!(lexical.status, 200, "{}", lexical.text());
    let knn = lab.json("POST", "/hybrid/_search", &knn_body).await;
    assert_eq!(knn.status, 200, "{}", knn.text());

    let combined = lab
        .json(
            "POST",
            "/hybrid/_search?search_pipeline=norm",
            &json!({
                "query": { "match": { "title": "alpha" } },
                "knn": { "field": "embedding", "vector": [0.0, 0.0], "k": 10 },
                "size": 10
            }),
        )
        .await;
    assert_eq!(combined.status, 200, "{}", combined.text());
    let expected = expected_combined(&lexical, &knn);
    let actual = ids(&combined);
    let expected_ids: Vec<String> = expected.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(actual, expected_ids, "{}", combined.text());
    for (id, score) in expected {
        assert_close(score_of(&combined, &id), score);
    }
}

#[tokio::test]
async fn os_search_pipeline_search_and_msearch_agree() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "agree", json!({ "title": { "type": "keyword" } })).await.status,
        200
    );
    for (id, title) in [("a", "keep"), ("b", "keep"), ("c", "drop")] {
        assert_eq!(put_doc(&lab, "agree", id, json!({"title": title})).await.status, 201);
    }
    let pipeline = json!({
        "response_processors": [
            { "rename_field": { "field": "title", "target_field": "label" } }
        ]
    });
    assert_eq!(
        lab.json("PUT", "/_search/pipeline/rename", &pipeline)
            .await
            .status,
        200
    );
    let body = json!({"query": {"term": {"title": "keep"}}});
    let single = lab
        .json("POST", "/agree/_search?search_pipeline=rename", &body)
        .await;
    assert_eq!(single.status, 200, "{}", single.text());

    let ndjson = format!(
        "{}\n{}\n",
        json!({"index": "agree"}),
        serde_json::to_string(&body).expect("body")
    );
    let multi = lab
        .ndjson("/_msearch?search_pipeline=rename", &ndjson)
        .await;
    assert_eq!(multi.status, 200, "{}", multi.text());
    let first = &multi.json()["responses"][0];
    assert_eq!(
        first["hits"]["hits"],
        single.json()["hits"]["hits"],
        "{}",
        multi.text()
    );
    assert_eq!(
        first["hits"]["hits"][0]["_source"]["label"],
        "keep",
        "{}",
        multi.text()
    );
}

// ---------------------------------------------------------------------------
// Transforms
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_transform_crud_batch_and_continuous() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    for i in 0..5 {
        assert_eq!(
            put_doc(&lab, "src", &format!("d{i}"), json!({"n": i})).await.status,
            201
        );
    }
    let body = json!({
        "transform": {
            "source_index": "src",
            "target_index": "dst",
            "batch_size": 2,
            "description": "copy"
        }
    });
    let put = lab.json("PUT", "/_plugins/_transform/copy", &body).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["acknowledged"], true);

    let get = lab.request("GET", "/_plugins/_transform/copy").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(get.json()["_source"]["transform"]["source_index"], "src");
    assert_eq!(get.json()["status"], "stopped");

    let listed = lab.request("GET", "/_plugins/_transform").await;
    assert_eq!(listed.status, 200, "{}", listed.text());
    assert_eq!(
        listed.json()["transforms"].as_array().map(Vec::len),
        Some(1)
    );

    let started = lab
        .request("POST", "/_plugins/_transform/copy/_start")
        .await;
    assert_eq!(started.status, 200, "{}", started.text());

    // One page per tick: 2 + 2 + 1, then a short page finishes a batch copy.
    for expected in [1u64, 2, 3] {
        let report = lab
            .engine
            .run_transform_tick(Some(lab.engine.node_id()))
            .await
            .expect("tick");
        assert!(report.leader, "{report:?}");
        assert_eq!(report.errors, Vec::<String>::new());
        let stats = lab.request("GET", "/_plugins/_transform/copy/_stats").await;
        assert_eq!(stats.status, 200, "{}", stats.text());
        assert_eq!(
            stats.json()["stats"]["batches"].as_u64(),
            Some(expected),
            "{}",
            stats.text()
        );
    }
    let finished = lab.request("GET", "/_plugins/_transform/copy").await;
    assert_eq!(finished.json()["status"], "finished", "{}", finished.text());
    assert_eq!(count(&lab, "dst").await, 5);

    let explain = lab
        .request("GET", "/_plugins/_transform/copy/_explain")
        .await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    assert_eq!(explain.json()["metadata_id"], "transform-copy");

    // A continuous transform stays `started` after a short page and picks up a
    // later source document.
    let continuous = json!({
        "transform": {
            "source_index": "src",
            "target_index": "dst2",
            "batch_size": 2,
            "continuous": true
        }
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_transform/tail", &continuous)
            .await
            .status,
        200
    );
    assert_eq!(
        lab.request("POST", "/_plugins/_transform/tail/_start")
            .await
            .status,
        200
    );
    for _ in 0..4 {
        lab.engine
            .run_transform_tick(Some(lab.engine.node_id()))
            .await
            .expect("tick");
    }
    let tail = lab.request("GET", "/_plugins/_transform/tail").await;
    assert_eq!(tail.json()["status"], "started", "{}", tail.text());
    assert_eq!(count(&lab, "dst2").await, 5);

    assert_eq!(
        put_doc(&lab, "src", "d5", json!({"n": 5})).await.status,
        201
    );
    lab.engine
        .run_transform_tick(Some(lab.engine.node_id()))
        .await
        .expect("tick");
    assert_eq!(count(&lab, "dst2").await, 6);

    // Stopping is durable and the transform no longer advances.
    assert_eq!(
        lab.request("POST", "/_plugins/_transform/tail/_stop")
            .await
            .status,
        200
    );
    let stopped = lab.request("GET", "/_plugins/_transform/tail").await;
    assert_eq!(stopped.json()["status"], "stopped", "{}", stopped.text());
}

#[tokio::test]
async fn os_transform_resume_after_restart_zero_duplicates() {
    let mut lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "resume-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    for i in 0..5 {
        assert_eq!(
            put_doc(&lab, "resume-src", &format!("d{i}"), json!({"n": i})).await.status,
            201
        );
    }
    let body = json!({
        "transform": {
            "source_index": "resume-src",
            "target_index": "resume-dst",
            "batch_size": 2
        }
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_transform/resume", &body)
            .await
            .status,
        200
    );
    assert_eq!(
        lab.request("POST", "/_plugins/_transform/resume/_start")
            .await
            .status,
        200
    );
    lab.engine
        .run_transform_tick(Some(lab.engine.node_id()))
        .await
        .expect("first page");
    assert_eq!(count(&lab, "resume-dst").await, 2);
    let before = lab.request("GET", "/_plugins/_transform/resume").await;
    let checkpoint = before.json()["checkpoint"].as_u64().expect("checkpoint");

    lab.restart().await;

    // The durable row (status + checkpoint) survives the restart and resumes
    // strictly after the checkpoint.
    let resumed = lab.request("GET", "/_plugins/_transform/resume").await;
    assert_eq!(resumed.status, 200, "{}", resumed.text());
    assert_eq!(resumed.json()["status"], "started", "{}", resumed.text());
    assert_eq!(resumed.json()["checkpoint"].as_u64(), Some(checkpoint));
    for _ in 0..4 {
        lab.engine
            .run_transform_tick(Some(lab.engine.node_id()))
            .await
            .expect("resume tick");
    }
    assert_eq!(count(&lab, "resume-dst").await, 5);
    let final_row = lab.request("GET", "/_plugins/_transform/resume").await;
    assert_eq!(
        final_row.json()["stats"]["documents_indexed"].as_u64(),
        Some(5),
        "{}",
        final_row.text()
    );
    assert_eq!(final_row.json()["status"], "finished", "{}", final_row.text());

    // Zero duplicates: the destination holds one document per source `_id`.
    let dest = lab
        .json(
            "POST",
            "/resume-dst/_search",
            &json!({"size": 10, "sort": [{"n": "asc"}]}),
        )
        .await;
    assert_eq!(ids(&dest), vec!["d0", "d1", "d2", "d3", "d4"]);
}

#[tokio::test]
async fn os_transform_checkpoint_conflict_refused() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "conflict-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    for i in 0..2 {
        assert_eq!(
            put_doc(&lab, "conflict-src", &format!("d{i}"), json!({"n": i})).await.status,
            201
        );
    }
    let body = json!({
        "transform": {
            "source_index": "conflict-src",
            "target_index": "conflict-dst",
            "batch_size": 5
        }
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_transform/conflict", &body)
            .await
            .status,
        200
    );
    assert_eq!(
        lab.request("POST", "/_plugins/_transform/conflict/_start")
            .await
            .status,
        200
    );
    lab.engine
        .run_transform_tick(Some(lab.engine.node_id()))
        .await
        .expect("copy");

    // The source is replaced by an empty index: its highest `_seq_no` is now
    // behind the durable checkpoint.
    assert_eq!(
        lab.request("DELETE", "/conflict-src").await.status,
        200
    );
    assert_eq!(
        create(&lab, "conflict-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    assert_eq!(
        lab.request("POST", "/_plugins/_transform/conflict/_stop")
            .await
            .status,
        200
    );
    let start = lab
        .request("POST", "/_plugins/_transform/conflict/_start")
        .await;
    assert_eq!(start.status, 400, "{}", start.text());
    assert!(
        start.error_reason().contains("[checkpoint_conflict]"),
        "{}",
        start.text()
    );
}

#[tokio::test]
async fn os_transform_destination_aliasing_source_refused() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "alias-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    let same = lab
        .json(
            "PUT",
            "/_plugins/_transform/self",
            &json!({
                "transform": { "source_index": "alias-src", "target_index": "alias-src" }
            }),
        )
        .await;
    assert_eq!(same.status, 400, "{}", same.text());
    assert!(
        same.error_reason().contains("[destination_aliases_source]"),
        "{}",
        same.text()
    );

    let alias = lab
        .json(
            "POST",
            "/_aliases",
            &json!({"actions": [{"add": {"index": "alias-src", "alias": "src-alias"}}]}),
        )
        .await;
    assert_eq!(alias.status, 200, "{}", alias.text());
    let through_alias = lab
        .json(
            "PUT",
            "/_plugins/_transform/alias",
            &json!({
                "transform": { "source_index": "alias-src", "target_index": "src-alias" }
            }),
        )
        .await;
    assert_eq!(through_alias.status, 400, "{}", through_alias.text());
    assert!(
        through_alias
            .error_reason()
            .contains("[destination_aliases_source]"),
        "{}",
        through_alias.text()
    );
}

#[tokio::test]
async fn os_transform_unexpressible_refused() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "pivot-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    for (key, body) in [
        (
            "pivot",
            json!({"transform": {"source_index": "pivot-src", "target_index": "pivot-dst", "pivot": {"group_by": {"n": {"terms": {"field": "n"}}}}}}),
        ),
        (
            "latest",
            json!({"transform": {"source_index": "pivot-src", "target_index": "pivot-dst", "latest": {"sort": "n"}}}),
        ),
        (
            "script",
            json!({"transform": {"source_index": "pivot-src", "target_index": "pivot-dst", "script": {"source": "1"}}}),
        ),
    ] {
        let reply = lab
            .json("PUT", &format!("/_plugins/_transform/{key}"), &body)
            .await;
        assert_eq!(reply.status, 400, "{key}: {}", reply.text());
        assert!(
            reply.error_reason().contains("[transform_unexpressible]"),
            "{key}: {}",
            reply.text()
        );
        assert!(reply.error_reason().contains(key), "{key}: {}", reply.text());
    }
}

// ---------------------------------------------------------------------------
// Federation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_ccs_peer_search_and_clusters_metadata() {
    let local = OsLab::boot().await;
    let peer = OsLab::boot().await;
    assert_eq!(
        create(&peer, "remote-logs", json!({ "msg": { "type": "keyword" } })).await.status,
        200
    );
    for (id, msg) in [("r1", "hello"), ("r2", "world")] {
        assert_eq!(
            put_doc(&peer, "remote-logs", id, json!({"msg": msg})).await.status,
            201
        );
    }
    assert_eq!(
        create(&local, "local-logs", json!({ "msg": { "type": "keyword" } })).await.status,
        200
    );
    assert_eq!(
        put_doc(&local, "local-logs", "l1", json!({"msg": "local"})).await.status,
        201
    );

    let secret = b"os-federation-secret".to_vec();
    let (port, cancel, accept) =
        spawn_peer_endpoint(Arc::clone(&peer.engine), secret.clone()).await;
    local.add_peer_remote("east", port, &secret).await;

    let info = local.request("GET", "/_remote/info").await;
    assert_eq!(info.status, 200, "{}", info.text());
    assert_eq!(info.json()["east"]["mode"], "space_storage");

    let clusters = local.request("GET", "/_clusters").await;
    assert_eq!(clusters.status, 200, "{}", clusters.text());
    assert_eq!(clusters.json()["remotes"][0]["name"], "east");

    let remote = local
        .json(
            "POST",
            "/east:remote-logs/_search",
            &json!({"query": {"match_all": {}}, "size": 10}),
        )
        .await;
    assert_eq!(remote.status, 200, "{}", remote.text());
    assert_eq!(total(&remote), 2, "{}", remote.text());
    assert_eq!(
        remote.json()["_clusters"]["total"].as_u64(),
        Some(1),
        "{}",
        remote.text()
    );
    assert_eq!(
        remote.json()["_clusters"]["successful"].as_u64(),
        Some(1),
        "{}",
        remote.text()
    );
    assert_eq!(
        remote.json()["_clusters"]["details"]["east"]["status"],
        "successful",
        "{}",
        remote.text()
    );

    // A local index and a remote index answer as one page.
    let mixed = local
        .json(
            "POST",
            "/local-logs,east:remote-logs/_search",
            &json!({"query": {"match_all": {}}, "size": 10}),
        )
        .await;
    assert_eq!(mixed.status, 200, "{}", mixed.text());
    assert_eq!(total(&mixed), 3, "{}", mixed.text());

    cancel.cancel();
    let _ = accept.await;
}

#[tokio::test]
async fn os_probe_ccs_foreign_remote_is_a_boundary() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "foreign-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    lab.add_foreign_remote("west", "https://opensearch.example:9200")
        .await;
    let reply = lab
        .json(
            "POST",
            "/west:foreign-src/_search",
            &json!({"query": {"match_all": {}}}),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.error_reason().contains("[foreign_federation]"),
        "{}",
        reply.text()
    );
    assert!(
        reply.json().get("hits").is_none(),
        "a refused federation never returns hits: {}",
        reply.text()
    );
}

#[tokio::test]
async fn os_ccr_remote_transform_copies_and_resumes() {
    let mut local = OsLab::boot().await;
    let peer = OsLab::boot().await;
    assert_eq!(
        create(&peer, "ccr-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    for i in 0..4 {
        assert_eq!(
            put_doc(&peer, "ccr-src", &format!("d{i}"), json!({"n": i})).await.status,
            201
        );
    }
    let secret = b"os-ccr-secret".to_vec();
    let (port, cancel, accept) =
        spawn_peer_endpoint(Arc::clone(&peer.engine), secret.clone()).await;
    local.add_peer_remote("east", port, &secret).await;

    let body = json!({
        "transform": {
            "source_index": "ccr-src",
            "target_index": "ccr-dst",
            "remote": "east",
            "batch_size": 2,
            "continuous": true
        }
    });
    let put = local.json("PUT", "/_plugins/_transform/ccr", &body).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(
        local
            .request("POST", "/_plugins/_transform/ccr/_start")
            .await
            .status,
        200
    );
    for _ in 0..3 {
        let report = local
            .engine
            .run_transform_tick(Some(local.engine.node_id()))
            .await
            .expect("remote tick");
        assert_eq!(report.errors, Vec::<String>::new(), "{report:?}");
    }
    assert_eq!(count(&local, "ccr-dst").await, 4);

    // A restart keeps the durable checkpoint and the remote definition; the
    // resumed copy is idempotent by `_id`.
    local.restart().await;
    local.add_peer_remote("east", port, &secret).await;
    let resumed = local.request("GET", "/_plugins/_transform/ccr").await;
    assert_eq!(resumed.status, 200, "{}", resumed.text());
    assert_eq!(resumed.json()["status"], "started", "{}", resumed.text());
    assert_eq!(resumed.json()["_source"]["transform"]["remote"], "east");
    local
        .engine
        .run_transform_tick(Some(local.engine.node_id()))
        .await
        .expect("resume tick");

    // A later peer document is picked up by the continuous copy.
    assert_eq!(
        put_doc(&peer, "ccr-src", "d4", json!({"n": 4})).await.status,
        201
    );
    local
        .engine
        .run_transform_tick(Some(local.engine.node_id()))
        .await
        .expect("tail tick");
    assert_eq!(count(&local, "ccr-dst").await, 5);
    let copied = local
        .json(
            "POST",
            "/ccr-dst/_search",
            &json!({"size": 10, "sort": [{"n": "asc"}]}),
        )
        .await;
    assert_eq!(ids(&copied), vec!["d0", "d1", "d2", "d3", "d4"]);

    cancel.cancel();
    let _ = accept.await;
}

#[tokio::test]
async fn os_probe_ccr_foreign_remote_is_a_boundary() {
    let lab = OsLab::boot().await;
    assert_eq!(
        create(&lab, "ccr-foreign-src", json!({ "n": { "type": "integer" } })).await.status,
        200
    );
    lab.add_foreign_remote("west", "https://opensearch.example:9200")
        .await;
    let reply = lab
        .json(
            "PUT",
            "/_plugins/_transform/foreign",
            &json!({
                "transform": {
                    "source_index": "ccr-foreign-src",
                    "target_index": "ccr-foreign-dst",
                    "remote": "west"
                }
            }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert!(
        reply.error_reason().contains("[foreign_federation]"),
        "{}",
        reply.text()
    );
    let missing = lab.request("GET", "/_plugins/_transform/foreign").await;
    assert_eq!(missing.status, 404, "{}", missing.text());
}

#[tokio::test]
async fn os_probe_remote_info_surface() {
    let lab = OsLab::boot().await;
    lab.add_foreign_remote("west", "https://opensearch.example:9200")
        .await;
    let info = lab.request("GET", "/_remote/info").await;
    assert_eq!(info.status, 200, "{}", info.text());
    assert_eq!(info.json()["west"]["mode"], "foreign", "{}", info.text());
    assert_eq!(
        info.json()["west"]["seeds"][0],
        "https://opensearch.example:9200"
    );
    let clusters = lab.request("GET", "/_clusters").await;
    assert_eq!(clusters.status, 200, "{}", clusters.text());
    assert_eq!(clusters.json()["remotes"][0]["name"], "west");
    assert!(
        clusters.json().get("_clusters").is_none(),
        "listing remotes is not a search: {}",
        clusters.text()
    );

    // Listing a remote is not the same as serving the CCS plugin REST surface:
    // federation is peer-only, so the plugin namespace is refused by name with
    // its own capability row (`OS-D14-006`).
    let plugin = lab
        .request("GET", "/_plugins/_cross_cluster_search/remote_clusters")
        .await;
    assert_eq!(plugin.status, 400, "{}", plugin.text());
    assert_eq!(
        plugin.error_type(),
        "unsupported_operation",
        "{}",
        plugin.text()
    );
    assert!(
        plugin.error_reason().contains("OS-D14-006"),
        "the CCS plugin refusal does not name its row: {}",
        plugin.text()
    );
}

// ---------------------------------------------------------------------------
// Plugin boundaries
// ---------------------------------------------------------------------------

async fn assert_boundary(lab: &OsLab, path: &str, row: &str, plugin: &str) {
    let reply = lab.request("GET", path).await;
    assert_eq!(reply.status, 400, "{path}: {}", reply.text());
    assert!(
        reply.error_reason().contains("[unsupported_plugin]"),
        "{path}: {}",
        reply.text()
    );
    assert!(
        reply.error_reason().contains(plugin),
        "{path}: {}",
        reply.text()
    );
    assert!(
        reply.error_reason().contains(row),
        "{path}: {}",
        reply.text()
    );
}

#[tokio::test]
async fn os_probe_ml_boundary() {
    let lab = OsLab::boot().await;
    assert_boundary(&lab, "/_plugins/_ml/models", "OS-D14-008", "_ml").await;
}

#[tokio::test]
async fn os_probe_alerting_boundary() {
    let lab = OsLab::boot().await;
    assert_boundary(&lab, "/_plugins/_alerting/monitors", "OS-D14-009", "_alerting").await;
}

#[tokio::test]
async fn os_probe_anomaly_detection_boundary() {
    let lab = OsLab::boot().await;
    assert_boundary(
        &lab,
        "/_plugins/_anomaly_detection/detectors",
        "OS-D14-010",
        "_anomaly_detection",
    )
    .await;
}

#[tokio::test]
async fn os_probe_notifications_boundary() {
    let lab = OsLab::boot().await;
    assert_boundary(
        &lab,
        "/_plugins/_notifications/configs",
        "OS-D14-011",
        "_notifications",
    )
    .await;
}

#[tokio::test]
async fn os_probe_asynchronous_search_boundary() {
    let lab = OsLab::boot().await;
    assert_boundary(
        &lab,
        "/_plugins/_asynchronous_search",
        "OS-D14-012",
        "_asynchronous_search",
    )
    .await;
}

#[tokio::test]
async fn os_probe_replication_boundary() {
    let lab = OsLab::boot().await;
    assert_boundary(
        &lab,
        "/_plugins/_replication/follower",
        "OS-D14-013",
        "_replication",
    )
    .await;
}
