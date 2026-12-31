//! `025` T069: the W1 crash-durability matrix over the seams S0–S14.
//!
//! Every case spawns a child process that drives the real engine through the
//! real HTTP handler, acknowledges rows, then crashes with a real `SIGKILL`
//! while the named seam (`crates/columnar/src/failpoint.rs`) is armed. The
//! parent reopens the same root — which runs recovery — and asserts the two
//! invariants of `contracts/manifest-and-recovery.md` §6:
//!
//! - no acknowledged row is lost;
//! - no row is visible twice.
//!
//! A row that was not acknowledged when the child died may appear zero or one
//! time (a lost ack is at-least-once), but never twice.
//!
//! Run: `cargo test -p spacestorage-conformance --features ch-core,ch-failpoints \
//!       --test ch_core_durability`

#![cfg(all(feature = "ch-core", feature = "ch-failpoints", unix))]

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::ClickHouseHttpHandler;
use spacestorage_query::capability::SharedColumnarOps;
use spacestorage_types::ContainerCatalog;

/// The rows the child acknowledges before it arms the seam.
const ACKED_ROWS: u64 = 4;
/// The row the child inserts (or merges) while the seam is armed. It is never
/// acknowledged, so it may be absent or present exactly once.
const IN_FLIGHT_ROW: u64 = ACKED_ROWS + 1;

const CHILD_ENV: &str = "SPACESTORAGE_CH_CRASH_CHILD";
const SEAM_ENV: &str = "SPACESTORAGE_CH_CRASH_SEAM";
const ROOT_ENV: &str = "SPACESTORAGE_CH_CRASH_ROOT";

// -- transport --------------------------------------------------------------

struct Server {
    addr: std::net::SocketAddr,
    task: JoinHandle<()>,
    cancel: CancellationToken,
}

async fn spawn_http(engine: SharedColumnarOps) -> Server {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ClickHouseHttpHandler::with_demo(catalog).with_columnar(engine);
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
                    let handler = handler.clone();
                    let cancel = child.clone();
                    tokio::spawn(async move { handler.serve(stream, cancel).await; });
                }
            }
        }
    });
    Server { addr, task, cancel }
}

async fn drain(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tokio::time::timeout(Duration::from_millis(250), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    out
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn request(addr: std::net::SocketAddr, sql: &str) -> Reply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let http = format!(
        "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sql}",
        sql.len()
    );
    stream.write_all(http.as_bytes()).await.unwrap();
    let raw = drain(&mut stream).await;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response has headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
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
    Reply {
        status,
        headers,
        body,
    }
}

async fn create_table(addr: std::net::SocketAddr, table: &str) -> Reply {
    request(
        addr,
        &format!("CREATE TABLE {table} (id UInt64) ENGINE = MergeTree() ORDER BY id"),
    )
    .await
}

async fn insert(addr: std::net::SocketAddr, table: &str, id: u64) -> Reply {
    request(addr, &format!("INSERT INTO {table} VALUES ({id})")).await
}

/// `T258`: the mutation table carries a second column the `UPDATE` rewrites.
async fn create_mutation_table(addr: std::net::SocketAddr, table: &str) -> Reply {
    request(
        addr,
        &format!("CREATE TABLE {table} (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id"),
    )
    .await
}

async fn insert_mutation_row(addr: std::net::SocketAddr, table: &str, id: u64) -> Reply {
    request(addr, &format!("INSERT INTO {table} VALUES ({id}, 0)")).await
}

async fn all_ids(addr: std::net::SocketAddr, table: &str) -> Reply {
    request(addr, &format!("SELECT id FROM {table} ORDER BY id")).await
}

fn parse_ids(body: &[u8]) -> Vec<u64> {
    String::from_utf8_lossy(body)
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.trim().parse::<u64>().expect("TSV id"))
        .collect()
}

// -- child ------------------------------------------------------------------

