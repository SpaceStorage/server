//! `025` T210 gate: cluster/replica health, merges/mutations/processes and the
//! engine's own resource counters come from live state, cancellation is
//! authorized before it flips a statement's token, and the system/settings/
//! permissions panels show the caller's real rights (`FR-CH-229`–`FR-CH-232`).
//!
//! The cluster half runs on a real `ClusterLab`: two engines, a real control
//! plane and the real internode fabric, so `system.replicas` and
//! `system.replication_queue` carry a genuine lag and a genuine pending part.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use serde_json::json;
use support::ch::{plan_for_tables, run_with_query_cancel};
use support::ch_cluster::{assert_ok, ClusterLab};
use support::ch_ui::{self, Harness};

use spacestorage_query::CancelToken;
use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::relational::RelationalPlan;

const CREATE_EVENTS: &str = "CREATE TABLE events (id UInt64, v Int64) \
     ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

/// One shard with two replicas, so `system.replicas`/the queue are real.
async fn replicated_lab() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    for index in 0..2 {
        assert_ok(
            lab.exec(
                index,
                &format!(
                    "CREATE TABLE events (id UInt64, v Int64) \
                     ENGINE = ReplicatedMergeTree('/clickhouse/tables/{{shard}}/events', 'n{index}') \
                     ORDER BY id"
                ),
            )
            .await,
        );
    }
    lab
}

fn dist_plan(lab: &ClusterLab, sql: &str) -> RelationalPlan {
    let descriptor = lab
        .coordinator()
        .engine
        .table_info("default", Some("default"), "dist")
        .unwrap();
    plan_for_tables(sql, std::slice::from_ref(&descriptor), "default", "default").unwrap()
}

