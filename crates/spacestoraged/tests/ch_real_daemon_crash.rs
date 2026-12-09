//! `025` `T235`: the W1 crash matrix against the real `spacestoraged` child.
//!
//! `crates/conformance/tests/ch_core_durability.rs` (`T069`) spawns the *test
//! binary* (`current_exe() --exact durability_child_process`), which opens
//! `ColumnarEngine` in-process and starts its own `spawn_http`. That proves the
//! S0–S17 properties of the library, but it never loads a config, binds the
//! shipped ports, runs recovery before ready, or reaches the engine through the
//! `T132`–`T134` handler wiring.
//!
//! This binary closes that gap. Every case:
//!
//! 1. launches the built `spacestoraged` executable (`CARGO_BIN_EXE_spacestoraged`)
//!    with `--config <temp>/case.conf`, the daemon's own config parser and
//!    `complete_product()` validation, a real membership bootstrap + control
//!    plane, real port binds and the real admin-http/ClickHouse handlers;
//! 2. acknowledges `ACKED_ROWS` rows over the ClickHouse HTTP port (the daemon's
//!    `014` bootstrap principal `demo`/`demo`, confined to `demo`);
//! 3. arms one crash seam by creating the file named in
//!    `SPACESTORAGE_TEST_FAILPOINT_ARM`; `SPACESTORAGE_TEST_FAILPOINT_CRASH`
//!    makes the first hit `SIGKILL` the daemon **inside the seam**, so the
//!    crash lands exactly where the library matrix puts its own `kill -9`;
//! 4. restarts the daemon on the same data root, waits for the daemon's own
//!    readiness surface (`GET /v1/health/ready` → `{"state":"ready"}`), proves
//!    the boot order from the daemon's log (`columnar recovery complete` →
//!    `entrypoint bound` → `node ready`), and only then reads.
//!
//! The last invariants are the ones `spec.md:620` (NFR-CH-001) states: no
//! acknowledged row is lost, no row is visible twice. A row that was never
//! acknowledged when the seam fired may appear zero or one time (at-least-once),
//! never twice.
//!
//! Merge seams `S9`–`S12` are in this binary too. The shipped daemon starts
//! `T082`'s scheduler (`T266`: `lifecycle::open_columnar` starts it and
//! `Node::run` drains it), so the merge sites are reachable from a product
//! insert. A merge case boots with a `clickhouse.merge_interval` wide enough
//! that no tick can run while the parent is inserting, acknowledges exactly
//! `MERGE_ROWS` single-row inserts (one level-0 part each, the policy's
//! `max_parts_per_level`), creates the arm file, and lets the **next scheduler
//! tick** build the merge job. The seam kills the daemon inside that merge —
//! not inside an HTTP statement — and the restart asserts the rows and the part
//! set. The scheduler owns the merge; no wire statement calls `merge_once`.
//!
//! Run: `cargo test -p spacestoraged --features clickhouse,ch-failpoints \
//!       --test ch_real_daemon_crash`

#![cfg(all(feature = "clickhouse", feature = "ch-failpoints", unix))]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// Rows the daemon acknowledges before the seam is armed.
const ACKED_ROWS: u64 = 4;
/// The row the in-flight statement writes while the seam is armed. It is never
/// acknowledged, so it may be absent or present exactly once.
const IN_FLIGHT_ROW: u64 = ACKED_ROWS + 1;
/// A debug `spacestoraged` boot (control-plane election + recovery) is seconds;
/// this only guards a hang.
const BOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the seam-armed statement may take to crash the daemon.
const CRASH_TIMEOUT: Duration = Duration::from_secs(60);
/// The daemon's `clickhouse.merge_interval` for the merge cases (`T235`): wide
/// enough that no scheduler tick can merge the parts while the parent is still
/// acknowledging them, and short enough that the armed tick lands well inside
/// `CRASH_TIMEOUT`.
const MERGE_INTERVAL: Duration = Duration::from_secs(15);
/// The documented policy (`MergePolicy::default`) merges at
/// `max_parts_per_level` = 4 inputs, so four single-row inserts are exactly one
/// merge job on the next tick. Four inputs also fit `max_inputs` = 8, so the
/// output is the whole table, never a partial generation.
const MERGE_ROWS: u64 = 4;
/// Crash tests are slow and CPU-hungry; one case at a time keeps the matrix
/// deterministic and the ports uncontended.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const ENV_SEAM: &str = "SPACESTORAGE_TEST_FAILPOINT";
const ENV_ARM: &str = "SPACESTORAGE_TEST_FAILPOINT_ARM";
const ENV_CRASH: &str = "SPACESTORAGE_TEST_FAILPOINT_CRASH";

