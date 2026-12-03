//! `023` Phase 8 (`T153`–`T164`): data streams, rollover, ISM/ILM policies and
//! the single leader-elected lifecycle executor.
//!
//! Every case drives the shipped HTTP surface over a real [`IndexEngine`], or
//! the engine's own `run_lifecycle_tick` when the assertion is about what one
//! elected process did. Definitions live in the durable `.os-lifecycle` rows, so
//! a restart is the real `OsLab::restart` path, not a fresh fixture.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};

use support::os_live::{
    lifecycle_data_stream_template, restart_and_resume_lifecycle, OsLab, Reply,
};

/// The data-stream template every lifecycle test creates first.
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

fn backing_indices(lab: &OsLab, stream: &str) -> Vec<String> {
    let def = lab.engine.data_stream(stream).expect("data stream exists");
    def.indices
}

fn assert_error(reply: &Reply, status: u16, needle: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    let reason = reply.error_reason();
    assert!(reason.contains(needle), "[{needle}] missing from {reason}");
}

#[tokio::test]
async fn os_data_stream_create_write_and_read() {
    let lab = OsLab::boot().await;
    let created = create_logs_stream(&lab).await;
    assert_eq!(created.status, 200, "{}", created.text());
    assert_eq!(created.json()["acknowledged"], true);

    let def = lab.engine.data_stream("logs-app").expect("stored stream");
    assert_eq!(def.generation, 1);
    assert_eq!(def.indices.len(), 1);
    assert!(def.indices[0].starts_with(".ds-logs-app-"));
    assert_eq!(def.template, "logs-template");

    // A write through the stream name lands in its one write index.
    let write = lab
        .json(
            "PUT",
            "/logs-app/_doc/1?refresh=true",
            &json!({"@timestamp": "2026-11-30T00:00:00Z", "message": "hello"}),
        )
        .await;
    assert_eq!(write.status, 201, "{}", write.text());

    let read = lab.request("GET", "/_data_stream/logs-app").await;
    assert_eq!(read.status, 200, "{}", read.text());
    let row = &read.json()["data_streams"][0];
    assert_eq!(row["name"], "logs-app");
    assert_eq!(row["generation"], 1);
    assert_eq!(row["hidden"], true);
    assert_eq!(row["indices"][0]["index_name"], def.indices[0]);

    // One backing index: the single-index search path resolves the stream.
    let search = lab
        .json("POST", "/logs-app/_search", &json!({"query": {"match_all": {}}}))
        .await;
    assert_eq!(search.status, 200, "{}", search.text());
    assert_eq!(search.json()["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn os_data_stream_generation_and_write_index() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    let first = backing_indices(&lab, "logs-app")[0].clone();

    let rolled = lab
        .json("POST", "/logs-app/_rollover", &json!({}))
        .await;
    assert_eq!(rolled.status, 200, "{}", rolled.text());
    let body = rolled.json();
    assert_eq!(body["rolled_over"], true);
    assert_eq!(body["old_index"], first.as_str());
    assert_ne!(body["new_index"], first.as_str());

    let def = lab.engine.data_stream("logs-app").expect("stream");
    assert_eq!(def.generation, 2);
    assert_eq!(def.indices.len(), 2);
    assert_eq!(def.write_index(), Some(def.indices[1].as_str()));

    // Exactly one index carries `is_write_index: true`, and it is the newest.
    let writers: Vec<(String, bool)> = def
        .indices
        .iter()
        .map(|index| {
            let metadata = lab.engine.index(index).unwrap().metadata();
            let flag = metadata
                .aliases
                .get("logs-app")
                .and_then(|body| body.get("is_write_index"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (index.clone(), flag)
        })
        .collect();
    assert_eq!(writers.len(), 2);
    assert!(!writers[0].1, "the old backing index must stop being the writer");
    assert!(writers[1].1, "the newest backing index must be the writer");
}

#[tokio::test]
async fn os_data_stream_write_only_to_write_index() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    assert_eq!(
        lab.json("POST", "/logs-app/_rollover", &json!({})).await.status,
        200
    );
    let indices = backing_indices(&lab, "logs-app");

    let old = lab
        .json(
            "PUT",
            &format!("/{}/_doc/1", indices[0]),
            &json!({"message": "old"}),
        )
        .await;
    assert_error(&old, 400, "write index");
    assert!(old.error_reason().contains(&indices[0]), "{}", old.text());

    let new = lab
        .json(
            "PUT",
            &format!("/{}/_doc/1?refresh=true", indices[1]),
            &json!({"message": "new"}),
        )
        .await;
    assert_eq!(new.status, 201, "{}", new.text());

    // A multi-index data stream search is refused by name, not fabricated.
    let multi = lab
        .json("POST", "/logs-app/_search", &json!({"query": {"match_all": {}}}))
        .await;
    assert_error(&multi, 400, "data_stream_search");
}

#[tokio::test]
async fn os_rollover_conditions_are_real() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    let first = lab
        .json(
            "PUT",
            "/logs-app/_doc/1?refresh=true",
            &json!({"message": "one"}),
        )
        .await;
    assert_eq!(first.status, 201, "{}", first.text());
    let second = lab
        .json(
            "PUT",
            "/logs-app/_doc/2?refresh=true",
            &json!({"message": "two"}),
        )
        .await;
    assert_eq!(second.status, 201, "{}", second.text());

    let unmet = lab
        .json(
            "POST",
            "/logs-app/_rollover",
            &json!({"conditions": {"max_docs": 10}}),
        )
        .await;
    assert_eq!(unmet.status, 200, "{}", unmet.text());
    assert_eq!(unmet.json()["rolled_over"], false);
    assert_eq!(unmet.json()["conditions"]["max_docs"]["actual"], 2);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 1);

    let dry = lab
        .json(
            "POST",
            "/logs-app/_rollover?dry_run=true",
            &json!({"conditions": {"max_docs": 1}}),
        )
        .await;
    assert_eq!(dry.status, 200, "{}", dry.text());
    assert_eq!(dry.json()["rolled_over"], false);
    assert_eq!(dry.json()["dry_run"], true);
    assert_eq!(dry.json()["conditions"]["max_docs"]["actual"], 2);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 1);

    let met = lab
        .json(
            "POST",
            "/logs-app/_rollover",
            &json!({"conditions": {"max_docs": 1}}),
        )
        .await;
    assert_eq!(met.status, 200, "{}", met.text());
    assert_eq!(met.json()["rolled_over"], true);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 2);

    // An unknown condition is refused by name, never ignored.
    let refused = lab
        .json(
            "POST",
            "/logs-app/_rollover",
            &json!({"conditions": {"max_cats": 1}}),
        )
        .await;
    assert_error(&refused, 400, "max_cats");
}