/// The child half. Inert unless the parent opted in, so a plain `cargo test`
/// never kills anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn durability_child_process() {
    if std::env::var(CHILD_ENV).as_deref() != Ok("1") {
        return;
    }
    let seam = std::env::var(SEAM_ENV).expect(SEAM_ENV);
    let root = PathBuf::from(std::env::var(ROOT_ENV).expect(ROOT_ENV));

    let engine = ColumnarEngine::open(root, ColumnarEngineConfig::default())
        .await
        .expect("child opens the engine");
    let server = spawn_http(engine.clone()).await;
    let addr = server.addr;

    let create = create_table(addr, "t").await;
    assert_eq!(create.status, 200, "child CREATE: {:?}", String::from_utf8_lossy(&create.body));

    for id in 1..=ACKED_ROWS {
        let reply = insert(addr, "t", id).await;
        assert_eq!(
            reply.status,
            200,
            "child INSERT {id}: {:?}",
            String::from_utf8_lossy(&reply.body)
        );
        println!("ACKED {id}");
    }

    // `T258`: the mutation seams need rows a non-idempotent `UPDATE` can rewrite.
    let mutation_seam = matches!(
        seam.as_str(),
        "s15_mutation_before_commit"
            | "s16_mutation_after_commit_before_publish"
            | "s17_mutation_after_publish_before_input_delete"
    );
    if mutation_seam {
        let create = create_mutation_table(addr, "m").await;
        assert_eq!(
            create.status,
            200,
            "child CREATE m: {:?}",
            String::from_utf8_lossy(&create.body)
        );
        for id in 1..=ACKED_ROWS {
            let reply = insert_mutation_row(addr, "m", id).await;
            assert_eq!(
                reply.status,
                200,
                "child INSERT m {id}: {:?}",
                String::from_utf8_lossy(&reply.body)
            );
        }
    }

    // Arm exactly the named seam from this point on.
    // SAFETY: the child owns its copy of the variable and sets it once.
    unsafe { std::env::set_var("SPACESTORAGE_TEST_FAILPOINT", &seam) };

    let fired = match seam.as_str() {
        // S0–S4 live on the insert path.
        "s0_parse" | "s1_append" | "s2_partial_flush" | "s3_after_flush_before_durable"
        | "s4_after_ack_before_memtable" => {
            let reply = insert(addr, "t", IN_FLIGHT_ROW).await;
            reply.status != 200
        }
        // S5–S8 live on the flush that follows an insert.
        "s5_part_write" | "s6_part_fsync_before_manifest" | "s7_manifest_rename"
        | "s8_manifest_swap_before_memtable_drop" => {
            let reply = insert(addr, "t", IN_FLIGHT_ROW).await;
            reply.status != 200
        }
        // S9–S12 live on the merge path.
        "s9_merge_output_write" | "s10_merge_fsync_before_commit"
        | "s11_after_commit_before_publish" | "s12_after_publish_before_input_delete" => {
            engine.merge_once("demo", "t").await.is_err()
        }
        // S13/S14 live on the DDL path.
        "s13_create_before_catalog" => create_table(addr, "u").await.status != 200,
        "s14_drop_before_catalog" => request(addr, "DROP TABLE t").await.status != 200,
        // `T258`: S15–S17 live on the mutation path.
        "s15_mutation_before_commit"
        | "s16_mutation_after_commit_before_publish"
        | "s17_mutation_after_publish_before_input_delete" => {
            request(addr, "ALTER TABLE m UPDATE v = v + 1").await.status != 200
        }
        other => panic!("unknown seam [{other}]"),
    };

    if !fired {
        println!("SEAM-NOT-FIRED {seam}");
        server.cancel.cancel();
        std::process::exit(3);
    }
    println!("SEAM-FIRED {seam}");

    // Die like a crash: no unwinding, no destructors, no further fsync.
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-9", pid.as_str()])
        .status();
    panic!("SIGKILL did not terminate the child");
}

// -- parent -----------------------------------------------------------------

fn spawn_child(seam: &str) -> std::process::Output {
    let exe = std::env::current_exe().expect("current test executable");
    std::process::Command::new(exe)
        .args(["--exact", "durability_child_process", "--nocapture"])
        .env(CHILD_ENV, "1")
        .env(SEAM_ENV, seam)
        .env(ROOT_ENV, std::env::var(ROOT_ENV).expect("parent root"))
        .output()
        .expect("spawn the durability child")
}

/// The root path travels through the environment, so only one case may set it
/// at a time even when libtest runs the seam tests concurrently.
static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run one seam case. Returns the reopened engine and its HTTP server.
async fn run_case(seam: &str) -> (Arc<ColumnarEngine>, Server, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let output = {
        let _guard = SPAWN_LOCK.lock().unwrap();
        // SAFETY: the lock serializes the only reader (`spawn_child`).
        unsafe { std::env::set_var(ROOT_ENV, root.path()) };
        let output = spawn_child(seam);
        unsafe { std::env::remove_var(ROOT_ENV) };
        output
    };

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&output.status),
        Some(9),
        "child [{seam}] did not die by SIGKILL: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    for id in 1..=ACKED_ROWS {
        assert!(
            stdout.contains(&format!("ACKED {id}")),
            "child [{seam}] never acknowledged row {id}; stdout:\n{stdout}"
        );
    }

    // Reopening the same root is the recovery path; the first statement is only
    // served after `open` returned, so a table that answers proves recovery
    // completed before ready.
    let engine = ColumnarEngine::open(root.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap_or_else(|error| panic!("child [{seam}] root did not recover: {error}"));
    let server = spawn_http(engine.clone()).await;
    (engine, server, root)
}