// -- HTTP -------------------------------------------------------------------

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

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn read_reply(stream: &mut TcpStream) -> std::io::Result<Reply> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(reply) = parse_reply(&raw, false) {
            return Ok(reply);
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    parse_reply(&raw, true).ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("no complete HTTP reply in {:?}", String::from_utf8_lossy(&raw)),
        )
    })
}

/// Parse one reply. `eof` means the peer closed or the idle timeout fired, so a
/// body without a declared length is taken as complete. ClickHouse answers
/// `Content-Length: 0` with `Connection: keep-alive` for DDL/DML and streams a
/// length-less `SELECT` body until close, so both forms must terminate here.
fn parse_reply(raw: &[u8], eof: bool) -> Option<Reply> {
    let split = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    let rest = &raw[split + 4..];
    let declared = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok());
    let body = match declared {
        Some(length) if rest.len() < length => {
            if !eof {
                return None;
            }
            rest.to_vec()
        }
        Some(length) => rest[..length].to_vec(),
        None if !eof => return None,
        None => rest.to_vec(),
    };
    Some(Reply {
        status,
        headers,
        body,
    })
}

fn send(addr: SocketAddr, head: &str, body: &[u8], timeout: Duration) -> std::io::Result<Reply> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    // Small replies: an idle read means the body ended (a `SELECT` closes, a
    // `Content-Length` reply parses before this fires).
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    read_reply(&mut stream)
}

fn get(addr: SocketAddr, path: &str) -> std::io::Result<Reply> {
    let head = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    send(addr, &head, b"", Duration::from_secs(5))
}

/// One ClickHouse HTTP statement as the daemon's bootstrap principal.
fn clickhouse(addr: SocketAddr, sql: &str) -> std::io::Result<Reply> {
    let head = format!(
        "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        sql.len()
    );
    send(addr, &head, sql.as_bytes(), Duration::from_secs(60))
}

fn clickhouse_without_auth(addr: SocketAddr, sql: &str) -> std::io::Result<Reply> {
    let head = format!(
        "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        sql.len()
    );
    send(addr, &head, sql.as_bytes(), Duration::from_secs(10))
}

fn ch_ok(addr: SocketAddr, sql: &str) -> Reply {
    let reply = clickhouse(addr, sql)
        .unwrap_or_else(|error| panic!("[{sql}] did not answer: {error}"));
    assert_eq!(
        reply.status,
        200,
        "[{sql}] refused: {:?} {:?}",
        reply.header("x-clickhouse-exception-code"),
        reply.text()
    );
    reply
}

fn parse_ids(body: &[u8]) -> Vec<u64> {
    String::from_utf8_lossy(body)
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.trim().parse::<u64>().expect("TSV id"))
        .collect()
}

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

