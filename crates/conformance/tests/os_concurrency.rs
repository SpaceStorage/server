//! `023` T236: concurrency (`FR-OS-1806`).
//!
//! Four races, each driven over the live TCP surface or the engine's own tick
//! entry point, and each asserting an invariant that a torn state would break:
//!
//! - index / delete / get / search on the same document;
//! - data-stream rollover racing writes;
//! - concurrent lifecycle passes over one managed index;
//! - concurrent transform ticks over one started transform.
//!
//! "No duplicate acknowledgement" is checked as the observable consequence:
//! one document is never returned twice, one rollout never advances a stream
//! twice, and one source document never produces two target documents.
//!
//! ```text
//! cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_concurrency
//! ```

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};

use support::os_live::{lifecycle_data_stream_template, OsLab, Reply};

fn logs_template() -> Value {
    lifecycle_data_stream_template(&["logs-*"])
}

async fn create_logs_stream(lab: &OsLab) -> Reply {
    let template = lab
        .json("PUT", "/_index_template/logs-template", &logs_template())
        .await;
    assert_eq!(template.status, 200, "{}", template.text());
    lab.json("PUT", "/_data_stream/logs-app", &json!({})).await
}

async fn count(lab: &OsLab, index: &str) -> u64 {
    let reply = lab
        .json("GET", &format!("/{index}/_search"), &json!({ "size": 0 }))
        .await;
    assert_eq!(reply.status, 200, "{index}: {}", reply.text());
    reply.json()["hits"]["total"]["value"]
        .as_u64()
        .unwrap_or_else(|| panic!("{index}: no hits.total.value in {}", reply.text()))
}

/// A data stream is searched one concrete backing index per request in this
/// build, so a whole-stream count sums its generations.
async fn count_all(lab: &OsLab, indices: &[String]) -> u64 {
    let mut total = 0;
    for index in indices {
        total += count(lab, index).await;
    }
    total
}

#[tokio::test]
async fn os_concurrency_index_delete_search_same_document() {
    let lab = OsLab::boot().await;
    assert_eq!(
        lab.json(
            "PUT",
            "/race",
            &json!({ "mappings": { "properties": { "n": { "type": "long" } } } })
        )
        .await
        .status,
        200
    );
    assert_eq!(
        lab.json("PUT", "/race/_doc/x?refresh=true", &json!({ "n": 0 }))
            .await
            .status,
        201
    );

    for round in 0..8u64 {
        let put = json!({ "n": round + 1 });
        let query = json!({ "query": { "match_all": {} } });
        let (indexed, fetched, deleted, searched) = tokio::join!(
            lab.json("PUT", "/race/_doc/x?refresh=true", &put),
            lab.request("GET", "/race/_doc/x"),
            lab.request("DELETE", "/race/_doc/x?refresh=true"),
            lab.json("POST", "/race/_search", &query),
        );

        // Every write is acknowledged once, with one result token. A concurrent
        // delete may make either side win; both outcomes are single acks.
        assert!(
            indexed.status == 200 || indexed.status == 201,
            "{}",
            indexed.text()
        );
        let indexed_body = indexed.json();
        assert_eq!(indexed_body["_id"], "x", "{}", indexed.text());
        assert!(
            indexed_body["result"] == "created" || indexed_body["result"] == "updated",
            "a torn write ack: {}",
            indexed.text()
        );
        assert!(
            deleted.status == 200 || deleted.status == 404,
            "{}",
            deleted.text()
        );
        if deleted.status == 200 {
            assert!(
                deleted.json()["result"] == "deleted",
                "{}",
                deleted.text()
            );
        }
        assert!(
            fetched.status == 200 || fetched.status == 404,
            "{}",
            fetched.text()
        );

        // The search never returns the same `_id` twice, and a returned hit is
        // a complete document — not a half-applied mapping merge.
        assert_eq!(searched.status, 200, "{}", searched.text());
        let body = searched.json();
        let hits = body["hits"]["hits"]
            .as_array()
            .unwrap_or_else(|| panic!("no hits array: {}", searched.text()));
        assert!(hits.len() <= 1, "duplicate hit for one _id: {}", searched.text());
        for hit in hits {
            assert_eq!(hit["_id"], "x", "{}", searched.text());
            let n = hit["_source"]["n"]
                .as_u64()
                .unwrap_or_else(|| panic!("torn _source: {}", searched.text()));
            assert!(n <= round + 1, "read a value that was never written: {n}");
        }
    }

    // After the race the document is either absent or present exactly once.
    let final_count = count(&lab, "race").await;
    assert!(final_count <= 1, "the same document was duplicated: {final_count}");
}