/// Every acknowledged row survives a crash at any seam, exactly once.
async fn assert_rows_exactly_once(seam: &str) {
    let (_engine, server, _root) = run_case(seam).await;
    let reply = all_ids(server.addr, "t").await;
    assert_eq!(
        reply.status,
        200,
        "child [{seam}] table is not served after recovery: {:?}",
        String::from_utf8_lossy(&reply.body)
    );
    let ids = parse_ids(&reply.body);
    for id in 1..=ACKED_ROWS {
        assert_eq!(
            ids.iter().filter(|candidate| **candidate == id).count(),
            1,
            "child [{seam}] acknowledged row {id} is not visible exactly once: {ids:?}"
        );
    }
    assert!(
        ids.iter().filter(|candidate| **candidate == IN_FLIGHT_ROW).count() <= 1,
        "child [{seam}] the in-flight row is visible twice: {ids:?}"
    );
    assert!(
        ids.iter().all(|id| *id <= IN_FLIGHT_ROW),
        "child [{seam}] recovery invented a row: {ids:?}"
    );
    server.cancel.cancel();
    let _ = server.task.await;
}

/// S0: the statement is refused before anything durable exists.
#[tokio::test]
async fn seam_s0_parse() {
    assert_rows_exactly_once("s0_parse").await;
}

/// S1: the block is refused before the WAL append.
#[tokio::test]
async fn seam_s1_append() {
    assert_rows_exactly_once("s1_append").await;
}

/// S2: a flush race leaves the row either durable-and-replayed or absent.
#[tokio::test]
async fn seam_s2_partial_flush() {
    assert_rows_exactly_once("s2_partial_flush").await;
}

/// S3: appended but not durable — no ack, and recovery is still exact.
#[tokio::test]
async fn seam_s3_after_flush_before_durable() {
    assert_rows_exactly_once("s3_after_flush_before_durable").await;
}

/// S4: durable but the process died before the memtable insert.
#[tokio::test]
async fn seam_s4_after_ack_before_memtable() {
    assert_rows_exactly_once("s4_after_ack_before_memtable").await;
}

/// S5: a partial `.part.tmp` is reaped; the WAL row is replayed once.
#[tokio::test]
async fn seam_s5_part_write() {
    assert_rows_exactly_once("s5_part_write").await;
}

/// S6: a durable part not yet in the manifest is an orphan and is reaped.
#[tokio::test]
async fn seam_s6_part_fsync_before_manifest() {
    assert_rows_exactly_once("s6_part_fsync_before_manifest").await;
}

/// S7: a crash between `manifest.tmp` and `rename` keeps the old generation.
#[tokio::test]
async fn seam_s7_manifest_rename() {
    assert_rows_exactly_once("s7_manifest_rename").await;
}

/// S8: the manifest is live but the memtable was not dropped; replay must not
/// duplicate the published rows.
#[tokio::test]
async fn seam_s8_manifest_swap_before_memtable_drop() {
    assert_rows_exactly_once("s8_manifest_swap_before_memtable_drop").await;
}

/// S9: a crash before the merge output is written leaves the inputs intact.
#[tokio::test]
async fn seam_s9_merge_output_write() {
    assert_rows_exactly_once("s9_merge_output_write").await;
}

/// S10: a durable merge output without a commit is reaped, inputs win.
#[tokio::test]
async fn seam_s10_merge_fsync_before_commit() {
    assert_rows_exactly_once("s10_merge_fsync_before_commit").await;
}

/// S11: a durable commit is published exactly once on recovery.
#[tokio::test]
async fn seam_s11_after_commit_before_publish() {
    assert_rows_exactly_once("s11_after_commit_before_publish").await;
}

/// S12: published and not yet cleaned up — inputs become orphans, rows once.
#[tokio::test]
async fn seam_s12_after_publish_before_input_delete() {
    assert_rows_exactly_once("s12_after_publish_before_input_delete").await;
}

/// S13: a durable `CreateTable` without a catalog entry is recreated on boot.
#[tokio::test]
async fn seam_s13_create_before_catalog() {
    let (_engine, server, _root) = run_case("s13_create_before_catalog").await;
    let created = all_ids(server.addr, "u").await;
    assert_eq!(
        created.status,
        200,
        "the replayed CREATE must be served: {:?}",
        String::from_utf8_lossy(&created.body)
    );
    assert!(parse_ids(&created.body).is_empty());
    // The original table still serves its acknowledged rows.
    let t = all_ids(server.addr, "t").await;
    assert_eq!(t.status, 200);
    let ids = parse_ids(&t.body);
    for id in 1..=ACKED_ROWS {
        assert_eq!(ids.iter().filter(|candidate| **candidate == id).count(), 1);
    }
    server.cancel.cancel();
    let _ = server.task.await;
}