// -- the daemon -------------------------------------------------------------

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind an ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn config_text(root: &Path, ports: &[u16; 5], merge_interval: Duration) -> String {
    let data = root.join("data").display().to_string();
    let token = root.join("admin.token").display().to_string();
    let master = root.join("master.key").display().to_string();
    let merge_ms = merge_interval.as_millis() as u64;
    format!(
        "node {{\n  name ch-crash;\n}}\n\
         \n\
         runtime {{\n  threads 2;\n  drain_timeout 5s;\n}}\n\
         \n\
         admin {{\n  token_file {token};\n}}\n\
         \n\
         disable admin;\n\
         \n\
         cluster {{\n  bootstrap;\n  starter_namespace demo;\n}}\n\
         \n\
         keys {{\n  master_key_file {master};\n  create_master_if_absent on;\n}}\n\
         \n\
         entrypoint admin-http {{\n  address 127.0.0.1;\n  port {admin};\n  handler admin-http;\n  plaintext;\n}}\n\
         \n\
         entrypoint internode {{\n  address 127.0.0.1;\n  port {internode};\n  handler internode;\n  plaintext;\n}}\n\
         \n\
         entrypoint replication {{\n  address 127.0.0.1;\n  port {replication};\n  handler replication;\n  plaintext;\n}}\n\
         \n\
         entrypoint clickhouse {{\n  address 127.0.0.1;\n  port {native};\n  handler clickhouse;\n  plaintext;\n}}\n\
         \n\
         entrypoint clickhouse-http {{\n  address 127.0.0.1;\n  port {http};\n  handler clickhouse-http;\n  plaintext;\n}}\n\
         \n\
         storage {{\n  data_dir {data};\n  sync fdatasync;\n}}\n\
         \n\
         clickhouse {{\n  enabled on;\n  merge_interval {merge_ms}ms;\n  flush_interval 1s;\n\
         \x20 index_granularity 8192;\n  max_memtable 256MiB;\n  max_memtable_blocks 64;\n\
         \x20 sort_max_bytes 64MiB;\n  read_result_max_bytes 64MiB;\n\
         \x20 durability per_block;\n  read_consistency local;\n}}\n",
        admin = ports[0],
        internode = ports[1],
        replication = ports[2],
        native = ports[3],
        http = ports[4],
        merge_ms = merge_ms,
    )
}

struct Daemon {
    child: Child,
    admin: SocketAddr,
    clickhouse: SocketAddr,
    log: PathBuf,
    _root: PathBuf,
}

impl Daemon {
    /// Spawn the shipped binary. `seam` arms the crash hook (with the file gate
    /// still closed); `None` is a plain restart. `merge_interval` is the
    /// daemon's own `clickhouse.merge_interval`, so a merge crash case can keep
    /// the scheduler quiet while the parent acknowledges rows.
    fn start(
        root: &Path,
        seam: Option<&str>,
        incarnation: u32,
        merge_interval: Duration,
    ) -> Daemon {
        let ports = [
            free_port(),
            free_port(),
            free_port(),
            free_port(),
            free_port(),
        ];
        let config = root.join("case.conf");
        fs::write(&config, config_text(root, &ports, merge_interval))
            .expect("write the daemon config");
        let log = root.join(format!("daemon-{incarnation}.log"));
        let log_file = fs::File::create(&log).expect("create the daemon log");

        let mut command = Command::new(env!("CARGO_BIN_EXE_spacestoraged"));
        command
            .arg("--config")
            .arg(&config)
            .stdout(log_file.try_clone().expect("clone the log handle"))
            .stderr(log_file)
            .env_remove(ENV_SEAM)
            .env_remove(ENV_ARM)
            .env_remove(ENV_CRASH);
        if let Some(seam) = seam {
            command
                .env(ENV_SEAM, seam)
                .env(ENV_ARM, root.join("armed"))
                .env(ENV_CRASH, "1");
        }
        let child = command.spawn().expect("spawn the built spacestoraged");
        Daemon {
            child,
            admin: SocketAddr::from(([127, 0, 0, 1], ports[0])),
            clickhouse: SocketAddr::from(([127, 0, 0, 1], ports[4])),
            log,
            _root: root.to_path_buf(),
        }
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().expect("wait on the daemon")
    }

    fn panic_with_log(&self, message: &str) -> ! {
        panic!("{message}\n--- daemon log ({}) ---\n{}", self.log.display(), self.log_text())
    }

