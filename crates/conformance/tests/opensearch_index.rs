//! `023` Phase 4 (`T114`): index management depth, aliases, templates, health.
//!
//! Every case drives the shipped HTTP surface over a real [`IndexEngine`] in a
//! per-test `TempDir`. Nothing asserts a fabricated shard row, counter or
//! status: aliases are read back from the catalog rows, templates are simulated
//! and then created, stats come from the pinned generation, and health is
//! derived from the real shard table.

#![cfg(feature = "opensearch")]

mod support;

use serde_json::{json, Value};
use spacestorage_search::store::ShardManifestState;

use support::os_live::{OsLab, Reply};

async fn create_plain(lab: &OsLab, index: &str) -> Reply {
    lab.request("PUT", &format!("/{index}")).await
}

async fn put_doc(lab: &OsLab, index: &str, id: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}/_doc/{id}?refresh=true"), &body)
        .await
}

fn assert_refusal(reply: &Reply, status: u16, needle: &str) {
    assert_eq!(reply.status, status, "{}", reply.text());
    let text = reply.text();
    assert!(text.contains(needle), "[{needle}] missing from {text}");
}

// ---------------------------------------------------------------------------
// T101/T102 — settings: static vs dynamic, persisted in the catalog row
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_index_settings_static_and_dynamic() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "orders").await.status, 200);

    let dynamic = lab
        .json(
            "PUT",
            "/orders/_settings",
            &json!({"index": {"number_of_replicas": 1, "refresh_interval": "2s"}}),
        )
        .await;
    assert_eq!(dynamic.status, 200, "{}", dynamic.text());
    assert_eq!(dynamic.json()["acknowledged"], true);

    let read = lab.request("GET", "/orders/_settings").await;
    assert_eq!(read.status, 200, "{}", read.text());
    assert_eq!(
        read.json()["orders"]["settings"]["index"]["number_of_replicas"],
        1
    );
    assert_eq!(
        read.json()["orders"]["settings"]["index"]["refresh_interval"],
        "2s"
    );
    // The dynamic replica count really changed the computed health.
    assert_eq!(
        lab.request("GET", "/_cluster/health/orders")
            .await
            .json()["status"],
        "yellow"
    );

    // A static setting cannot change while the index is open.
    let static_refusal = lab
        .json("PUT", "/orders/_settings", &json!({"index": {"number_of_shards": 2}}))
        .await;
    assert_refusal(&static_refusal, 400, "close the index first");

    // An unknown setting is refused by name, never stored and ignored.
    let unknown = lab
        .json("PUT", "/orders/_settings", &json!({"index": {"not_a_setting": 1}}))
        .await;
    assert_refusal(&unknown, 400, "not_a_setting");
    assert_eq!(unknown.error_type(), "illegal_argument_exception");

    // `include_defaults` exposes the effective runtime values separately.
    let defaults = lab
        .request("GET", "/orders/_settings?include_defaults=true")
        .await;
    assert_eq!(
        defaults.json()["orders"]["settings"]["defaults"]["index"]["max_result_window"],
        10_000
    );

    // The global route reports every index.
    let all = lab.request("GET", "/_settings").await;
    assert!(all.json().get("orders").is_some(), "{}", all.text());
}

// ---------------------------------------------------------------------------
// T103 — aliases and all-or-nothing multi-action
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_alias_atomicity() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "idx_a").await.status, 200);
    assert_eq!(create_plain(&lab, "idx_b").await.status, 200);

    let add = lab
        .json(
            "POST",
            "/_aliases",
            &json!({"actions": [
                {"add": {"index": "idx_a", "alias": "current"}},
                {"add": {"index": "idx_b", "alias": "current"}}
            ]}),
        )
        .await;
    assert_eq!(add.status, 200, "{}", add.text());
    assert_eq!(add.json()["acknowledged"], true);

    let read = lab.request("GET", "/_alias/current").await;
    assert_eq!(read.status, 200, "{}", read.text());
    assert!(read.json().get("idx_a").is_some());
    assert!(read.json().get("idx_b").is_some());

    // A failing action must leave every earlier action unapplied.
    let atomic = lab
        .json(
            "POST",
            "/_aliases",
            &json!({"actions": [
                {"add": {"index": "idx_a", "alias": "atomic"}},
                {"add": {"index": "does-not-exist", "alias": "atomic"}}
            ]}),
        )
        .await;
    assert_refusal(&atomic, 404, "does-not-exist");
    let absent = lab.request("GET", "/_alias/atomic").await;
    assert_eq!(absent.status, 404, "{}", absent.text());

    // `filter`/`routing` are stored on the alias and reported back.
    let filtered = lab
        .json(
            "PUT",
            "/idx_a/_alias/tagged",
            &json!({"filter": {"term": {"tag": "x"}}, "routing": "r1"}),
        )
        .await;
    assert_eq!(filtered.status, 200, "{}", filtered.text());
    let body = lab.request("GET", "/idx_a/_alias/tagged").await.json();
    assert_eq!(body["idx_a"]["aliases"]["tagged"]["routing"], "r1");
    assert_eq!(
        body["idx_a"]["aliases"]["tagged"]["filter"]["term"]["tag"],
        "x"
    );

    let removed = lab
        .request("DELETE", "/idx_a/_alias/current")
        .await;
    assert_eq!(removed.status, 200, "{}", removed.text());
    assert!(lab
        .request("GET", "/idx_a/_alias/current")
        .await
        .status
        == 404);
}