/// S14: a durable drop tombstone without a catalog removal wins on boot.
#[tokio::test]
async fn seam_s14_drop_before_catalog() {
    let (_engine, server, _root) = run_case("s14_drop_before_catalog").await;
    let reply = all_ids(server.addr, "t").await;
    assert_eq!(reply.status, 500, "the dropped table must not serve");
    assert_eq!(reply.header("x-clickhouse-exception-code"), Some("60"));
    server.cancel.cancel();
    let _ = server.task.await;
}

/// `T258`: parse the `SELECT id, v` TSV body into `(id, v)` pairs.
fn parse_pairs(body: &[u8]) -> Vec<(u64, i64)> {
    String::from_utf8_lossy(body)
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.split('\t');
            let id = fields.next().expect("id").trim().parse().expect("TSV id");
            let v = fields.next().expect("v").trim().parse().expect("TSV v");
            (id, v)
        })
        .collect()
}

/// `T258`: a non-idempotent `UPDATE v = v + 1` is applied exactly once across a
/// crash at any mutation seam, and `system.mutations` reports the command done
/// with no target left.
async fn assert_mutation_exactly_once(seam: &str) {
    let (_engine, server, _root) = run_case(seam).await;
    let reply = request(server.addr, "SELECT id, v FROM m ORDER BY id").await;
    assert_eq!(
        reply.status,
        200,
        "child [{seam}] mutation table is not served after recovery: {:?}",
        String::from_utf8_lossy(&reply.body)
    );
    let rows = parse_pairs(&reply.body);
    assert_eq!(rows.len(), ACKED_ROWS as usize, "child [{seam}]: {rows:?}");
    for (id, v) in &rows {
        assert!(
            (1..=ACKED_ROWS).contains(id),
            "child [{seam}] invented row {id}"
        );
        assert_eq!(
            *v, 1,
            "child [{seam}] row {id} was mutated more than once: {rows:?}"
        );
    }

    let mutations = request(
        server.addr,
        "SELECT is_done, parts_to_do FROM system.mutations WHERE table = 'm'",
    )
    .await;
    assert_eq!(mutations.status, 200, "child [{seam}]: {:?}", mutations.body);
    let body_text = String::from_utf8_lossy(&mutations.body).to_string();
    let lines: Vec<&str> = body_text
        .lines()
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "child [{seam}] mutation rows: {lines:?}");
    assert_eq!(
        lines[0], "1\t0",
        "child [{seam}] mutation must be done with no target left"
    );

    server.cancel.cancel();
    let _ = server.task.await;
}

/// `T258`: crash before the part-completion record.
#[tokio::test]
async fn seam_s15_mutation_before_commit() {
    assert_mutation_exactly_once("s15_mutation_before_commit").await;
}

/// `T258`: crash after the record, before the manifest publish.
#[tokio::test]
async fn seam_s16_mutation_after_commit_before_publish() {
    assert_mutation_exactly_once("s16_mutation_after_commit_before_publish").await;
}

/// `T258`: crash after the publish, before the input delete.
#[tokio::test]
async fn seam_s17_mutation_after_publish_before_input_delete() {
    assert_mutation_exactly_once("s17_mutation_after_publish_before_input_delete").await;
}

/// T069 also pins the seam vocabulary itself, so a renamed seam cannot silently
/// disappear from the matrix.
#[test]
fn every_seam_has_a_case() {
    use spacestorage_columnar::failpoint::site;
    let seams = [
        site::S0_PARSE,
        site::S1_APPEND,
        site::S2_PARTIAL_FLUSH,
        site::S3_AFTER_FLUSH_BEFORE_DURABLE,
        site::S4_AFTER_ACK_BEFORE_MEMTABLE,
        site::S5_PART_WRITE,
        site::S6_PART_FSYNC_BEFORE_MANIFEST,
        site::S7_MANIFEST_RENAME,
        site::S8_MANIFEST_SWAP_BEFORE_MEMTABLE_DROP,
        site::S9_MERGE_OUTPUT_WRITE,
        site::S10_MERGE_FSYNC_BEFORE_COMMIT,
        site::S11_AFTER_COMMIT_BEFORE_PUBLISH,
        site::S12_AFTER_PUBLISH_BEFORE_INPUT_DELETE,
        site::S13_CREATE_BEFORE_CATALOG,
        site::S14_DROP_BEFORE_CATALOG,
        site::S15_MUTATION_BEFORE_COMMIT,
        site::S16_MUTATION_AFTER_COMMIT_BEFORE_PUBLISH,
        site::S17_MUTATION_AFTER_PUBLISH_BEFORE_INPUT_DELETE,
    ];
    assert_eq!(seams.len(), 18);
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ch_core_durability.rs"),
    )
    .unwrap();
    for seam in seams {
        assert!(
            source.contains(&format!("\"{seam}\"")),
            "seam {seam} has no case in ch_core_durability"
        );
    }
}