#[tokio::test]
async fn os_ism_policy_crud_attach_and_explain() {
    let lab = OsLab::boot().await;
    assert_eq!(
        lab.request("PUT", "/orders").await.status,
        200,
        "plain index"
    );
    lab.json("PUT", "/orders/_doc/1?refresh=true", &json!({"n": 1}))
        .await;

    let policy = json!({
        "policy": {
            "states": [
                {
                    "name": "hot",
                    "actions": [{"read_only": {}}],
                    "transitions": [
                        {"state_name": "warm", "conditions": {"min_doc_count": 1}}
                    ]
                },
                {"name": "warm", "actions": [{"delete": {}}]}
            ]
        }
    });
    let put = lab.json("PUT", "/_plugins/_ism/policies/keep", &policy).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["_id"], "keep");

    let get = lab.request("GET", "/_plugins/_ism/policies/keep").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert_eq!(get.json()["policies"][0]["_id"], "keep");
    assert_eq!(
        get.json()["policies"][0]["policy"]["states"][1]["name"],
        "warm"
    );

    let attach = lab
        .json(
            "POST",
            "/_plugins/_ism/add/orders",
            &json!({"policy_id": "keep"}),
        )
        .await;
    assert_eq!(attach.status, 200, "{}", attach.text());
    assert_eq!(attach.json()["updated_indices"], 1);

    let explain = lab.request("GET", "/_plugins/_ism/explain/orders").await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    let row = &explain.json()["orders"];
    assert_eq!(row["managed"], true);
    assert_eq!(row["policy_id"], "keep");
    assert_eq!(row["state"]["name"], "hot");

    // Deleting an attached policy is refused by name.
    let refused = lab
        .request("DELETE", "/_plugins/_ism/policies/keep")
        .await;
    assert_error(&refused, 400, "attached");

    // The executor applies the real read_only action once the policy runs.
    let report = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("lifecycle tick");
    assert_eq!(report.applied, 1);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let blocked = lab
        .json("PUT", "/orders/_doc/2", &json!({"n": 2}))
        .await;
    assert_error(&blocked, 400, "read-only");

    let removed = lab.request("POST", "/_plugins/_ism/remove/orders").await;
    assert_eq!(removed.status, 200, "{}", removed.text());
    let deleted = lab
        .request("DELETE", "/_plugins/_ism/policies/keep")
        .await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());
    assert_eq!(deleted.json()["result"], "deleted");
}