// ---------------------------------------------------------------------------
// T104 — templates, composition, priority and simulation equality
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_index_templates_simulate_and_apply() {
    let lab = OsLab::boot().await;

    let component = lab
        .json(
            "PUT",
            "/_component_template/common",
            &json!({
                "template": {
                    "settings": {"number_of_replicas": 1},
                    "mappings": {"properties": {"tag": {"type": "keyword"}}}
                }
            }),
        )
        .await;
    assert_eq!(component.status, 200, "{}", component.text());

    let low = lab
        .json(
            "PUT",
            "/_index_template/logs-low",
            &json!({
                "index_patterns": ["logs-*"],
                "priority": 100,
                "composed_of": ["common"],
                "template": {"settings": {"refresh_interval": "9s"}}
            }),
        )
        .await;
    assert_eq!(low.status, 200, "{}", low.text());

    let high = lab
        .json(
            "PUT",
            "/_index_template/logs-high",
            &json!({
                "index_patterns": ["logs-*"],
                "priority": 200,
                "template": {
                    "settings": {"refresh_interval": "5s"},
                    "aliases": {"logs_current": {}}
                }
            }),
        )
        .await;
    assert_eq!(high.status, 200, "{}", high.text());

    let listed = lab.request("GET", "/_index_template/logs-high").await;
    assert_eq!(listed.status, 200, "{}", listed.text());
    assert_eq!(listed.json()["index_templates"][0]["name"], "logs-high");

    let simulated = lab
        .request("POST", "/_index_template/_simulate_index/logs-2026")
        .await;
    assert_eq!(simulated.status, 200, "{}", simulated.text());
    let template = &simulated.json()["template"];
    assert_eq!(template["settings"]["refresh_interval"], "5s");
    assert_eq!(template["settings"]["number_of_replicas"], 1);
    assert_eq!(template["mappings"]["properties"]["tag"]["type"], "keyword");
    assert!(template["aliases"].get("logs_current").is_some());

    // A create inherits exactly the simulated template.
    let created = create_plain(&lab, "logs-2026").await;
    assert_eq!(created.status, 200, "{}", created.text());
    let stored = lab.request("GET", "/logs-2026").await.json();
    assert_eq!(
        stored["settings"]["index"]["number_of_replicas"],
        template["settings"]["number_of_replicas"]
    );
    assert_eq!(
        stored["settings"]["index"]["refresh_interval"],
        "5000ms",
        "the effective interval matches the simulated 5s"
    );
    assert_eq!(
        stored["mappings"]["properties"]["tag"]["type"],
        template["mappings"]["properties"]["tag"]["type"]
    );
    assert!(stored["aliases"].get("logs_current").is_some());

    let deleted = lab.request("DELETE", "/_index_template/logs-high").await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());
    assert_eq!(
        lab.request("GET", "/_index_template/logs-high").await.status,
        404
    );
}