#[tokio::test]
async fn os_concurrency_rollover_with_writes() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);

    let a = json!({ "n": 1 });
    let b = json!({ "n": 2 });
    let c = json!({ "n": 3 });
    let d = json!({ "n": 4 });
    let empty = json!({});
    let (w1, w2, r1, w3, r2, w4) = tokio::join!(
        lab.json("PUT", "/logs-app/_doc/a?refresh=true", &a),
        lab.json("PUT", "/logs-app/_doc/b?refresh=true", &b),
        lab.json("POST", "/logs-app/_rollover", &empty),
        lab.json("PUT", "/logs-app/_doc/c?refresh=true", &c),
        lab.json("POST", "/logs-app/_rollover", &empty),
        lab.json("PUT", "/logs-app/_doc/d?refresh=true", &d),
    );

    for (name, reply) in [("a", &w1), ("b", &w2), ("c", &w3), ("d", &w4)] {
        assert_eq!(reply.status, 201, "write {name}: {}", reply.text());
        assert_eq!(reply.json()["_id"], name, "{}", reply.text());
    }

    let mut advanced = 0u32;
    let mut refused = 0u32;
    for (name, reply) in [("r1", &r1), ("r2", &r2)] {
        // A concurrent rollover is serialized by the new backing index name: the
        // winner advances, the loser is a `409` and must not have advanced. A
        // torn rollover would report success without advancing, or advance twice.
        if reply.status == 409 {
            refused += 1;
            assert_eq!(
                reply.error_type(),
                "resource_already_exists_exception",
                "{name}: {}",
                reply.text()
            );
            continue;
        }
        assert_eq!(reply.status, 200, "rollover {name}: {}", reply.text());
        let body = reply.json();
        assert_eq!(body["rolled_over"], true, "{}", reply.text());
        assert_ne!(body["old_index"], body["new_index"], "{}", reply.text());
        advanced += 1;
    }
    assert!(advanced >= 1, "no concurrent rollover advanced the stream");
    assert_eq!(advanced + refused, 2);

    let stream = lab.engine.data_stream("logs-app").expect("stream");
    // One generation per successful rollover, and every generation has its own
    // backing index: a torn rollover would make these drift apart.
    assert_eq!(stream.generation, 1 + advanced);
    assert_eq!(stream.indices.len() as u32, stream.generation);
    let write_index = stream.write_index().expect("one write index");
    assert_eq!(
        Some(write_index),
        stream.indices.last().map(String::as_str),
        "the newest backing index must be the only writer"
    );

    // Each write landed exactly once, across the rolled generations.
    assert_eq!(count_all(&lab, &stream.indices).await, 4);
    let mut seen = std::collections::BTreeSet::new();
    for index in &stream.indices {
        for doc in ["a", "b", "c", "d"] {
            let get = lab.request("GET", &format!("/{index}/_doc/{doc}")).await;
            if get.status == 200 {
                assert_eq!(get.json()["_id"], doc, "{}", get.text());
                assert!(seen.insert(doc.to_string()), "document {doc} exists twice");
            } else {
                assert_eq!(get.status, 404, "{index}/{doc}: {}", get.text());
            }
        }
    }
    assert_eq!(seen.len(), 4, "a concurrent write was lost: {seen:?}");
}

#[tokio::test]
async fn os_concurrency_lifecycle_steps_advance_once() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);

    let policy = json!({
        "policy": {
            "states": [{
                "name": "hot",
                "actions": [{ "rollover": { "max_docs": 3 } }],
            }]
        }
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_ism/policies/roller", &policy)
            .await
            .status,
        200
    );
    let attach = lab
        .json(
            "POST",
            "/_plugins/_ism/add/logs-app",
            &json!({ "policy_id": "roller" }),
        )
        .await;
    assert_eq!(attach.status, 200, "{}", attach.text());
    assert_eq!(attach.json()["updated_indices"], 1);

    for i in 0..6 {
        let written = lab
            .json(
                "PUT",
                &format!("/logs-app/_doc/{i}?refresh=true"),
                &json!({ "n": i }),
            )
            .await;
        assert_eq!(written.status, 201, "{}", written.text());
    }

    let node = lab.engine.node_id().to_string();
    // The lifecycle executor is elected per node, so the supported concurrency
    // is a leader pass racing a pass from another node: exactly one may apply.
    let (leader, follower) = tokio::join!(
        lab.engine.run_lifecycle_tick(Some(&node)),
        lab.engine.run_lifecycle_tick(Some("another-node")),
    );
    let leader = leader.expect("leader tick");
    assert!(leader.leader, "the elected node must apply the tick");
    assert!(leader.errors.is_empty(), "{:?}", leader.errors);
    assert_eq!(leader.applied, 1, "the rollover must be acknowledged exactly once");
    let follower = follower.expect("follower tick");
    assert!(!follower.leader, "a non-leader pass must be a no-op");
    assert_eq!(follower.applied, 0);
    assert!(follower.errors.is_empty(), "{:?}", follower.errors);

    let stream = lab.engine.data_stream("logs-app").expect("stream");
    assert_eq!(stream.generation, 2, "the concurrent pass rolled over twice");
    assert_eq!(stream.indices.len(), 2);

    // No document was lost or duplicated by the concurrent transition.
    assert_eq!(count_all(&lab, &stream.indices).await, 6);
    let explain = lab.request("GET", "/_plugins/_ism/explain").await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    let rows = explain.json();
    let managed: Vec<&String> = rows
        .as_object()
        .expect("explain object")
        .keys()
        .filter(|key| rows[key]["managed"] == true)
        .collect();
    assert_eq!(managed.len(), 1, "exactly one index is managed: {}", explain.text());
    let row = &rows[managed[0]];
    assert_eq!(row["policy_id"], "roller", "{}", explain.text());
    assert!(
        row["applied_actions"]
            .as_array()
            .is_some_and(|actions| actions.iter().any(|action| action == "hot:rollover")),
        "the applied rollover is not recorded: {}",
        explain.text()
    );
}