#[tokio::test]
async fn os_ilm_policy_parity_and_status() {
    let lab = OsLab::boot().await;
    assert_eq!(lab.request("PUT", "/orders").await.status, 200);

    let policy = json!({
        "policy": {
            "phases": {
                "hot": {"actions": {"read_only": {}}},
                "warm": {"min_age": "1d", "actions": {"read_only": {}}}
            }
        }
    });
    let put = lab.json("PUT", "/_ilm/policy/warmup", &policy).await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["acknowledged"], true);

    let get = lab.request("GET", "/_ilm/policy/warmup").await;
    assert_eq!(get.status, 200, "{}", get.text());
    assert!(get.json()["warmup"]["policy"]["phases"]["hot"].is_object());
    assert_eq!(
        get.json()["warmup"]["policy"]["phases"]["warm"]["min_age"],
        "1d"
    );

    let attach = lab
        .json(
            "PUT",
            "/orders/_settings",
            &json!({"index": {"lifecycle": {"name": "warmup"}}}),
        )
        .await;
    assert_eq!(attach.status, 200, "{}", attach.text());

    let explain = lab.request("GET", "/_ilm/explain").await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    let row = &explain.json()["indices"]["orders"];
    assert_eq!(row["policy_id"], "warmup");
    assert_eq!(row["state"]["name"], "hot");
    assert_eq!(explain.json()["operation_mode"], "RUNNING");

    let status = lab.request("GET", "/_ilm/status").await;
    assert_eq!(status.status, 200, "{}", status.text());
    assert_eq!(status.json()["operation_mode"], "RUNNING");

    // Detaching through the empty setting removes the managed row.
    let detach = lab
        .json(
            "PUT",
            "/orders/_settings",
            &json!({"index": {"lifecycle": {"name": ""}}}),
        )
        .await;
    assert_eq!(detach.status, 200, "{}", detach.text());
    let explain = lab.request("GET", "/_ilm/explain").await;
    assert_eq!(explain.json()["indices"], json!({}));
}

#[tokio::test]
async fn os_lifecycle_unsupported_action_refused() {
    let lab = OsLab::boot().await;

    let ism = lab
        .json(
            "PUT",
            "/_plugins/_ism/policies/shrinker",
            &json!({"policy": {"states": [{"name": "hot", "actions": [{"shrink": {"num_new_shards": 1}}]}]}}),
        )
        .await;
    assert_error(&ism, 400, "shrink");
    assert_eq!(ism.error_type(), "unsupported_operation");

    let ilm = lab
        .json(
            "PUT",
            "/_ilm/policy/mover",
            &json!({"policy": {"phases": {"warm": {"actions": {"allocate": {"number_of_replicas": 1}}}}}}),
        )
        .await;
    assert_error(&ilm, 400, "allocate");
    assert_eq!(ilm.error_type(), "unsupported_operation");

    // Nothing was stored: the refused policies have no row.
    assert_eq!(
        lab.request("GET", "/_plugins/_ism/policies/shrinker").await.status,
        404
    );
    assert_eq!(
        lab.request("GET", "/_ilm/policy/mover").await.status,
        404
    );
}

#[tokio::test]
async fn os_lifecycle_delete_write_index_refused() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);

    let put = lab
        .json(
            "PUT",
            "/_plugins/_ism/policies/reaper",
            &json!({"policy": {"states": [{"name": "hot", "actions": [{"delete": {}}]}]}}),
        )
        .await;
    assert_eq!(put.status, 200, "{}", put.text());

    let refused = lab
        .json(
            "POST",
            "/_plugins/_ism/add/logs-app",
            &json!({"policy_id": "reaper"}),
        )
        .await;
    assert_error(&refused, 400, "write index");

    // The refusal did not leave a managed row behind.
    let explain = lab.request("GET", "/_plugins/_ism/explain/logs-app").await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    assert_eq!(explain.json()["managed"], false);
}