// ---------------------------------------------------------------------------
// T105 — close/open: read refusal, reopen restores the searcher
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_index_open_close_refusal() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "closed_idx").await.status, 200);
    assert_eq!(put_doc(&lab, "closed_idx", "1", json!({"n": 1})).await.status, 201);

    let close = lab.request("POST", "/closed_idx/_close").await;
    assert_eq!(close.status, 200, "{}", close.text());
    assert_eq!(close.json()["acknowledged"], true);

    let refused = lab
        .json("POST", "/closed_idx/_search", &json!({"query": {"match_all": {}}}))
        .await;
    assert_refusal(&refused, 400, "index_closed_exception");

    // Metadata is still readable while closed.
    let meta = lab.request("GET", "/closed_idx").await;
    assert_eq!(meta.status, 200, "{}", meta.text());

    // Health reports the closed index as red with the cluster block.
    let health = lab.request("GET", "/_cluster/health/closed_idx").await;
    assert_eq!(health.json()["status"], "red");
    assert_eq!(health.json()["active_primary_shards"], 0);

    let forcemerge = lab.request("POST", "/closed_idx/_forcemerge").await;
    assert_refusal(&forcemerge, 400, "index_closed_exception");

    let open = lab.request("POST", "/closed_idx/_open").await;
    assert_eq!(open.status, 200, "{}", open.text());
    let search = lab
        .json("POST", "/closed_idx/_search", &json!({"query": {"match_all": {}}}))
        .await;
    assert_eq!(search.status, 200, "{}", search.text());
    assert_eq!(search.json()["hits"]["total"]["value"], 1);
}

// ---------------------------------------------------------------------------
// T106 — stats, segments and recovery from real shard state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_index_stats_segments_recovery() {
    let mut lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "counted_idx").await.status, 200);
    for n in 1..=3 {
        assert_eq!(
            put_doc(&lab, "counted_idx", &n.to_string(), json!({"n": n}))
                .await
                .status,
            201
        );
    }

    let stats = lab.request("GET", "/counted_idx/_stats").await;
    assert_eq!(stats.status, 200, "{}", stats.text());
    let one = &stats.json()["indices"]["counted_idx"];
    assert_eq!(one["primaries"]["docs"]["count"], 3);
    assert_eq!(one["total"]["docs"]["count"], 3);
    assert_eq!(one["primaries"]["segments"]["count"], 1);
    assert!(
        one["primaries"]["store"]["size_in_bytes"]
            .as_u64()
            .unwrap()
            > 0,
        "{}",
        stats.text()
    );
    assert_eq!(stats.json()["_shards"]["total"], 1);
    // The wildcard expression resolves through the one resolver.
    let wildcard = lab.request("GET", "/count*/_stats").await;
    assert_eq!(wildcard.status, 200, "{}", wildcard.text());

    let segments = lab.request("GET", "/counted_idx/_segments").await;
    assert_eq!(segments.status, 200, "{}", segments.text());
    let shard = &segments.json()["indices"]["counted_idx"]["shards"]["0"][0];
    assert_eq!(shard["num_committed_segments"], 1);
    assert!(shard["segments"].as_object().unwrap().len() == 1);

    let recovery = lab.request("GET", "/counted_idx/_recovery").await;
    assert_eq!(recovery.status, 200, "{}", recovery.text());
    let rec = &recovery.json()["indices"]["counted_idx"]["shards"]["0"][0];
    assert_eq!(rec["type"], "EMPTY_STORE");
    assert_eq!(rec["stage"], "DONE");
    assert_eq!(rec["translog"]["recovered"], 0);

    // After a real recovery the same route reports the recorded counters.
    lab.restart().await;
    let recovered = lab.request("GET", "/counted_idx/_recovery").await;
    let rec = &recovered.json()["indices"]["counted_idx"]["shards"]["0"][0];
    assert_eq!(rec["type"], "EXISTING_STORE", "{}", recovered.text());
    assert!(
        rec["recovered_records"].as_u64().unwrap() >= 1,
        "{}",
        recovered.text()
    );

    let cat = lab.request("GET", "/_cat/indices/count*?format=json").await;
    assert_eq!(cat.status, 200, "{}", cat.text());
    assert_eq!(cat.json().as_array().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// T107 — forcemerge runs a real rewrite on the blocking seam
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_forcemerge_rewrites_segments() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "merged").await.status, 200);
    for n in 1..=3 {
        assert_eq!(
            put_doc(&lab, "merged", &n.to_string(), json!({"n": n}))
                .await
                .status,
            201
        );
    }

    let merged = lab
        .request("POST", "/merged/_forcemerge?max_num_segments=1&flush=true")
        .await;
    assert_eq!(merged.status, 200, "{}", merged.text());
    let body = merged.json();
    assert_eq!(body["_shards"]["total"], 1);
    assert_eq!(body["_shards"]["successful"], 1);
    assert_eq!(body["indices"]["merged"]["shards"]["0"][0]["after_segments"], 1);
    assert_eq!(body["indices"]["merged"]["shards"]["0"][0]["before_segments"], 1);

    // `only_expunge_deletes` is accepted and still reports real counts.
    let expunge = lab
        .request("POST", "/merged/_forcemerge?only_expunge_deletes=true")
        .await;
    assert_eq!(expunge.status, 200, "{}", expunge.text());

    let search = lab
        .json("POST", "/merged/_search", &json!({"query": {"match_all": {}}}))
        .await;
    assert_eq!(search.json()["hits"]["total"]["value"], 3);
}