    /// Wait for the daemon's own readiness surface.
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        loop {
            if let Some(status) = self.exited() {
                self.panic_with_log(&format!("daemon exited before ready: {status:?}"));
            }
            if let Ok(reply) = get(self.admin, "/v1/health/ready") {
                if reply.status == 200 && reply.text().contains("\"ready\"") {
                    return;
                }
            }
            if Instant::now() > deadline {
                self.panic_with_log("daemon did not report ready before the timeout");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Block until the seam kills the process; a clean exit or a timeout is a
    /// failure, not a pass.
    fn wait_for_sigkill(&mut self) -> ExitStatus {
        let deadline = Instant::now() + CRASH_TIMEOUT;
        loop {
            if let Some(status) = self.exited() {
                assert_eq!(
                    std::os::unix::process::ExitStatusExt::signal(&status),
                    Some(9),
                    "the seam must crash the daemon with SIGKILL, got {status:?}\n{}",
                    self.log_text()
                );
                return status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.panic_with_log("the seam never crashed the daemon");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// The daemon's boot path is in the loop only if its own log says recovery
    /// finished before a listener was bound and before the node advertised
    /// ready. A harness that opened the engine in-process cannot produce this
    /// order.
    fn assert_recovery_precedes_bind_and_ready(&self) {
        let log = self.log_text();
        let recovery = log
            .find("columnar recovery complete")
            .unwrap_or_else(|| self.panic_with_log("no columnar recovery line in the boot log"));
        let bound = log
            .find("entrypoint bound")
            .unwrap_or_else(|| self.panic_with_log("no entrypoint bind line in the boot log"));
        let ready = log
            .find("node ready")
            .unwrap_or_else(|| self.panic_with_log("no node-ready line in the boot log"));
        assert!(
            recovery < bound,
            "recovery must finish before a port is bound (recovery={recovery}, bound={bound})\n{log}"
        );
        assert!(
            bound < ready,
            "ports must be bound before ready (bound={bound}, ready={ready})\n{log}"
        );
    }
}

// -- cases ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Trigger {
    Insert,
    Create,
    Drop,
    Mutate,
}

fn seam_trigger(seam: &str) -> Trigger {
    match seam {
        "s0_parse"
        | "s1_append"
        | "s2_partial_flush"
        | "s3_after_flush_before_durable"
        | "s4_after_ack_before_memtable"
        | "s5_part_write"
        | "s6_part_fsync_before_manifest"
        | "s7_manifest_rename"
        | "s8_manifest_swap_before_memtable_drop" => Trigger::Insert,
        "s13_create_before_catalog" => Trigger::Create,
        "s14_drop_before_catalog" => Trigger::Drop,
        "s15_mutation_before_commit"
        | "s16_mutation_after_commit_before_publish"
        | "s17_mutation_after_publish_before_input_delete" => Trigger::Mutate,
        other => panic!("seam [{other}] has no daemon trigger"),
    }
}

/// `T235`: one seam through the shipped process.
fn crash_case(seam: &str) {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    fs::write(root.path().join("admin.token"), b"t235-admin-token\n").unwrap();
    let trigger = seam_trigger(seam);

    // -- incarnation 1: acknowledge rows, then crash at the seam ------------
    let mut daemon = Daemon::start(root.path(), Some(seam), 1, Duration::from_secs(5));
    daemon.wait_ready();

    // The seam cannot have fired: the arm file does not exist yet.
    ch_ok(
        daemon.clickhouse,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    );
    for id in 1..=ACKED_ROWS {
        ch_ok(daemon.clickhouse, &format!("INSERT INTO t VALUES ({id})"));
    }
    if trigger == Trigger::Mutate {
        ch_ok(
            daemon.clickhouse,
            "CREATE TABLE m (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        );
        for id in 1..=ACKED_ROWS {
            ch_ok(
                daemon.clickhouse,
                &format!("INSERT INTO m VALUES ({id}, 0)"),
            );
        }
    }

    // Arm the seam and let the in-flight statement reach it. The crash is
    // inside the daemon, so the client sees a broken connection, never an ack.
    fs::write(root.path().join("armed"), b"armed").expect("arm the seam");
    let in_flight = match trigger {
        Trigger::Insert => clickhouse(daemon.clickhouse, &format!("INSERT INTO t VALUES ({IN_FLIGHT_ROW})")),
        Trigger::Create => {
            clickhouse(daemon.clickhouse, "CREATE TABLE u (id UInt64) ENGINE = MergeTree() ORDER BY id")
        }
        Trigger::Drop => clickhouse(daemon.clickhouse, "DROP TABLE t"),
        Trigger::Mutate => clickhouse(daemon.clickhouse, "ALTER TABLE m UPDATE v = v + 1"),
    };
    // A reply can only arrive if the daemon answered before it died; either way
    // the row/DDL is not acknowledged as applied.
    let _ = in_flight;
    daemon.wait_for_sigkill();

    // -- incarnation 2: recovery before ready, then read ---------------------
    let mut restarted = Daemon::start(root.path(), None, 2, Duration::from_secs(5));
    restarted.wait_ready();
    restarted.assert_recovery_precedes_bind_and_ready();

    // The shipped `014` store is wired: an unauthenticated statement is 516,
    // which the in-process `with_demo` harness never does.
    let unauthenticated = clickhouse_without_auth(restarted.clickhouse, "SELECT 1")
        .expect("the restarted daemon answers");
    assert_eq!(unauthenticated.status, 403, "unauthenticated CH must be 403");
    assert_eq!(
        unauthenticated.header("x-clickhouse-exception-code"),
        Some("516"),
        "unauthenticated CH must be AUTHENTICATION_FAILED: {}",
        unauthenticated.text()
    );

    match trigger {
        Trigger::Create => {
            // The durable CreateTable without a catalog entry is replayed.
            let created = ch_ok(restarted.clickhouse, "SELECT id FROM u ORDER BY id");
            assert!(
                parse_ids(&created.body).is_empty(),
                "the replayed CREATE must be empty: {}",
                created.text()
            );
            assert_acked_rows_exactly_once(&restarted, seam);
        }
        Trigger::Drop => {
            let reply = clickhouse(restarted.clickhouse, "SELECT id FROM t ORDER BY id").unwrap();
            assert_eq!(reply.status, 500, "the dropped table must not serve");
            assert_eq!(
                reply.header("x-clickhouse-exception-code"),
                Some("60"),
                "the drop tombstone must win on recovery: {}",
                reply.text()
            );
        }
        Trigger::Mutate => {
            let reply = ch_ok(restarted.clickhouse, "SELECT id, v FROM m ORDER BY id");
            let rows = parse_pairs(&reply.body);
            assert_eq!(rows.len(), ACKED_ROWS as usize, "[{seam}]: {rows:?}");
            for (id, v) in &rows {
                assert!(
                    (1..=ACKED_ROWS).contains(id),
                    "[{seam}] recovery invented row {id}"
                );
                assert_eq!(
                    *v, 1,
                    "[{seam}] row {id} was mutated more than once: {rows:?}"
                );
            }
            let mutations = ch_ok(
                restarted.clickhouse,
                "SELECT is_done, parts_to_do FROM system.mutations WHERE table = 'm'",
            );
            let lines: Vec<String> = mutations
                .text()
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect();
            assert_eq!(lines, vec!["1\t0".to_string()], "[{seam}] mutation rows: {lines:?}");
            assert_acked_rows_exactly_once(&restarted, seam);
        }
        Trigger::Insert => assert_acked_rows_exactly_once(&restarted, seam),
    }

    restarted.kill();
}

fn assert_acked_rows_exactly_once(daemon: &Daemon, seam: &str) {
    let reply = clickhouse(daemon.clickhouse, "SELECT id FROM t ORDER BY id").unwrap_or_else(|error| {
        panic!("[{seam}] the recovered table did not answer: {error}")
    });
    assert_eq!(
        reply.status,
        200,
        "[{seam}] the table is not served after recovery: {:?}",
        reply.text()
    );
    let ids = parse_ids(&reply.body);
    for id in 1..=ACKED_ROWS {
        assert_eq!(
            ids.iter().filter(|candidate| **candidate == id).count(),
            1,
            "[{seam}] acknowledged row {id} is not visible exactly once: {ids:?}"
        );
    }
    assert!(
        ids.iter().filter(|candidate| **candidate == IN_FLIGHT_ROW).count() <= 1,
        "[{seam}] the in-flight row is visible twice: {ids:?}"
    );
    assert!(
        ids.iter().all(|id| *id <= IN_FLIGHT_ROW),
        "[{seam}] recovery invented a row: {ids:?}"
    );
}

// -- merge path: S9–S12 ------------------------------------------------------

/// One live `system.parts` row as `(level, rows, part_name)`, sorted by name.
fn active_parts(daemon: &Daemon, seam: &str) -> Vec<(u64, u64, String)> {
    let reply = ch_ok(
        daemon.clickhouse,
        "SELECT level, rows, part_name FROM system.parts WHERE table = 't'",
    );
    let mut parts: Vec<(u64, u64, String)> = reply
        .text()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.split('\t');
            let level = fields
                .next()
                .unwrap_or_default()
                .trim()
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("[{seam}] system.parts level in {line:?}"));
            let rows = fields
                .next()
                .unwrap_or_default()
                .trim()
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("[{seam}] system.parts rows in {line:?}"));
            let name = fields.next().unwrap_or_default().trim().to_string();
            (level, rows, name)
        })
        .collect();
    parts.sort_by(|left, right| left.2.cmp(&right.2));
    parts
}

/// Every `*.part` file under the daemon's data root, named the way
/// `system.parts.part_name` names it (relative to the table directory).
fn part_files_on_disk(root: &Path) -> Vec<String> {
    let tables = root.join("data").join("columnar_wal").join("tables");
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&tables) else {
        return out;
    };
    for table in entries.flatten() {
        if table.path().is_dir() {
            collect_part_files(&table.path(), "", &mut out);
        }
    }
    out.sort();
    out
}

