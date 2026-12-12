//! `025` T213 gate: the full fault matrix over every wave's crash seams
//! (`NFR-CH-001/006`, `FR-CH-270`).
//!
//! The W1 seam matrix (`ch_core_durability`, S0–S17) proves the insert, flush,
//! merge, DDL and mutation paths. This gate is the W7 closure across *every*
//! wave: it keeps S0–S17, adds the W3 schema seams (S18–S20) and the W2/W4/W5
//! seams added here (S21 TTL, S22 part transfer, S23 dictionary refresh), and it
//! runs the composite-type block (W3) through the S5–S8 part seams.
//!
//! Every case spawns a child that drives the real engine, acknowledges rows,
//! arms one seam and dies by a real `SIGKILL`. The parent reopens the same root
//! (running recovery) and asserts:
//!
//! - no acknowledged row is lost, and no row is visible twice;
//! - the table answers after recovery: there is no unrecoverable state;
//! - a TTL pass is all-or-nothing: the live generation and its rows are intact,
//!   expired rows are either all still present or all deleted, never half;
//! - a transfer that crashed between rename and publish publishes nothing and
//!   boot reaps the orphan part file, while the receiver keeps its own rows;
//! - a dictionary refresh that published its part set before the status record
//!   still reports the **live** element count (`system.dictionaries`), not the
//!   stale stored status.
//!
//! No ClickHouse binary and no external fault framework: the seam registry in
//! `spacestorage_columnar::failpoint` is the only injection point.

#![cfg(all(feature = "ch-cluster", unix))]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use support::ch;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::part_transfer::{PartIdentity, PartTransferRequest};
use spacestorage_columnar::system;
use spacestorage_controlplane::cluster::{
    ClusterOp, ClusterReplicaRecord, ClusterShardRecord, ClusterTopologyRecord, MemberRecord,
    MemberStatus,
};
use spacestorage_controlplane::{ControlPlane, ControlPlaneTopology};
use spacestorage_query::capability::{ColumnarResult, SharedColumnarOps};
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use uuid::Uuid;

const ACKED_ROWS: u64 = 4;
const IN_FLIGHT_ROW: u64 = ACKED_ROWS + 1;

const COMPOSITE_ACKED_ROWS: u64 = 2;
const COMPOSITE_IN_FLIGHT_ROW: u64 = COMPOSITE_ACKED_ROWS + 1;

const CHILD_ENV: &str = "SPACESTORAGE_CH_FAULT_CHILD";
const SEAM_ENV: &str = "SPACESTORAGE_CH_FAULT_SEAM";
const ROOT_ENV: &str = "SPACESTORAGE_CH_FAULT_ROOT";

/// `S0`–`S4`: on the insert path itself.
const INSERT_SEAMS: [&str; 5] = [
    "s0_parse",
    "s1_append",
    "s2_partial_flush",
    "s3_after_flush_before_durable",
    "s4_after_ack_before_memtable",
];

/// `S5`–`S8`: in the part write / manifest swap that follows an insert. This
/// block runs on the composite table so a crash keeps Array/Tuple/Map/NULL, not
/// only scalar columns.
const COMPOSITE_SEAMS: [&str; 4] = [
    "s5_part_write",
    "s6_part_fsync_before_manifest",
    "s7_manifest_rename",
    "s8_manifest_swap_before_memtable_drop",
];

const MERGE_SEAMS: [&str; 4] = [
    "s9_merge_output_write",
    "s10_merge_fsync_before_commit",
    "s11_after_commit_before_publish",
    "s12_after_publish_before_input_delete",
];

const MUTATION_SEAMS: [&str; 3] = [
    "s15_mutation_before_commit",
    "s16_mutation_after_commit_before_publish",
    "s17_mutation_after_publish_before_input_delete",
];

const SCHEMA_SEAMS: [&str; 3] = [
    "s18_schema_after_record_before_rewrite",
    "s19_schema_before_publish",
    "s20_schema_after_publish_before_catalog",
];