// ---------------------------------------------------------------------------
// T108 — index expressions through `_resolve/index`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_index_resolve_expressions() {
    let lab = OsLab::boot().await;
    for name in ["logs-2024", "logs-2025", "metrics"] {
        assert_eq!(create_plain(&lab, name).await.status, 200);
    }
    assert_eq!(
        lab.json(
            "PUT",
            "/logs-2024/_alias/logs_current",
            &json!({})
        )
        .await
        .status,
        200
    );

    let wildcard = lab.request("GET", "/_resolve/index/logs-*").await;
    assert_eq!(wildcard.status, 200, "{}", wildcard.text());
    let resolved = wildcard.json();
    let names: Vec<&str> = resolved["indices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["logs-2024", "logs-2025"]);
    assert_eq!(resolved["aliases"][0]["name"], "logs_current");

    let excluded = lab.request("GET", "/_resolve/index/logs-*,-logs-2025").await;
    assert_eq!(
        excluded.json()["indices"].as_array().unwrap().len(),
        1,
        "{}",
        excluded.text()
    );

    let by_alias = lab.request("GET", "/_resolve/index/logs_current").await;
    assert_eq!(by_alias.json()["indices"][0]["name"], "logs-2024");

    let cross = lab.request("GET", "/_resolve/index/other:logs").await;
    assert_refusal(&cross, 400, "other:logs");
}

// ---------------------------------------------------------------------------
// T111/T112/T112a — multi-shard health at cluster|indices|shards
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_health_multishard_levels() {
    let mut lab = OsLab::boot_with_shards(2).await;
    assert_eq!(create_plain(&lab, "sharded").await.status, 200);
    assert_eq!(
        create_plain(&lab, "replicated").await.status,
        200
    );
    assert_eq!(
        lab.json(
            "PUT",
            "/replicated/_settings",
            &json!({"index": {"number_of_replicas": 1}})
        )
        .await
        .status,
        200
    );

    let shards = lab.request("GET", "/_cluster/health/sharded?level=shards").await;
    assert_eq!(shards.status, 200, "{}", shards.text());
    let rows = shards.json()["indices"]["sharded"]["shards"]
        .as_object()
        .expect("per-shard rows")
        .clone();
    assert_eq!(rows.len(), 2);
    for ordinal in ["0", "1"] {
        assert_eq!(rows[ordinal][0]["state"], "STARTED");
    }
    assert_eq!(shards.json()["active_primary_shards"], 2);
    assert_eq!(shards.json()["indices"]["sharded"]["number_of_replicas"], 0);

    let yellow = lab.request("GET", "/_cluster/health/replicated").await;
    assert_eq!(yellow.json()["status"], "yellow");
    // Two primaries plus two declared replicas: only the primaries are active.
    assert_eq!(yellow.json()["unassigned_shards"], 2);
    assert_eq!(yellow.json()["active_primary_shards"], 2);

    // One forced-red primary out of two is a red index, not a whole-cluster lie.
    lab.force_shard_state_on("sharded", 1, ShardManifestState::Red);
    lab.restart().await;
    let red = lab.request("GET", "/_cluster/health/sharded?level=shards").await;
    assert_eq!(red.json()["status"], "red");
    assert_eq!(red.json()["active_primary_shards"], 1);
    assert_eq!(red.json()["unassigned_shards"], 1);
    let shard_one = &red.json()["indices"]["sharded"]["shards"]["1"][0];
    assert_eq!(shard_one["state"], "UNASSIGNED");
    assert_eq!(shard_one["unassigned_reason"], "ALLOCATION_FAILED");

    let cluster = lab.request("GET", "/_cluster/health?level=indices").await;
    assert_eq!(cluster.json()["status"], "red");
    assert_eq!(cluster.json()["indices"]["sharded"], "red");
    assert_eq!(cluster.json()["indices"]["replicated"], "yellow");

    // `wait_for_status` is evaluated, not slept on.
    let waited = lab
        .request("GET", "/_cluster/health/sharded?wait_for_status=green&timeout=1s")
        .await;
    assert_eq!(waited.status, 200);
    assert_eq!(waited.json()["timed_out"], true);

    // `_cat/indices/{expression}` resolves the same shard table.
    let cat = lab.request("GET", "/_cat/indices/shard*?format=json").await;
    assert_eq!(cat.status, 200, "{}", cat.text());
    assert_eq!(cat.json().as_array().unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// T104 — the legacy `_template` API is refused, not silently accepted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_probe_legacy_template() {
    let lab = OsLab::boot().await;
    let reply = lab
        .json("PUT", "/_template/legacy", &json!({"index_patterns": ["*"]}))
        .await;
    assert_refusal(&reply, 400, "OS-D2-009");
    assert_eq!(reply.error_type(), "unsupported_operation");
}

// ---------------------------------------------------------------------------
// T243/T244 — document mutation depth, cluster-scope maintenance, real `_cat`
// ---------------------------------------------------------------------------

/// T243/T244: `_refresh`, `_flush` and `_cache/clear` report the real affected
/// shard count at index and cluster scope.
#[tokio::test]
async fn os_refresh_flush_cache_scope() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "mt").await.status, 200);
    assert_eq!(put_doc(&lab, "mt", "1", json!({"n": 1})).await.status, 201);

    for (method, path) in [
        ("POST", "/mt/_refresh"),
        ("POST", "/_refresh"),
        ("POST", "/mt/_flush"),
        ("POST", "/_flush"),
        ("POST", "/mt/_cache/clear"),
        ("GET", "/_cache/clear"),
    ] {
        let reply = lab.request(method, path).await;
        assert_eq!(reply.status, 200, "{method} {path}: {}", reply.text());
        assert_eq!(
            reply.json()["_shards"]["total"], 1,
            "{method} {path}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["_shards"]["successful"], 1, "{path}");
        assert_eq!(reply.json()["_shards"]["failed"], 0, "{path}");
    }

    // The flush carries the real durable counters, not a placeholder.
    let flush = lab.request("POST", "/mt/_flush").await;
    assert!(flush.json()["segments_fsynced"].is_number(), "{}", flush.text());
    assert!(flush.json()["bytes"].is_number(), "{}", flush.text());
}