fn collect_part_files(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let current = if prefix.is_empty() {
        dir.to_path_buf()
    } else {
        dir.join(prefix)
    };
    let Ok(entries) = fs::read_dir(&current) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if entry.path().is_dir() {
            collect_part_files(dir, &relative, out);
        } else if relative.ends_with(".part") {
            out.push(relative);
        }
    }
}

/// `T235`: one merge seam through the shipped process. The seam is armed after
/// the rows are acknowledged, and the **scheduler's next tick** — not an HTTP
/// statement — builds the merge that reaches `S9`–`S12`.
fn merge_case(seam: &str) {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    fs::write(root.path().join("admin.token"), b"t235-admin-token\n").unwrap();

    // -- incarnation 1: acknowledge rows with the seam inert ----------------
    let mut daemon = Daemon::start(root.path(), Some(seam), 1, MERGE_INTERVAL);
    daemon.wait_ready();

    // The seam cannot have fired: the arm file does not exist yet, and the
    // merge interval keeps the scheduler from merging during this phase.
    ch_ok(
        daemon.clickhouse,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    );
    for id in 1..=MERGE_ROWS {
        ch_ok(daemon.clickhouse, &format!("INSERT INTO t VALUES ({id})"));
    }
    let before = active_parts(&daemon, seam);
    let level0 = before.iter().filter(|(level, _, _)| *level == 0).count();
    assert_eq!(
        level0, MERGE_ROWS as usize,
        "[{seam}] the {MERGE_ROWS} acknowledged inserts must be {MERGE_ROWS} level-0 parts \
         before the seam is armed; the policy needs that many to build a job: {before:?}"
    );

    // Arm. Only the merge sites are reachable from here, and a merge runs only
    // from `scheduler_cycle` → `merge_once_in`, so the crash lands inside a
    // product merge rather than inside a statement.
    fs::write(root.path().join("armed"), b"armed").expect("arm the seam");
    daemon.wait_for_sigkill();

    // -- incarnation 2: recovery before ready, then read ---------------------
    let mut restarted = Daemon::start(root.path(), None, 2, MERGE_INTERVAL);
    restarted.wait_ready();
    restarted.assert_recovery_precedes_bind_and_ready();
    assert_merge_outcome(&restarted, seam);
    // S12 is the one seam whose post-crash state is stable: the manifest holds
    // only the merged output, so the restart has no mergeable job and the disk
    // state after boot reap is deterministic.
    if seam == "s12_after_publish_before_input_delete" {
        assert_publish_precedes_input_delete(root.path(), &restarted, seam);
    }
    restarted.kill();
}

