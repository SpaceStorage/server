//! `023` T193: cluster / node / cat / task conformance (`Increment 10`).
//!
//! Every case boots a fresh real engine on a loopback port and reads values the
//! engine computed from its shard table, its published segment generations, its
//! blocking pool and its live task registry. No case asserts a constant: a
//! colour is cross-checked against the shard state that produced it, a counter
//! against the same accessor the JSON API uses, and a task against the request
//! that is really in flight.

#![cfg(feature = "opensearch")]

mod support;

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use spacestorage_search::store::ShardManifestState;

use support::os_live::{encode_request, OsClient, OsLab, Reply};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn create_plain(lab: &OsLab, index: &str) -> Reply {
    lab.request("PUT", &format!("/{index}")).await
}

async fn create(lab: &OsLab, index: &str, body: Value) -> Reply {
    lab.json("PUT", &format!("/{index}"), &body).await
}

fn rows(reply: &Reply) -> Vec<Value> {
    reply
        .json()
        .as_array()
        .unwrap_or_else(|| panic!("expected a JSON array: {}", reply.text()))
        .clone()
}

fn text_lines(reply: &Reply) -> Vec<String> {
    reply
        .text()
        .lines()
        .map(str::to_string)
        .filter(|line| !line.is_empty())
        .collect()
}

fn assert_row_refusal(reply: &Reply, needle: &str) {
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "unsupported_operation", "{}", reply.text());
    assert!(
        reply.error_reason().contains(needle),
        "reason [{}] must name [{needle}]",
        reply.error_reason()
    );
}

// ---------------------------------------------------------------------------
// T181/T182 — health is derived from the shard table
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cluster_health_red_is_computed() {
    let mut lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "healthy").await.status, 200);
    assert_eq!(create_plain(&lab, "doomed").await.status, 200);
    let doc = lab
        .json("PUT", "/healthy/_doc/1?refresh=true", &json!({ "n": 1 }))
        .await;
    assert_eq!(doc.status, 201, "{}", doc.text());

    // A forced-red primary is durable state, so a restart keeps it red.
    lab.force_shard_state("doomed", ShardManifestState::Red);
    lab.restart().await;

    let cluster = lab.request("GET", "/_cluster/health").await;
    assert_eq!(cluster.status, 200, "{}", cluster.text());
    let body = cluster.json();
    assert_eq!(body["status"], "red", "{}", cluster.text());
    assert_eq!(body["active_primary_shards"], 1);
    assert_eq!(body["active_shards"], 1);
    assert_eq!(body["unassigned_shards"], 1);
    assert_eq!(body["active_shards_percent_as_number"], 50.0);
    assert_eq!(body["docs"]["count"], 1);

    // The same derivation at `level=indices`: one red, one green. A constant
    // status could not produce both in one document.
    let indices = lab.request("GET", "/_cluster/health?level=indices").await;
    assert_eq!(indices.status, 200, "{}", indices.text());
    assert_eq!(indices.json()["indices"]["doomed"], "red");
    assert_eq!(indices.json()["indices"]["healthy"], "green");

    let shards = lab
        .request("GET", "/_cluster/health/doomed?level=shards")
        .await;
    assert_eq!(shards.status, 200, "{}", shards.text());
    let shard = &shards.json()["indices"]["doomed"]["shards"]["0"][0];
    assert_eq!(shard["state"], "UNASSIGNED");
    assert_eq!(shard["unassigned_reason"], "ALLOCATION_FAILED");

    // `_cat/health` reads the very same aggregation.
    let cat = lab.request("GET", "/_cat/health?format=json").await;
    assert_eq!(cat.status, 200, "{}", cat.text());
    assert_eq!(rows(&cat)[0]["status"], "red");
    assert_eq!(rows(&cat)[0]["unassign"], 1);

    // A deadline that cannot be met reports the real status and times out.
    let waited = lab
        .request(
            "GET",
            "/_cluster/health/doomed?wait_for_status=green&timeout=1s",
        )
        .await;
    assert_eq!(waited.status, 200, "{}", waited.text());
    assert_eq!(waited.json()["status"], "red");
    assert_eq!(waited.json()["timed_out"], true);
}