/// T243: `_update` merges `doc`, runs an update script patch, accepts
/// `upsert`/`doc_as_upsert`, reports `noop` for an unchanged merge and replays a
/// real `_seq_no` conflict under `retry_on_conflict`.
#[tokio::test]
async fn os_update_script_and_upsert() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "upd").await.status, 200);
    assert_eq!(
        put_doc(&lab, "upd", "1", json!({"count": 1, "name": "a", "nested": {"x": 1}}))
            .await
            .status,
        201
    );

    // `doc` is a real deep merge: `nested.x` survives and `nested.y` is added.
    let merged = lab
        .json(
            "POST",
            "/upd/_update/1",
            &json!({"doc": {"name": "b", "nested": {"y": 2}}}),
        )
        .await;
    assert_eq!(merged.status, 200, "{}", merged.text());
    assert_eq!(merged.json()["result"], "updated");
    let read = lab.request("GET", "/upd/_doc/1").await;
    assert_eq!(read.json()["_source"]["nested"]["x"], 1);
    assert_eq!(read.json()["_source"]["nested"]["y"], 2);
    assert_eq!(read.json()["_source"]["name"], "b");

    // The script result is an object patch merged into `_source`.
    let scripted = lab
        .json(
            "POST",
            "/upd/_update/1",
            &json!({
                "script": {"source": "params.patch", "params": {"patch": {"total": 5}}}
            }),
        )
        .await;
    assert_eq!(scripted.status, 200, "{}", scripted.text());
    let read = lab.request("GET", "/upd/_doc/1").await;
    assert_eq!(read.json()["_source"]["total"], 5);
    assert_eq!(read.json()["_source"]["count"], 1);

    // `detect_noop` reports an identical merge as `noop`.
    let noop = lab
        .json("POST", "/upd/_update/1", &json!({"doc": {"name": "b"}, "detect_noop": true}))
        .await;
    assert_eq!(noop.status, 200, "{}", noop.text());
    assert_eq!(noop.json()["result"], "noop");

    // A missing document without an upsert is a named `404`.
    let missing = lab
        .json("POST", "/upd/_update/nope", &json!({"doc": {"a": 1}}))
        .await;
    assert_eq!(missing.status, 404, "{}", missing.text());

    // `doc_as_upsert` creates the missing document from `doc`.
    let created = lab
        .json(
            "POST",
            "/upd/_update/2",
            &json!({"doc": {"a": 1}, "doc_as_upsert": true}),
        )
        .await;
    assert_eq!(created.status, 201, "{}", created.text());
    assert_eq!(created.json()["result"], "created");
    assert_eq!(
        lab.request("GET", "/upd/_doc/2").await.json()["_source"]["a"],
        1
    );

    // `upsert` wins over `doc` when the document does not exist.
    let upserted = lab
        .json(
            "POST",
            "/upd/_update/3",
            &json!({"doc": {"a": 1}, "upsert": {"a": 2}}),
        )
        .await;
    assert_eq!(upserted.status, 201, "{}", upserted.text());
    assert_eq!(
        lab.request("GET", "/upd/_doc/3").await.json()["_source"]["a"],
        2
    );

    // Four concurrent merges each add their own field. Every attempt reads the
    // document, so only `retry_on_conflict` keeps a merge from being lost.
    let mut tasks = Vec::new();
    for field in ["f1", "f2", "f3", "f4"] {
        let lab = &lab;
        tasks.push(async move {
            lab.json(
                "POST",
                "/upd/_update/1?retry_on_conflict=10",
                &json!({"doc": {field: field}}),
            )
            .await
        });
    }
    for reply in futures::future::join_all(tasks).await {
        assert_eq!(reply.status, 200, "{}", reply.text());
    }
    let read = lab.request("GET", "/upd/_doc/1").await.json();
    for field in ["f1", "f2", "f3", "f4"] {
        assert_eq!(read["_source"][field], field, "lost merge for {field}: {read}");
    }
    // An unknown update body key is refused by name.
    let refused = lab
        .json("POST", "/upd/_update/1", &json!({"doc": {"a": 1}, "doc_as_upzert": true}))
        .await;
    assert_refusal(&refused, 400, "doc_as_upzert");
}

