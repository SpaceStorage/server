//! Search-console conformance — `023` Phase 12 (`T214`–`T222`).
//!
//! Every assertion here runs against a booted node: the `/v1/ui/os` bridge is
//! the same code path the browser uses, and the answer is the OpenSearch
//! handler's own JSON. Nothing in this file constructs a fake cluster, a
//! hardcoded row or a client-side aggregate.
//!
//! What this file does **not** do: it does not drive a browser, so axe, 360 px
//! and 200 % zoom are not exercised here. They are recorded as not run in
//! `specs/023-opensearch/artifacts/regression-fence.md`; the static half of that
//! obligation lives in `crates/admin-ui/tests/ui_a11y.rs`.

use serde_json::{json, Value};
use spacestorage_admin_ui::shell::SEARCH_PAGES;
use spacestorage_admin_ui::ui_components::{shipped_assets, JS_BUDGET_BYTES};
use spacestorage_conformance::{boot_tenancy_one_node, LabNode, LAB_ADMIN_TOKEN};
use spacestorage_search::store::ShardManifestState;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const SEARCH_UI_JS: &str = include_str!("../../admin-ui/src/assets/search-ui.js");
const SEARCH_UI_CSS: &str = include_str!("../../admin-ui/src/assets/search-ui.css");
const KEYED_JS: &str = include_str!("../../admin-ui/src/assets/keyed.js");

const BRIDGE: &str = "/v1/ui/os";

// ---------------------------------------------------------------- harness --

struct Ui {
    port: u16,
    host: String,
    cookie: String,
}

impl Ui {
    async fn login(lab: &LabNode) -> Self {
        let port = lab.ports.admin_http;
        let host = format!("127.0.0.1:{port}");
        let request = format!(
            "POST /v1/auth/login HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
             Content-Type: application/json\r\nAuthorization: Bearer {LAB_ADMIN_TOKEN}\r\n\
             Content-Length: 2\r\n\r\n{{}}"
        );
        let (_, text) = raw(port, &request).await;
        let head = text.split("\r\n\r\n").next().unwrap_or("");
        let cookie = head
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
            .and_then(|line| line.splitn(2, ':').nth(1))
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| panic!("login did not mint a session cookie: {head}"));
        Self {
            port,
            host,
            cookie,
        }
    }

    /// One request with the session cookie; returns the status and the body.
    async fn call(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        let payload = body.unwrap_or("");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nCookie: {}\r\nConnection: close\r\n",
            self.host, self.cookie
        );
        if !payload.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
        }
        request.push_str("\r\n");
        request.push_str(payload);
        let (status, text) = raw(self.port, &request).await;
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default();
        (status, body)
    }

    /// One allow-listed `/v1/ui/os` call; the body must be JSON.
    async fn bridge(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
        let (status, text) = self.call(method, &format!("{BRIDGE}{path}"), body).await;
        let parsed = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{method} {path} did not answer JSON: {error}: {text}"));
        (status, parsed)
    }

    /// One bridge call that must succeed.
    async fn ok(&self, method: &str, path: &str, body: Option<&str>) -> Value {
        let (status, value) = self.bridge(method, path, body).await;
        assert!(
            (200..300).contains(&status),
            "{method} {path} answered {status}: {value}"
        );
        value
    }
}