// ---------------------------------------------------------------------------
// T184 — `_cluster/state` agrees with `_cluster/health`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cluster_state_agrees_with_health() {
    let lab = OsLab::boot_with_shards(2).await;
    assert_eq!(create_plain(&lab, "alpha").await.status, 200);
    assert_eq!(
        create(
            &lab,
            "beta",
            json!({ "settings": { "number_of_replicas": 1 } })
        )
        .await
        .status,
        200
    );

    let health = lab.request("GET", "/_cluster/health?level=indices").await;
    assert_eq!(health.status, 200, "{}", health.text());
    let health = health.json();
    assert_eq!(health["status"], "yellow");
    let active = health["active_shards"].as_u64().expect("active_shards");
    let unassigned = health["unassigned_shards"].as_u64().expect("unassigned");
    assert_eq!(active, 4);
    assert_eq!(unassigned, 2);

    let state = lab.request("GET", "/_cluster/state").await;
    assert_eq!(state.status, 200, "{}", state.text());
    let state = state.json();
    assert_eq!(state["cluster_name"], health["cluster_name"]);
    assert_eq!(state["routing_table"]["indices"]["alpha"]["shards"].as_object().unwrap().len(), 2);
    assert_eq!(state["routing_table"]["indices"]["beta"]["shards"].as_object().unwrap().len(), 2);

    // Every copy health counted appears once in the routing table.
    let mut copies = 0u64;
    let mut unassigned_rows = 0u64;
    for index in ["alpha", "beta"] {
        for (_, list) in state["routing_table"]["indices"][index]["shards"]
            .as_object()
            .expect("shard map")
        {
            for copy in list.as_array().expect("copy list") {
                copies += 1;
                if copy["state"] == "UNASSIGNED" {
                    unassigned_rows += 1;
                    assert!(copy["node"].is_null(), "{copy}");
                }
            }
        }
    }
    assert_eq!(copies, active + unassigned);
    assert_eq!(unassigned_rows, unassigned);
    assert_eq!(
        state["routing_nodes"]["unassigned"].as_array().unwrap().len() as u64,
        unassigned
    );
    let assigned = state["routing_nodes"]["nodes"]
        .as_object()
        .map(|nodes| {
            nodes
                .values()
                .map(|list| list.as_array().map(Vec::len).unwrap_or(0))
                .sum::<usize>()
        })
        .unwrap_or(0);
    assert_eq!(assigned as u64, active);

    // The metadata component names exactly the indices health aggregated.
    let metadata = state["metadata"]["indices"].as_object().expect("metadata");
    let mut names: Vec<&String> = metadata.keys().collect();
    names.sort();
    assert_eq!(names, vec!["alpha", "beta"]);

    // A metric+index projection keeps only that index.
    let only = lab.request("GET", "/_cluster/state/metadata/alpha").await;
    assert_eq!(only.status, 200, "{}", only.text());
    let only = only.json();
    assert_eq!(only["metadata"]["indices"].as_object().unwrap().len(), 1);
    assert!(only.get("routing_table").is_none());

    // `_cluster/stats` reports the same colour and the same shard counts.
    let stats = lab.request("GET", "/_cluster/stats").await;
    assert_eq!(stats.status, 200, "{}", stats.text());
    assert_eq!(stats.json()["status"], "yellow");
    assert_eq!(stats.json()["indices"]["shards"]["primaries"], 4);
    assert_eq!(stats.json()["indices"]["shards"]["total"], 6);
}