/// Every acknowledged row survives exactly once, and the live part set is one
/// whole generation. Both the four level-0 inputs *and* the merged output in
/// the manifest would double-count every row, so the manifest's own accounting
/// is the torn-part-set check.
fn assert_merge_outcome(daemon: &Daemon, seam: &str) {
    let reply = clickhouse(daemon.clickhouse, "SELECT id FROM t ORDER BY id")
        .unwrap_or_else(|error| panic!("[{seam}] the recovered table did not answer: {error}"));
    assert_eq!(
        reply.status,
        200,
        "[{seam}] the table is not served after recovery: {:?}",
        reply.text()
    );
    let ids = parse_ids(&reply.body);
    assert_eq!(
        ids.len(),
        MERGE_ROWS as usize,
        "[{seam}] visible rows: {ids:?}"
    );
    for id in 1..=MERGE_ROWS {
        assert_eq!(
            ids.iter().filter(|candidate| **candidate == id).count(),
            1,
            "[{seam}] acknowledged row {id} is not visible exactly once: {ids:?}"
        );
    }
    assert!(
        ids.iter().all(|id| *id <= MERGE_ROWS),
        "[{seam}] recovery invented a row: {ids:?}"
    );

    let parts = active_parts(daemon, seam);
    assert!(
        !parts.is_empty(),
        "[{seam}] the table has no live part after recovery"
    );
    let rows: u64 = parts.iter().map(|(_, rows, _)| *rows).sum();
    assert_eq!(
        rows, MERGE_ROWS,
        "[{seam}] the live part set covers {rows} rows, not {MERGE_ROWS}: the old and the new \
         generation are both live (torn part set): {parts:?}"
    );
    for (level, rows, name) in &parts {
        assert!(
            *rows > 0,
            "[{seam}] live part {name} at level {level} holds no rows: {parts:?}"
        );
    }
}

