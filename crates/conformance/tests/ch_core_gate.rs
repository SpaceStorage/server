//! `025` T137/T138: the W1 ledger gate and the shell gate.
//!
//! T137 grades the matrix: a W1 row that claims a test must name a test binary
//! that exists, the re-waved rows must stay `INVESTIGATED`, and the system
//! tables whose wave moved must behave as recorded (`48` for the two unbuilt
//! names, a real row for `system.merges` while a merge runs).
//!
//! T138 is the gate script itself. This test only drives it from the shell. The
//! script exports `SPACESTORAGE_GATE_CHILD=1` for every child `cargo test`; under
//! that marker the gate test returns early, so a child run can never shell back
//! out and the gate never invokes `cargo test` recursively.

#![cfg(feature = "ch-core")]

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::system::MergeView;
use spacestorage_handler_clickhouse::{
    ChStatement, ClickHouseHttpHandler, StatementRoute, classify_timeseries, route_statement,
};
use spacestorage_query::capability::SharedColumnarOps;
use spacestorage_types::{ContainerCatalog, L3Model, TypeCatalog};
use uuid::Uuid;

/// Statuses at or above `INVESTIGATED` that claim a test binary.
const TESTED_STATUSES: &[&str] = &[
    "UNIT TESTED",
    "INTEGRATION TESTED",
    "FAULT TESTED",
    "COMPATIBILITY VERIFIED",
    "COMPLETE",
];

/// The expanded C5 set. Every one of these moved wave in T136 and must not be
/// graded back up without the evidence its new wave names.
const REWAVED: &[&str] = &[
    "CH-SYSTEM-001",
    "CH-SYSTEM-005",
    "CH-ENGINES-011",
    "CH-ENGINES-012",
    "CH-TYPES-010",
    "CH-TYPES-016",
    "CH-PROTO-007",
    "CH-PROTO-008",
    "CH-SQL-026",
    "CH-SQL-036",
    "CH-SQL-038",
    "CH-SQL-046",
    "CH-STORAGE-009",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Top-level `.rs` files are test binaries; `support/` is a module.
fn test_binaries() -> BTreeSet<String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("tests directory") {
        let path = entry.expect("tests entry").path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                out.insert(stem.to_string());
            }
        }
    }
    out
}

fn names_existing_binary(row: &serde_json::Value, binaries: &BTreeSet<String>) -> bool {
    let mut text = String::new();
    for key in ["feature", "reference", "product_mapping", "notes"] {
        if let Some(value) = row.get(key).and_then(serde_json::Value::as_str) {
            text.push_str(value);
            text.push(' ');
        }
    }
    let text = text.to_ascii_lowercase();
    binaries
        .iter()
        .any(|binary| text.contains(&binary.to_ascii_lowercase()))
}

fn matrix() -> serde_json::Value {
    let (json_path, _) = spacestorage_conformance::ch_matrix::matrix_paths();
    let json = std::fs::read_to_string(&json_path).expect("matrix JSON");
    serde_json::from_str(&json).expect("matrix JSON parses")
}

// -- T137: ledger ----------------------------------------------------------

#[test]
fn w1_rows_are_at_the_earned_status_and_rewaved_rows_stay_investigated() {
    let value = matrix();
    let rows = value
        .get("rows")
        .and_then(serde_json::Value::as_array)
        .expect("matrix rows");
    let binaries = test_binaries();

    let mut w1 = 0usize;
    for row in rows {
        let id = row
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<missing id>");
        let wave = row
            .get("wave")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let status = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if wave != "W1" {
            continue;
        }
        w1 += 1;
        assert!(
            TESTED_STATUSES.contains(&status),
            "{id}: W1 row is {status:?}, below the earned W1 status"
        );
        assert!(
            names_existing_binary(row, &binaries),
            "{id}: W1 row claims {status} but names no existing test binary"
        );
    }
    assert!(w1 >= 38, "matrix has only {w1} W1 rows");

    // A row re-waved out of W1 may only be graded above `INVESTIGATED` by the
    // wave that now owns it, and only when its row names an existing test
    // binary. W2 advanced `CH-SQL-038` (`DESCRIBE`/`SHOW`/`EXISTS`) through
    // `ch_analytics_describe`; the W1 gate itself still proves nothing about
    // the rows that remain at `INVESTIGATED`.
    for id in REWAVED {
        let row = rows
            .iter()
            .find(|row| row.get("id").and_then(serde_json::Value::as_str) == Some(id))
            .unwrap_or_else(|| panic!("{id}: missing from the matrix"));
        let status = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if status == "INVESTIGATED" {
            continue;
        }
        assert!(
            TESTED_STATUSES.contains(&status),
            "{id}: re-waved row is {status:?}, below the earned status"
        );
        assert!(
            names_existing_binary(row, &binaries),
            "{id}: re-waved row claims {status} but names no existing test binary"
        );
    }

    // The two names that moved out of W1 stay W2, and `system.merges` is the row
    // promoted into W1 and must carry its live test. A W2 row may only be graded
    // above `INVESTIGATED` by the wave that now owns it (W5 `T198` advanced
    // `system.databases`/`system.parts_columns`), and then only when the row
    // names an existing test binary.
    for (id, wave, status) in [
        ("CH-SYSTEM-001", "W2", "INVESTIGATED"),
        ("CH-SYSTEM-005", "W2", "INVESTIGATED"),
        ("CH-SYSTEM-006", "W1", "INTEGRATION TESTED"),
    ] {
        let row = rows
            .iter()
            .find(|row| row.get("id").and_then(serde_json::Value::as_str) == Some(id))
            .unwrap_or_else(|| panic!("{id}: missing from the matrix"));
        assert_eq!(row.get("wave").and_then(serde_json::Value::as_str), Some(wave));
        let actual = row
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if wave == "W2" && actual != status {
            assert!(
                TESTED_STATUSES.contains(&actual),
                "{id}: advanced W2 row is {actual:?}, below the earned status"
            );
            assert!(
                names_existing_binary(row, &binaries),
                "{id}: advanced W2 row names no existing test binary"
            );
            continue;
        }
        assert_eq!(Some(actual), Some(status), "{id}: unexpected status");
    }
}

