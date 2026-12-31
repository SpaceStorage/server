//! `025` T266 gate: the documented merge policy runs in the shipped process.
//!
//! The unit matrix proves `merge_once` (S9–S12) at library level, but the
//! shipped daemon never reached it: `lifecycle::open_columnar` opened the engine
//! without `start_scheduler` and no wire statement called `merge_once`, so a
//! product insert of N parts stayed N level-0 parts forever. This binary boots a
//! real `Node`, opens the columnar engine through the production lifecycle
//! (`open_columnar`, the only opener), drives `CREATE`/`INSERT`/`SELECT` through
//! the node's registered `clickhouse-http` adapter bound to the node's own
//! engine slot, and asserts a real merged part appears. If the lifecycle stops
//! starting the scheduler the merge never happens and the poll times out.
//!
//! The durable outcome is asserted, not the transient `system.merges` row: a
//! level-1 part in `system.parts`, the MergeParts events in `system.part_log`
//! with the input names, and every acknowledged row still readable.

#![cfg(feature = "ch-core")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use spacestorage_authz::Verb;
use spacestorage_config::model::{ClusterDecl, EffectiveLimits, NodeConfig, QueryDefaults};
use spacestorage_node::Node;
use spacestorage_tenancy::roles::ScopeKind;
use spacestorage_tenancy::{Role, Tenancy};

const MERGE_INTERVAL: Duration = Duration::from_millis(150);
const MERGE_TIMEOUT: Duration = Duration::from_secs(20);
/// Basic `demo:demo`, the shipped `014` bootstrap principal.
const BOOTSTRAP_AUTH: &str = "Basic ZGVtbzpkZW1v";

fn node_config(dir: &std::path::Path) -> NodeConfig {
    let mut clickhouse = spacestorage_config::ClickhouseDecl::default();
    // The scheduler tick from the declared `merge_interval`, not a test-only knob.
    clickhouse.merge_interval = MERGE_INTERVAL;
    NodeConfig {
        node_name: "t266-merge".into(),
        threads: Some(1),
        drain_timeout: Duration::from_secs(2),
        log_level: "info".into(),
        log_format: "text".into(),
        admin_token_file: None,
        disable_admin: true,
        disable_admin_http: true,
        clickhouse,
        mongodb: Default::default(),
        entrypoints: Vec::new(),
        buffers: BTreeMap::new(),
        cluster: ClusterDecl::default(),
        keys: Default::default(),
        query_defaults: QueryDefaults::default(),
        labels: BTreeMap::new(),
        storage_data_dir: Some(dir.join("data").display().to_string()),
        storage: Default::default(),
        limits: EffectiveLimits::built_in(),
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

/// The `014` namespace the bootstrap principal is confined to, registered the
/// same way the daemon's own tenancy is (`025` T252).
fn seed_bootstrap_tenant(node: &Node) {
    let tenancy: &Arc<Tenancy> = &node.tenancy;
    tenancy
        .registry
        .lock()
        .create(Verb::CLUSTER_ADMIN.bits(), "demo")
        .unwrap();
    tenancy.roles.lock().insert(
        "demo".to_string(),
        Role {
            name: "demo".to_string(),
            scope_kind: ScopeKind::Namespace,
            verbs: Verb::READ.bits() | Verb::WRITE.bits(),
            container_ids: Vec::new(),
        },
    );
}

struct HttpServer {
    addr: std::net::SocketAddr,
    task: JoinHandle<()>,
    cancel: CancellationToken,
}

/// Serve the node's own registered `clickhouse-http` adapter over loopback TCP.
async fn spawn_node_http(node: &Node) -> HttpServer {
    let handler = node
        .handlers
        .read()
        .unwrap()
        .get("clickhouse-http")
        .expect("Node::boot registers the ClickHouse HTTP adapter");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handler = Arc::clone(&handler);
                    let cancel = child.clone();
                    tokio::spawn(async move { handler.serve(Box::new(stream), cancel).await });
                }
            }
        }
    });
    HttpServer { addr, task, cancel }
}

async fn drain<R: AsyncReadExt + Unpin>(stream: &mut R) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        // The adapter keeps the session open; a quiet period is the end of one
        // reply (`Connection: close` is not honoured by every path).
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    out
}