/// S12: the publish is durable before the crash, so recovery must serve the
/// merged output and must not resurrect an input. The four level-0 inputs are
/// unreferenced after the publish, and boot reaps unreferenced parts with a
/// zero grace, so they are gone from disk while the output stays. A crash that
/// deleted an input *before* publishing would instead have failed the row
/// assertion above.
fn assert_publish_precedes_input_delete(root: &Path, daemon: &Daemon, seam: &str) {
    let parts = active_parts(daemon, seam);
    assert_eq!(
        parts.len(),
        1,
        "[{seam}] the published generation is exactly the merged output: {parts:?}"
    );
    let (level, rows, name) = &parts[0];
    assert!(
        *level >= 1,
        "[{seam}] the live part must be the merge output, not an input (level {level}): {parts:?}"
    );
    assert_eq!(*rows, MERGE_ROWS, "[{seam}] merged output rows: {parts:?}");

    let files = part_files_on_disk(root);
    assert_eq!(
        files,
        vec![name.clone()],
        "[{seam}] the merge inputs must be reaped as unreferenced orphans after the publish, \
         leaving only the output on disk: {files:?}"
    );
}

// -- insert path: S0–S4 ------------------------------------------------------

#[test]
fn daemon_crash_s0_parse() {
    crash_case("s0_parse");
}

#[test]
fn daemon_crash_s1_append() {
    crash_case("s1_append");
}

#[test]
fn daemon_crash_s2_partial_flush() {
    crash_case("s2_partial_flush");
}

#[test]
fn daemon_crash_s3_after_flush_before_durable() {
    crash_case("s3_after_flush_before_durable");
}

#[test]
fn daemon_crash_s4_after_ack_before_memtable() {
    crash_case("s4_after_ack_before_memtable");
}

// -- part/manifest path: S5–S8 ----------------------------------------------

#[test]
fn daemon_crash_s5_part_write() {
    crash_case("s5_part_write");
}