#[tokio::test]
async fn os_lifecycle_hidden_expansion() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    let backing = backing_indices(&lab, "logs-app")[0].clone();

    let default = lab.request("GET", "/_cat/indices?format=json").await;
    assert_eq!(default.status, 200, "{}", default.text());
    let default_rows = default.json();
    let names: Vec<&str> = default_rows
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["index"].as_str())
        .collect();
    assert!(
        !names.contains(&backing.as_str()),
        "a hidden backing index must not be listed by default: {names:?}"
    );

    let expanded = lab
        .request("GET", "/_cat/indices?format=json&expand_wildcards=open,hidden")
        .await;
    assert_eq!(expanded.status, 200, "{}", expanded.text());
    let row = expanded
        .json()
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["index"].as_str() == Some(backing.as_str()))
        .expect("the hidden backing index appears when hidden is expanded")
        .clone();
    assert_eq!(row["hidden"], true);

    // An explicitly named hidden index always resolves, without the flag.
    let direct = lab
        .request("GET", &format!("/_cat/indices/{backing}?format=json"))
        .await;
    assert_eq!(direct.status, 200, "{}", direct.text());
    assert_eq!(direct.json()[0]["index"].as_str(), Some(backing.as_str()));

    // A bad expand_wildcards token is refused by name.
    let bad = lab
        .request("GET", "/_cat/indices?expand_wildcards=sideways")
        .await;
    assert_error(&bad, 400, "sideways");
}

#[tokio::test]
async fn os_lifecycle_single_executor_zero_duplicates() {
    let mut lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    lab.json(
        "PUT",
        "/logs-app/_doc/1?refresh=true",
        &json!({"message": "one"}),
    )
    .await;

    let policy = json!({
        "policy": {
            "states": [
                {"name": "hot", "actions": [{"rollover": {"max_docs": 1}}]}
            ]
        }
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_ism/policies/grow", &policy)
            .await
            .status,
        200
    );
    assert_eq!(
        lab.json(
            "POST",
            "/_plugins/_ism/add/logs-app",
            &json!({"policy_id": "grow"})
        )
        .await
        .status,
        200
    );

    // A non-leader performs no action at all.
    let not_leader = lab
        .engine
        .run_lifecycle_tick(Some("another-node"))
        .await
        .expect("tick");
    assert_eq!(not_leader.leader, false);
    assert_eq!(not_leader.applied, 0);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 1);

    // The elected leader applies the rollover exactly once.
    let leader = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("tick");
    assert_eq!(leader.leader, true);
    assert_eq!(leader.applied, 1);
    assert!(leader.errors.is_empty(), "{:?}", leader.errors);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 2);

    // A second pass does not repeat the applied action.
    let again = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("tick");
    assert_eq!(again.applied, 0);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 2);

    // Restart, reconcile, and pass again: still one rollover, no duplicate.
    let after = restart_and_resume_lifecycle(&mut lab).await;
    assert_eq!(after.applied, 0);
    let def = lab.engine.data_stream("logs-app").expect("stream survives");
    assert_eq!(def.generation, 2);
    assert_eq!(def.indices.len(), 2, "zero-duplicate rollover");
    for index in &def.indices {
        assert!(lab.engine.index(index).is_ok(), "{index} exists");
    }
}

#[tokio::test]
async fn os_lifecycle_definition_survives_restart() {
    let mut lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    lab.json("PUT", "/orders", &json!({})).await;
    let policy = json!({
        "policy": {"states": [{"name": "hot", "actions": [{"read_only": {}}]}]}
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_ism/policies/keep", &policy)
            .await
            .status,
        200
    );
    assert_eq!(
        lab.json(
            "POST",
            "/_plugins/_ism/add/orders",
            &json!({"policy_id": "keep"})
        )
        .await
        .status,
        200
    );

    lab.restart().await;

    let streams = lab.request("GET", "/_data_stream/logs-app").await;
    assert_eq!(streams.status, 200, "{}", streams.text());
    assert_eq!(streams.json()["data_streams"][0]["generation"], 1);

    let policies = lab.request("GET", "/_plugins/_ism/policies/keep").await;
    assert_eq!(policies.status, 200, "{}", policies.text());
    assert_eq!(policies.json()["policies"][0]["_id"], "keep");

    let explain = lab.request("GET", "/_plugins/_ism/explain/orders").await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    assert_eq!(explain.json()["orders"]["state"]["name"], "hot");

    let report = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("tick after restart");
    assert_eq!(report.applied, 1);
}

#[tokio::test]
async fn os_data_stream_delete_removes_backing_indices() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    assert_eq!(
        lab.json("POST", "/logs-app/_rollover", &json!({})).await.status,
        200
    );
    let indices = backing_indices(&lab, "logs-app");
    assert_eq!(indices.len(), 2);

    let deleted = lab.request("DELETE", "/_data_stream/logs-app").await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());
    assert_eq!(deleted.json()["acknowledged"], true);

    assert!(lab.engine.data_stream("logs-app").is_none());
    for index in indices {
        assert!(lab.engine.index(&index).is_err(), "{index} is gone");
    }
    assert_eq!(
        lab.request("GET", "/_data_stream/logs-app").await.status,
        404
    );
}