async fn raw(port: u16, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

fn error_type(body: &Value) -> &str {
    body["error"]["type"].as_str().unwrap_or("")
}

fn error_reason(body: &Value) -> &str {
    body["error"]["reason"].as_str().unwrap_or("")
}

/// A refusal that keeps its `error.type`/`error.reason`, which is what the page
/// prints (`FR-OS-1616`). A page can never show a reason the server did not say.
fn assert_refusal(status: u16, body: &Value, expected_type: &str, context: &str) {
    assert!(
        (400..600).contains(&status),
        "{context} must refuse, answered {status}: {body}"
    );
    assert_eq!(error_type(body), expected_type, "{context}: {body}");
    assert!(
        !error_reason(body).is_empty(),
        "{context} refused without a reason: {body}"
    );
}

/// A `2xx` order or a template with `data_stream` set, so a stream can exist.
async fn create_stream(ui: &Ui, template: &str, pattern: &str, stream: &str) {
    ui.ok(
        "PUT",
        &format!("/_index_template/{template}"),
        Some(&json!({ "index_patterns": [pattern], "data_stream": {}, "template": {} }).to_string()),
    )
    .await;
    ui.ok("PUT", &format!("/_data_stream/{stream}"), Some("{}"))
        .await;
}

// ------------------------------------------------------------------ tests --

/// `T222`/`T249`: every pair the bridge exposes is answered by a route the
/// handler really serves. A real route answers with its own status; no bridged
/// pair may fall through to the router's unnamed `404 no route`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_bridged_route_is_a_real_route() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    // The two probes below need one real index to decide about.
    ui.ok(
        "PUT",
        "/orders",
        Some(r#"{"settings":{"number_of_shards":1}}"#),
    )
    .await;

    // Reads the pages issue, plus the writes that need no fixture.
    for (method, path, body) in [
        ("GET", "/_cluster/health", None),
        ("GET", "/_cluster/state?metric=metadata,routing_table", None),
        ("GET", "/_cluster/stats", None),
        ("GET", "/_cluster/settings", None),
        ("GET", "/_nodes", None),
        ("GET", "/_nodes/stats", None),
        ("GET", "/_nodes/hot_threads", None),
        ("GET", "/_nodes/ingest", None),
        ("GET", "/_tasks", None),
        ("GET", "/_cat/indices?format=json", None),
        ("GET", "/_cat/shards?format=json", None),
        ("GET", "/_cat/aliases?format=json", None),
        ("GET", "/_index_template", None),
        ("GET", "/_component_template", None),
        ("GET", "/_data_stream", None),
        ("GET", "/_plugins/_ism/policies", None),
        ("GET", "/_plugins/_ism/explain", None),
        ("GET", "/_ilm/policy", None),
        ("GET", "/_ilm/explain", None),
        ("GET", "/_ingest/pipeline", None),
        ("GET", "/_field_caps", None),
        ("GET", "/_search", None),
        ("GET", "/_snapshot/primary", None),
        ("GET", "/_plugins/_security/api/roles", None),
        ("GET", "/_security/_authenticate", None),
        ("POST", "/orders/_rollover", Some("{}")),
        ("POST", "/_ingest/pipeline/_simulate", Some(r#"{"docs":[]}"#)),
        ("POST", "/_cluster/reroute", Some(r#"{"dry_run":true}"#)),
        (
            "GET",
            "/_cluster/allocation/explain",
            Some(r#"{"index":"orders","shard":0,"primary":true}"#),
        ),
    ] {
        let (status, body) = ui.bridge(method, path, body).await;
        let reason = error_reason(&body);
        assert!(
            !reason.starts_with("no route for") && !reason.starts_with("no such route"),
            "{method} {path} is bridged but the handler has no route: {status} {body}"
        );
    }

    // `T240` made both probes real routes: a reroute with no `commands` is the
    // handler's own named refusal, not a missing route.
    let (status, refusal) = ui
        .bridge("POST", "/_cluster/reroute", Some(r#"{"dry_run":true}"#))
        .await;
    assert_refusal(
        status,
        &refusal,
        "illegal_argument_exception",
        "a reroute without [commands]",
    );
    assert!(
        error_reason(&refusal).contains("commands"),
        "the refusal must name what is missing: {refusal}"
    );

    // An empty index whose manifest is `Red` is what an empty index looks like
    // after a restart with no published generation. `T240` proves the applied
    // half in `opensearch_cluster`; here the dry run must decide and change
    // nothing.
    let engine = lab.node.search.as_ref().expect("search engine");
    for entry in engine.index("orders").expect("orders exists").shard_table() {
        entry
            .store
            .set_manifest_state(ShardManifestState::Red)
            .expect("red manifest");
    }
    let before = ui.ok("GET", "/_cluster/health/orders", None).await;
    assert_eq!(before["status"], "red", "{before}");

    // The explain route reads the same manifest the health route reads.
    let (status, explain) = ui
        .bridge(
            "GET",
            "/_cluster/allocation/explain",
            Some(r#"{"index":"orders","shard":0,"primary":true}"#),
        )
        .await;
    assert_eq!(status, 200, "{explain}");
    assert_eq!(explain["current_state"], "unassigned", "{explain}");
    assert_eq!(explain["can_allocate"], "yes", "{explain}");
    assert_eq!(
        explain["node_allocation_decisions"][0]["deciders"][0]["decider"], "placement_planner",
        "{explain}"
    );

    // The dry run returns the planner's decision and applies nothing.
    let (status, dry) = ui
        .bridge(
            "POST",
            "/_cluster/reroute",
            Some(
                r#"{"dry_run":true,"commands":[{"allocate_empty_primary":{"index":"orders","shard":0}}]}"#,
            ),
        )
        .await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(dry["acknowledged"], false, "{dry}");
    assert_eq!(dry["explanations"][0]["command"], "allocate_empty_primary", "{dry}");
    assert_eq!(dry["explanations"][0]["accepted"], true, "{dry}");
    assert_eq!(dry["explanations"][0]["applied"], false, "{dry}");
    let after = ui.ok("GET", "/_cluster/health/orders", None).await;
    assert_eq!(
        after["status"], "red",
        "a dry run must leave the shard table untouched: {after}"
    );

    lab.shutdown().await;
}

/// `T214`: templates, aliases, data streams with generations, lifecycle and
/// ingest pipelines all round-trip through the handler.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn data_management_pages_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    // Index and component templates, then the stream built on the template.
    create_stream(&ui, "logs-template", "logs-*", "logs-app").await;
    ui.ok(
        "PUT",
        "/_component_template/base",
        Some(r#"{"template":{"settings":{"number_of_replicas":0}}}"#),
    )
    .await;
    let templates = ui.ok("GET", "/_index_template", None).await;
    let names: Vec<&str> = templates["index_templates"]
        .as_array()
        .expect("index_templates")
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert!(names.contains(&"logs-template"), "{templates}");
    let components = ui.ok("GET", "/_component_template", None).await;
    assert!(components["component_templates"].is_array(), "{components}");

    // Data stream + rollover: the generation counter is the server's.
    let created = ui.ok("GET", "/_data_stream/logs-app", None).await;
    let stream = &created["data_streams"][0];
    assert_eq!(stream["name"], "logs-app");
    assert_eq!(stream["generation"], 1);
    assert_eq!(stream["template"], "logs-template");
    let rollover = ui.ok("POST", "/logs-app/_rollover", Some("{}")).await;
    assert_eq!(rollover["rolled_over"], true, "{rollover}");
    let rolled = ui.ok("GET", "/_data_stream/logs-app", None).await;
    assert_eq!(rolled["data_streams"][0]["generation"], 2, "{rolled}");
    assert_eq!(
        rolled["data_streams"][0]["indices"]
            .as_array()
            .expect("indices")
            .len(),
        2
    );

    // An index, an alias and the alias list the page renders.
    ui.ok("PUT", "/orders", Some(r#"{"settings":{"number_of_shards":1}}"#))
        .await;
    ui.ok(
        "PUT",
        "/orders/_alias/current",
        Some(r#"{"is_write_index":true}"#),
    )
    .await;
    let aliases = ui.ok("GET", "/_cat/aliases?format=json", None).await;
    assert!(
        aliases
            .as_array()
            .expect("alias rows")
            .iter()
            .any(|row| row["alias"] == "current" && row["index"] == "orders"),
        "{aliases}"
    );

    // ISM: policy, attach, explain. ILM: policy and explain.
    ui.ok(
        "PUT",
        "/_plugins/_ism/policies/hot",
        Some(
            &json!({"policy":{"description":"hot","default_state":"hot","states":[{"name":"hot","actions":[],"transitions":[]}]}})
                .to_string(),
        ),
    )
    .await;
    ui.ok(
        "POST",
        "/_plugins/_ism/add/orders",
        Some(r#"{"policy_id":"hot"}"#),
    )
    .await;
    let explain = ui.ok("GET", "/_plugins/_ism/explain", None).await;
    assert!(
        explain.get("orders").is_some(),
        "the attached index is missing from the explain answer: {explain}"
    );
    ui.ok(
        "PUT",
        "/_ilm/policy/warm",
        Some(r#"{"policy":{"phases":{"warm":{"actions":{}}}}}"#),
    )
    .await;
    let ilm = ui.ok("GET", "/_ilm/policy", None).await;
    assert!(ilm.get("warm").is_some(), "{ilm}");
    let ilm_explain = ui.ok("GET", "/_ilm/explain", None).await;
    assert!(ilm_explain["indices"].is_object(), "{ilm_explain}");

    // Ingest: stored pipeline, stored simulate, inline simulate.
    ui.ok(
        "PUT",
        "/_ingest/pipeline/p1",
        Some(r#"{"processors":[{"set":{"field":"tag","value":"kept"}}]}"#),
    )
    .await;
    let pipelines = ui.ok("GET", "/_ingest/pipeline", None).await;
    assert!(pipelines.get("p1").is_some(), "{pipelines}");
    let stored = ui.ok(
        "POST",
        "/_ingest/pipeline/p1/_simulate",
        Some(r#"{"docs":[{"_source":{"x":1}}]}"#),
    )
    .await;
    assert_eq!(stored["docs"][0]["doc"]["_source"]["tag"], "kept", "{stored}");
    let inline = ui.ok(
        "POST",
        "/_ingest/pipeline/_simulate",
        Some(
            r#"{"pipeline":{"processors":[{"set":{"field":"a","value":"b"}}]},"docs":[{"_source":{"x":1}}]}"#,
        ),
    )
    .await;
    assert_eq!(inline["docs"][0]["doc"]["_source"]["a"], "b", "{inline}");
    ui.ok("DELETE", "/_ingest/pipeline/p1", None).await;

    lab.shutdown().await;
}

/// `T215`/`T216`/`T217`: the workbench, Discover and the chart builders are fed
/// by real `_search`, `_field_caps`, SQL and PPL answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_workbench_and_discover_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    ui.ok(
        "PUT",
        "/orders",
        Some(
            r#"{"settings":{"number_of_shards":1,"number_of_replicas":0},"mappings":{"properties":{"@timestamp":{"type":"date"},"status":{"type":"keyword"},"amount":{"type":"long"}}}}"#,
        ),
    )
    .await;
    for (id, status, amount, timestamp) in [
        ("1", "new", 5, "2026-01-01T00:00:00Z"),
        ("2", "new", 7, "2026-01-02T00:00:00Z"),
        ("3", "done", 11, "2026-01-02T03:00:00Z"),
    ] {
        let body = json!({ "@timestamp": timestamp, "status": status, "amount": amount });
        ui.ok(
            "PUT",
            &format!("/orders/_doc/{id}"),
            Some(&body.to_string()),
        )
        .await;
    }
    ui.ok("POST", "/orders/_refresh", None).await;

    // Field list: the types, `searchable` and `aggregatable` are the engine's.
    let caps = ui.ok("GET", "/orders/_field_caps", None).await;
    let fields = caps["fields"].as_object().expect("fields");
    for path in ["@timestamp", "status", "amount"] {
        let entry = fields.get(path).unwrap_or_else(|| panic!("{path}: {caps}"));
        let (type_name, details) = entry.as_object().expect("type map").iter().next().unwrap();
        assert!(!type_name.is_empty());
        assert_eq!(details["searchable"], true, "{path}: {details}");
        assert_eq!(details["aggregatable"], true, "{path}: {details}");
    }

    // Discover's histogram and Visualize's buckets come from one real body.
    let chart = ui.ok(
        "POST",
        "/orders/_search",
        Some(
            &json!({
                "size": 0,
                "aggs": {
                    "by_status": { "terms": { "field": "status" } },
                    "over_time": {
                        "date_histogram": { "field": "@timestamp", "fixed_interval": "1d" }
                    }
                }
            })
            .to_string(),
        ),
    )
    .await;
    let buckets = chart["aggregations"]["by_status"]["buckets"]
        .as_array()
        .expect("terms buckets");
    assert_eq!(buckets.len(), 2, "{chart}");
    let total: i64 = buckets
        .iter()
        .map(|bucket| bucket["doc_count"].as_i64().unwrap_or(0))
        .sum();
    assert_eq!(total, 3, "{chart}");
    let histogram = chart["aggregations"]["over_time"]["buckets"]
        .as_array()
        .expect("date buckets");
    assert_eq!(histogram.len(), 2, "{chart}");
    assert!(
        histogram.iter().all(|bucket| bucket["key_as_string"].is_string()),
        "{chart}"
    );

    // The time filter the pages send: epoch milliseconds, because the engine
    // compares a date field against a number and not a date string. The page
    // resolves `now-7d` / ISO-8601 to this number and shows the body it sends.
    let bounded = ui.ok(
        "POST",
        "/orders/_search",
        Some(
            &json!({
                "size": 10,
                "query": { "bool": { "filter": [
                    { "range": { "@timestamp": { "gte": 1_735_689_600_000i64, "lte": 1_798_761_600_000i64 } } }
                ] } }
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(bounded["hits"]["total"]["value"], 3, "{bounded}");

    // Hits carry `_source`, so the results table and the doc drawer are real.
    let hits = ui.ok(
        "POST",
        "/orders/_search",
        Some(r#"{"size":2,"query":{"term":{"status":"new"}}}"#),
    )
    .await;
    let rows = hits["hits"]["hits"].as_array().expect("hits");
    assert_eq!(rows.len(), 2, "{hits}");
    assert!(rows[0]["_source"]["status"].is_string(), "{hits}");

    // SQL / PPL and their `_explain` answers.
    let sql = ui.ok(
        "POST",
        "/_plugins/_sql",
        Some(r#"{"query":"SELECT status, COUNT(*) FROM orders GROUP BY status"}"#),
    )
    .await;
    assert!(sql["schema"].is_array() && sql["datarows"].is_array(), "{sql}");
    let sql_explain = ui.ok(
        "POST",
        "/_plugins/_sql/_explain",
        Some(r#"{"query":"SELECT status FROM orders"}"#),
    )
    .await;
    assert!(sql_explain["root"].is_object(), "{sql_explain}");
    let ppl = ui.ok(
        "POST",
        "/_plugins/_ppl",
        Some(r#"{"query":"source=orders | stats count() by status"}"#),
    )
    .await;
    assert_eq!(ppl["total"], 2, "{ppl}");
    let ppl_explain = ui.ok(
        "POST",
        "/_plugins/_ppl/_explain",
        Some(r#"{"query":"source=orders | fields status"}"#),
    )
    .await;
    assert!(ppl_explain["root"].is_object(), "{ppl_explain}");

    // A refused query is the server's refusal, not a silent empty result.
    let (status, refused) = ui
        .bridge(
            "POST",
            "/_plugins/_sql",
            Some(r#"{"query":"SELECT FROM"}"#),
        )
        .await;
    assert_refusal(status, &refused, "SyntaxCheckException", "a malformed SQL query");

    // The workbench's copy-as-curl and the DSL editor address one index.
    let (status, missing) = ui.bridge("POST", "/absent/_search", Some(r#"{"size":1}"#)).await;
    assert_refusal(
        status,
        &missing,
        "index_not_found_exception",
        "a search against an index that does not exist",
    );

    lab.shutdown().await;
}

/// `T219`: cluster settings, allocation, snapshots and restore answer from the
/// handler; an unsupported setting is refused by name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_ops_pages_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    ui.ok("PUT", "/orders", Some(r#"{"settings":{"number_of_shards":1}}"#))
        .await;
    ui.ok(
        "PUT",
        "/orders/_doc/1",
        Some(r#"{"status":"new"}"#),
    )
    .await;
    ui.ok("POST", "/orders/_refresh", None).await;

    // A supported key round-trips; an unsupported key is refused by name.
    let applied = ui
        .ok(
            "PUT",
            "/_cluster/settings",
            Some(r#"{"persistent":{"search.max_buckets":9000}}"#),
        )
        .await;
    assert_eq!(applied["acknowledged"], true, "{applied}");
    let settings = ui.ok("GET", "/_cluster/settings?include_defaults=false", None).await;
    assert_eq!(
        settings["persistent"]["search"]["max_buckets"], 9000,
        "{settings}"
    );
    let (status, refused) = ui
        .bridge(
            "PUT",
            "/_cluster/settings",
            Some(r#"{"persistent":{"cluster.routing.allocation.enable":"none"}}"#),
        )
        .await;
    assert_refusal(
        status,
        &refused,
        "illegal_argument_exception",
        "an unsupported dynamic setting",
    );
    assert!(
        error_reason(&refused).contains("search.max_buckets"),
        "the refusal must name the settings this build supports: {refused}"
    );

    // Snapshots: repository, snapshot, list, then a real restore.
    ui.ok(
        "PUT",
        "/_snapshot/primary",
        Some(r#"{"type":"fs","settings":{"location":"backups"}}"#),
    )
    .await;
    ui.ok(
        "PUT",
        "/_snapshot/primary/snap-1",
        Some(r#"{"indices":"orders"}"#),
    )
    .await;
    let snapshots = ui.ok("GET", "/_snapshot/primary/_all", None).await;
    assert_eq!(snapshots["snapshots"][0]["state"], "SUCCESS", "{snapshots}");
    assert_eq!(snapshots["snapshots"][0]["snapshot"], "snap-1");

    // Restoring over a live index is the server's `409`, printed verbatim.
    let (status, exists) = ui
        .bridge(
            "POST",
            "/_snapshot/primary/snap-1/_restore",
            Some(r#"{"indices":"orders"}"#),
        )
        .await;
    assert_refusal(
        status,
        &exists,
        "resource_already_exists_exception",
        "a restore over an index that still exists",
    );

    ui.ok("DELETE", "/orders", None).await;
    ui.ok(
        "POST",
        "/_snapshot/primary/snap-1/_restore",
        Some(r#"{"indices":"orders"}"#),
    )
    .await;
    let restored = ui.ok("GET", "/orders", None).await;
    assert_eq!(
        restored["settings"]["index"]["provided_name"], "orders",
        "{restored}"
    );
    let (status, doc) = ui.bridge("GET", "/orders/_doc/1", None).await;
    assert_eq!(status, 200, "{doc}");
    assert_eq!(doc["_source"]["status"], "new", "{doc}");

    // An absent repository is a 404 with the repository named.
    let (status, absent) = ui.bridge("GET", "/_snapshot/absent", None).await;
    assert_refusal(
        status,
        &absent,
        "resource_not_found_exception",
        "a snapshot repository that does not exist",
    );
    assert!(error_reason(&absent).contains("absent"), "{absent}");

    lab.shutdown().await;
}

/// `T219`: the security page ships only read-only surfaces; there is no API-key
/// endpoint in this build, and every mutation is refused by the bridge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn security_page_is_read_only_and_backed_by_real_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    for path in [
        "/_plugins/_security/api/roles",
        "/_plugins/_security/api/rolesmapping",
        "/_plugins/_security/api/internalusers",
        "/_plugins/_security/api/account",
        "/_plugins/_security/api/audit",
        "/_plugins/_security/authinfo",
        "/_security/_authenticate",
    ] {
        let (status, body) = ui.bridge("GET", path, None).await;
        if status == 200 {
            // A node with a wired identity store answers with objects; this lab
            // node has none, so the branch below is the expected one.
            assert!(body.is_object(), "{path}: {body}");
            continue;
        }
        assert_refusal(
            status,
            &body,
            "unsupported_operation",
            &format!("{path} without a wired identity store"),
        );
        assert!(
            error_reason(&body).contains("identity store"),
            "{path} must name what is missing: {body}"
        );
    }

    // No page sends these, and no endpoint backs an "API keys" panel.
    for (method, path, body) in [
        ("POST", "/_plugins/_security/api/roles/hot", Some("{}")),
        ("PUT", "/_plugins/_security/api/internalusers/bob", Some("{}")),
        ("GET", "/_plugins/_security/api/api_keys", None),
        ("GET", "/_plugins/_security/api/securityconfig", None),
        ("GET", "/_opendistro/_security/roles", None),
    ] {
        let (status, value) = ui.bridge(method, path, body).await;
        assert_refusal(
            status,
            &value,
            "ui_bridge_refused",
            &format!("{method} {path}"),
        );
    }

    lab.shutdown().await;
}

/// `T222`: the bridge is an allow list, not a proxy. Anything else is refused
/// before the handler runs, so a page cannot reach a route the console was not
/// designed against.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_refuses_what_no_page_sends() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    for (method, path) in [
        ("POST", "/_bulk"),
        ("POST", "/orders/_bulk"),
        ("POST", "/_msearch"),
        ("GET", "/_slm/policy"),
        ("PUT", "/_slm/policy/nightly"),
        ("GET", "/_plugins/_transform"),
        ("POST", "/_reindex"),
        ("GET", "/_field_capabilities"),
        ("GET", "/_aliases"),
        ("GET", "/_alias"),
        ("GET", "/_ilm/status"),
        ("GET", "/_snapshot"),
        ("DELETE", "/_search"),
        ("GET", ""),
    ] {
        let (status, body) = ui.bridge(method, path, None).await;
        assert_refusal(
            status,
            &body,
            "ui_bridge_refused",
            &format!("{method} {path}"),
        );
        assert!(
            error_reason(&body).contains(BRIDGE),
            "the refusal must name the prefix it mirrors: {body}"
        );
    }

    // A reserved `_`-prefixed segment is never treated as an index name.
    let (status, body) = ui.bridge("GET", "/_not_a_route", None).await;
    assert_refusal(status, &body, "ui_bridge_refused", "a reserved segment");

    lab.shutdown().await;
}

/// `T219`/`T222`: the bridge requires a cluster-scoped session and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_requires_a_cluster_scoped_session() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    // No cookie at all.
    let request = format!(
        "GET {BRIDGE}/_cluster/health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        ui.host
    );
    let (status, _) = raw(ui.port, &request).await;
    assert_eq!(status, 401, "the bridge is not anonymous");

    // A namespace-scoped session is refused by the bridge, not by the handler.
    let cookie = mint_namespace_session(&lab, vec!["acme".into()]).await;
    let request = format!(
        "GET {BRIDGE}/_cluster/health HTTP/1.1\r\nHost: {}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n",
        ui.host
    );
    let (status, text) = raw(ui.port, &request).await;
    assert_eq!(status, 403, "{text}");
    let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_refusal(
        status,
        &body,
        "security_exception",
        "a namespace-scoped session on the cluster bridge",
    );

    lab.shutdown().await;
}

/// `T220`/`T221`: every console page is rendered by the node, ships from the
/// local asset route, and the process exports the `opensearch_ui_*` series.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_page_renders_and_the_metrics_exist() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let ui = Ui::login(&lab).await;

    for (path, section) in [
        ("/ui/overview", None),
        ("/ui/nodes", Some("nodes")),
        ("/ui/indices", Some("indices")),
        ("/ui/shards", Some("shards")),
        ("/ui/data-streams", Some("data-streams")),
        ("/ui/ingest", Some("ingest")),
        ("/ui/search", Some("search")),
        ("/ui/discover", Some("discover")),
        ("/ui/visualize", Some("visualize")),
        ("/ui/dashboards", Some("dashboards")),
        ("/ui/snapshots", Some("snapshots")),
        ("/ui/security", Some("security")),
        ("/ui/settings", Some("settings")),
    ] {
        let (status, html) = ui.call("GET", path, None).await;
        assert_eq!(status, 200, "{path}");
        assert!(html.contains("<html lang=\"en\">"), "{path} has no language");
        assert!(html.contains("class=\"ss-skip\" href=\"#main\""), "{path}");
        assert!(html.contains("id=\"main\""), "{path}");
        assert_eq!(html.matches("<h1").count(), 1, "{path} must have one h1");
        assert!(
            html.contains("role=\"alert\""),
            "{path} has no alert surface for a refusal"
        );
        assert!(
            html.contains("class=\"ss-fresh\""),
            "{path} has no freshness slot"
        );
        assert!(
            !html.contains("<script src=\"http"),
            "{path} downloads a script instead of using the local asset route"
        );
        // The page view is recorded for every search-console section.
        let Some(section) = section else {
            continue;
        };
        let (status, body) = ui.call("GET", "/metrics", None).await;
        assert_eq!(status, 200);
        assert!(
            body.contains(&format!(
                "opensearch_ui_page_views_total{{section=\"{section}\"}}"
            )),
            "{path} did not record a page view for {section}"
        );
    }

    // A bridge call bumps the request and latency series.
    ui.ok("GET", "/_cluster/health", None).await;
    let (_, metrics) = ui.call("GET", "/metrics", None).await;
    for name in [
        "opensearch_ui_page_views_total",
        "opensearch_ui_bridge_requests_total",
        "opensearch_ui_bridge_errors_total",
        "opensearch_ui_bridge_latency_microseconds_total",
        "opensearch_ui_bridge_latency_microseconds_max",
    ] {
        assert!(metrics.contains(name), "/metrics has no {name}");
    }

    // Assets are served by the node itself, never by a CDN.
    for (name, bytes) in shipped_assets() {
        let (status, text) = ui.call("GET", &format!("/ui/assets/{name}"), None).await;
        assert_eq!(status, 200, "/ui/assets/{name}");
        assert_eq!(
            text.as_bytes().len(),
            bytes,
            "/ui/assets/{name} changed size in transit"
        );
    }

    lab.shutdown().await;
}

/// `FR-OS-1615`/`FR-OS-1625`: the console ships no remote dependency, no
/// `innerHTML` whole-view replacement and no client-side aggregation.
#[test]
fn shipped_assets_are_local_and_never_rebuild_the_dom() {
    for (name, source) in [
        ("search-ui.js", SEARCH_UI_JS),
        ("search-ui.css", SEARCH_UI_CSS),
        ("keyed.js", KEYED_JS),
    ] {
        assert!(
            !source.contains("innerHTML"),
            "{name} replaces a view through innerHTML"
        );
        assert!(!source.contains("https://"), "{name} references a remote origin");
        assert!(
            !source.contains("cdn."),
            "{name} references a content delivery network"
        );
        assert!(
            !source.contains("XMLHttpRequest"),
            "{name} bypasses the keyed transport"
        );
        // The only absolute URL allowed is the SVG namespace, which is an
        // identifier, not a fetch target.
        for line in source.lines() {
            if let Some(index) = line.find("http://") {
                assert!(
                    line[index..].starts_with("http://www.w3.org/2000/svg"),
                    "{name} fetches over http://: {line}"
                );
            }
        }
    }

    let total: usize = shipped_assets().iter().map(|(_, bytes)| *bytes).sum();
    assert!(
        total <= JS_BUDGET_BYTES,
        "shipped assets are {total} bytes, over the {JS_BUDGET_BYTES} byte budget"
    );
    assert!(
        SEARCH_UI_JS.contains("fetch(BASE + path"),
        "the page script must send every request through the bridge base URL"
    );
    // The engine's `range` parses numbers only, so a `range` on a `date` field
    // is sent as epoch milliseconds. Dropping the conversion must fail here,
    // not silently return nothing in the browser.
    assert!(
        SEARCH_UI_JS.contains("function epochMs"),
        "search-ui.js no longer converts a range bound to epoch milliseconds"
    );
    assert!(
        SEARCH_UI_JS.contains("timeBound("),
        "search-ui.js no longer builds the epoch-millisecond range bound"
    );
}

/// `FR-OS-1615`/`FR-OS-1619`: no page ships for a capability the build cannot
/// back, and a `partial` capability is always paired with a named limitation.
#[test]
fn no_page_ships_for_an_unbacked_capability() {
    assert_eq!(SEARCH_PAGES.len(), 13, "the console ships thirteen pages");
    for page in SEARCH_PAGES.iter() {
        assert!(
            page.is_backed(),
            "{} ships without a backing row or without a limitation for a partial row",
            page.section.id()
        );
        assert!(
            page.owner_task.is_none(),
            "{} still claims to be owned by {}",
            page.section.id(),
            page.owner_task.unwrap_or("")
        );
        // `blocked_rows` also lists documented `not_applicable` notes, so the
        // gate is on the required rows: nothing a page needs may be unservable.
        for row in page.required {
            assert!(
                row.is_supported(),
                "{} requires {}, which this build cannot serve",
                page.section.id(),
                row.feature_id
            );
        }
        // Every `partial` row the page requires is named in a limitation the
        // page prints, so a partial capability is never presented as complete.
        for row in page.required.iter().filter(|row| row.is_partial()) {
            assert!(
                page.limitations
                    .iter()
                    .any(|text| text.contains(row.feature_id)),
                "{} requires partial {} without a limitation naming it",
                page.section.id(),
                row.feature_id
            );
        }
    }
}

// ------------------------------------------------------------------ support --

async fn mint_namespace_session(lab: &LabNode, scopes: Vec<String>) -> String {
    let principal_id = uuid::Uuid::new_v4();
    spacestorage_conformance::seed_session_principal(&lab.node, principal_id, "ns_admin", 0).await;
    let mut store = lab.node.sessions.write().unwrap();
    let (hex, record) = store.issue(
        principal_id,
        "ns_admin",
        false,
        0,
        Duration::from_secs(3600),
    );
    store.set_namespace_scopes(&record.token_hash, scopes);
    format!("ss_session={hex}")
}