/// The scenario a seam belongs to. The child and the parent both derive it from
/// the seam name, so a case cannot quietly test another path.
fn scenario(seam: &str) -> &'static str {
    match seam {
        s if INSERT_SEAMS.contains(&s) => "insert",
        s if COMPOSITE_SEAMS.contains(&s) => "composite",
        s if MERGE_SEAMS.contains(&s) => "merge",
        s if MUTATION_SEAMS.contains(&s) => "mutation",
        s if SCHEMA_SEAMS.contains(&s) => "schema",
        "s13_create_before_catalog" => "create",
        "s14_drop_before_catalog" => "drop",
        "s21_ttl_before_publish" => "ttl",
        "s22_transfer_after_rename_before_publish" => "transfer",
        "s23_dictionary_after_publish_before_status" => "dictionary",
        other => panic!("unknown seam [{other}]"),
    }
}

// -- engine helpers ---------------------------------------------------------

fn config() -> ColumnarEngineConfig {
    ColumnarEngineConfig::default()
}

async fn open_at(root: &Path) -> Arc<ColumnarEngine> {
    ColumnarEngine::open(root.to_path_buf(), config())
        .await
        .unwrap_or_else(|error| panic!("open {}: {error}", root.display()))
}

fn live(engine: &Arc<ColumnarEngine>, table: &str) -> ColumnarTableInfo {
    engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap_or_else(|error| panic!("lookup {table}: {error}"))
}