#[tokio::test]
async fn os_data_stream_named_rollover_and_stats_agree() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    for id in ["1", "2"] {
        let write = lab
            .json(
                "PUT",
                &format!("/logs-app/_doc/{id}?refresh=true"),
                &json!({"@timestamp": "2026-11-30T00:00:00Z", "message": id}),
            )
            .await;
        assert_eq!(write.status, 201, "{}", write.text());
    }

    // The named route is the real data-stream rollover: a dry run reports the
    // counters of the current write index and mutates nothing.
    let dry = lab
        .json(
            "POST",
            "/_data_stream/logs-app/_rollover?dry_run=true",
            &json!({"conditions": {"max_docs": 100}}),
        )
        .await;
    assert_eq!(dry.status, 200, "{}", dry.text());
    assert_eq!(dry.json()["dry_run"], true);
    assert_eq!(dry.json()["rolled_over"], false);
    assert_eq!(dry.json()["conditions"]["max_docs"]["actual"], 2);

    let unmet = lab
        .json(
            "POST",
            "/_data_stream/logs-app/_rollover",
            &json!({"conditions": {"max_docs": 100}}),
        )
        .await;
    assert_eq!(unmet.status, 200, "{}", unmet.text());
    assert_eq!(unmet.json()["rolled_over"], false);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 1);

    let rolled = lab
        .json("POST", "/_data_stream/logs-app/_rollover", &json!({}))
        .await;
    assert_eq!(rolled.status, 200, "{}", rolled.text());
    assert_eq!(rolled.json()["rolled_over"], true);
    let def = lab.engine.data_stream("logs-app").expect("stream");
    assert_eq!(def.generation, 2);
    assert_eq!(rolled.json()["old_index"], def.indices[0].as_str());
    assert_eq!(rolled.json()["new_index"], def.indices[1].as_str());

    // The stats counters are the `_cat/indices` counters of the same indices.
    let cat = lab
        .request("GET", "/_cat/indices?format=json&expand_wildcards=all")
        .await;
    assert_eq!(cat.status, 200, "{}", cat.text());
    let cat_rows: Vec<Value> = cat
        .json()
        .as_array()
        .expect("cat rows")
        .iter()
        .filter(|row| def.indices.iter().any(|index| row["index"] == index.as_str()))
        .cloned()
        .collect();
    assert_eq!(cat_rows.len(), 2);
    let cat_bytes: u64 = cat_rows
        .iter()
        .map(|row| row["pri.store.size"].as_u64().expect("cat store size"))
        .sum();
    let cat_docs: u64 = cat_rows
        .iter()
        .map(|row| row["docs.count"].as_u64().expect("cat doc count"))
        .sum();

    let stats = lab.request("GET", "/_data_stream/logs-app/_stats").await;
    assert_eq!(stats.status, 200, "{}", stats.text());
    let body = stats.json();
    assert_eq!(body["data_stream_count"], 1);
    assert_eq!(body["backing_indices"], 2);
    assert_eq!(body["total_store_size_bytes"], cat_bytes);
    assert_eq!(body["_shards"]["failed"], 0);
    assert_eq!(body["_shards"]["total"], body["_shards"]["successful"]);
    let row = &body["data_streams"][0];
    assert_eq!(row["data_stream"], "logs-app");
    assert_eq!(row["backing_indices"], 2);
    assert_eq!(row["store_size_bytes"], cat_bytes);
    assert_eq!(row["docs"], cat_docs);
    assert_eq!(row["generation"], 2);
    assert_eq!(row["write_index"], def.indices[1].as_str());
    assert_eq!(row["lifecycle"]["managed"], false);

    // `GET /_data_stream` and the stats row agree on the same stream.
    let list = lab.request("GET", "/_data_stream/logs-app").await;
    assert_eq!(list.status, 200, "{}", list.text());
    let listed = &list.json()["data_streams"][0];
    assert_eq!(listed["generation"], row["generation"]);
    assert_eq!(
        listed["indices"].as_array().unwrap().len() as u64,
        row["backing_indices"].as_u64().unwrap()
    );

    // An attached policy is the real lifecycle state, not a constant.
    let policy = json!({
        "policy": {"states": [{"name": "hot", "actions": [{"read_only": {}}]}]}
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_ism/policies/track", &policy).await.status,
        200
    );
    let attach = lab
        .json("POST", "/_plugins/_ism/add/logs-app", &json!({"policy_id": "track"}))
        .await;
    assert_eq!(attach.status, 200, "{}", attach.text());
    let stats = lab.request("GET", "/_data_stream/logs-app/_stats").await;
    let lifecycle = &stats.json()["data_streams"][0]["lifecycle"];
    assert_eq!(lifecycle["managed"], true);
    assert_eq!(lifecycle["policy_id"], "track");
    assert_eq!(lifecycle["kind"], "ism");
    assert_eq!(lifecycle["state"], "hot");

    // The all-streams form reports the same numbers for the same stream.
    let all = lab.request("GET", "/_data_stream/_stats").await;
    assert_eq!(all.status, 200, "{}", all.text());
    assert_eq!(all.json()["data_stream_count"], 1);
    assert_eq!(all.json()["backing_indices"], 2);
    assert_eq!(all.json()["total_store_size_bytes"], cat_bytes);

    // An unknown stream is a named 404 on both routes.
    assert_error(
        &lab.request("GET", "/_data_stream/nope/_stats").await,
        404,
        "no such data stream",
    );
    assert_error(
        &lab.json("POST", "/_data_stream/nope/_rollover", &json!({})).await,
        404,
        "no such data stream",
    );
}