// ---------------------------------------------------------------------------
// T184 — durable, validated `_cluster/settings`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cluster_settings_persist_and_validate() {
    let mut lab = OsLab::boot().await;

    let put = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "search": { "max_buckets": 20000 } } }),
        )
        .await;
    assert_eq!(put.status, 200, "{}", put.text());
    assert_eq!(put.json()["acknowledged"], true);
    assert_eq!(put.json()["persistent"]["search.max_buckets"], 20000);

    let transient = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "transient": { "index": { "max_result_window": 5000 } } }),
        )
        .await;
    assert_eq!(transient.status, 200, "{}", transient.text());
    assert_eq!(
        transient.json()["transient"]["index.max_result_window"],
        5000
    );

    let flat = lab
        .request("GET", "/_cluster/settings?flat_settings=true")
        .await;
    assert_eq!(flat.status, 200, "{}", flat.text());
    assert_eq!(flat.json()["persistent"]["search.max_buckets"], 20000);
    assert_eq!(
        flat.json()["transient"]["index.max_result_window"],
        5000
    );

    // The transient default really applies to an index created afterwards.
    assert_eq!(create_plain(&lab, "windowed").await.status, 200);
    let settings = lab.request("GET", "/windowed/_settings").await;
    assert_eq!(settings.status, 200, "{}", settings.text());
    assert_eq!(
        settings.json()["windowed"]["settings"]["index"]["max_result_window"],
        5000
    );

    // Persistent survives a restart; transient is process state and does not.
    lab.restart().await;
    let reopened = lab.request("GET", "/_cluster/settings").await;
    assert_eq!(reopened.status, 200, "{}", reopened.text());
    assert_eq!(reopened.json()["persistent"]["search"]["max_buckets"], 20000);
    assert_eq!(reopened.json()["transient"], json!({}));

    // A static and an unknown key are refused by name.
    let static_key = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "cluster.name": "hacked" } }),
        )
        .await;
    assert_eq!(static_key.status, 400, "{}", static_key.text());
    assert!(
        static_key.error_reason().contains("cluster.name"),
        "{}",
        static_key.text()
    );
    let unknown = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "foo.bar": 1 } }),
        )
        .await;
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert!(
        unknown.error_reason().contains("foo.bar"),
        "{}",
        unknown.text()
    );
    let wrong_type = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "search.max_buckets": "many" } }),
        )
        .await;
    assert_eq!(wrong_type.status, 400, "{}", wrong_type.text());
    assert!(
        wrong_type.error_reason().contains("search.max_buckets"),
        "{}",
        wrong_type.text()
    );

    // `cluster.blocks.read_only` is applied, not stored for decoration.
    let block = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "cluster.blocks.read_only": true } }),
        )
        .await;
    assert_eq!(block.status, 200, "{}", block.text());
    let denied = lab
        .json("PUT", "/windowed/_doc/1", &json!({ "n": 1 }))
        .await;
    assert_eq!(denied.status, 400, "{}", denied.text());
    assert!(
        denied.error_reason().contains("cluster.blocks.read_only"),
        "{}",
        denied.text()
    );

    // `null` resets the key and lifts the block.
    let reset = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "cluster.blocks.read_only": null } }),
        )
        .await;
    assert_eq!(reset.status, 200, "{}", reset.text());
    assert!(
        reset.json()["persistent"]
            .get("cluster.blocks.read_only")
            .is_none(),
        "{}",
        reset.text()
    );
    assert_eq!(reset.json()["persistent"]["search.max_buckets"], 20000);
    let allowed = lab
        .json("PUT", "/windowed/_doc/1", &json!({ "n": 1 }))
        .await;
    assert_eq!(allowed.status, 201, "{}", allowed.text());

    // `cluster.max_shards_per_node` really stops the next create.
    let shards = lab
        .json(
            "PUT",
            "/_cluster/settings",
            &json!({ "persistent": { "cluster.max_shards_per_node": 1 } }),
        )
        .await;
    assert_eq!(shards.status, 200, "{}", shards.text());
    let refused = create_plain(&lab, "one-too-many").await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert!(
        refused.error_reason().contains("cluster.max_shards_per_node"),
        "{}",
        refused.text()
    );
}