/// T243: `_reindex` copies with `script`, partitions with `slices`, honours
/// `version_type`/`conflicts` and reports the real operation counts.
#[tokio::test]
async fn os_reindex_script_slices_and_conflicts() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "src").await.status, 200);
    for id in ["1", "2", "3", "4"] {
        assert_eq!(
            put_doc(&lab, "src", id, json!({"n": id.parse::<u32>().unwrap()})).await.status,
            201
        );
    }
    assert_eq!(create_plain(&lab, "dst").await.status, 200);
    assert_eq!(create_plain(&lab, "dst-script").await.status, 200);
    assert_eq!(create_plain(&lab, "dst-ext").await.status, 200);

    let copy = lab
        .json(
            "POST",
            "/_reindex",
            &json!({"source": {"index": "src"}, "dest": {"index": "dst"}, "slices": 2, "refresh": true}),
        )
        .await;
    assert_eq!(copy.status, 200, "{}", copy.text());
    assert_eq!(copy.json()["created"], 4, "{}", copy.text());
    assert_eq!(copy.json()["total"], 4);
    assert_eq!(copy.json()["failures"].as_array().unwrap().len(), 0);
    assert_eq!(lab.request("GET", "/dst/_count").await.json()["count"], 4);

    let scripted = lab
        .json(
            "POST",
            "/_reindex",
            &json!({
                "source": {"index": "src"},
                "dest": {"index": "dst-script"},
                "script": {"source": "params.patch", "params": {"patch": {"copied": true}}}
            }),
        )
        .await;
    assert_eq!(scripted.status, 200, "{}", scripted.text());
    assert_eq!(scripted.json()["created"], 4);
    let copied = lab.request("GET", "/dst-script/_doc/1").await;
    assert_eq!(copied.json()["_source"]["copied"], true);

    let external = lab
        .json(
            "POST",
            "/_reindex",
            &json!({
                "source": {"index": "src"},
                "dest": {"index": "dst-ext"},
                "version_type": "external",
                "conflicts": "proceed"
            }),
        )
        .await;
    assert_eq!(external.status, 200, "{}", external.text());
    assert_eq!(external.json()["created"], 4);
    assert_eq!(external.json()["version_conflicts"], 0);

    // A second copy into the same destination with `dest.op_type=create` and
    // `conflicts=proceed` counts the conflicts instead of aborting.
    let repeated = lab
        .json(
            "POST",
            "/_reindex",
            &json!({
                "source": {"index": "src"},
                "dest": {"index": "dst", "op_type": "create"},
                "conflicts": "proceed"
            }),
        )
        .await;
    assert_eq!(repeated.status, 200, "{}", repeated.text());
    assert_eq!(repeated.json()["version_conflicts"], 4, "{}", repeated.text());

    // `slices=auto` has no shard-aware reader here and is refused by name.
    let auto = lab
        .json(
            "POST",
            "/_reindex",
            &json!({"source": {"index": "src"}, "dest": {"index": "dst"}, "slices": "auto"}),
        )
        .await;
    assert_refusal(&auto, 400, "slices=auto");
}