#[tokio::test]
async fn cluster_panel_reports_live_topology_replica_health_and_queues() {
    let lab = replicated_lab().await;
    // A real `ON CLUSTER` task leaves a durable row in `system.distributed_ddl_queue`.
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE sysq ON CLUSTER lab (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    // n0 publishes a part; n1 cannot reach the source and keeps a real queue entry.
    assert_ok(lab.exec(0, "INSERT INTO events (id, v) VALUES (1, 10)").await);
    lab.nodes[0]
        .engine
        .flush("default", Some("default"), "events")
        .await
        .unwrap();
    lab.tick(0).await;
    lab.part_fabric.detach(lab.nodes[0].id);
    let failed = lab.tick(1).await;
    assert_eq!(failed.failed, 1, "n1 has a real failed pull: {failed:?}");

    let harness = Harness::on_engine(
        lab.nodes[1].engine.clone(),
        lab.node_dir(1).to_path_buf(),
        ch_ui::cluster_admin(),
    )
    .await;
    let reply = harness
        .get("/v1/ch/operations/cluster?database=default")
        .await;
    assert!(reply.ok(), "{:?}", reply.body);

    let clusters = reply.body["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 2, "{clusters:?}");
    let hosts: Vec<&str> = clusters
        .iter()
        .map(|row| row["host_name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(hosts, vec!["n0", "n1"]);

    let replicas = reply.body["replicas"].as_array().unwrap();
    assert_eq!(replicas.len(), 2, "both group members: {replicas:?}");
    let health = reply.body["replica_health"].as_array().unwrap();
    let lagging = health
        .iter()
        .find(|row| row["replica_name"] == "n1")
        .unwrap_or_else(|| panic!("n1 is not in {health:?}"));
    assert_eq!(lagging["state"], "lagging", "{lagging}");
    assert!(
        lagging["absolute_delay"].as_f64().unwrap_or(0.0) > 0.0,
        "the row keeps the engine's real delay: {lagging}"
    );
    assert_eq!(reply.body["health"], "degraded");

    let queue = reply.body["replication_queue"].as_array().unwrap();
    assert_eq!(queue.len(), 1, "{queue:?}");
    assert_eq!(queue[0]["table"], "events");
    assert!(
        queue[0]["last_exception"]
            .as_str()
            .unwrap_or_default()
            .contains("part_transfer_source_down"),
        "the pending entry keeps its real cause: {queue:?}"
    );

    let ddl = reply.body["distributed_ddl_queue"].as_array().unwrap();
    assert!(!ddl.is_empty(), "the durable ON CLUSTER task is visible");
    assert_eq!(ddl[0]["cluster"], "lab");
    assert!(ddl[0]["query"]
        .as_str()
        .unwrap_or_default()
        .contains("ON CLUSTER lab"));
}

#[tokio::test]
async fn activity_panel_shows_live_state_and_cancels_a_statement_after_authz() {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10), (2, 20)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (3, 30)").await);
    // A real mutation on the coordinator's own table, so the panel has a live row.
    assert_ok(
        lab.exec(0, "ALTER TABLE events UPDATE v = v + 1 WHERE id = 1")
            .await,
    );
    assert_ok(lab.exec(0, CREATE_DIST).await);

    let engine = lab.coordinator().engine.clone();
    let query = dist_plan(&lab, "SELECT id FROM dist");
    let shard = lab.endpoint(1);
    let pause = shard.pause_next_execution();
    let task = tokio::spawn({
        let engine = engine.clone();
        async move {
            run_with_query_cancel(
                &engine,
                query,
                "SELECT id FROM dist",
                "alice",
                CancelToken::new(),
            )
            .await
        }
    });
    pause.started().await;

    let harness = Harness::on_engine(
        lab.nodes[0].engine.clone(),
        lab.node_dir(0).to_path_buf(),
        ch_ui::cluster_admin(),
    )
    .await;
    let activity = harness
        .get("/v1/ch/operations/activity?database=default")
        .await;
    assert!(activity.ok(), "{:?}", activity.body);

    let mutations = activity.body["mutations"].as_array().unwrap();
    assert!(!mutations.is_empty(), "the real ALTER is visible: {}", activity.body);
    assert!(
        mutations.iter().any(|row| row["command"]
            .as_str()
            .unwrap_or_default()
            .contains("UPDATE")),
        "the mutation panel shows the recorded command: {mutations:?}"
    );

    let processes = activity.body["processes"].as_array().unwrap();
    let running = processes
        .iter()
        .find(|row| row["query"].as_str() == Some("SELECT id FROM dist"))
        .unwrap_or_else(|| panic!("the live statement is not in {processes:?}"));
    let query_id = running["query_id"].as_str().unwrap().to_string();
    assert_eq!(running["user"], "alice");
    assert_eq!(running["tenant"], "default");
    let cancellable = activity.body["cancellable"].as_array().unwrap();
    assert!(
        cancellable
            .iter()
            .any(|id| id.as_str() == Some(query_id.as_str())),
        "the panel offers the live id: {cancellable:?}"
    );
    assert!(!activity.body["metrics"].as_array().unwrap().is_empty());
    assert!(activity.body["totals"]["processes"].as_u64().unwrap() >= 1);

    // Another tenant may see the namespace's live rows, never cancel them.
    let stranger = Harness::on_engine(
        lab.nodes[0].engine.clone(),
        lab.node_dir(0).to_path_buf(),
        ch_ui::tenant("mallory"),
    )
    .await;
    let forbidden = stranger
        .post(
            "/v1/ch/operations/cancel?database=default",
            json!({ "query_id": query_id }),
        )
        .await;
    assert_eq!(
        forbidden.status,
        StatusCode::FORBIDDEN,
        "{:?}",
        forbidden.body
    );
    assert!(
        forbidden.message().contains("alice"),
        "the refusal names the owner: {}",
        forbidden.body
    );

    // The cluster admin cancels the statement; the paused shard really aborts.
    let cancelled = harness
        .post(
            "/v1/ch/operations/cancel?database=default",
            json!({ "query_id": query_id }),
        )
        .await;
    assert!(cancelled.ok(), "{:?}", cancelled.body);
    assert_eq!(cancelled.body["cancelled"], true);
    let outcome = task.await.unwrap();
    assert!(
        matches!(outcome, Err(spacestorage_query::ExecError::Cancelled)),
        "expected Cancelled, got {outcome:?}"
    );
    assert!(
        shard.cancels() >= 1,
        "the paused shard received a cancel frame, got {}",
        shard.cancels()
    );

    // A finished statement is a named miss, never a second silent success.
    let again = harness
        .post(
            "/v1/ch/operations/cancel?database=default",
            json!({ "query_id": query_id }),
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "{:?}", again.body);
    assert_eq!(again.code(), Some("not_found"));

    // The node-wide mutation/process registries are filtered per tenant: no row
    // from `alice`'s namespace leaks. The only statement this tenant can see is
    // its own live `system.processes` scan, which is real engine state.
    let other = Harness::on_engine(
        lab.nodes[0].engine.clone(),
        lab.node_dir(0).to_path_buf(),
        ch_ui::tenant("other"),
    )
    .await;
    let reply = other
        .get("/v1/ch/operations/activity?database=other")
        .await;
    assert!(reply.ok(), "{:?}", reply.body);
    assert!(
        reply.body["mutations"].as_array().unwrap().is_empty(),
        "another tenant sees no mutation row: {}",
        reply.body
    );
    let processes = reply.body["processes"].as_array().unwrap();
    assert!(
        processes
            .iter()
            .all(|row| row["user"] == "other"
                && row["query"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("system.processes")),
        "another tenant sees only its own in-flight scan: {processes:?}"
    );
}

#[tokio::test]
async fn activity_and_system_pages_refuse_a_request_beyond_the_declared_bound() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;

    let activity = harness
        .get("/v1/ch/operations/activity?database=demo&limit=501")
        .await;
    assert_eq!(activity.status, StatusCode::BAD_REQUEST, "{:?}", activity.body);
    assert_eq!(activity.code(), Some("bound_exceeded"));
    assert_eq!(activity.body["what"], "activity rows");
    assert_eq!(activity.body["max"], 500);

    let zero = harness
        .get("/v1/ch/operations/activity?database=demo&limit=0")
        .await;
    assert_eq!(zero.status, StatusCode::BAD_REQUEST, "{:?}", zero.body);
    assert_eq!(zero.code(), Some("bound_exceeded"));

    let system = harness
        .get("/v1/ch/system?database=demo&table=settings&limit=1001")
        .await;
    assert_eq!(system.status, StatusCode::BAD_REQUEST, "{:?}", system.body);
    assert_eq!(system.code(), Some("bound_exceeded"));
    assert_eq!(system.body["what"], "system table rows");
    assert_eq!(system.body["max"], 1000);
}

#[tokio::test]
async fn system_browser_and_permissions_show_real_engine_state() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;

    let settings = harness.get("/v1/ch/system?database=demo&table=settings").await;
    assert!(settings.ok(), "{:?}", settings.body);
    assert_eq!(settings.body["table"], "settings");
    assert!(
        !settings.body["rows"].as_array().unwrap().is_empty(),
        "system.settings has real rows: {}",
        settings.body
    );
    assert!(!settings.body["columns"].as_array().unwrap().is_empty());
    assert_eq!(settings.body["truncated"], false);

    // A known-but-unbuilt grant table is the engine's `48`, by name.
    let grants = harness.get("/v1/ch/system?database=demo&table=grants").await;
    assert_eq!(grants.status, StatusCode::BAD_REQUEST, "{:?}", grants.body);
    assert_eq!(grants.body["code"], 48);
    assert_eq!(grants.body["name"], "NOT_IMPLEMENTED");
    assert!(
        grants.message().contains("grants"),
        "the refusal names the table: {}",
        grants.body
    );

    let invalid = harness
        .get("/v1/ch/system?database=demo&table=bad-name")
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST, "{:?}", invalid.body);
    assert_eq!(invalid.code(), Some("invalid"));

    let permissions = harness.get("/v1/ch/permissions?database=demo").await;
    assert!(permissions.ok(), "{:?}", permissions.body);
    assert_eq!(permissions.body["login"], "admin");
    assert_eq!(permissions.body["session"]["cluster_admin"], true);
    assert!(!permissions.body["settings"].as_array().unwrap().is_empty());
    assert!(permissions.body["tenancy_role"].is_null());
    assert!(
        permissions.body["grant_note"]
            .as_str()
            .unwrap_or_default()
            .contains("48"),
        "the panel says which grant tables are unbuilt: {}",
        permissions.body
    );
    assert_eq!(
        permissions.body["unbuilt_grant_tables"],
        json!(["grants", "users", "roles"])
    );
}

#[tokio::test]
async fn permissions_show_the_callers_own_014_and_tenancy_rights() {
    let (harness, _auth) = ch_ui::two_tenant(ch_ui::tenant("alice")).await;

    let reply = harness.get("/v1/ch/permissions?database=alpha").await;
    assert!(reply.ok(), "{:?}", reply.body);
    assert_eq!(reply.body["login"], "alice");
    assert_eq!(reply.body["session"]["cluster_admin"], false);

    let role = &reply.body["tenancy_role"];
    assert_eq!(role["name"], "alice");
    assert_eq!(role["scope_kind"], "namespace");
    let verbs: Vec<&str> = role["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|verb| verb.as_str().unwrap_or_default())
        .collect();
    assert!(
        verbs.contains(&"read") && verbs.contains(&"write"),
        "the real role bits are named: {verbs:?}"
    );
    assert!(!reply.body["settings"].as_array().unwrap().is_empty());
}