// ---------------------------------------------------------------------------
// T184 — `_cluster/stats` real counters
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cluster_stats_real_counters() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "measured").await.status, 200);
    for n in 1..=3 {
        let reply = lab
            .json(
                "PUT",
                &format!("/measured/_doc/{n}?refresh=true"),
                &json!({ "n": n }),
            )
            .await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }

    let stats = lab.request("GET", "/_cluster/stats").await;
    assert_eq!(stats.status, 200, "{}", stats.text());
    let body = stats.json();
    assert_eq!(body["indices"]["count"], 1);
    assert_eq!(body["indices"]["docs"]["count"], 3);
    assert_eq!(body["indices"]["shards"]["primaries"], 1);
    assert_eq!(body["indices"]["shards"]["total"], 1);
    assert!(
        body["indices"]["store"]["size_in_bytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(body["indices"]["segments"]["count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(body["nodes"]["count"]["total"], 1);
    assert_eq!(body["nodes"]["process"]["pid"], std::process::id());
    assert!(
        body["nodes"]["process"]["thread_pool"]["search"]["max"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(
        body["nodes"]["process"]["uptime_in_millis"]
            .as_u64()
            .is_some()
    );
    // There is no JVM: the section is absent, never an empty object.
    assert!(body.get("jvm").is_none(), "{}", stats.text());

    // The counters equal the accessor `_stats` reports.
    let one = lab.request("GET", "/_stats").await;
    assert_eq!(one.status, 200, "{}", one.text());
    assert_eq!(one.json()["_all"]["total"]["docs"]["count"], 3);
    assert_eq!(
        one.json()["_all"]["total"]["store"]["size_in_bytes"],
        body["indices"]["store"]["size_in_bytes"]
    );
    let health = lab.request("GET", "/_cluster/health").await;
    assert_eq!(health.status, 200, "{}", health.text());
    assert_eq!(body["status"], health.json()["status"]);
}

// ---------------------------------------------------------------------------
// T183 — `_nodes`, `_nodes/{id}`, `_nodes/stats`, `_nodes/{id}/stats`
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_nodes_stats_real_counters() {
    let lab = OsLab::boot().await;
    let node_id = lab.engine.node_id().to_string();

    let info = lab.request("GET", "/_nodes").await;
    assert_eq!(info.status, 200, "{}", info.text());
    let info = info.json();
    assert_eq!(info["_nodes"]["total"], 1);
    assert_eq!(info["_nodes"]["successful"], 1);
    assert_eq!(info["_nodes"]["failed"], 0);
    assert_eq!(info["nodes"][&node_id]["name"], node_id.as_str());
    assert_eq!(
        info["nodes"][&node_id]["version"]["number"],
        lab.engine.version_band().number
    );

    let by_id = lab.request("GET", &format!("/_nodes/{node_id}")).await;
    assert_eq!(by_id.status, 200, "{}", by_id.text());
    assert_eq!(by_id.json()["_nodes"]["total"], 1);
    let missing = lab.request("GET", "/_nodes/not-this-node").await;
    assert_eq!(missing.status, 200, "{}", missing.text());
    assert_eq!(missing.json()["_nodes"]["total"], 0);
    assert!(missing.json()["nodes"].as_object().unwrap().is_empty());

    let stats = lab.request("GET", "/_nodes/stats").await;
    assert_eq!(stats.status, 200, "{}", stats.text());
    let node = &stats.json()["nodes"][&node_id];
    assert_eq!(node["process"]["pid"], std::process::id());
    assert!(node["os"]["available_processors"].as_u64().unwrap_or(0) >= 1);
    assert!(node["thread_pool"]["search"]["max"].as_u64().unwrap_or(0) > 0);
    assert!(node.get("jvm").is_none(), "{}", stats.text());

    // A metric projection returns only the requested section.
    let os_only = lab
        .request("GET", &format!("/_nodes/{node_id}/stats?metric=os"))
        .await;
    assert_eq!(os_only.status, 200, "{}", os_only.text());
    let os_only = &os_only.json()["nodes"][&node_id];
    assert!(os_only.get("os").is_some());
    assert!(os_only.get("process").is_none());

    // `jvm` is a named `not_applicable` boundary, not a silent empty object.
    let jvm = lab.request("GET", "/_nodes/stats?metric=jvm").await;
    assert_eq!(jvm.status, 400, "{}", jvm.text());
    assert!(jvm.error_reason().contains("jvm"), "{}", jvm.text());
}

// ---------------------------------------------------------------------------
// T185 — `_cat` table/format parity
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cat_format_parity() {
    let lab = OsLab::boot_with_shards(2).await;
    assert_eq!(create_plain(&lab, "cat-index").await.status, 200);
    let doc = lab
        .json(
            "PUT",
            "/cat-index/_doc/1?refresh=true",
            &json!({ "n": 1 }),
        )
        .await;
    assert_eq!(doc.status, 201, "{}", doc.text());
    let alias = lab
        .json("PUT", "/cat-index/_alias/current", &json!({}))
        .await;
    assert_eq!(alias.status, 200, "{}", alias.text());
    let template = lab
        .json(
            "PUT",
            "/_index_template/cat-template",
            &json!({ "index_patterns": ["cat-*"], "template": { "settings": {} } }),
        )
        .await;
    assert_eq!(template.status, 200, "{}", template.text());

    let tables = [
        "indices",
        "shards",
        "nodes",
        "health",
        "aliases",
        "templates",
        "count",
        "segments",
    ];
    for table in tables {
        let json = lab
            .request("GET", &format!("/_cat/{table}?format=json"))
            .await;
        assert_eq!(json.status, 200, "_cat/{table} json: {}", json.text());
        let json_rows = rows(&json);
        assert!(!json_rows.is_empty(), "_cat/{table} has no rows");

        let text = lab.request("GET", &format!("/_cat/{table}")).await;
        assert_eq!(text.status, 200, "_cat/{table} text: {}", text.text());
        assert_eq!(
            text_lines(&text).len(),
            json_rows.len(),
            "_cat/{table}: text and json disagree\n{}",
            text.text()
        );

        let yaml = lab.request("GET", &format!("/_cat/{table}?format=yaml")).await;
        assert_eq!(yaml.status, 200, "_cat/{table} yaml: {}", yaml.text());
        let yaml_rows = yaml
            .text()
            .lines()
            .filter(|line| line.starts_with("- "))
            .count();
        assert_eq!(
            yaml_rows,
            json_rows.len(),
            "_cat/{table}: yaml and json disagree\n{}",
            yaml.text()
        );

        // `?v` prints the documented column header; the JSON object carries the
        // same columns (object member order is not part of the contract).
        let verbose = lab.request("GET", &format!("/_cat/{table}?v")).await;
        assert_eq!(verbose.status, 200, "{}", verbose.text());
        let header = verbose.text().lines().next().unwrap_or_default().to_string();

        // `?help` lists the same column set, in the documented order.
        let help = lab
            .request("GET", &format!("/_cat/{table}?help&format=json"))
            .await;
        assert_eq!(help.status, 200, "{}", help.text());
        let help_columns: Vec<String> = rows(&help)
            .iter()
            .map(|row| row["name"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            help_columns
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            "_cat/{table}: ?v header disagrees with ?help"
        );
        let mut expected = help_columns.clone();
        expected.sort();
        let mut actual: Vec<String> = json_rows[0]
            .as_object()
            .expect("row object")
            .keys()
            .cloned()
            .collect();
        actual.sort();
        assert_eq!(actual, expected, "_cat/{table}: JSON columns disagree with ?help");

        // `?h=` projects exactly the requested column.
        let first = &help_columns[0];
        let projected = lab
            .request(
                "GET",
                &format!("/_cat/{table}?format=json&h={first}"),
            )
            .await;
        assert_eq!(projected.status, 200, "{}", projected.text());
        for row in rows(&projected) {
            assert_eq!(row.as_object().unwrap().len(), 1, "{row}");
            assert!(row.get(first.as_str()).is_some(), "{row}");
        }

        // An unknown column names the available set.
        let bad = lab
            .request("GET", &format!("/_cat/{table}?h=definitely-not-a-column"))
            .await;
        assert_eq!(bad.status, 400, "{}", bad.text());
        assert!(
            bad.error_reason().contains("definitely-not-a-column"),
            "{}",
            bad.text()
        );
    }

    // Each table's values agree with the JSON API that backs it.
    let health = lab.request("GET", "/_cluster/health?level=indices").await;
    let health = health.json();
    let cat_indices = rows(
        &lab.request("GET", "/_cat/indices?format=json").await,
    );
    assert_eq!(
        cat_indices.len(),
        health["indices"].as_object().unwrap().len()
    );
    assert_eq!(
        cat_indices[0]["health"],
        health["indices"]["cat-index"].as_str().unwrap()
    );

    let cat_health = rows(&lab.request("GET", "/_cat/health?format=json").await);
    assert_eq!(cat_health[0]["status"], health["status"]);
    assert_eq!(
        cat_health[0]["shards"].as_u64().unwrap(),
        health["active_shards"].as_u64().unwrap()
    );

    let cat_shards = rows(&lab.request("GET", "/_cat/shards?format=json").await);
    assert_eq!(
        cat_shards.len() as u64,
        health["active_shards"].as_u64().unwrap()
            + health["unassigned_shards"].as_u64().unwrap()
    );
    assert_eq!(cat_shards.iter().filter(|row| row["state"] == "STARTED").count() as u64, health["active_primary_shards"].as_u64().unwrap());

    let cat_count = rows(&lab.request("GET", "/_cat/count?format=json").await);
    assert_eq!(cat_count[0]["count"], 1);

    let cat_nodes = rows(&lab.request("GET", "/_cat/nodes?format=json").await);
    assert_eq!(cat_nodes[0]["docs"], health["docs"]["count"]);

    let cat_aliases = rows(&lab.request("GET", "/_cat/aliases?format=json").await);
    assert_eq!(cat_aliases[0]["alias"], "current");
    assert_eq!(cat_aliases[0]["index"], "cat-index");

    let cat_templates = rows(&lab.request("GET", "/_cat/templates?format=json").await);
    assert!(cat_templates
        .iter()
        .any(|row| row["name"] == "cat-template"));

    let cat_segments = rows(&lab.request("GET", "/_cat/segments?format=json").await);
    assert!(!cat_segments.is_empty());
    assert_eq!(cat_segments[0]["index"], "cat-index");
}

// ---------------------------------------------------------------------------
// T186 — `_tasks` over real in-flight work, and cancellation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_tasks_list_and_cancel() {
    let lab = OsLab::boot().await;
    // A yellow index can never become green, so `wait_for_status=green` really
    // waits until it is cancelled or its deadline expires.
    assert_eq!(
        create(
            &lab,
            "never-green",
            json!({ "settings": { "number_of_replicas": 1 } })
        )
        .await
        .status,
        200
    );

    // The listing request registers itself (`T186`), so the only row is that
    // live request — never a synthesised "idle cluster" task.
    let idle = lab.request("GET", "/_tasks").await;
    assert_eq!(idle.status, 200, "{}", idle.text());
    let node_id = lab.engine.node_id().to_string();
    let visible = idle.json()["nodes"][&node_id]["tasks"]
        .as_object()
        .expect("tasks object")
        .clone();
    for row in visible.values() {
        assert_eq!(row["action"], "TASKS", "{row}");
    }

    let port = lab.port;
    let waiting = tokio::spawn(async move {
        let mut client = OsClient::connect(port).await;
        client
            .write(&encode_request(
                "GET",
                "/_cluster/health/never-green?wait_for_status=green&timeout=30s",
                &[],
                &[],
            ))
            .await;
        client.read_reply().await
    });

    // Find the real in-flight task by polling the registry.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut task_id = None;
    while Instant::now() < deadline {
        let listed = lab.request("GET", "/_tasks?actions=CLUSTER/HEALTH").await;
        assert_eq!(listed.status, 200, "{}", listed.text());
        if let Some(tasks) = listed.json()["nodes"][&node_id]["tasks"].as_object() {
            if let Some((id, row)) = tasks.iter().next() {
                assert_eq!(row["action"], "CLUSTER/HEALTH");
                assert_eq!(row["cancelled"], false);
                task_id = Some(id.clone());
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let task_id = task_id.expect("the waiting health request registers a task");

    let single = lab.request("GET", &format!("/_tasks/{task_id}")).await;
    assert_eq!(single.status, 200, "{}", single.text());
    assert_eq!(
        single.json()["nodes"][&node_id]["tasks"][&task_id]["id"],
        task_id.as_str()
    );

    // Cancelling flips the route's token, so the wait ends now, not at 30s.
    let started = Instant::now();
    let cancel = lab
        .request("POST", &format!("/_tasks/{task_id}/_cancel"))
        .await;
    assert_eq!(cancel.status, 200, "{}", cancel.text());
    assert_eq!(
        cancel.json()["nodes"][&node_id]["tasks"][&task_id]["cancelled"],
        true
    );
    let waited = waiting.await.expect("waiting request join");
    assert_eq!(waited.status, 200, "{}", waited.text());
    assert_eq!(waited.json()["timed_out"], true);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancellation did not stop the poll: {:?}",
        started.elapsed()
    );

    // The finished request is gone: the only task left is this `_tasks` read.
    let after = lab.request("GET", "/_tasks").await;
    for row in after.json()["nodes"][&node_id]["tasks"]
        .as_object()
        .unwrap()
        .values()
    {
        assert_eq!(row["action"], "TASKS", "the cancelled request is still listed: {row}");
    }

    // An unknown id is a real 404, not an empty success.
    let missing = lab.request("GET", "/_tasks/not-a-task").await;
    assert_eq!(missing.status, 404, "{}", missing.text());
    assert_eq!(missing.error_type(), "resource_not_found_exception");
    let missing_cancel = lab.request("POST", "/_tasks/not-a-task/_cancel").await;
    assert_eq!(missing_cancel.status, 404, "{}", missing_cancel.text());
}

// ---------------------------------------------------------------------------
// T183 — `_nodes/hot_threads` is a named boundary (`OS-D13-012`)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_probe_hot_threads() {
    let lab = OsLab::boot().await;
    for method in ["GET", "POST"] {
        let reply = lab.request(method, "/_nodes/hot_threads").await;
        assert_row_refusal(&reply, "_nodes/hot_threads");
        assert!(
            reply.error_reason().contains("OS-D13-012"),
            "{}",
            reply.text()
        );
        assert!(
            reply.error_reason().contains("Tokio"),
            "the boundary must name the real runtime: {}",
            reply.text()
        );
        assert!(
            !reply.text().contains("\"hot_threads\""),
            "a refusal must not fabricate a thread dump: {}",
            reply.text()
        );
    }
}

// ---------------------------------------------------------------------------
// T240 — reroute and allocation explain from real placement decisions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_cluster_reroute_allocates_a_real_primary() {
    let mut lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "reroute").await.status, 200);
    // An empty index survives the restart as `red`; a non-empty one is promoted
    // by recovery, which is a different path than reroute.
    lab.force_shard_state("reroute", ShardManifestState::Red);
    lab.restart().await;

    let red = lab.request("GET", "/_cluster/health/reroute").await;
    assert_eq!(red.json()["status"], "red");
    assert_eq!(red.json()["active_primary_shards"], 0);

    // The explain route reads the same manifest the health route reads.
    let explain = lab
        .json(
            "POST",
            "/_cluster/allocation/explain",
            &json!({ "index": "reroute", "shard": 0, "primary": true }),
        )
        .await;
    assert_eq!(explain.status, 200, "{}", explain.text());
    assert_eq!(explain.json()["current_state"], "unassigned");
    assert_eq!(explain.json()["can_allocate"], "yes");
    assert_eq!(
        explain.json()["node_allocation_decisions"][0]["node_decision"],
        "YES"
    );
    assert_eq!(
        explain.json()["node_allocation_decisions"][0]["deciders"][0]["decider"],
        "placement_planner"
    );

    // A dry run reports the decision and changes nothing.
    let dry = lab
        .json(
            "POST",
            "/_cluster/reroute?dry_run=true",
            &json!({ "commands": [{ "allocate_empty_primary": { "index": "reroute", "shard": 0 } }] }),
        )
        .await;
    assert_eq!(dry.status, 200, "{}", dry.text());
    assert_eq!(dry.json()["acknowledged"], false);
    assert_eq!(dry.json()["explanations"][0]["accepted"], true);
    assert_eq!(dry.json()["explanations"][0]["applied"], false);
    let still_red = lab.request("GET", "/_cluster/health/reroute").await;
    assert_eq!(still_red.json()["status"], "red");

    // The real command promotes the manifest and republishes the generation.
    let applied = lab
        .json(
            "POST",
            "/_cluster/reroute",
            &json!({ "commands": [{ "allocate_empty_primary": { "index": "reroute", "shard": 0 } }] }),
        )
        .await;
    assert_eq!(applied.status, 200, "{}", applied.text());
    assert_eq!(applied.json()["acknowledged"], true);
    assert_eq!(applied.json()["explanations"][0]["applied"], true);

    let green = lab.request("GET", "/_cluster/health/reroute").await;
    assert_eq!(green.json()["status"], "green", "{}", green.text());
    assert_eq!(green.json()["active_primary_shards"], 1);
    assert_eq!(green.json()["unassigned_shards"], 0);
    let shards = lab
        .request("GET", "/_cat/shards/reroute?format=json")
        .await;
    assert_eq!(rows(&shards)[0]["state"], "STARTED");
    assert_eq!(rows(&shards)[0]["docs"], 0);
}

#[tokio::test]
async fn os_cluster_reroute_refuses_impossible_actions() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "plain").await.status, 200);
    assert_eq!(
        create(
            &lab,
            "replicated",
            json!({ "settings": { "number_of_replicas": 1 } }),
        )
        .await
        .status,
        200
    );

    let moved = lab
        .json(
            "POST",
            "/_cluster/reroute",
            &json!({ "commands": [{ "move": {
                "index": "plain", "shard": 0, "from_node": "n1", "to_node": "n2"
            } }] }),
        )
        .await;
    assert_eq!(moved.status, 400, "{}", moved.text());
    assert_eq!(moved.error_type(), "illegal_argument_exception");
    assert!(moved.error_reason().contains("move"), "{}", moved.text());
    assert!(
        moved.error_reason().contains("one data node"),
        "{}",
        moved.text()
    );

    let replica = lab
        .json(
            "POST",
            "/_cluster/reroute",
            &json!({ "commands": [{ "allocate_replica": { "index": "replicated", "shard": 0 } }] }),
        )
        .await;
    assert_eq!(replica.status, 400, "{}", replica.text());
    assert!(
        replica.error_reason().contains("allocate_replica"),
        "{}",
        replica.text()
    );
    assert!(
        replica.error_reason().contains("unsatisfiable"),
        "the refusal must be the real planner decision: {}",
        replica.text()
    );

    let cancelled = lab
        .json(
            "POST",
            "/_cluster/reroute",
            &json!({ "commands": [{ "cancel": { "index": "plain", "shard": 0, "node": "n1" } }] }),
        )
        .await;
    assert_eq!(cancelled.status, 400, "{}", cancelled.text());
    assert!(
        cancelled.error_reason().contains("no relocation"),
        "{}",
        cancelled.text()
    );

    // An already-started primary cannot be allocated again.
    let started = lab
        .json(
            "POST",
            "/_cluster/reroute",
            &json!({ "commands": [{ "allocate_empty_primary": { "index": "plain", "shard": 0 } }] }),
        )
        .await;
    assert_eq!(started.status, 400, "{}", started.text());
    assert!(
        started.error_reason().contains("already started"),
        "{}",
        started.text()
    );

    let empty = lab
        .json("POST", "/_cluster/reroute", &json!({ "commands": [] }))
        .await;
    assert_eq!(empty.status, 400, "{}", empty.text());
    assert!(empty.error_reason().contains("empty"), "{}", empty.text());

    let unknown = lab
        .json(
            "POST",
            "/_cluster/reroute",
            &json!({ "commands": [{ "teleport": { "index": "plain", "shard": 0 } }] }),
        )
        .await;
    assert_eq!(unknown.status, 400, "{}", unknown.text());
    assert!(
        unknown.error_reason().contains("not one of"),
        "{}",
        unknown.text()
    );

    // None of the refusals changed the real shard table.
    let health = lab.request("GET", "/_cluster/health/plain").await;
    assert_eq!(health.json()["status"], "green");
}