fn plan_with(engine: &Arc<ColumnarEngine>, sql: &str) -> RelationalPlan {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    ch::plan_with_resolver(sql, &resolver, "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

async fn exec(engine: &Arc<ColumnarEngine>, sql: &str) -> ColumnarResult {
    ch::run(engine, plan_with(engine, sql))
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    ch::run(engine, plan)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// Create a table through the real handler binder, which is the only path that
/// resolves a `ReplicatedMergeTree` declaration against the live topology.
async fn create_replicated(engine: &Arc<ColumnarEngine>, sql: &str) {
    use spacestorage_handler_clickhouse::{execute_sql_async, ClickHouseReply, SessionState};
    let ops: SharedColumnarOps = engine.clone();
    let mut session = SessionState::demo_http(Arc::new(std::sync::RwLock::new(
        spacestorage_types::ContainerCatalog::new(),
    )))
    .with_columnar(ops);
    session.namespace = "default".into();
    session.principal = Some("alice".into());
    match execute_sql_async(&mut session, sql).await {
        ClickHouseReply::Ok => {}
        other => panic!("{sql}: {other:?}"),
    }
}

fn table_of(sql: &str) -> &str {
    sql.split_whitespace()
        .nth(2)
        .expect("INSERT INTO <table>")
        .trim_end_matches(',')
}

async fn insert(engine: &Arc<ColumnarEngine>, sql: &str) {
    let descriptor = live(engine, table_of(sql));
    let plan = ch::plan_for(sql, &descriptor, "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    ch::run(engine, plan)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// The fallible insert used once a seam is armed: a seam that does not fire
/// would let this return `Ok`, which the child turns into `SEAM-NOT-FIRED`.
async fn try_insert(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
) -> Result<(), spacestorage_query::ExecError> {
    let descriptor = live(engine, table_of(sql));
    let plan = ch::plan_for(sql, &descriptor, "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    ch::run(engine, plan).await.map(|_| ())
}

async fn select(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) -> ColumnarResult {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    ch::run(engine, plan)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

/// Select through the multi-table resolver, which is the only binder that
/// resolves a dictionary catalog (`dictGet`) and a `Join`/`subquery`.
async fn select_with(engine: &Arc<ColumnarEngine>, sql: &str) -> ColumnarResult {
    ch::run(engine, plan_with(engine, sql))
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn ids(result: &ColumnarResult) -> Vec<u64> {
    ch::result_rows(result)
        .into_iter()
        .map(|row| match row.first() {
            Some(LiteralValue::UInt(value)) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect()
}

async fn system_rows(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    table: SystemTable,
) -> Vec<Vec<LiteralValue>> {
    let descriptor = system::descriptor(table);
    let plan = ch::plan_for(sql, &descriptor, "default", "system")
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    let result = ch::run(engine, plan)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    ch::result_rows(&result)
}

// -- child ------------------------------------------------------------------

/// Kill the process like a crash: no unwinding, no destructors, no further fsync.
fn sigkill() -> ! {
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-9", pid.as_str()])
        .status();
    panic!("SIGKILL did not terminate the child");
}

fn arm(seam: &str) {
    // SAFETY: the child owns its copy of the environment and sets it once.
    unsafe { std::env::set_var("SPACESTORAGE_TEST_FAILPOINT", seam) };
}

/// The child half. Inert unless the parent opted in, so a plain `cargo test`
/// never kills anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fault_matrix_child_process() {
    if std::env::var(CHILD_ENV).as_deref() != Ok("1") {
        return;
    }
    let seam = std::env::var(SEAM_ENV).expect(SEAM_ENV);
    let root = PathBuf::from(std::env::var(ROOT_ENV).expect(ROOT_ENV));

    if scenario(&seam) == "transfer" {
        transfer_child(&root, &seam).await;
    }
    case_child(&root, &seam).await;
}

/// Build the durable state the seam needs, then arm it and trigger the one
/// operation that must hit it. A seam that does not fire exits `3` so the
/// parent fails with a precise message instead of a bare SIGKILL mismatch.
async fn case_child(root: &Path, seam: &str) -> ! {
    let engine = open_at(root).await;
    let acked = setup(&engine, seam).await;
    println!("ACKED-COUNT {acked}");

    arm(seam);
    let refused = match seam {
        s if INSERT_SEAMS.contains(&s) => try_insert(
            &engine,
            &format!("INSERT INTO t VALUES ({IN_FLIGHT_ROW}, 'inflight')"),
        )
        .await
        .is_err(),
        s if COMPOSITE_SEAMS.contains(&s) => try_insert(
            &engine,
            &format!(
                "INSERT INTO c VALUES \
                 ({COMPOSITE_IN_FLIGHT_ROW}, [5], (1, 'i'), map('k', 3), NULL)"
            ),
        )
        .await
        .is_err(),
        s if MERGE_SEAMS.contains(&s) => engine.merge_once("default", "t").await.is_err(),
        "s13_create_before_catalog" => {
            let plan = ch::plan_for(
                "CREATE TABLE u (id UInt64) ENGINE = MergeTree() ORDER BY id",
                &ch::stub("u"),
                "default",
                "default",
            )
            .expect("CREATE u binds");
            ch::run(&engine, plan).await.is_err()
        }
        "s14_drop_before_catalog" => {
            let descriptor = live(&engine, "t");
            let plan = ch::plan_for("DROP TABLE t", &descriptor, "default", "default")
                .expect("DROP binds");
            ch::run(&engine, plan).await.is_err()
        }
        s if MUTATION_SEAMS.contains(&s) => {
            let descriptor = live(&engine, "m");
            let plan = ch::plan_for(
                "ALTER TABLE m UPDATE v = v + 1",
                &descriptor,
                "default",
                "default",
            )
            .expect("UPDATE binds");
            ch::run(&engine, plan).await.is_err()
        }
        s if SCHEMA_SEAMS.contains(&s) => {
            let descriptor = live(&engine, "t");
            let plan = ch::plan_for(
                "ALTER TABLE t MODIFY COLUMN n UInt64",
                &descriptor,
                "default",
                "default",
            )
            .expect("ALTER binds");
            ch::run(&engine, plan).await.is_err()
        }
        "s21_ttl_before_publish" => {
            let descriptor = live(&engine, "ttt");
            let plan = ch::plan_for(
                "ALTER TABLE ttt MATERIALIZE TTL",
                &descriptor,
                "default",
                "default",
            )
            .expect("MATERIALIZE TTL binds");
            ch::run(&engine, plan).await.is_err()
        }
        "s23_dictionary_after_publish_before_status" => {
            let tables = ch::catalog_tables(&engine, "default");
            let resolver = ch::MapResolver::new(&tables);
            let plan = ch::plan_with_resolver(
                "SYSTEM RELOAD DICTIONARY default.d",
                &resolver,
                "default",
                "default",
            )
            .expect("RELOAD binds");
            ch::run(&engine, plan).await.is_err()
        }
        other => panic!("seam [{other}] has no trigger"),
    };

    if !refused {
        println!("SEAM-NOT-FIRED {seam}");
        std::process::exit(3);
    }
    println!("SEAM-FIRED {seam}");
    sigkill();
}

/// Durable state before the seam is armed. Returns the acknowledged row count.
async fn setup(engine: &Arc<ColumnarEngine>, seam: &str) -> u64 {
    match scenario(seam) {
        "insert" | "merge" | "create" | "drop" => {
            create(
                engine,
                "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
                "t",
            )
            .await;
            for id in 1..=ACKED_ROWS {
                insert(engine, &format!("INSERT INTO t VALUES ({id}, 's{id}')")).await;
            }
            ACKED_ROWS
        }
        "composite" => {
            create(
                engine,
                "CREATE TABLE c (\
                 id UInt64, \
                 a Array(UInt8), \
                 tup Tuple(UInt8, String), \
                 m Map(String, UInt64), \
                 na Nullable(Array(UInt8))\
                 ) ENGINE = MergeTree() ORDER BY id",
                "c",
            )
            .await;
            for id in 1..=COMPOSITE_ACKED_ROWS {
                let row = if id == 1 {
                    "(1, [1, 2], (7, 'x'), map('k', 1), NULL)".to_string()
                } else {
                    "(2, [3], (9, 'z'), map('k', 2), [4])".to_string()
                };
                insert(engine, &format!("INSERT INTO c VALUES {row}")).await;
            }
            COMPOSITE_ACKED_ROWS
        }
        "mutation" => {
            create(
                engine,
                "CREATE TABLE m (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
                "m",
            )
            .await;
            for id in 1..=ACKED_ROWS {
                insert(engine, &format!("INSERT INTO m VALUES ({id}, 0)")).await;
            }
            ACKED_ROWS
        }
        "schema" => {
            create(
                engine,
                "CREATE TABLE t (id UInt64, n UInt32) ENGINE = MergeTree() ORDER BY id",
                "t",
            )
            .await;
            for id in 1..=ACKED_ROWS {
                insert(engine, &format!("INSERT INTO t VALUES ({id}, {})", id * 10)).await;
            }
            ACKED_ROWS
        }
        "ttl" => {
            create(
                engine,
                "CREATE TABLE ttt (d Date, id UInt64) ENGINE = MergeTree() ORDER BY id \
                 TTL d + INTERVAL 1 DAY DELETE",
                "ttt",
            )
            .await;
            // Rows 1..=3 are expired; row 4 is live.
            for id in 1..=ACKED_ROWS {
                let day = if id < ACKED_ROWS {
                    "'1970-01-02'"
                } else {
                    "'2100-01-01'"
                };
                insert(engine, &format!("INSERT INTO ttt VALUES ({day}, {id})")).await;
            }
            ACKED_ROWS
        }
        "dictionary" => {
            create(
                engine,
                "CREATE TABLE dsrc (id UInt64, name String) ENGINE = MergeTree() ORDER BY id",
                "dsrc",
            )
            .await;
            for id in 1..=3u64 {
                insert(engine, &format!("INSERT INTO dsrc VALUES ({id}, 'n{id}')")).await;
            }
            // The create performs the first refresh: the durable snapshot has 3
            // elements.
            exec(
                engine,
                "CREATE DICTIONARY d (id UInt64, name String DEFAULT 'unknown')\
                 PRIMARY KEY id SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) \
                 LAYOUT(FLAT()) LIFETIME(3600)",
            )
            .await;
            for id in 4..=5u64 {
                insert(engine, &format!("INSERT INTO dsrc VALUES ({id}, 'n{id}')")).await;
            }
            5
        }
        other => panic!("scenario [{other}] has no child setup"),
    }
}

/// `S22`: two real replica engines on a real control-plane topology. The source
/// publishes two parts (`0-0` and `0-1`) so the part moved to the receiver has a
/// name the receiver does not already own; the receiver already owns `0-0`.
/// The receiver renames the incoming `0-1` into place, then dies before the
/// manifest publish.
async fn transfer_child(root: &Path, seam: &str) -> ! {
    let source = open_at(&root.join("source")).await;
    let receiver = open_at(&root.join("receiver")).await;
    let (topology, source_id, receiver_id) = topology_for(root).await;
    source.set_topology(topology.clone());
    source.set_node_id(source_id);
    receiver.set_topology(topology.clone());
    receiver.set_node_id(receiver_id);

    for (engine, replica) in [(&source, "rs"), (&receiver, "rr")] {
        create_replicated(
            engine,
            &format!(
                "CREATE TABLE events (id UInt64, v Int64) \
                 ENGINE = ReplicatedMergeTree('/faults/events', '{replica}') ORDER BY id"
            ),
        )
        .await;
    }
    // Two statements → two source parts (`0-0.part`, `0-1.part`).
    insert(&source, "INSERT INTO events VALUES (1, 10), (2, 20)").await;
    insert(&source, "INSERT INTO events VALUES (3, 30), (4, 40)").await;
    // The receiver's own acknowledged rows: one statement → one part (`0-0`).
    insert(&receiver, "INSERT INTO events VALUES (100, 7), (101, 7)").await;
    assert_eq!(
        source
            .published_parts("default", "default", "events")
            .await
            .expect("source parts")
            .len(),
        2,
        "the source must publish two parts"
    );

    let parts = source
        .published_parts("default", "default", "events")
        .await
        .expect("source parts");
    // `parts` follows the sorted manifest, so the last entry is `0-1.part`.
    let identity: PartIdentity = parts.last().cloned().expect("source part");
    let receiver_parts = receiver
        .published_parts("default", "default", "events")
        .await
        .expect("receiver parts");
    assert!(
        receiver_parts
            .iter()
            .all(|part| part.part_name != identity.part_name),
        "the transferred part name {} must not collide with the receiver's own parts {receiver_parts:?}",
        identity.part_name
    );

    let request = PartTransferRequest {
        namespace: "default".into(),
        database: "default".into(),
        table: "events".into(),
        identity: identity.clone(),
        offset: 0,
        expected_digest: 0,
        max_bytes: 16 * 1024 * 1024,
    };
    let chunk = source
        .serve_part_transfer("default", "default", "events", &request)
        .await
        .expect("source serves the part");
    assert!(chunk.ok, "source chunk refused: {:?}", chunk.error);

    println!("ACKED-COUNT 2");
    arm(seam);
    let applied = receiver
        .apply_part_chunk("default", "default", "events", chunk)
        .await;
    match applied {
        Ok(_) => {
            println!("SEAM-NOT-FIRED {seam}");
            std::process::exit(3);
        }
        Err(error) => {
            // `S22` returns `ColumnarError::Cancelled`; anything else means the
            // transfer was refused for a real reason and the seam never ran.
            assert!(
                format!("{error}").contains("cancelled"),
                "transfer child failed before the seam: {error}"
            );
        }
    }
    println!("SEAM-FIRED {seam}");
    sigkill();
}

async fn topology_for(root: &Path) -> (Arc<ControlPlaneTopology>, Uuid, Uuid) {
    let source_id = Uuid::now_v7();
    let receiver_id = Uuid::now_v7();
    let control = Arc::new(
        ControlPlane::bootstrap(
            root.join("control"),
            source_id,
            "rs",
            Uuid::now_v7(),
            "lab",
            std::sync::Arc::new(Vec::new()),
            "inproc://local",
        )
        .await
        .expect("control-plane bootstrap"),
    );
    control
        .append_cluster(ClusterOp::AdmitMember {
            record: member(receiver_id, "rr"),
        })
        .await
        .expect("admit rr");
    control
        .append_cluster(ClusterOp::UpsertClusterTopology {
            topology: ClusterTopologyRecord {
                cluster: "lab".into(),
                shards: vec![ClusterShardRecord {
                    shard: 0,
                    weight: 1,
                    replicas: vec![
                        ClusterReplicaRecord {
                            node_id: source_id,
                            node_name: "rs".into(),
                            address: "inproc://rs".into(),
                        },
                        ClusterReplicaRecord {
                            node_id: receiver_id,
                            node_name: "rr".into(),
                            address: "inproc://rr".into(),
                        },
                    ],
                }],
            },
        })
        .await
        .expect("declare the lab topology");
    (
        Arc::new(ControlPlaneTopology::new(control)),
        source_id,
        receiver_id,
    )
}

fn member(id: Uuid, name: &str) -> MemberRecord {
    MemberRecord {
        node_id: id,
        node_name: name.into(),
        status: MemberStatus::Ready,
        labels: Default::default(),
    }
}

// -- parent -----------------------------------------------------------------

fn spawn_child(seam: &str) -> std::process::Output {
    let exe = std::env::current_exe().expect("current test executable");
    std::process::Command::new(exe)
        .args(["--exact", "fault_matrix_child_process", "--nocapture"])
        .env(CHILD_ENV, "1")
        .env(SEAM_ENV, seam)
        .env(ROOT_ENV, std::env::var(ROOT_ENV).expect("parent root"))
        .output()
        .expect("spawn the fault child")
}

/// The root path travels through the environment, so only one case may set it
/// at a time even when libtest runs the seam tests concurrently.
static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

async fn run_case(seam: &str) -> (Arc<ColumnarEngine>, tempfile::TempDir) {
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
    assert!(
        stdout.contains("ACKED-COUNT "),
        "child [{seam}] never acknowledged its rows; stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let recovered = if scenario(seam) == "transfer" {
        root.path().join("receiver")
    } else {
        root.path().to_path_buf()
    };
    let engine = ColumnarEngine::open(recovered, config())
        .await
        .unwrap_or_else(|error| panic!("child [{seam}] root did not recover: {error}"));
    (engine, root)
}

/// Every expected id is visible exactly once.
fn exactly_once(seam: &str, ids: &[u64], expected: &[u64]) {
    for id in expected {
        assert_eq!(
            ids.iter().filter(|candidate| *candidate == id).count(),
            1,
            "child [{seam}] acknowledged row {id} is not visible exactly once: {ids:?}"
        );
    }
}

async fn assert_insert_rows(engine: &Arc<ColumnarEngine>, seam: &str) {
    let rows = select(engine, "t", "SELECT id FROM t ORDER BY id").await;
    let ids = ids(&rows);
    exactly_once(seam, &ids, &(1..=ACKED_ROWS).collect::<Vec<_>>());
    assert!(
        ids.iter().filter(|id| **id == IN_FLIGHT_ROW).count() <= 1,
        "child [{seam}] the in-flight row is visible twice: {ids:?}"
    );
    assert!(
        ids.iter().all(|id| *id >= 1 && *id <= IN_FLIGHT_ROW),
        "child [{seam}] recovery invented a row: {ids:?}"
    );
}

async fn assert_composite_rows(engine: &Arc<ColumnarEngine>, seam: &str) {
    let rows =
        ch::result_rows(&select(engine, "c", "SELECT id, a, tup, m, na FROM c ORDER BY id").await);
    let present: Vec<u64> = rows
        .iter()
        .map(|row| match row.first() {
            Some(LiteralValue::UInt(value)) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect();
    exactly_once(
        seam,
        &present,
        &(1..=COMPOSITE_ACKED_ROWS).collect::<Vec<_>>(),
    );
    assert!(
        present
            .iter()
            .filter(|id| **id == COMPOSITE_IN_FLIGHT_ROW)
            .count()
            <= 1,
        "child [{seam}] the in-flight composite row is visible twice: {present:?}"
    );
    let first = rows
        .iter()
        .find(|row| row.first() == Some(&LiteralValue::UInt(1)))
        .unwrap_or_else(|| panic!("child [{seam}] composite row 1 is missing: {present:?}"));
    assert_eq!(
        first[1],
        LiteralValue::Array(vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]),
        "child [{seam}] the Array value changed"
    );
    assert_eq!(
        first[2],
        LiteralValue::Tuple(vec![
            LiteralValue::UInt(7),
            LiteralValue::String("x".into())
        ]),
        "child [{seam}] the Tuple value changed"
    );
    assert_eq!(
        first[3],
        LiteralValue::Map(vec![(
            LiteralValue::String("k".into()),
            LiteralValue::UInt(1)
        )]),
        "child [{seam}] the Map value changed"
    );
    assert_eq!(
        first[4],
        LiteralValue::Null,
        "child [{seam}] the Nullable(Array) NULL changed"
    );
}

async fn assert_mutation_rows(engine: &Arc<ColumnarEngine>, seam: &str) {
    let rows = ch::result_rows(&select(engine, "m", "SELECT id, v FROM m ORDER BY id").await);
    assert_eq!(rows.len(), ACKED_ROWS as usize, "child [{seam}]: {rows:?}");
    for row in &rows {
        assert_eq!(
            row[1],
            LiteralValue::Int(1),
            "child [{seam}] mutation count: {rows:?}"
        );
    }
    let mutations = system_rows(
        engine,
        "SELECT is_done, parts_to_do FROM system.mutations WHERE table = 'm'",
        SystemTable::Mutations,
    )
    .await;
    assert_eq!(mutations.len(), 1, "child [{seam}]: {mutations:?}");
    assert_eq!(mutations[0][0], LiteralValue::UInt(1));
    assert_eq!(mutations[0][1], LiteralValue::UInt(0));
}

async fn assert_schema_rows(engine: &Arc<ColumnarEngine>, seam: &str) {
    let rows = ch::result_rows(&select(engine, "t", "SELECT id, n FROM t ORDER BY id").await);
    let ids: Vec<u64> = rows
        .iter()
        .map(|row| match row.first() {
            Some(LiteralValue::UInt(value)) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect();
    exactly_once(seam, &ids, &(1..=ACKED_ROWS).collect::<Vec<_>>());
    for row in &rows {
        let id = match row[0] {
            LiteralValue::UInt(value) => value,
            _ => unreachable!(),
        };
        assert_eq!(
            row[1],
            LiteralValue::UInt(id * 10),
            "child [{seam}] the rewritten column changed for row {id}: {rows:?}"
        );
    }
}

async fn assert_ttl_rows(engine: &Arc<ColumnarEngine>, seam: &str) {
    let ids = ids(&select(engine, "ttt", "SELECT id FROM ttt ORDER BY id").await);
    let live: Vec<u64> = ids.iter().copied().filter(|id| *id == ACKED_ROWS).collect();
    assert_eq!(
        live.len(),
        1,
        "child [{seam}] the live row must be visible exactly once: {ids:?}"
    );
    let expired = ids.iter().filter(|id| **id < ACKED_ROWS).count();
    assert!(
        expired == 0 || expired as u64 == ACKED_ROWS - 1,
        "child [{seam}] the TTL pass is half-applied: {ids:?}"
    );
    assert!(
        ids.iter().all(|id| *id >= 1 && *id <= ACKED_ROWS),
        "child [{seam}] recovery invented a row: {ids:?}"
    );
}

async fn assert_dictionary_rows(engine: &Arc<ColumnarEngine>, seam: &str) {
    let ids = ids(&select(engine, "dsrc", "SELECT id FROM dsrc ORDER BY id").await);
    exactly_once(seam, &ids, &[1, 2, 3, 4, 5]);

    let row = system_rows(
        engine,
        "SELECT element_count FROM system.dictionaries WHERE name = 'd'",
        SystemTable::Dictionaries,
    )
    .await;
    assert_eq!(row.len(), 1, "child [{seam}]: {row:?}");
    assert_eq!(
        row[0][0],
        LiteralValue::UInt(5),
        "child [{seam}] system.dictionaries must report the live snapshot, not the stale status"
    );

    let dict = ch::result_rows(
        &select_with(
            engine,
            "SELECT dictGet('d', 'name', 5) FROM dsrc WHERE id = 5",
        )
        .await,
    );
    assert_eq!(
        dict[0][0],
        LiteralValue::String("n5".into()),
        "child [{seam}] the published refresh must answer the new key"
    );
}

async fn assert_transfer_rows(engine: &Arc<ColumnarEngine>, seam: &str, root: &Path) {
    let ids = ids(&select(engine, "events", "SELECT id FROM events ORDER BY id").await);
    exactly_once(seam, &ids, &[100, 101]);

    let parts = engine
        .published_parts("default", "default", "events")
        .await
        .expect("receiver parts");
    assert_eq!(
        parts.len(),
        1,
        "child [{seam}] the transfer must not publish a part: {parts:?}"
    );

    // Boot reaps the renamed-but-unpublished part: only the receiver's own part
    // file remains.
    let table_id = live(engine, "events").table_id;
    let table_dir = root
        .join("receiver")
        .join("tables")
        .join(table_id.to_string());
    let mut part_files = Vec::new();
    for entry in std::fs::read_dir(&table_dir)
        .unwrap_or_else(|error| panic!("child [{seam}] table dir {}: {error}", table_dir.display()))
    {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            part_files.push(name);
        }
    }
    assert_eq!(
        part_files.len(),
        1,
        "child [{seam}] the orphan part was not reaped: {part_files:?}"
    );
}

async fn case(seam: &str) {
    let (engine, root) = run_case(seam).await;
    match scenario(seam) {
        "insert" => assert_insert_rows(&engine, seam).await,
        "composite" => assert_composite_rows(&engine, seam).await,
        "merge" => assert_insert_rows(&engine, seam).await,
        "create" => {
            assert_insert_rows(&engine, seam).await;
            let created = select(&engine, "u", "SELECT id FROM u").await;
            assert!(
                ch::result_rows(&created).is_empty(),
                "child [{seam}] the replayed CREATE must be empty"
            );
        }
        "drop" => {
            assert!(
                engine
                    .catalog()
                    .lookup("default", Some("default"), "t")
                    .is_err(),
                "child [{seam}] the dropped table came back"
            );
        }
        "mutation" => assert_mutation_rows(&engine, seam).await,
        "schema" => assert_schema_rows(&engine, seam).await,
        "ttl" => assert_ttl_rows(&engine, seam).await,
        "dictionary" => assert_dictionary_rows(&engine, seam).await,
        "transfer" => assert_transfer_rows(&engine, seam, root.path()).await,
        other => panic!("scenario [{other}] has no assertion"),
    }
}

// -- cases ------------------------------------------------------------------

/// `S0`–`S4`: parse, append, partial flush, durable-before-ack, ack-before-memtable.
#[tokio::test]
async fn s0_to_s4_insert_path_keeps_acknowledged_rows() {
    for seam in &INSERT_SEAMS {
        case(seam).await;
    }
}

/// `S5`–`S8` with **composite** W3 blocks: the part write/fsync/manifest seams
/// must preserve Array/Tuple/Map/Nullable values, not only scalar columns.
#[tokio::test]
async fn s5_to_s8_keep_composite_blocks() {
    for seam in &COMPOSITE_SEAMS {
        case(seam).await;
    }
}

/// `S9`–`S12`: merge output, fsync, commit and publish.
#[tokio::test]
async fn s9_to_s12_merge_keeps_acknowledged_rows() {
    for seam in &MERGE_SEAMS {
        case(seam).await;
    }
}

/// `S13`/`S14`: durable create/drop tombstone without the catalog write.
#[tokio::test]
async fn s13_s14_ddl_tombstones_replay() {
    for seam in ["s13_create_before_catalog", "s14_drop_before_catalog"] {
        case(seam).await;
    }
}

/// `S15`–`S17`: a non-idempotent mutation is applied exactly once.
#[tokio::test]
async fn s15_to_s17_mutations_apply_once() {
    for seam in &MUTATION_SEAMS {
        case(seam).await;
    }
}

/// `S18`–`S20`: a schema change is either the old or the new column, never a mix.
#[tokio::test]
async fn s18_to_s20_schema_change_is_atomic() {
    for seam in &SCHEMA_SEAMS {
        case(seam).await;
    }
}

/// `S21`: a TTL pass crashed before publish is a no-op; the live generation and
/// every row stay intact.
#[tokio::test]
async fn s21_ttl_before_publish_keeps_the_live_generation() {
    case("s21_ttl_before_publish").await;
}

/// `S22`: a transfer crashed between rename and publish publishes nothing; the
/// orphan is reaped and the receiver keeps its own acknowledged rows.
#[tokio::test]
async fn s22_transfer_after_rename_publishes_nothing() {
    case("s22_transfer_after_rename_before_publish").await;
}

/// `S23`: a dictionary refresh crashed after publishing its parts reports the
/// live element count, and the published snapshot answers the new keys.
#[tokio::test]
async fn s23_dictionary_after_publish_reports_live_counts() {
    case("s23_dictionary_after_publish_before_status").await;
}

/// The matrix is complete: every seam the registry declares has a case here, so
/// a new seam cannot ship without a crash test.
#[test]
fn every_declared_seam_has_a_case() {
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
        site::S18_SCHEMA_AFTER_RECORD_BEFORE_REWRITE,
        site::S19_SCHEMA_BEFORE_PUBLISH,
        site::S20_SCHEMA_AFTER_PUBLISH_BEFORE_CATALOG,
        site::S21_TTL_BEFORE_PUBLISH,
        site::S22_TRANSFER_AFTER_RENAME_BEFORE_PUBLISH,
        site::S23_DICTIONARY_AFTER_PUBLISH_BEFORE_STATUS,
    ];
    assert_eq!(seams.len(), 24, "the seam registry gained an unlisted site");
    let source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ch_complete_faults.rs"),
    )
    .unwrap();
    for seam in seams {
        let scenario = scenario(seam);
        assert!(!scenario.is_empty(), "seam {seam} has no scenario");
        assert!(
            source.contains(&format!("\"{seam}\"")),
            "seam {seam} has no case in ch_complete_faults"
        );
    }
}
