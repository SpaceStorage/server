//! `025` T211 gate: the admin console is a view over the *same* SQL gate, not a
//! second authorization path (`FR-CH-233/235/236`).
//!
//! Every route the node advertises is exercised on a real `ColumnarOps` handle
//! that counts `execute` calls, so a panel that answered from a cache, a stub or
//! a direct catalog read would fail. Cross-tenant access is the engine's `497` on
//! every route, a wrong HTTP method is `405`, and a node with no columnar engine
//! mounts no console at all — absent, not a placeholder.

#![cfg(feature = "ch-ui")]

mod support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use support::ch_ui::{self, Harness};

use spacestorage_admin_ui::UiPrincipal;
use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_node::Node;
use spacestorage_node::handler::clickhouse_ui::{CH_UI_PATHS, console_router, mounted};
use spacestorage_query::ExecError;
use spacestorage_query::admission::AdmissionController;
use spacestorage_query::capability::{
    ColumnarCapability, ColumnarCatalog, ColumnarExec, ColumnarOp, ColumnarOps, ColumnarResult,
    SharedColumnarOps,
};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::distributed::{ClusterTopology, ReplicationTarget};

/// The engine's own handle with one added counter: a panel that reaches the
/// engine records the statement it ran, and every SQL effect still executes on
/// the real engine.
struct CountingOps {
    engine: Arc<ColumnarEngine>,
    executed: Arc<Mutex<Vec<String>>>,
}

impl CountingOps {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.executed.lock().unwrap())
    }
}