#[tokio::test]
async fn os_ilm_start_stop_controls_the_executor() {
    let mut lab = OsLab::boot().await;
    assert_eq!(lab.request("PUT", "/orders").await.status, 200);
    let policy = json!({"policy": {"phases": {"hot": {"actions": {"read_only": {}}}}}});
    assert_eq!(
        lab.json("PUT", "/_ilm/policy/freeze", &policy).await.status,
        200
    );
    assert_eq!(
        lab.json(
            "PUT",
            "/orders/_settings",
            &json!({"index": {"lifecycle": {"name": "freeze"}}}),
        )
        .await
        .status,
        200
    );

    let stop = lab.request("POST", "/_ilm/stop").await;
    assert_eq!(stop.status, 200, "{}", stop.text());
    assert_eq!(stop.json()["acknowledged"], true);
    assert_eq!(
        lab.request("GET", "/_ilm/status").await.json()["operation_mode"],
        "STOPPED"
    );
    assert_eq!(
        lab.request("GET", "/_ilm/explain").await.json()["operation_mode"],
        "STOPPED"
    );

    // Stopped means stopped: the tick evaluates no action and the index stays
    // writable.
    let report = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("tick while stopped");
    assert!(report.leader);
    assert!(report.paused);
    assert_eq!(report.applied, 0);
    let write = lab.json("PUT", "/orders/_doc/1", &json!({"n": 1})).await;
    assert_eq!(write.status, 201, "{}", write.text());

    // The mode is a durable row: a restart resumes STOPPED, not RUNNING.
    let report = restart_and_resume_lifecycle(&mut lab).await;
    assert!(report.paused);
    assert_eq!(report.applied, 0);
    assert_eq!(
        lab.request("GET", "/_ilm/status").await.json()["operation_mode"],
        "STOPPED"
    );

    // `_ilm/start` resumes the executor; the real read_only action lands once.
    let start = lab.request("POST", "/_ilm/start").await;
    assert_eq!(start.status, 200, "{}", start.text());
    assert_eq!(start.json()["acknowledged"], true);
    assert_eq!(
        lab.request("GET", "/_ilm/status").await.json()["operation_mode"],
        "RUNNING"
    );
    let report = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("tick after start");
    assert!(!report.paused);
    assert_eq!(report.applied, 1);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let blocked = lab.json("PUT", "/orders/_doc/2", &json!({"n": 2})).await;
    assert_error(&blocked, 400, "read-only");
}