/// T243/T244: the documented `remote` source is refused by name, with the row
/// that records the limitation (`OS-D3-012`, partial).
#[tokio::test]
async fn os_probe_reindex_remote() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "src").await.status, 200);
    assert_eq!(create_plain(&lab, "dst").await.status, 200);
    let remote = lab
        .json(
            "POST",
            "/_reindex",
            &json!({
                "source": {"remote": {"host": "http://other:9200"}, "index": "src"},
                "dest": {"index": "dst"}
            }),
        )
        .await;
    assert_eq!(remote.status, 400, "{}", remote.text());
    assert_eq!(remote.error_type(), "unsupported_operation", "{}", remote.text());
    assert!(remote.error_reason().contains("remote"), "{}", remote.text());

    let async_copy = lab
        .json(
            "POST",
            "/_reindex?wait_for_completion=false",
            &json!({"source": {"index": "src"}, "dest": {"index": "dst"}}),
        )
        .await;
    assert_eq!(async_copy.status, 400, "{}", async_copy.text());
    assert_eq!(async_copy.error_type(), "unsupported_operation");
}

/// T247: a configured threshold records the real request; the default `-1` keeps
/// the slow log off, at index and cluster scope.
#[tokio::test]
async fn os_slowlog_threshold_records_real_request() {
    let lab = OsLab::boot().await;
    // Default disabled: a search and a write record nothing.
    assert_eq!(create_plain(&lab, "quiet").await.status, 200);
    assert_eq!(put_doc(&lab, "quiet", "1", json!({"n": 1})).await.status, 201);
    assert_eq!(lab.request("GET", "/quiet/_search").await.status, 200);
    assert!(
        lab.engine.slow_log().records().is_empty(),
        "the default threshold must not log"
    );

    let created = lab
        .json(
            "PUT",
            "/slow",
            &json!({"settings": {"index": {
                "search": {"slowlog": {"threshold": {"trace": "0ms"}}},
                "indexing": {"slowlog": {"threshold": {"trace": "0ms"}}}
            }}}),
        )
        .await;
    assert_eq!(created.status, 200, "{}", created.text());
    assert_eq!(put_doc(&lab, "slow", "1", json!({"n": 1})).await.status, 201);
    assert_eq!(lab.request("GET", "/slow/_search").await.status, 200);

    let records = lab.engine.slow_log().records();
    assert_eq!(records.len(), 2, "{records:?}");
    let search = records
        .iter()
        .find(|record| record.kind == spacestorage_search::index::slowlog::Kind::Search)
        .expect("a search record");
    assert_eq!(search.index, "slow");
    assert_eq!(search.shard, "0");
    assert!(!search.detail.is_empty());
    let indexing = records
        .iter()
        .find(|record| record.kind == spacestorage_search::index::slowlog::Kind::Indexing)
        .expect("an indexing record");
    assert_eq!(indexing.index, "slow");
    assert_eq!(indexing.shard, "0");
    assert!(
        indexing.detail.contains("\"id\":\"1\""),
        "{}",
        indexing.detail
    );

    let metrics = lab.engine.slowlog_metrics();
    assert!(
        metrics.contains("opensearch_slowlog_records_total{kind=\"search\",level=\"trace\"} 1"),
        "{metrics}"
    );
    assert!(
        metrics.contains("opensearch_slowlog_records_total{kind=\"indexing\",level=\"trace\"} 1"),
        "{metrics}"
    );

    // A cluster-scope threshold applies to an index that configures none.
    let cluster = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({"persistent": {"index.search.slowlog.threshold.trace": "0ms"}}),
        )
        .await;
    assert_eq!(cluster.status, 200, "{}", cluster.text());
    assert_eq!(create_plain(&lab, "inherited").await.status, 200);
    assert_eq!(lab.request("GET", "/inherited/_search").await.status, 200);
    assert!(
        lab.engine
            .slow_log()
            .records()
            .iter()
            .any(|record| record.index == "inherited"),
        "the cluster-scope threshold must apply"
    );
}