/// The live half of T137 re-checked after `025` W5 `T198`: `system.databases`
/// and `system.parts_columns` are real tables through the HTTP front end now, a
/// system table with no backing state (`system.zookeeper`) still refuses `48` by
/// name there, and `system.merges` returns the running job's result part name.
#[tokio::test]
async fn rewritten_system_rows_have_their_claimed_live_behaviour() {
    let (engine, server) = spawn_http().await;

    for sql in [
        "SELECT * FROM system.databases",
        "SELECT * FROM system.parts_columns",
    ] {
        let response = http_query(server.addr, sql).await;
        assert_eq!(response.status, 200, "{sql}: {}", response.body);
        assert_eq!(
            response.body.trim(),
            "",
            "{sql}: an empty catalog has no fabricated row"
        );
    }

    let zookeeper = http_query(server.addr, "SELECT * FROM system.zookeeper").await;
    assert_eq!(zookeeper.status, 500, "{}", zookeeper.body);
    assert_eq!(zookeeper.exception_code(), Some("48"));
    assert!(
        zookeeper.body.contains("system.zookeeper"),
        "{}",
        zookeeper.body
    );

    // A real merge row exists only while the registry holds the job, and the
    // node-wide merge registry is filtered to tables this namespace owns
    // (`FR-CH-231/234`, `T210`), so the fixture creates the real table first.
    let created = http_query(
        server.addr,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.body);
    let job = Uuid::now_v7();
    engine.merge_started(
        job,
        MergeView {
            job_id: job,
            database: "demo".into(),
            table: "t".into(),
            elapsed: 0.0,
            progress: 0.5,
            num_parts: 2,
            source_part_names: vec!["a".into(), "b".into()],
            result_part_name: "c".into(),
            memory_usage: 0,
        },
    );
    let running = http_query(server.addr, "SELECT result_part_name FROM system.merges").await;
    assert_eq!(running.status, 200, "{}", running.body);
    assert_eq!(running.body.trim(), "c");

    engine.merge_finished(job);
    let stopped = http_query(server.addr, "SELECT result_part_name FROM system.merges").await;
    assert_eq!(stopped.status, 200, "{}", stopped.body);
    assert_eq!(stopped.body.trim(), "", "no fabricated merge row");

    server.cancel.cancel();
    let _ = server.task.await;
}

// -- T138: the shell gate --------------------------------------------------