#[tokio::test]
async fn os_cluster_allocation_explain_names_decisors() {
    let lab = OsLab::boot().await;
    assert_eq!(create_plain(&lab, "explain").await.status, 200);
    assert_eq!(
        create(
            &lab,
            "explain_replica",
            json!({ "settings": { "number_of_replicas": 1 } }),
        )
        .await
        .status,
        200
    );

    let started = lab
        .json(
            "POST",
            "/_cluster/allocation/explain",
            &json!({ "index": "explain", "shard": 0, "primary": true }),
        )
        .await;
    assert_eq!(started.status, 200, "{}", started.text());
    assert_eq!(started.json()["current_state"], "started");
    assert_eq!(started.json()["can_allocate"], "no");
    assert_eq!(
        started.json()["node_allocation_decisions"][0]["deciders"][0]["decider"],
        "shard_started"
    );

    // A declared replica is refused by the real anti-affinity planner.
    let replica = lab
        .json(
            "POST",
            "/_cluster/allocation/explain",
            &json!({ "index": "explain_replica", "shard": 0, "primary": false }),
        )
        .await;
    assert_eq!(replica.status, 200, "{}", replica.text());
    assert_eq!(replica.json()["can_allocate"], "no");
    assert_eq!(
        replica.json()["node_allocation_decisions"][0]["deciders"][0]["decider"],
        "same_shard"
    );
    assert!(
        replica.json()["allocate_explanation"]
            .as_str()
            .unwrap_or_default()
            .contains("unsatisfiable"),
        "{}",
        replica.text()
    );

    // The health route reports the same unassigned replica the explain does.
    let health = lab
        .request("GET", "/_cluster/health/explain_replica")
        .await;
    assert_eq!(health.json()["status"], "yellow");
    assert_eq!(health.json()["unassigned_shards"], 1);

    let no_replica = lab
        .json(
            "POST",
            "/_cluster/allocation/explain",
            &json!({ "index": "explain", "shard": 0, "primary": false }),
        )
        .await;
    assert_eq!(no_replica.status, 200, "{}", no_replica.text());
    assert_eq!(
        no_replica.json()["node_allocation_decisions"][0]["deciders"][0]["decider"],
        "replica_count"
    );

    let missing = lab
        .json(
            "POST",
            "/_cluster/allocation/explain",
            &json!({ "shard": 0, "primary": true }),
        )
        .await;
    assert_eq!(missing.status, 400, "{}", missing.text());
    assert!(missing.error_reason().contains("index"), "{}", missing.text());

    let out_of_range = lab
        .json(
            "POST",
            "/_cluster/allocation/explain",
            &json!({ "index": "explain", "shard": 7, "primary": true }),
        )
        .await;
    assert_eq!(out_of_range.status, 400, "{}", out_of_range.text());
    assert!(
        out_of_range.error_reason().contains("does not exist"),
        "{}",
        out_of_range.text()
    );
}