#[test]
fn daemon_crash_s6_part_fsync_before_manifest() {
    crash_case("s6_part_fsync_before_manifest");
}

#[test]
fn daemon_crash_s7_manifest_rename() {
    crash_case("s7_manifest_rename");
}

#[test]
fn daemon_crash_s8_manifest_swap_before_memtable_drop() {
    crash_case("s8_manifest_swap_before_memtable_drop");
}

// -- DDL path: S13/S14 -------------------------------------------------------

#[test]
fn daemon_crash_s13_create_before_catalog() {
    crash_case("s13_create_before_catalog");
}

#[test]
fn daemon_crash_s14_drop_before_catalog() {
    crash_case("s14_drop_before_catalog");
}

// -- mutation path: S15–S17 --------------------------------------------------

#[test]
fn daemon_crash_s15_mutation_before_commit() {
    crash_case("s15_mutation_before_commit");
}

#[test]
fn daemon_crash_s16_mutation_after_commit_before_publish() {
    crash_case("s16_mutation_after_commit_before_publish");
}

#[test]
fn daemon_crash_s17_mutation_after_publish_before_input_delete() {
    crash_case("s17_mutation_after_publish_before_input_delete");
}

// -- merge path: S9–S12 (scheduler tick) -------------------------------------

#[test]
fn daemon_crash_s9_merge_output_write() {
    merge_case("s9_merge_output_write");
}

#[test]
fn daemon_crash_s10_merge_fsync_before_commit() {
    merge_case("s10_merge_fsync_before_commit");
}

#[test]
fn daemon_crash_s11_after_commit_before_publish() {
    merge_case("s11_after_commit_before_publish");
}

#[test]
fn daemon_crash_s12_after_publish_before_input_delete() {
    merge_case("s12_after_publish_before_input_delete");
}

/// The matrix must not rot: every seam this binary claims to cover through the
/// daemon is still a real name in the registry, and each seam is claimed by the
/// case shape that actually reaches it (insert/DDL/mutation statements, or the
/// scheduler's own merge).
#[test]
fn daemon_matrix_names_only_real_seams() {
    use spacestorage_columnar::failpoint::site;
    let statement_seams = [
        site::S0_PARSE,
        site::S1_APPEND,
        site::S2_PARTIAL_FLUSH,
        site::S3_AFTER_FLUSH_BEFORE_DURABLE,
        site::S4_AFTER_ACK_BEFORE_MEMTABLE,
        site::S5_PART_WRITE,
        site::S6_PART_FSYNC_BEFORE_MANIFEST,
        site::S7_MANIFEST_RENAME,
        site::S8_MANIFEST_SWAP_BEFORE_MEMTABLE_DROP,
        site::S13_CREATE_BEFORE_CATALOG,
        site::S14_DROP_BEFORE_CATALOG,
        site::S15_MUTATION_BEFORE_COMMIT,
        site::S16_MUTATION_AFTER_COMMIT_BEFORE_PUBLISH,
        site::S17_MUTATION_AFTER_PUBLISH_BEFORE_INPUT_DELETE,
    ];
    // `T235`: the merge seams are reached from `scheduler_cycle` →
    // `merge_once_in`, so they get a merge case instead of a statement.
    let merge_seams = [
        site::S9_MERGE_OUTPUT_WRITE,
        site::S10_MERGE_FSYNC_BEFORE_COMMIT,
        site::S11_AFTER_COMMIT_BEFORE_PUBLISH,
        site::S12_AFTER_PUBLISH_BEFORE_INPUT_DELETE,
    ];
    assert_eq!(statement_seams.len(), 14);
    assert_eq!(merge_seams.len(), 4);
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ch_real_daemon_crash.rs"),
    )
    .unwrap();
    for seam in statement_seams {
        assert!(
            source.contains(&format!("crash_case(\"{seam}\")")),
            "seam {seam} has no daemon statement case"
        );
    }
    for seam in merge_seams {
        assert!(
            source.contains(&format!("merge_case(\"{seam}\")")),
            "merge seam {seam} has no daemon merge case"
        );
    }
}