#[tokio::test]
async fn os_ism_retry_repeats_the_failed_step() {
    let lab = OsLab::boot().await;
    assert_eq!(create_logs_stream(&lab).await.status, 200);
    let write_index = backing_indices(&lab, "logs-app")[0].clone();
    for id in ["1", "2"] {
        let write = lab
            .json(
                "PUT",
                &format!("/logs-app/_doc/{id}?refresh=true"),
                &json!({"@timestamp": "2026-11-30T00:00:00Z", "message": id}),
            )
            .await;
        assert_eq!(write.status, 201, "{}", write.text());
    }
    let policy = json!({
        "policy": {"states": [{"name": "hot", "actions": [{"rollover": {"max_docs": 100}}]}]}
    });
    assert_eq!(
        lab.json("PUT", "/_plugins/_ism/policies/roll-me", &policy)
            .await
            .status,
        200
    );
    let attach = lab
        .json("POST", "/_plugins/_ism/add/logs-app", &json!({"policy_id": "roll-me"}))
        .await;
    assert_eq!(attach.status, 200, "{}", attach.text());
    assert_eq!(attach.json()["index"], write_index.as_str());

    // The first tick records the step durably but cannot meet the condition.
    let report = lab
        .engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("tick");
    assert_eq!(report.applied, 0);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 1);
    let managed = lab.engine.managed_index(&write_index).expect("managed row");
    assert_eq!(managed.applied.len(), 1);
    assert_eq!(managed.applied[0].action, "rollover");

    // Make the condition true, but do not tick: only the retry may act.
    let mut bulk = String::new();
    for n in 3..=120 {
        bulk.push_str(&format!(
            "{{\"index\":{{\"_index\":\"{write_index}\",\"_id\":\"{n}\"}}}}\n\
             {{\"@timestamp\":\"2026-11-30T00:00:00Z\",\"message\":\"{n}\"}}\n"
        ));
    }
    let bulk = lab.ndjson("/_bulk?refresh=true", &bulk).await;
    assert_eq!(bulk.status, 200, "{}", bulk.text());
    assert_eq!(bulk.json()["errors"], false);
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 1);

    let retry = lab
        .json(
            "POST",
            &format!("/_plugins/_ism/_retry/{write_index}"),
            &json!({}),
        )
        .await;
    assert_eq!(retry.status, 200, "{}", retry.text());
    let body = retry.json();
    assert_eq!(body["updated_indices"], 1);
    assert_eq!(body["failures"], false);
    assert_eq!(body["retried"], json!([write_index]));
    assert_eq!(body["retried_steps"], json!(["hot:rollover"]));
    assert_eq!(body["executed"], true);
    assert_eq!(body["operation_mode"], "RUNNING");
    assert_eq!(body["states"][0]["applied_actions"], json!(["hot:rollover"]));
    assert_eq!(lab.engine.data_stream("logs-app").unwrap().generation, 2);

    // The retried step is durable, so explain reports it as applied.
    let explain = lab
        .request("GET", &format!("/_plugins/_ism/explain/{write_index}"))
        .await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    assert_eq!(
        explain.json()[write_index.as_str()]["applied_actions"],
        json!(["hot:rollover"])
    );

    // A paused cluster records the retry but does not execute it.
    assert_eq!(lab.request("POST", "/_ilm/stop").await.status, 200);
    let paused = lab
        .json(
            "POST",
            &format!("/_plugins/_ism/_retry/{write_index}"),
            &json!({}),
        )
        .await;
    assert_eq!(paused.status, 200, "{}", paused.text());
    assert_eq!(paused.json()["executed"], false);
    assert_eq!(paused.json()["operation_mode"], "STOPPED");
    assert_eq!(lab.request("POST", "/_ilm/start").await.status, 200);

    // A retry only names managed indices; anything else is a named 404.
    assert_eq!(lab.request("PUT", "/plain").await.status, 200);
    assert_error(
        &lab
            .json("POST", "/_plugins/_ism/_retry/plain", &json!({}))
            .await,
        404,
        "no such managed index",
    );
}