// ---------------------------------------------------------------------------
// T244 — `_nodes/plugins` reports the same native subsystem list as
// `_plugins`; `_cluster/pending_tasks` is a named refusal (no master queue)
// ---------------------------------------------------------------------------

/// `GET /_nodes/plugins` describes the real node and the same subsystem list
/// `GET /_plugins` serves, and never advertises a plugin route the handler does
/// not have.
#[tokio::test]
async fn os_nodes_plugins_native_subsystems() {
    let lab = OsLab::boot().await;
    let node = lab.engine.node_id();
    let plugins = lab.request("GET", "/_plugins").await;
    assert_eq!(plugins.status, 200, "{}", plugins.text());

    let reply = lab.request("GET", "/_nodes/plugins").await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["_nodes"]["total"], 1, "{}", reply.text());
    assert_eq!(reply.json()["_nodes"]["failed"], 0);
    assert_eq!(reply.json()["nodes"][node]["name"], node);
    assert_eq!(
        reply.json()["nodes"][node]["plugins"],
        plugins.json()["plugins"]
    );
    assert_eq!(
        reply.json()["nodes"][node]["modules"],
        plugins.json()["modules"]
    );
    assert_eq!(reply.json()["nodes"][node]["plugins"], json!([]));

    // `_all`, `*` and the real id select the one node; an unknown id selects
    // none instead of inventing a node.
    let selected_paths = [
        "/_nodes/_all/plugins".to_string(),
        "/_nodes/*/plugins".to_string(),
        format!("/_nodes/{node}/plugins"),
    ];
    for selected in selected_paths {
        let reply = lab.request("GET", &selected).await;
        assert_eq!(reply.status, 200, "{selected}: {}", reply.text());
        assert_eq!(reply.json()["_nodes"]["total"], 1, "{selected}");
    }
    let absent = lab.request("GET", "/_nodes/not-a-node/plugins").await;
    assert_eq!(absent.status, 200, "{}", absent.text());
    assert_eq!(absent.json()["_nodes"]["total"], 0, "{}", absent.text());
    assert!(absent.json()["nodes"].as_object().unwrap().is_empty());
}

/// One process has no separate master election, so `_cluster/pending_tasks` is
/// refused by name with the row that records the absence.
#[tokio::test]
async fn os_probe_cluster_pending_tasks() {
    let lab = OsLab::boot().await;
    let reply = lab.request("GET", "/_cluster/pending_tasks").await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.error_type(), "unsupported_operation", "{}", reply.text());
    assert!(
        reply.error_reason().contains("OS-D13-016"),
        "{}",
        reply.text()
    );
}