/// T138: the gate runs on and off, records §4 verbatim, and keeps the existing
/// feature line green. Under `SPACESTORAGE_GATE_CHILD` this is a no-op, so the
/// script's child `cargo test` never recurses.
#[test]
fn w1_gate_runs_on_and_off() {
    if std::env::var_os("SPACESTORAGE_GATE_CHILD").is_some() {
        return;
    }

    let script = repo_root().join("scripts/check-w1-gate.sh");
    assert!(script.is_file(), "{} is missing", script.display());
    let text = std::fs::read_to_string(&script).expect("read gate script");

    // §4 commands are recorded verbatim (whitespace-normalized).
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for command in [
        "cargo test -p spacestorage-chsql",
        "cargo test -p spacestorage-columnar --lib",
        "cargo test -p spacestorage-query",
        "cargo test -p spacestorage-conformance --features ch-core -- wave0_",
        "cargo test -p spacestorage-conformance --features ch-core -- wave0_matrix",
        "scripts/check-ch-isolation.sh",
        "cargo test -p spacestorage-conformance --features ch-core",
        "cargo test -p spacestorage-conformance --test compat_wire_handlers_complete",
        "cargo test -p spacestorage-conformance --test ch_default_auth_gate",
        "cargo test -p spacestorage-conformance",
        "cargo test -p spacestorage-conformance --features complete-product",
        "cargo test --workspace",
    ] {
        assert!(
            normalized.contains(command),
            "gate script does not record `{command}`"
        );
    }

    let output = Command::new("bash")
        .arg(&script)
        .env("SPACESTORAGE_GATE_SCOPE", "w1")
        .output()
        .expect("run check-w1-gate.sh");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "W1 gate failed\nstdout tail:\n{}\nstderr tail:\n{}",
        tail(&stdout),
        tail(&stderr)
    );

    // The default scope exercises one live binary per existing spec line.
    for marker in [
        "GATE-COVERED: w1-binaries",
        "GATE-COVERED: 015-compat",
        "GATE-COVERED: 017-redis",
        "GATE-COVERED: 018-admin-ui",
        "GATE-COVERED: 019-s3",
        "GATE-COVERED: 020-vector",
        "GATE-COVERED: 021-timeseries",
        "GATE-COVERED: 022-webdav",
        "GATE-COVERED: 023-opensearch",
        "GATE-COVERED: 024-cassandra",
        "GATE-COVERED: 025-default-auth",
        "GATE-COVERED: first-binary",
        "GATE-COVERED: handlers-absent",
    ] {
        assert!(
            stdout.contains(marker),
            "gate did not report `{marker}`\nstdout tail:\n{}",
            tail(&stdout)
        );
    }

    // The first-binary catalog is still unchanged: `columnar_table` is absent.
    let fb = TypeCatalog::first_binary();
    assert!(
        fb.get("columnar_table").is_none(),
        "first-binary catalog must not expose columnar_table"
    );
    assert!(
        !L3Model::first_binary_creatable().contains(&L3Model::ColumnarTable),
        "columnar_table must not be first-binary creatable"
    );

    // `handlers_absent` behaviour is unchanged: both `002` ClickHouse handler
    // names remain bindable even with no `ch-*` feature.
    for handler in ["clickhouse", "clickhouse-http"] {
        assert!(
            spacestorage_node::HANDLER_NAMES.contains(&handler),
            "{handler} must stay a known handler"
        );
    }

    // C4 / `021` precedence, checked in-process: the time-series classifier is
    // consulted before `chsql`, and only a statement it declines is routed to
    // the columnar front end.
    let ts_create = "CREATE TABLE metrics (series String, ts DateTime, value Float64) \
                     ENGINE = MergeTree() ORDER BY (series, ts)";
    assert!(matches!(
        classify_timeseries(ts_create),
        Ok(Some(ChStatement::CreateTable { .. }))
    ));
    assert_eq!(
        route_statement(ts_create, true),
        StatementRoute::Timeseries,
        "a 021 statement must keep its precedence"
    );
    assert!(matches!(
        classify_timeseries("SELECT * FROM metrics WHERE id > 1"),
        Ok(None)
    ));
    assert_eq!(
        route_statement("SELECT * FROM metrics WHERE id > 1", true),
        StatementRoute::Columnar
    );
    // `chsql` is never reached by `starts_with`/`contains`: with no engine
    // wired the same statement keeps the legacy path.
    assert_eq!(
        route_statement("SELECT * FROM metrics WHERE id > 1", false),
        StatementRoute::Legacy
    );
    // A statement `chsql` cannot parse (`62`) stays legacy (`CREATE DATABASE`).
    assert_eq!(
        route_statement("CREATE DATABASE demo", true),
        StatementRoute::Legacy
    );
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().rev().take(40).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

// -- live HTTP harness -----------------------------------------------------

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpReply {
    fn exception_code(&self) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("x-clickhouse-exception-code"))
            .map(|(_, value)| value.as_str())
    }
}

async fn http_query(addr: SocketAddr, sql: &str) -> HttpReply {
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let request = format!(
        "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sql}",
        sql.len()
    );
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tokio::time::timeout(Duration::from_millis(250), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => raw.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response has headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = String::from_utf8_lossy(&raw[split + 4..]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    HttpReply {
        status,
        headers,
        body,
    }
}

struct LiveServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
    cancel: CancellationToken,
}

async fn spawn_http() -> (Arc<ColumnarEngine>, LiveServer) {
    let dir = tempfile::tempdir().expect("tempdir");
    // The engine outlives the tempdir guard only inside this test; keep the
    // directory alive by leaking the handle for the duration of the test.
    let root = dir.keep();
    let engine = ColumnarEngine::open(root, ColumnarEngineConfig::default())
        .await
        .expect("engine");
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ClickHouseHttpHandler::with_demo(catalog)
        .with_columnar(Arc::clone(&engine) as SharedColumnarOps);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handler = handler.clone();
                    let cancel = child.clone();
                    tokio::spawn(async move { handler.serve(stream, cancel).await; });
                }
            }
        }
    });
    (engine, LiveServer { addr, task, cancel })
}