impl ColumnarCatalog for CountingOps {
    fn table_info(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<ColumnarTableInfo, ExecError> {
        self.engine.table_info(namespace, database, table)
    }

    fn list_tables(&self, namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError> {
        self.engine.list_tables(namespace)
    }

    fn cluster_topology(&self, cluster: &str) -> Result<ClusterTopology, ExecError> {
        self.engine.cluster_topology(cluster)
    }

    fn replication_plan(
        &self,
        path: &str,
        replica: &str,
        database: &str,
        table: &str,
    ) -> Result<ReplicationTarget, ExecError> {
        self.engine.replication_plan(path, replica, database, table)
    }
}

impl ColumnarCapability for CountingOps {
    fn supports(&self, op: ColumnarOp) -> bool {
        self.engine.supports(op)
    }
}

#[async_trait]
impl ColumnarOps for CountingOps {
    async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError> {
        self.executed
            .lock()
            .unwrap()
            .push(ctx.options.query_text.clone().unwrap_or_default());
        self.engine.execute(ctx).await
    }

    fn admission(&self) -> &AdmissionController {
        self.engine.admission()
    }

    fn cancel_process(&self, query_id: &str) -> bool {
        self.engine.cancel_process(query_id)
    }
}

/// One route and the request that exercises it.
struct Probe {
    method: &'static str,
    path: &'static str,
    uri: &'static str,
    body: Option<Value>,
    /// A fragment the route's one real statement must carry, when it composes one.
    expects_sql: Option<&'static str>,
}

/// The probe table. It must name exactly the routes in [`CH_UI_PATHS`], so a
/// route can never be mounted without a test that drives it.
fn probes(tenant: &str) -> Vec<Probe> {
    let scope = format!("?database={tenant}");
    let table_scope = format!("?database={tenant}&table=t");
    vec![
        Probe {
            method: "GET",
            path: "/v1/ch/catalog/databases",
            uri: Box::leak(format!("/v1/ch/catalog/databases{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/catalog/tables",
            uri: Box::leak(format!("/v1/ch/catalog/tables{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/catalog/table",
            uri: Box::leak(format!("/v1/ch/catalog/table{scope}&table=t").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/completion",
            uri: Box::leak(format!("/v1/ch/completion{scope}&prefix=t").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/query",
            uri: Box::leak(format!("/v1/ch/query{scope}").into_boxed_str()),
            body: Some(json!({ "sql": "SELECT id FROM t" })),
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/explain",
            uri: Box::leak(format!("/v1/ch/explain{scope}").into_boxed_str()),
            body: Some(json!({ "sql": "SELECT id FROM t" })),
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/history",
            uri: Box::leak(format!("/v1/ch/history{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/history/{query_id}",
            uri: Box::leak(format!("/v1/ch/history/absent{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/browse",
            uri: Box::leak(format!("/v1/ch/browse{scope}").into_boxed_str()),
            body: Some(json!({ "database": tenant, "table": "t" })),
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/insert",
            uri: Box::leak(format!("/v1/ch/insert{scope}").into_boxed_str()),
            body: Some(json!({
                "database": tenant,
                "table": "t",
                "columns": ["id", "d"],
                "values": [[7, "2026-01-15"]],
            })),
            expects_sql: Some("INSERT INTO"),
        },
        Probe {
            method: "POST",
            path: "/v1/ch/export",
            uri: Box::leak(format!("/v1/ch/export{scope}").into_boxed_str()),
            body: Some(json!({ "database": tenant, "table": "t" })),
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/parts",
            uri: Box::leak(format!("/v1/ch/parts{table_scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/parts/action",
            uri: Box::leak(format!("/v1/ch/parts/action{scope}").into_boxed_str()),
            body: Some(json!({
                "database": tenant,
                "table": "t",
                "action": "detach",
                "partition_id": "202601",
            })),
            expects_sql: Some("DETACH PARTITION ID"),
        },
        Probe {
            method: "GET",
            path: "/v1/ch/views",
            uri: Box::leak(format!("/v1/ch/views{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/dictionaries",
            uri: Box::leak(format!("/v1/ch/dictionaries{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/objects/action",
            uri: Box::leak(format!("/v1/ch/objects/action{scope}").into_boxed_str()),
            body: Some(json!({
                "database": tenant,
                "name": "v",
                "kind": "view",
                "action": "drop",
            })),
            expects_sql: Some("DROP VIEW"),
        },
        Probe {
            method: "GET",
            path: "/v1/ch/operations/cluster",
            uri: Box::leak(format!("/v1/ch/operations/cluster{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/operations/activity",
            uri: Box::leak(format!("/v1/ch/operations/activity{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "POST",
            path: "/v1/ch/operations/cancel",
            uri: Box::leak(format!("/v1/ch/operations/cancel{scope}").into_boxed_str()),
            body: Some(json!({ "query_id": "absent" })),
            expects_sql: Some("FROM system.processes"),
        },
        Probe {
            method: "GET",
            path: "/v1/ch/system",
            uri: Box::leak(
                format!("/v1/ch/system{scope}&table=settings").into_boxed_str(),
            ),
            body: None,
            expects_sql: None,
        },
        Probe {
            method: "GET",
            path: "/v1/ch/permissions",
            uri: Box::leak(format!("/v1/ch/permissions{scope}").into_boxed_str()),
            body: None,
            expects_sql: None,
        },
    ]
}

struct CountingConsole {
    harness: Harness,
    executed: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

async fn counting_console(principal: UiPrincipal, seed: bool) -> CountingConsole {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("columnar");
    let engine = ColumnarEngine::open(root.clone(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let executed = Arc::new(Mutex::new(Vec::new()));
    let ops: SharedColumnarOps = Arc::new(CountingOps {
        engine: engine.clone(),
        executed: Arc::clone(&executed),
    });
    let harness = Harness::on_ops(ops, engine, root, principal.clone()).await;
    if seed {
        use spacestorage_node::handler::clickhouse_ui::EditorReply;
        for sql in [
            "CREATE TABLE t (id UInt64, d Date) ENGINE = MergeTree() \
             PARTITION BY toYYYYMM(d) ORDER BY id",
            "INSERT INTO t (id, d) VALUES (1, '2026-01-15')",
        ] {
            match harness.service.execute(&principal, &Default::default(), sql).await {
                Ok(EditorReply::Ok { .. }) => {}
                Ok(other) => panic!("seed {sql}: unexpected {other:?}"),
                Err(error) => panic!("seed {sql}: {error:?}"),
            }
        }
        let _ = executed.lock().unwrap().drain(..);
    }
    CountingConsole {
        harness,
        executed,
        _dir: dir,
    }
}

#[tokio::test]
async fn every_declared_route_goes_through_the_sql_gate() {
    let declared: BTreeSet<(&str, &str)> = CH_UI_PATHS.iter().copied().collect();
    let all = probes("demo");
    let probed: BTreeSet<(&str, &str)> =
        all.iter().map(|probe| (probe.method, probe.path)).collect();
    assert_eq!(
        probed, declared,
        "the probe table must cover exactly the routes CH_UI_PATHS advertises"
    );
    assert_eq!(
        all.len(),
        probed.len(),
        "a path/method pair must appear once in the probe table"
    );

    for probe in all {
        let console = counting_console(ch_ui::cluster_admin(), true).await;
        let method = Method::from_bytes(probe.method.as_bytes()).unwrap();
        let reply = console
            .harness
            .request(method, probe.uri, probe.body.clone())
            .await;
        let executed = std::mem::take(&mut *console.executed.lock().unwrap());
        assert!(
            !executed.is_empty(),
            "{} {} answered without a SQL execution: {:?}",
            probe.method,
            probe.path,
            reply.body
        );
        if let Some(expected) = probe.expects_sql {
            assert!(
                executed.iter().any(|sql| sql.contains(expected)),
                "{} {} ran {executed:?}, expected a statement containing {expected}",
                probe.method,
                probe.path
            );
        }
    }
}

#[tokio::test]
async fn cross_tenant_ui_access_is_497_on_every_route() {
    let (harness, _auth) = ch_ui::two_tenant(ch_ui::tenant("alice")).await;

    for probe in probes("beta") {
        let method = Method::from_bytes(probe.method.as_bytes()).unwrap();
        let reply = harness
            .request(method, probe.uri, probe.body.clone())
            .await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{} {} must refuse a foreign namespace: {:?}",
            probe.method,
            probe.path,
            reply.body
        );
        assert_eq!(
            reply.body["code"], 497,
            "{} {} must carry the wire code: {:?}",
            probe.method,
            probe.path,
            reply.body
        );
        assert!(
            reply.message().contains("beta"),
            "{} {} names the addressed namespace: {}",
            probe.method,
            probe.path,
            reply.body
        );
    }
}

#[tokio::test]
async fn a_wrong_method_is_405_on_every_route() {
    let console = counting_console(ch_ui::cluster_admin(), false).await;
    for probe in probes("demo") {
        let wrong = if probe.method == "GET" { "POST" } else { "GET" };
        let method = Method::from_bytes(wrong.as_bytes()).unwrap();
        let reply = console.harness.request(method, probe.path, None).await;
        assert_eq!(
            reply.status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{} {} with {} must not reach a panel: {:?}",
            probe.method,
            probe.path,
            wrong,
            reply.body
        );
    }
    assert!(
        console.executed.lock().unwrap().is_empty(),
        "a method mismatch never executes SQL"
    );
}

fn node_config(dir: &std::path::Path) -> spacestorage_config::model::NodeConfig {
    use std::collections::BTreeMap;
    use std::time::Duration;

    spacestorage_config::model::NodeConfig {
        node_name: "ch-ui-absence".into(),
        threads: Some(1),
        drain_timeout: Duration::from_secs(2),
        log_level: "info".into(),
        log_format: "text".into(),
        admin_token_file: None,
        disable_admin: true,
        disable_admin_http: true,
        clickhouse: Default::default(),
        mongodb: Default::default(),
        entrypoints: Vec::new(),
        buffers: BTreeMap::new(),
        cluster: Default::default(),
        keys: Default::default(),
        query_defaults: Default::default(),
        labels: BTreeMap::new(),
        storage_data_dir: Some(dir.join("data").display().to_string()),
        storage: Default::default(),
        limits: spacestorage_config::model::EffectiveLimits::built_in(),
        query: Default::default(),
        metrics: Default::default(),
        log_kafka: None,
        log_syslog: None,
        jobs: Default::default(),
        kafka_ingests: Vec::new(),
        namespaces: Vec::new(),
        protocols: Default::default(),
    }
}

#[tokio::test]
async fn a_node_without_an_engine_mounts_no_console_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("node.conf");
    std::fs::write(&config_path, "# ch-ui absence gate\n").unwrap();
    let node = Node::boot(config_path, node_config(dir.path()), 1, "ch-ui-absence".into());

    assert!(!mounted(&node), "no engine means no console to advertise");
    assert!(
        console_router(&node).is_none(),
        "no route is mounted, not an empty panel"
    );

    let engine = ColumnarEngine::open(dir.path().join("columnar"), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let ops: SharedColumnarOps = engine;
    *node.columnar.write().unwrap() = Some(ops);

    assert!(mounted(&node), "an open engine mounts the console");
    assert!(
        console_router(&node).is_some(),
        "the same node now serves the real routes"
    );
}