/// T248: every `_cat` table FR-OS-1308 names is served from real state and the
/// same `?format`/`?h`/`?v`/`?help` contract.
#[tokio::test]
async fn os_cat_all_eighteen_tables() {
    use spacestorage_search::cluster::cat::CatKind;

    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "catted").await.status, 200);
    assert_eq!(put_doc(&lab, "catted", "1", json!({"n": 1})).await.status, 201);

    assert_eq!(CatKind::ALL.len(), 18);
    for kind in CatKind::ALL {
        let reply = lab
            .request("GET", &format!("/_cat/{}?format=json", kind.name()))
            .await;
        assert_eq!(reply.status, 200, "_cat/{}: {}", kind.name(), reply.text());
        assert!(
            reply.json().is_array(),
            "_cat/{} is not a JSON array: {}",
            kind.name(),
            reply.text()
        );
    }

    let master = lab.request("GET", "/_cat/master?format=json").await;
    assert_eq!(master.json()[0]["node"], lab.engine.node_id());
    let allocation = lab.request("GET", "/_cat/allocation?format=json").await;
    assert_eq!(allocation.json()[0]["shards"], 1);
    assert!(allocation.json()[0]["disk.indices"].as_u64().unwrap() > 0);
    let threads = lab.request("GET", "/_cat/thread_pool?format=json").await;
    assert_eq!(threads.json()[0]["name"], "search");
    let recovery = lab.request("GET", "/_cat/recovery?format=json").await;
    assert_eq!(recovery.json()[0]["index"], "catted");
    assert_eq!(recovery.json()[0]["stage"], "DONE");
    let indices = lab.request("GET", "/_cat/indices?format=json").await;
    let shards = lab.request("GET", "/_cat/shards?format=json").await;
    assert_eq!(indices.json()[0]["docs.count"], shards.json()[0]["docs"]);

    // Tables whose surface genuinely has no rows stay empty rather than
    // reporting invented numbers.
    for table in ["fielddata", "nodeattrs", "pending_tasks", "plugins"] {
        let reply = lab
            .request("GET", &format!("/_cat/{table}?format=json"))
            .await;
        assert_eq!(reply.status, 200, "{table}");
        assert!(reply.json().as_array().unwrap().is_empty(), "{table}");
    }

    // `h`, `v` and `help` behave the same on a new table.
    let selected = lab
        .request("GET", "/_cat/thread_pool?format=json&h=name,active")
        .await;
    let object = selected.json()[0].as_object().unwrap().clone();
    assert_eq!(object.keys().cloned().collect::<Vec<_>>(), ["active", "name"]);
    let help = lab
        .request("GET", "/_cat/thread_pool?format=json&help=true")
        .await;
    assert!(help.json().as_array().unwrap().len() >= 5);
    let text = lab.request("GET", "/_cat/thread_pool?v=true").await;
    assert!(text.text().starts_with("node_name name active queue rejected\n"));
}

/// T244: `GET /_snapshot` lists the registry and `_snapshot/{repo}/_verify`
/// re-runs the real writability probe.
#[tokio::test]
async fn os_snapshot_repository_list_and_verify() {
    let lab = OsLab::boot().await;
    let empty = lab.request("GET", "/_snapshot").await;
    assert_eq!(empty.status, 200, "{}", empty.text());
    assert!(empty.json().as_object().unwrap().is_empty(), "{}", empty.text());

    let location = lab.engine.index_root().join("repositories/primary");
    std::fs::create_dir_all(&location).expect("repository dir");
    let created = lab
        .json(
            "PUT",
            "/_snapshot/primary",
            &json!({"type": "fs", "settings": {"location": location}}),
        )
        .await;
    assert_eq!(created.status, 200, "{}", created.text());

    let listed = lab.request("GET", "/_snapshot").await;
    assert_eq!(listed.status, 200, "{}", listed.text());
    assert_eq!(listed.json()["primary"]["type"], "fs");
    assert_eq!(
        lab.request("GET", "/_snapshot/primary").await.json()["primary"]["type"],
        "fs"
    );

    let verified = lab.request("POST", "/_snapshot/primary/_verify").await;
    assert_eq!(verified.status, 200, "{}", verified.text());
    assert_eq!(
        verified.json()["nodes"][lab.engine.node_id()]["name"],
        lab.engine.node_id()
    );

    let missing = lab.request("POST", "/_snapshot/nope/_verify").await;
    assert_eq!(missing.status, 404, "{}", missing.text());
    assert!(missing.error_reason().contains("nope"), "{}", missing.text());
}

// ---------------------------------------------------------------------------
// T244 — `_clone`/`_split`/`_shrink` are named refusals (`OS-D2-017`): they
// need a second physical shard set this build has no placement for
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_probe_clone_split_shrink() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "source").await.status, 200);
    for path in [
        "/_clone/target",
        "/_split/target",
        "/_shrink/target",
        "/source/_clone/target",
        "/source/_split/target",
        "/source/_shrink/target",
    ] {
        let reply = lab.request("POST", path).await;
        assert_refusal(&reply, 400, "OS-D2-017");
    }
}