#[tokio::test]
async fn os_concurrency_transform_runs_produce_each_document_once() {
    let lab = OsLab::boot().await;
    assert_eq!(
        lab.json(
            "PUT",
            "/src",
            &json!({ "mappings": { "properties": { "n": { "type": "long" } } } })
        )
        .await
        .status,
        200
    );
    for i in 0..9u64 {
        let written = lab
            .json(
                "PUT",
                &format!("/src/_doc/d{i}?refresh=true"),
                &json!({ "n": i }),
            )
            .await;
        assert_eq!(written.status, 201, "{}", written.text());
    }

    let definition = json!({
        "transform": {
            "source_index": "src",
            "target_index": "dst",
            "batch_size": 2,
            "description": "concurrent copy"
        }
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_transform/copy", &definition)
            .await
            .status,
        200
    );
    assert_eq!(
        lab.request("POST", "/_plugins/_transform/copy/_start")
            .await
            .status,
        200
    );

    let node = lab.engine.node_id().to_string();
    // Prime the first tick so the destination exists before the concurrent
    // passes; the race under test is the run itself, not target creation.
    let primed = lab
        .engine
        .run_transform_tick(Some(&node))
        .await
        .expect("priming tick");
    assert!(primed.errors.is_empty(), "{:?}", primed.errors);
    // The transform executor is elected per node, so the supported concurrency
    // is a leader run racing a non-leader run: one advances, one is a no-op.
    let (leader, follower) = tokio::join!(
        lab.engine.run_transform_tick(Some(&node)),
        lab.engine.run_transform_tick(Some("another-node")),
    );
    let leader = leader.expect("leader tick");
    assert!(leader.leader);
    assert!(leader.errors.is_empty(), "{:?}", leader.errors);
    let follower = follower.expect("follower tick");
    assert!(!follower.leader, "a non-leader run must be a no-op");
    assert_eq!(follower.advanced, 0);
    assert!(follower.errors.is_empty(), "{:?}", follower.errors);

    // Drain the rest sequentially; concurrency must not have skipped a batch.
    for _ in 0..12 {
        let status = lab.request("GET", "/_plugins/_transform/copy").await;
        if status.json()["status"] == "finished" {
            break;
        }
        let tick = lab
            .engine
            .run_transform_tick(Some(&node))
            .await
            .expect("tick");
        assert!(tick.errors.is_empty(), "{:?}", tick.errors);
    }
    let finished = lab.request("GET", "/_plugins/_transform/copy").await;
    assert_eq!(finished.json()["status"], "finished", "{}", finished.text());

    // Every source document produced exactly one target document.
    assert_eq!(count(&lab, "dst").await, 9);
    let all = lab
        .json("GET", "/dst/_search", &json!({ "size": 100 }))
        .await;
    assert_eq!(all.status, 200, "{}", all.text());
    let hits = all.json()["hits"]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(hits.len(), 9, "{}", all.text());
    let mut ids: Vec<&str> = hits
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id"))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 9, "a concurrent run duplicated a target document");

    let stats = lab.request("GET", "/_plugins/_transform/copy/_stats").await;
    assert_eq!(stats.status, 200, "{}", stats.text());
    assert!(
        stats.json()["stats"]["documents_processed"].as_u64().unwrap_or(0) >= 9,
        "the acknowledged work is not reported: {}",
        stats.text()
    );
}