/// One HTTP statement on a fresh connection. Returns the TSV body on `200` and
/// panics with the body on any other status, so a refused INSERT cannot pass as
/// "no rows".
async fn query(addr: std::net::SocketAddr, sql: &str) -> String {
    let request = format!(
        "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\nAuthorization: {BOOTSTRAP_AUTH}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{sql}",
        sql.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let raw = drain(&mut stream).await;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response has headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = String::from_utf8_lossy(&raw[split + 4..]).into_owned();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    assert_eq!(status, 200, "{sql}: {head}\n{body}");
    body
}

fn count(body: &str) -> u64 {
    body.trim()
        .parse()
        .unwrap_or_else(|_| panic!("expected one count row, got {body:?}"))
}

/// T266: five product-path inserts produce five level-0 parts; the node's
/// scheduler merges them without losing a row.
#[tokio::test]
async fn product_insert_merges_under_the_node_scheduler() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("node.conf");
    std::fs::write(&config_path, "# T266 merge policy gate\n").unwrap();
    let node = Node::boot(
        config_path,
        node_config(dir.path()),
        1,
        "t266-test".into(),
    );
    seed_bootstrap_tenant(&node);

    // The production opener, exactly the call `Node::run` makes before `Ready`.
    spacestorage_node::lifecycle::open_columnar(&node)
        .await
        .expect("the columnar engine opens through the node lifecycle");
    assert!(
        node.columnar.read().unwrap().is_some(),
        "the engine is in the node slot"
    );
    {
        let slot = node.columnar_scheduler.lock().unwrap();
        let handle = slot
            .as_ref()
            .expect("open_columnar must start the T082 scheduler in the product");
        assert!(!handle.is_finished(), "the scheduler is running after open");
    }

    let server = spawn_node_http(&node).await;
    let addr = server.addr;
    // A DDL statement answers `Ok` with an empty body; `query` asserts 200.
    query(
        addr,
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    for id in 0..5u64 {
        // One statement per row: each INSERT flushes one level-0 part.
        query(addr, &format!("INSERT INTO t VALUES ({id}, 'p{id}')")).await;
    }
    assert_eq!(count(&query(addr, "SELECT count() FROM t").await), 5);

    // Poll the product's own `system.parts` through the same adapter; the merge
    // only runs if the node lifecycle started the scheduler.
    let deadline = std::time::Instant::now() + MERGE_TIMEOUT;
    let mut merged_parts = 0;
    let mut total_parts = 0;
    while std::time::Instant::now() < deadline {
        merged_parts = count(
            &query(
                addr,
                "SELECT count() FROM system.parts WHERE table = 't' AND level >= 1",
            )
            .await,
        );
        total_parts = count(
            &query(addr, "SELECT count() FROM system.parts WHERE table = 't'").await,
        );
        if merged_parts >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        merged_parts, 1,
        "no merges happened: the scheduler did not run the documented policy \
         (parts={total_parts})"
    );
    assert!(
        total_parts < 5,
        "a merge must consume level-0 parts, still {total_parts} active parts"
    );

    // The merge is the documented one: MergeParts events name the input parts,
    // and every acknowledged row is still there exactly once.
    let merges = count(
        &query(
            addr,
            "SELECT count() FROM system.part_log WHERE table = 't' AND event_type = 2",
        )
        .await,
    );
    assert!(merges >= 1, "system.part_log records no MergeParts event");
    let merged_from = query(
        addr,
        "SELECT merged_from FROM system.part_log WHERE table = 't' AND event_type = 2",
    )
    .await;
    assert!(
        merged_from.split(',').filter(|part| !part.trim().is_empty()).count() >= 2,
        "the MergeParts event must name its inputs, got {merged_from:?}"
    );
    let ids = query(addr, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(
        ids.trim().lines().collect::<Vec<_>>(),
        vec!["0", "1", "2", "3", "4"],
        "a merge preserves every acknowledged row"
    );

    server.cancel.cancel();
    let _ = server.task.await;

    // Shutdown drains the scheduler and takes the handle with it.
    spacestorage_node::lifecycle::shutdown_columnar(&node).await;
    assert!(
        node.columnar_scheduler.lock().unwrap().is_none(),
        "shutdown_columnar must consume the scheduler handle"
    );
}
