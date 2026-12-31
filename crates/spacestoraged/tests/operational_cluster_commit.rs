//! The three-process commit matrix (030).
//!
//! Nine cases, one failure per named surface. Every case is `#[ignore]`d in
//! phase 0 and un-ignored by the phase that makes it pass; the ignore reason
//! names that phase, and that phase rewrites the reason when it un-ignores the
//! case. The common shape is `quickstart.md` §2:
//!
//! 1. boot three daemons through `support/cluster.rs`,
//! 2. write at the level the client asks for (`TWO` for a write),
//! 3. `SIGKILL` the process that accepted the write,
//! 4. read the value at `QUORUM` on a survivor **before** any restart,
//! 5. restart the killed process, `wait_ready`, read again.
//!
//! Steps 3–4 are the acceptance pair: a survivor serving what the acceptor
//! acknowledged is SC-001, and it fails on today's code because the write is
//! local-only until the owning phase converts the surface.
//!
//! Run: `cargo test -p spacestoraged --test operational_cluster_commit`

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use support::cassandra::{CONSISTENCY_ONE, CONSISTENCY_QUORUM, CqlClient};
use support::cluster::{
    Cluster, CommitFailpointGate, NodePlan, boot_two_eligible, roster_members,
};
use support::redis;
use support::s3;
use support::webdav;
use support::mongodb;
use bson::{Bson, doc};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Shared idempotency token for operational replay tests (phase 9 / SC-003).
const IDEM_HEX: &str = "00112233445566778899aabbccddeeff";

// ---------------------------------------------------------------------------
// Phase 2 — one commit, two replica attempts, a lost second ack
// ---------------------------------------------------------------------------

#[test]
fn lost_second_ack() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    // RF 3, one quorum domain, write at TWO: two durable acknowledgements are
    // owed. The write returns `Ok`, so the commit is the accepting process'
    // truth; the sibling that produced the second ack is then `SIGKILL`ed, so
    // its acknowledgement is lost after the commit already returned.
    let writer = 0usize;
    let second_ack = 1usize;
    let survivor = 2usize;
    redis::set_with_consistency_and_token(
        cluster.redis_addr(writer),
        "probe",
        "one",
        "two",
        Some(IDEM_HEX),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET probe at TWO: {e}")));
    cluster.sigkill(second_ack);

    // The value the client was told is committed is readable at QUORUM on the
    // survivor, with no restart involved: the lost ack must not roll it back.
    wait_for_quorum_read(&mut cluster, survivor, "probe", "one");
    // The accepting process still holds it too, so the write was not local-only.
    wait_for_quorum_read(&mut cluster, writer, "probe", "one");

    // A restart of the killed replica must not resurrect a different version or
    // erase the committed one: no rollback after recovery either.
    cluster.restart(second_ack);
    cluster.wait_ready(second_ack);
    wait_for_quorum_read(&mut cluster, second_ack, "probe", "one");
    wait_for_quorum_read(&mut cluster, survivor, "probe", "one");
    // T091 / SC-003: same-token retry after a lost replica ack must not append again.
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    let lines_before = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([112, 114, 111, 98, 101]),
    );
    assert_eq!(lines_before.len(), 1, "initial TWO commit: {lines_before:?}");
    let op_before = lines_before[0]["op_id"].as_str().unwrap().to_string();
    redis::set_with_consistency_and_token(
        cluster.redis_addr(survivor),
        "probe",
        "one",
        "two",
        Some(IDEM_HEX),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("same-token retry on survivor: {e}")));
    let lines_after = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([112, 114, 111, 98, 101]),
    );
    assert_eq!(
        lines_after.len(),
        1,
        "idempotent replay must not grow the version log: {lines_after:?}"
    );
    assert_eq!(
        lines_after[0]["op_id"].as_str().unwrap(),
        op_before.as_str(),
        "replay must return the original op_id"
    );
}

// ---------------------------------------------------------------------------
// Phase 3 — a container identity with no committed placement
// ---------------------------------------------------------------------------

// Definition and placement are one committed fold (`UpsertContainer`), so no
// process operation can leave a committed definition without a placement row.
// The process-level `PlacementUnsatisfiable` refusal is exercised through the
// create commit when no initial replica list can be chosen; the missing-row
// `pin_replicas` arm is covered by the node unit test
// `placement_unsatisfiable_performs_zero_dials`.
#[test]
fn placement_unsatisfiable() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, _ids) = boot_two_eligible(root.path(), "cc");
    let admin = cluster.admin(0);
    // A commit against an identity that cannot receive a placement row must be
    // refused by name, with no fallback `SetReplicaList` or `UpsertContainer`
    // written for it.
    let commit_index_before = admin.commit_index();
    let log_before = cluster.raft_log_text(0);
    let reply = admin
        .try_console_create("demo", "redis", "kv")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(reply.status, 422, "create refusal: {}", reply.text());
    let body = reply.json();
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("placement_unsatisfiable"),
        "refusal must name PlacementUnsatisfiable: {body}"
    );
    assert_eq!(
        admin.commit_index(),
        commit_index_before,
        "a refused placement commit appends no Raft entry"
    );
    let log_after = cluster.raft_log_text(0);
    assert_eq!(log_after, log_before, "Raft log must gain no fallback row");
    assert!(!log_after.contains("set_replica_list"));
    assert!(!log_after.contains("upsert_container"));
    assert!(
        admin.replica_drain_status("demo", "redis").is_err(),
        "no fallback placement row may be written"
    );
}

// ---------------------------------------------------------------------------
// Phase 4 — Redis (SC-001 for the key/value surface)
// ---------------------------------------------------------------------------

#[test]
fn three_process_redis() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    let writer = 0usize;
    let survivor = 1usize;
    let third = 2usize;
    let members = roster_members(&cluster.admin(writer).membership());
    let id_of = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, id, _)| id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    let silent_after_kill = [id_of(cluster.name(writer)), id_of(cluster.name(third))];

    redis::set_with_consistency(cluster.redis_addr(writer), "probe", "one", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET probe at TWO: {e}")));

    // Kill the process that accepted the write: a survivor must already hold it.
    cluster.sigkill(writer);

    wait_for_quorum_read(&mut cluster, survivor, "probe", "one");

    // Negative half: leave only one process alive and attempt a write at TWO.
    // It must be refused by name (level, counted acks, silent peers) and never
    // become readable as if it had committed locally.
    cluster.sigkill(third);
    let refused =
        redis::set_with_consistency(cluster.redis_addr(survivor), "refused", "never", "two")
            .expect_err("SET at TWO with two dead peers must be refused");
    for needle in [
        "quorum_miss",
        "level",
        "two",
        "required",
        "2",
        "durable_acks",
        "1",
        "misses",
    ] {
        assert!(
            refused.contains(needle),
            "refused SET error must name {needle:?}, got: {refused}"
        );
    }
    for peer in &silent_after_kill {
        assert!(
            refused.contains(peer),
            "refused SET error must name silent peer {peer}, got: {refused}"
        );
    }
    match redis::get_with_consistency(cluster.redis_addr(survivor), "refused", "one") {
        Ok(None) => {}
        other => cluster.panic_with_logs(&format!(
            "refused key must not be readable as committed, got {other:?}"
        )),
    }

    // The restart must not resurrect a local-only value as if it were committed.
    cluster.restart(writer);
    cluster.wait_ready(writer);
    wait_for_quorum_read(&mut cluster, writer, "probe", "one");
    wait_for_local_absent(&mut cluster, writer, "refused");
    // Bring the third process back so the cluster is left whole for Drop.
    cluster.restart(third);
    cluster.wait_ready(third);
}

#[test]
fn memory_mode() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "redis", "kv", Some("memory"), &[0, 1, 2]);

    let writer = 0usize;
    redis::set_with_consistency(cluster.redis_addr(writer), "memkey", "memval", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("memory SET at TWO: {e}")));
    match redis::get_with_consistency(cluster.redis_addr(writer), "memkey", "one") {
        Ok(Some(value)) if value == "memval" => {}
        other => cluster.panic_with_logs(&format!(
            "memory container must serve its acknowledged value: {other:?}"
        )),
    }

    // Memory rows are not crash-durable: restarting the acceptor drops them
    // unless the client repopulates the key.
    cluster.sigkill(writer);
    cluster.restart(writer);
    cluster.wait_ready(writer);
    wait_for_local_absent(&mut cluster, writer, "memkey");
    redis::set_with_consistency(cluster.redis_addr(writer), "memkey", "repopulated", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("memory SET repopulate: {e}")));
    match redis::get_with_consistency(cluster.redis_addr(writer), "memkey", "one") {
        Ok(Some(value)) if value == "repopulated" => {}
        other => cluster.panic_with_logs(&format!(
            "memory key must be readable once repopulated: {other:?}"
        )),
    }
}

/// Non-`SET` writers must commit the canonical encoded entry through the same
/// path: after the acceptor is killed, one survivor still holds the mutation.
#[test]
fn lpush_writer_replicates_encoded_entry() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    redis::lpush(cluster.redis_addr(writer), "listkey", "one")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("LPUSH at TWO: {e}")));
    cluster.sigkill(writer);
    wait_for_any_survivor(&mut cluster, "LPUSH", "one", |addr| {
        redis::lindex(addr, "listkey", "0")
    });
}

#[test]
fn hset_writer_replicates_encoded_entry() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    redis::hset(cluster.redis_addr(writer), "hashkey", "field", "hashval")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("HSET at TWO: {e}")));
    cluster.sigkill(writer);
    wait_for_any_survivor(&mut cluster, "HSET", "hashval", |addr| {
        redis::hget(addr, "hashkey", "field")
    });
}

#[test]
fn zadd_writer_replicates_encoded_entry() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    redis::zadd(cluster.redis_addr(writer), "zsetkey", "1.5", "member")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("ZADD at TWO: {e}")));
    cluster.sigkill(writer);
    wait_for_any_survivor(&mut cluster, "ZADD", "1.5", |addr| {
        redis::zscore(addr, "zsetkey", "member")
    });
}

#[test]
fn expire_writer_replicates_encoded_entry() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    redis::set(cluster.redis_addr(writer), "expkey", "value")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET expkey: {e}")));
    assert_eq!(
        redis::expire(cluster.redis_addr(writer), "expkey", "600")
            .unwrap_or_else(|e| cluster.panic_with_logs(&format!("EXPIRE at TWO: {e}"))),
        1,
        "EXPIRE must update the existing key"
    );
    let deadline = redis::expiretime(cluster.redis_addr(writer), "expkey")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("EXPIRETIME on writer: {e}")));
    assert!(deadline > 0, "EXPIRE must record an absolute deadline");
    cluster.sigkill(writer);
    wait_for_any_survivor(&mut cluster, "EXPIRE", &deadline.to_string(), |addr| {
        redis::expiretime(addr, "expkey").map(|at| (at > 0).then(|| at.to_string()))
    });
}

// ---------------------------------------------------------------------------
// Phase 5 — PostgreSQL document rows
// ---------------------------------------------------------------------------

use support::postgresql::{PgClient, PgQueryResult};

fn version_lines(cluster: &Cluster, node: usize) -> Vec<serde_json::Value> {
    let path = cluster
        .data_dir(node)
        .join("replication")
        .join("versions.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect()
}

fn pg_ok(result: PgQueryResult, context: &str) -> PgQueryResult {
    assert!(
        result.error.is_none(),
        "{context} must succeed, got: {}",
        result.error_text()
    );
    result
}

fn pg_select_row(
    cluster: &mut Cluster,
    node: usize,
    sql: &str,
    expected: &[&str],
) -> PgQueryResult {
    let expected: Vec<Option<String>> = expected.iter().map(|v| Some((*v).to_string())).collect();
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        match PgClient::connect(cluster.postgresql_addr(node)) {
            Ok(mut client) => {
                let set = client.query("SET LOCAL spacestorage.read_consistency = 'quorum'");
                match set {
                    Ok(result) if result.error.is_none() => {}
                    Ok(result) => last = format!("SET failed: {}", result.error_text()),
                    Err(error) => {
                        last = format!("SET error: {error}");
                        if Instant::now() > deadline {
                            cluster.panic_with_logs(&format!(
                                "{} must accept the read setting: {last}",
                                cluster.name(node)
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(200));
                        continue;
                    }
                }
                match client.query(sql) {
                    Ok(result)
                        if result.error.is_none() && result.rows == vec![expected.clone()] =>
                    {
                        return result;
                    }
                    Ok(result) if result.error.is_none() => {
                        last = format!("rows {:?}", result.rows);
                    }
                    Ok(result) => last = result.error_text(),
                    Err(error) => last = error,
                }
            }
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} must QUORUM-read {sql} from the committed row: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn three_process_postgresql() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);

    let writer = 0usize;
    let survivor = 1usize;

    let mut client = PgClient::connect(cluster.postgresql_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg connect: {e}")));
    let inserted = client
        .query("INSERT INTO t VALUES ('1', 'a')")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg INSERT: {e}")));
    let inserted = pg_ok(inserted, "INSERT into committed demo.t");
    assert_eq!(
        inserted.tag, "INSERT 0 1",
        "INSERT acknowledges only after commit"
    );

    // The accepting process' version log holds the committed row at ack time.
    let table_id = spacestorage_types::container_id_for("demo", "t").to_string();
    let lines = version_lines(&cluster, writer);
    assert!(
        lines.iter().any(|line| {
            line["container_id"].as_str() == Some(table_id.as_str())
                && line["key"] == serde_json::json!([49])
                && line["tombstone"] == serde_json::json!(false)
        }),
        "INSERT 0 1 must be emitted only after the row commit landed: {lines:?}"
    );

    // Kill the accepting process; a survivor must serve the row at QUORUM.
    cluster.sigkill(writer);
    let selected = pg_select_row(
        &mut cluster,
        survivor,
        "SELECT * FROM t WHERE id = '1'",
        &["1", "a"],
    );
    assert_eq!(selected.columns, vec!["id".to_string(), "v".to_string()]);

    // Restart the killed process and read the committed row there too.
    cluster.restart(writer);
    cluster.wait_ready(writer);
    pg_select_row(
        &mut cluster,
        writer,
        "SELECT * FROM t WHERE id = '1'",
        &["1", "a"],
    );
}

struct FailingSecondCommit {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl spacestorage_commit::CommitService for FailingSecondCommit {
    async fn commit(
        &self,
        req: spacestorage_commit::CommitRequest,
    ) -> Result<spacestorage_commit::Committed, spacestorage_commit::CommitError> {
        use std::sync::atomic::Ordering;
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 {
            return Err(spacestorage_commit::CommitError::QuorumMiss {
                level: spacestorage_commit::QuorumLevel::Two,
                required: 2,
                durable_acks: 1,
                non_durable_acks: 0,
                misses: vec![uuid::Uuid::from_u128(7)],
                attempts: 2,
            });
        }
        let tombstone = matches!(req.mutation, spacestorage_commit::Mutation::Delete);
        Ok(spacestorage_commit::Committed {
            container_id: spacestorage_types::container_id_for(&req.namespace, &req.container),
            key: req.key,
            version: spacestorage_commit::CommittedVersion {
                op_id: uuid::Uuid::from_u128(1),
                hlc: spacestorage_commit::HlcStamp {
                    domain_id: "lab".into(),
                    physical_micros: 1,
                    logical: 0,
                    node_id: uuid::Uuid::from_u128(1),
                },
                tombstone,
                token: req.idempotency,
            },
            durable_acks: 1,
            required: 1,
            non_durable_acks: 0,
            applied_level: spacestorage_commit::QuorumLevel::One,
            crash_durable: true,
            interim: spacestorage_commit::Interim::None,
            idempotent_replay: false,
            attempts: 1,
        })
    }

    async fn read_point(
        &self,
        _req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, spacestorage_commit::CommitError> {
        Err(spacestorage_commit::CommitError::ContainerNotFound)
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<spacestorage_commit::ReplicaView, spacestorage_commit::CommitError> {
        Err(spacestorage_commit::CommitError::ContainerNotFound)
    }

    async fn create_container(
        &self,
        _def: spacestorage_types::ContainerDefinitionRecord,
    ) -> Result<spacestorage_types::ContainerId, spacestorage_commit::CommitError> {
        Err(spacestorage_commit::CommitError::ContainerNotCommitted)
    }

    async fn drop_container(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<(), spacestorage_commit::CommitError> {
        Err(spacestorage_commit::CommitError::ContainerNotCommitted)
    }
}

#[test]
fn postgresql_multi_row_commits_per_row() {
    use spacestorage_query::{
        CancelToken, LogicalRequest, PlannerEngine, QueryEngine, QueryOptions,
    };
    use spacestorage_types::{
        ContainerCatalog, ContainerSchema, Field, L3Model, StorageModeChoice, ValueDomain,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};

    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);
    let writer = 0usize;
    let table_id = spacestorage_types::container_id_for("demo", "t").to_string();

    let mut client = PgClient::connect(cluster.postgresql_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg connect: {e}")));
    let inserted = client
        .query("INSERT INTO t VALUES ('1', 'a'), ('2', 'b')")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg multi INSERT: {e}")));
    let inserted = pg_ok(inserted, "multi-row INSERT");
    assert_eq!(inserted.tag, "INSERT 0 2", "acknowledges after all rows");
    let key_rows = |lines: &[serde_json::Value]| -> usize {
        lines
            .iter()
            .filter(|line| {
                line["container_id"].as_str() == Some(table_id.as_str())
                    && (line["key"] == serde_json::json!([49])
                        || line["key"] == serde_json::json!([50]))
                    && line["tombstone"] == serde_json::json!(false)
            })
            .count()
    };
    let after_insert = version_lines(&cluster, writer);
    let count_after_insert = key_rows(&after_insert);
    assert_eq!(
        count_after_insert, 2,
        "multi-row INSERT commits once per row: {after_insert:?}"
    );

    let updated = client
        .query("UPDATE t SET v = 'c'")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg multi UPDATE: {e}")));
    let updated = pg_ok(updated, "multi-row UPDATE");
    assert_eq!(updated.tag, "UPDATE 2", "acknowledges after all rows");
    let after_update = version_lines(&cluster, writer);
    let count_after_update = key_rows(&after_update);
    assert_eq!(
        count_after_update - count_after_insert,
        2,
        "multi-row UPDATE commits once per row: {after_update:?}"
    );

    // Failure on row N: row 1 commits and projects, row 2 fails, and the error
    // names the partial result with no cross-row atomicity claimed.
    let schema = ContainerSchema {
        fields: vec![
            Field {
                name: "id".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            },
            Field {
                name: "v".into(),
                domain: ValueDomain::Utf8,
                nullable: true,
            },
        ],
    };
    let mut catalog = ContainerCatalog::new();
    let container_id = catalog
        .create(
            "demo",
            "t",
            L3Model::RelationalTable,
            false,
            Some(schema),
            StorageModeChoice::Persistent,
        )
        .expect("persistent table");
    let catalog = Arc::new(RwLock::new(catalog));
    let commit = Arc::new(FailingSecondCommit {
        calls: AtomicUsize::new(0),
    });
    let engine = PlannerEngine::new(Arc::clone(&catalog)).with_commit(commit.clone());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let result = runtime.block_on(async {
        engine
            .execute(
                "demo",
                "partial-session",
                "postgresql",
                LogicalRequest::AdHocSql {
                    sql: "INSERT INTO t VALUES ('1', 'a'), ('2', 'b')".into(),
                },
                QueryOptions::default(),
                CancelToken::new(),
            )
            .await
    });
    let error = result.expect_err("row 2 commit failure must fail the statement");
    let text = error.to_string();
    assert!(
        text.contains("quorum_miss"),
        "error must name quorum_miss: {text}"
    );
    assert!(
        text.contains("partial_rows:1"),
        "error must report the partial row count: {text}"
    );
    assert_eq!(
        commit.calls.load(Ordering::SeqCst),
        2,
        "the INSERT attempts a commit for each row"
    );
    let cat = catalog.read().expect("catalog");
    assert!(
        cat.get(container_id, "1").expect("row map").is_some(),
        "row 1 must be projected after its commit"
    );
    assert!(
        cat.get(container_id, "2").expect("row map").is_none(),
        "failed row 2 must not be projected"
    );
}

#[test]
fn postgresql_quorum_read_returns_named_error_when_one_of_three_alive() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);

    let writer = 0usize;
    let mut client = PgClient::connect(cluster.postgresql_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg connect: {e}")));
    let inserted = client
        .query("INSERT INTO t VALUES ('1', 'a')")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg INSERT: {e}")));
    pg_ok(inserted, "INSERT before read-level case");

    // Kill two of three processes: only the writer (which holds local bytes) is alive.
    cluster.sigkill(1);
    cluster.sigkill(2);
    let set = client
        .query("SET LOCAL spacestorage.read_consistency = 'quorum'")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg SET: {e}")));
    let set = pg_ok(set, "SET LOCAL read consistency");
    assert_eq!(set.tag, "SET");

    let selected = client
        .query("SELECT * FROM t WHERE id = '1'")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg QUORUM SELECT: {e}")));
    let error = selected.error.as_ref().unwrap_or_else(|| {
        cluster.panic_with_logs("QUORUM read with one of three alive must fail")
    });
    for needle in ["quorum_miss", "level:quorum", "required:2"] {
        assert!(
            error.message.contains(needle),
            "quorum read error must name {needle:?}: {} {}",
            error.sqlstate,
            error.message
        );
    }
    assert!(
        selected.rows.is_empty(),
        "a refused QUORUM read must not return local bytes: {:?}",
        selected.rows
    );

    // Existing isolation refusal is unchanged.
    let serializable = client
        .query("BEGIN ISOLATION LEVEL SERIALIZABLE")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg BEGIN SERIALIZABLE: {e}")));
    let serializable_error = serializable
        .error
        .as_ref()
        .unwrap_or_else(|| cluster.panic_with_logs("SERIALIZABLE must remain refused"));
    assert_eq!(
        serializable_error.sqlstate, "0A000",
        "SERIALIZABLE stays the existing 0A000 refusal: {}",
        serializable_error.message
    );

    cluster.restart(1);
    cluster.wait_ready(1);
    cluster.restart(2);
    cluster.wait_ready(2);
}

// ---------------------------------------------------------------------------
// Phase 6 — Cassandra
// ---------------------------------------------------------------------------

#[test]
fn three_process_cassandra() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);

    let writer = 0usize;
    let survivor = 1usize;

    let mut client = CqlClient::connect(cluster.cassandra_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql connect: {e}")));
    for ddl in [
        "CREATE KEYSPACE IF NOT EXISTS demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}",
        "CREATE TABLE IF NOT EXISTS demo.t (id text PRIMARY KEY, v text)",
    ] {
        client
            .query(ddl, CONSISTENCY_QUORUM)
            .unwrap_or_else(|e| cluster.panic_with_logs(&format!("ddl `{ddl}`: {e}")));
    }
    let inserted = client
        .query(
            "INSERT INTO demo.t (id, v) VALUES ('1', 'a')",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("INSERT: {e}")));
    assert_eq!(inserted.kind, "void", "INSERT acknowledges only after commit");
    cql_select_row_with_level(
        &mut cluster,
        writer,
        "SELECT id, v FROM demo.t WHERE id = '1'",
        &[Some("1".into()), Some("a".into())],
        CONSISTENCY_ONE,
    );

    cluster.sigkill(writer);
    cql_ensure_schema(&mut cluster, survivor);

    cql_select_row(
        &mut cluster,
        survivor,
        "SELECT id, v FROM demo.t WHERE id = '1'",
        &[Some("1".into()), Some("a".into())],
    );

    cluster.restart(writer);
    cluster.wait_ready(writer);
    cql_ensure_schema(&mut cluster, writer);
    cql_select_row(
        &mut cluster,
        writer,
        "SELECT id, v FROM demo.t WHERE id = '1'",
        &[Some("1".into()), Some("a".into())],
    );
}

/// Non-`demo` CQL tables use the same committed identity as row writes (`030` T135 / T129).
#[test]
fn three_process_cassandra_committed_user_keyspace() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    let writer = 0usize;
    let survivor = 1usize;

    let mut client = CqlClient::connect(cluster.cassandra_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql connect: {e}")));
    for ddl in [
        "CREATE KEYSPACE analytics WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}",
        "CREATE TABLE analytics.events (id text PRIMARY KEY, v text)",
    ] {
        client
            .query(ddl, CONSISTENCY_QUORUM)
            .unwrap_or_else(|e| cluster.panic_with_logs(&format!("ddl `{ddl}`: {e}")));
    }
    let inserted = client
        .query(
            "INSERT INTO analytics.events (id, v) VALUES ('e1', 'live')",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("INSERT: {e}")));
    assert_eq!(inserted.kind, "void", "INSERT acknowledges only after commit");

    cluster.sigkill(writer);
    cql_select_row(
        &mut cluster,
        survivor,
        "SELECT id, v FROM analytics.events WHERE id = 'e1'",
        &[Some("e1".into()), Some("live".into())],
    );
}

#[test]
fn cassandra_two_coordinator_lwt_race() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);

    for node in [0usize, 1usize, 2usize] {
        cql_ensure_schema(&mut cluster, node);
    }

    let mut seq0 = CqlClient::connect(cluster.cassandra_addr(0))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql seq: {e}")));
    seq0
        .query(
            "INSERT INTO demo.t (id, v) VALUES ('serial', '1')",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("seed insert: {e}")));
    cql_select_row(
        &mut cluster,
        1,
        "SELECT id, v FROM demo.t WHERE id = 'serial'",
        &[Some("serial".into()), Some("1".into())],
    );

    let mut seq1 = CqlClient::connect(cluster.cassandra_addr(1))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql cross: {e}")));
    let cross = seq1
        .query(
            "INSERT INTO demo.t (id, v) VALUES ('serial', 'z') IF NOT EXISTS",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cross if not exists: {e}")));
    assert!(
        !cql_applied_flag(&cross),
        "coordinator 1 must see coordinator 0's row and return [applied]=false"
    );

    cassandra_barrier_lwt_race_rounds(&mut cluster, 6);
}

/// Version-log key bytes for `encode_partition_key` on `demo.t` (single `text` PK).
fn cassandra_text_partition_key_json(id: &str) -> serde_json::Value {
    let payload = id.as_bytes();
    let mut key = (payload.len() as u32).to_be_bytes().to_vec();
    key.extend_from_slice(payload);
    serde_json::Value::Array(
        key.iter()
            .map(|byte| serde_json::json!(*byte))
            .collect(),
    )
}

/// Parallel coordinators release a barrier together; each round uses a fresh key.
fn cassandra_barrier_lwt_race_rounds(cluster: &mut Cluster, rounds: usize) {
    let table_id = spacestorage_types::container_id_for("demo", "t").to_string();
    let addr_a = cluster.cassandra_addr(0);
    let addr_b = cluster.cassandra_addr(1);

    for round in 0..rounds {
        let race_key = format!("barrier{round}");
        let sql = format!(
            "INSERT INTO demo.t (id, v) VALUES ('{race_key}', 'x') IF NOT EXISTS"
        );
        let partition_key = cassandra_text_partition_key_json(&race_key);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let race = std::thread::scope(|scope| {
            let sql_a = sql.clone();
            let sql_b = sql.clone();
            let gate = Arc::clone(&barrier);
            let handle_a = scope.spawn(move || {
                let mut client_a =
                    CqlClient::connect(addr_a).map_err(|e| format!("cql coordinator a: {e}"))?;
                gate.wait();
                client_a
                    .query(&sql_a, CONSISTENCY_QUORUM)
                    .map_err(|e| format!("insert coordinator a: {e}"))
            });
            let gate = Arc::clone(&barrier);
            let handle_b = scope.spawn(move || {
                let mut client_b =
                    CqlClient::connect(addr_b).map_err(|e| format!("cql coordinator b: {e}"))?;
                gate.wait();
                client_b
                    .query(&sql_b, CONSISTENCY_QUORUM)
                    .map_err(|e| format!("insert coordinator b: {e}"))
            });
            barrier.wait();
            let result_a = handle_a.join().expect("thread a");
            let result_b = handle_b.join().expect("thread b");
            (result_a, result_b)
        });
        let (result_a, result_b) = match race {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => cluster.panic_with_logs(&e),
        };
        let applied = [cql_applied_flag(&result_a), cql_applied_flag(&result_b)];
        assert_eq!(
            applied.iter().filter(|v| **v).count(),
            1,
            "round {round} must have exactly one [applied]=true, got {applied:?}"
        );
        assert_eq!(
            applied.iter().filter(|v| !**v).count(),
            1,
            "round {round} must have exactly one [applied]=false, got {applied:?}"
        );

        let mut op_ids = BTreeSet::new();
        for node in 0..3 {
            cql_select_row_with_level(
                cluster,
                node,
                &format!("SELECT id, v FROM demo.t WHERE id = '{race_key}'"),
                &[Some(race_key.clone().into()), Some("x".into())],
                CONSISTENCY_QUORUM,
            );
            let lines =
                version_lines_for_key(cluster, node, &table_id, partition_key.clone());
            assert_eq!(
                lines.len(),
                1,
                "node {node} must hold one committed version for round {round}: {lines:?}"
            );
            op_ids.insert(
                lines[0]["op_id"]
                    .as_str()
                    .expect("op_id")
                    .to_string(),
            );
        }
        assert_eq!(
            op_ids.len(),
            1,
            "all replicas must converge on one op_id for round {round}"
        );
    }
}

#[test]
fn cassandra_restart_recovers_from_committed_version_log() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);
    let writer = 0usize;

    cql_ensure_schema(&mut cluster, writer);
    let mut client = CqlClient::connect(cluster.cassandra_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql connect: {e}")));
    client
        .query(
            "INSERT INTO demo.t (id, v) VALUES ('wal-free', 'from-log')",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("INSERT: {e}")));

    let table_id = spacestorage_types::container_id_for("demo", "t").to_string();
    let lines = version_lines(&cluster, writer);
    assert!(
        lines.iter().any(|line| {
            line["container_id"].as_str() == Some(table_id.as_str())
                && line["tombstone"] == serde_json::json!(false)
        }),
        "version log must hold the committed row before restart: {lines:?}"
    );

    // Committed rows live in the version log; strip any private WAL segments so
    // restart cannot restore the row from the demoted log alone.
    cluster.sigkill(writer);
    best_effort_truncate_cassandra_private_wal(&cluster, writer);

    cluster.restart(writer);
    cluster.wait_ready(writer);
    cql_ensure_schema(&mut cluster, writer);
    cql_select_row(
        &mut cluster,
        writer,
        "SELECT id, v FROM demo.t WHERE id = 'wal-free'",
        &[Some("wal-free".into()), Some("from-log".into())],
    );
}

fn best_effort_truncate_cassandra_private_wal(cluster: &Cluster, node: usize) {
    let dir = cluster.data_dir(node).join("cassandra");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|x| x.to_str()) == Some("wal") {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn cql_bool_cell(cell: &str) -> bool {
    cell.as_bytes().first().copied().unwrap_or(0) != 0 || cell.eq_ignore_ascii_case("true")
}

fn cql_applied_flag(result: &support::cassandra::CqlResult) -> bool {
    let cell = result
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|value| value.as_deref());
    let flag = cell
        .and_then(|bytes| bytes.as_bytes().first().copied())
        .or_else(|| {
            cell.map(|s| u8::from(s.eq_ignore_ascii_case("true")))
        })
        .unwrap_or(0);
    flag != 0
}

fn cql_ensure_schema(cluster: &mut Cluster, node: usize) {
    let mut client = CqlClient::connect(cluster.cassandra_addr(node))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql schema connect: {e}")));
    for ddl in [
        "CREATE KEYSPACE IF NOT EXISTS demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}",
        "CREATE TABLE IF NOT EXISTS demo.t (id text PRIMARY KEY, v text)",
    ] {
        client
            .query(ddl, CONSISTENCY_QUORUM)
            .unwrap_or_else(|e| cluster.panic_with_logs(&format!("schema ddl on {}: {e}", cluster.name(node))));
    }
}

fn cql_select_row(
    cluster: &mut Cluster,
    node: usize,
    cql: &str,
    expected: &[Option<String>],
) {
    cql_select_row_with_level(cluster, node, cql, expected, CONSISTENCY_QUORUM);
}

fn cql_select_row_with_level(
    cluster: &mut Cluster,
    node: usize,
    cql: &str,
    expected: &[Option<String>],
    consistency: u16,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = String::new();
    loop {
        match CqlClient::connect(cluster.cassandra_addr(node)) {
            Ok(mut client) => match client.query(cql, consistency) {
                Ok(result) if result.rows == vec![expected.to_vec()] => return,
                Ok(result) => last = format!("rows {:?}", result.rows),
                Err(error) => last = error,
            },
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} must QUORUM-read `{cql}` from committed rows: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------
// Phase 9 — idempotency token replay and conflict (SC-003)
// ---------------------------------------------------------------------------

fn version_lines_for_key(
    cluster: &Cluster,
    node: usize,
    container_id: &str,
    key: serde_json::Value,
) -> Vec<serde_json::Value> {
    version_lines(cluster, node)
        .into_iter()
        .filter(|line| {
            line["container_id"].as_str() == Some(container_id)
                && line["key"] == key
                && line["tombstone"] == serde_json::json!(false)
        })
        .collect()
}

#[test]
fn idempotency_retry_and_conflict_on_redis_s3_and_postgresql() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let token = IDEM_HEX;

    // Fresh data dirs per section: reusing one root leaves cc-{a,b,c} raft state
    // from the prior cluster and breaks container projection.
    let redis_root = tempfile::tempdir().expect("redis cluster root");
    let mut cluster = boot_three(&redis_root);
    let writer = 0usize;
  let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    redis::set_with_consistency_and_token(
        cluster.redis_addr(writer),
        "idem",
        "one",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET idem: {e}")));
    let lines_after_first = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([105, 100, 101, 109]),
    );
    assert_eq!(lines_after_first.len(), 1, "first commit appends one line");
    let first_op = lines_after_first[0]["op_id"]
        .as_str()
        .expect("op_id")
        .to_string();
    redis::set_with_consistency_and_token(
        cluster.redis_addr(writer),
        "idem",
        "one",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET idem retry: {e}")));
    let lines_after_retry = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([105, 100, 101, 109]),
    );
    assert_eq!(
        lines_after_retry.len(),
        1,
        "same-token replay must not grow the version log: {lines_after_retry:?}"
    );
    assert_eq!(
        lines_after_retry[0]["op_id"].as_str(),
        Some(first_op.as_str()),
        "replay must return the original op_id"
    );
    let conflict =
        redis::set_with_consistency_and_token(
            cluster.redis_addr(writer),
            "idem",
            "two",
            "two",
            Some(token),
        )
        .expect_err("different bytes with same token must fail");
    assert!(
        conflict.contains("idempotency_conflict"),
        "different bytes with same token: {conflict}"
    );
    assert_eq!(
        redis::get_with_consistency(cluster.redis_addr(writer), "idem", "one")
            .unwrap()
            .as_deref(),
        Some("one"),
        "stored bytes must be unchanged after conflict"
    );

    // S3
    let s3_root = tempfile::tempdir().expect("s3 cluster root");
    let mut cluster = boot_three_objects(&s3_root);
    let obj_id = spacestorage_types::container_id_for("demo", "obj").to_string();
    let put = s3::put_object_with_idempotency(
        cluster.s3_addr(writer),
        "obj",
        "tok",
        b"alpha",
        "TWO",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("S3 PUT: {e}")));
    assert_eq!(put.status, 200, "S3 PUT body={:?}", put.body());
    let s3_key = serde_json::json!([116, 111, 107]);
    let s3_lines = version_lines_for_key(&cluster, writer, &obj_id, s3_key.clone());
    assert_eq!(s3_lines.len(), 1);
    let s3_op = s3_lines[0]["op_id"].as_str().unwrap().to_string();
    let retry = s3::put_object_with_idempotency(
        cluster.s3_addr(writer),
        "obj",
        "tok",
        b"alpha",
        "TWO",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("S3 retry: {e}")));
    assert_eq!(retry.status, 200);
    let s3_retry_lines = version_lines_for_key(&cluster, writer, &obj_id, s3_key.clone());
    assert_eq!(s3_retry_lines.len(), 1);
    assert_eq!(s3_retry_lines[0]["op_id"].as_str(), Some(s3_op.as_str()));
    let bad = s3::put_object_with_idempotency(
        cluster.s3_addr(writer),
        "obj",
        "tok",
        b"beta",
        "TWO",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("S3 conflict: {e}")));
    assert!(
        bad.status == 409
            || bad.status == 400 && bad.body().windows(20).any(|w| w == b"idempotency_conflict"),
        "status={} body={:?}",
        bad.status,
        bad.body()
    );

    // PostgreSQL
    let pg_root = tempfile::tempdir().expect("pg cluster root");
    let mut cluster = boot_three_bare(&pg_root);
    cluster.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);
    let table_id = spacestorage_types::container_id_for("demo", "t").to_string();
    let mut client = PgClient::connect(cluster.postgresql_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg connect: {e}")));
    client
        .query(&format!(
            "SET LOCAL spacestorage.idempotency_key = '{token}'; INSERT INTO t VALUES ('9', 'a')"
        ))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg first insert: {e}")));
    let pg_lines = version_lines_for_key(&cluster, writer, &table_id, serde_json::json!([57]));
    assert_eq!(pg_lines.len(), 1);
    let pg_op = pg_lines[0]["op_id"].as_str().unwrap().to_string();
    client
        .query(&format!(
            "SET LOCAL spacestorage.idempotency_key = '{token}'; UPDATE t SET v = 'a' WHERE id = '9'"
        ))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg retry: {e}")));
    let pg_retry = version_lines_for_key(&cluster, writer, &table_id, serde_json::json!([57]));
    assert_eq!(pg_retry.len(), 1);
    assert_eq!(pg_retry[0]["op_id"].as_str(), Some(pg_op.as_str()));
    let conflict = client
        .query(&format!(
            "SET LOCAL spacestorage.idempotency_key = '{token}'; UPDATE t SET v = 'b' WHERE id = '9'"
        ))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pg conflict: {e}")));
    assert!(
        conflict.error.as_ref().is_some_and(|err| err.message.contains("idempotency_conflict")),
        "pg conflict: {:?}",
        conflict.error
    );
}

/// `030` T104 / FR-009: LWT races use `NodeCommit` `ExpectedVersion`; `SET NX` does not append on mismatch.
#[test]
fn fr009_redis_set_nx_on_existing_key_appends_nothing() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("redis cluster root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    redis::set_with_consistency(cluster.redis_addr(writer), "nxprobe", "held", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("seed SET: {e}")));
    let lines = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([110, 120, 112, 114, 111, 98, 101]),
    );
    assert_eq!(lines.len(), 1, "seed commit appends one line");
    let nx = redis::set_nx_with_consistency(
        cluster.redis_addr(writer),
        "nxprobe",
        "lost",
        "two",
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET NX: {e}")));
    assert!(nx.is_none(), "NX on an existing key must return nil, got {nx:?}");
    let after = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([110, 120, 112, 114, 111, 98, 101]),
    );
    assert_eq!(
        after.len(),
        1,
        "compare refusal must not grow the version log: {after:?}"
    );
    assert_eq!(
        redis::get_with_consistency(cluster.redis_addr(writer), "nxprobe", "one")
            .unwrap()
            .as_deref(),
        Some("held"),
        "stored bytes must be unchanged"
    );
}

#[test]
fn fr009_redis_set_xx_on_missing_key_appends_nothing() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("redis cluster root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    let xx = redis::set_xx_with_consistency(
        cluster.redis_addr(writer),
        "xxprobe",
        "lost",
        "two",
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET XX: {e}")));
    assert!(xx.is_none(), "XX on a missing key must return nil, got {xx:?}");
    let lines = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([120, 120, 112, 114, 111, 98, 101]),
    );
    assert!(lines.is_empty(), "compare refusal must not append: {lines:?}");
}

/// `030` T105: every converted surface renders `interim` and `crash_durable`.
#[test]
fn interim_and_crash_durable_rendering_on_reporting_surfaces() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("rendering surfaces root");
    let mut cluster = boot_three(&root);
    let writer = 0usize;

    // Redis persistent KV
    let redis_ack = redis::set_with_commit_report(
        cluster.redis_addr(writer),
        "surf",
        "v",
        "two",
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("redis SET/COMMITACK: {e}")));
    assert!(
        redis_ack.contains("crash_durable=true") && redis_ack.contains("interim=none"),
        "redis reply path: {redis_ack}"
    );

    // S3 object layer header
    let obj_root = tempfile::tempdir().expect("s3 surface root");
    let mut objects = boot_three_objects(&obj_root);
    let put = s3::put_object(objects.s3_addr(writer), "obj", "surf", b"x", "TWO")
        .unwrap_or_else(|e| objects.panic_with_logs(&format!("s3 PUT: {e}")));
    let s3_hdr = put
        .header("x-spacestorage-applied-quorum")
        .expect("s3 applied header");
    assert!(
        s3_hdr.contains("crash_durable=true") && s3_hdr.contains("interim=none"),
        "s3 header: {s3_hdr}"
    );

    // WebDAV shares object_layer reporting with S3
    let dav_root = tempfile::tempdir().expect("webdav surface root");
    let mut dav = boot_three_objects(&dav_root);
    let dav_put = webdav::put_resource(dav.webdav_addr(writer), "obj/surf", b"x", "TWO")
        .unwrap_or_else(|e| dav.panic_with_logs(&format!("webdav PUT: {e}")));
    let dav_hdr = dav_put
        .header("x-spacestorage-applied-quorum")
        .expect("webdav applied header");
    assert!(
        dav_hdr.contains("crash_durable=true") && dav_hdr.contains("interim=none"),
        "webdav header: {dav_hdr}"
    );

    // MongoDB writeConcern report
    let doc_root = tempfile::tempdir().expect("mongo surface root");
    let mut docs = boot_three_docs(&doc_root);
    let insert = mongodb::insert_with_write_concern(
        docs.mongodb_addr(writer),
        "demo",
        "probe",
        doc! { "_id": "surf", "payload": "p" },
        doc! { "w": 2i32 },
    )
    .unwrap_or_else(|e| docs.panic_with_logs(&format!("mongo insert: {e}")));
    assert_eq!(insert.get_f64("ok").unwrap_or(0.0), 1.0, "mongo insert: {insert:?}");
    let concern = insert
        .get_document("writeConcern")
        .expect("writeConcern on insert ack");
    assert!(concern.get_bool("crashDurable").unwrap_or(false));
    assert_eq!(concern.get_str("interim").unwrap_or(""), "none");
    let report = concern.get_str("spacestorageReport").expect("surface report");
    assert!(
        report.contains("crash_durable=true") && report.contains("interim=none"),
        "mongodb: {report}"
    );

    // Cassandra `[applied]` row columns on LWT success
    let cas_root = tempfile::tempdir().expect("cassandra surface root");
    let mut cas = boot_three_bare(&cas_root);
    cas.create_committed_container_with_mode("demo", "t", "table", None, &[0, 1, 2]);
    for node in 0..3 {
        cql_ensure_schema(&mut cas, node);
    }
    let mut cql = CqlClient::connect(cas.cassandra_addr(writer))
        .unwrap_or_else(|e| cas.panic_with_logs(&format!("cql surf: {e}")));
    let lwt = cql
        .query(
            "INSERT INTO demo.t (id, v) VALUES ('surf', 'ok') IF NOT EXISTS",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cas.panic_with_logs(&format!("cassandra LWT: {e}")));
    assert!(cql_applied_flag(&lwt), "LWT seed must apply");
    let meta = lwt.rows.first().expect("LWT metadata row");
    assert!(
        meta.get(1)
            .and_then(|cell| cell.as_deref())
            .is_some_and(cql_bool_cell),
        "crash_durable column: {meta:?}"
    );
    assert_eq!(
        meta.get(2).and_then(|cell| cell.as_deref()),
        Some("none"),
        "interim column"
    );

    // Memory container: not crash-durable
    let mem_root = tempfile::tempdir().expect("memory root");
    let mut mem = boot_three_bare(&mem_root);
    mem.create_committed_container_with_mode("demo", "redis", "kv", Some("memory"), &[0, 1, 2]);
    let mem_ack = redis::set_with_commit_report(mem.redis_addr(writer), "mem-surf", "mv", "two")
        .unwrap_or_else(|e| mem.panic_with_logs(&format!("memory SET/COMMITACK: {e}")));
    assert!(
        mem_ack.contains("crash_durable=false"),
        "memory redis: {mem_ack}"
    );
}

/// `030` T106 / FR-026: concurrent mutable-key writers converge; interim is visible.
#[test]
fn concurrent_mutable_list_append_reports_lww_interim() {
    use std::sync::Arc;
    use std::thread;

    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("mutable concurrent root");
    let mut cluster = boot_three(&root);
    let addr_a = cluster.redis_addr(0);
    let addr_b = cluster.redis_addr(1);
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let b0 = Arc::clone(&barrier);
    let b1 = Arc::clone(&barrier);
    let t0 = thread::spawn(move || {
        b0.wait();
        redis::lpush_with_commit_report(addr_a, "race-list", "from-a")
    });
    let t1 = thread::spawn(move || {
        b1.wait();
        redis::lpush_with_commit_report(addr_b, "race-list", "from-b")
    });
    barrier.wait();
    let r0 = t0.join().expect("thread a");
    let r1 = t1.join().expect("thread b");
    assert!(
        r0.is_ok() || r1.is_ok(),
        "at least one LPUSH must succeed: {:?} {:?}",
        r0,
        r1
    );

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut head = None;
    let mut tail = None;
    let mut observed_on = None;
    while Instant::now() < deadline {
        for node in 0..cluster.len() {
            let h = redis::lindex(cluster.redis_addr(node), "race-list", "0")
                .ok()
                .flatten();
            let t = redis::lindex(cluster.redis_addr(node), "race-list", "1")
                .ok()
                .flatten();
            if h.is_some() {
                head = h;
                tail = t;
                observed_on = Some(node);
                break;
            }
        }
        if head.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        head.is_some(),
        "cluster must converge on one list head (last poll on node {:?})",
        observed_on
    );
    assert!(
        matches!(head.as_deref(), Some("from-a") | Some("from-b")),
        "LWW keeps one writer's element, got {head:?}"
    );
    assert!(
        tail.is_none(),
        "whole-key LWW keeps one element, got head={head:?} tail={tail:?}"
    );

    let ack_a = r0.ok();
    let ack_b = r1.ok();
    let interim_reported = [ack_a.as_deref(), ack_b.as_deref()]
        .iter()
        .any(|ack| ack.is_some_and(|text| text.contains("interim=lww_interim")));
    assert!(
        interim_reported,
        "at least one coordinator must report LwwInterim (acks={ack_a:?} {ack_b:?})"
    );
    for ack in [ack_a, ack_b].into_iter().flatten() {
        assert!(
            !ack.contains("durable_acks=2") || ack.contains("interim=lww_interim"),
            "never claim two durable mutable commits: {ack}"
        );
    }
}

/// P9-14: durable commit finished; coordinator dies before the wire reply. Retry
/// on another coordinator replays the original op without a new version-log line.
#[test]
fn coordinator_sigkill_after_durable_commit_before_client_reply_idempotent_retry() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let token = IDEM_HEX;
    let key_json = serde_json::json!([109, 105, 100, 45, 114, 101, 112, 108, 121]);
    let key = "mid-reply";

    let redis_root = tempfile::tempdir().expect("redis root");
    let gate = CommitFailpointGate::new(redis_root.path());
    let mut cluster = boot_three(&redis_root);
    let writer = 0usize;
    let survivor = 1usize;
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    gate.arm_node(
        &mut cluster,
        writer,
        CommitFailpointGate::after_durable_commit_before_reply(),
    );
    cluster.restart(writer);
    cluster.wait_ready(writer);
    let addr = cluster.redis_addr(writer);
    let set_thread = std::thread::spawn(move || {
        redis::set_with_consistency_and_token(addr, key, "payload", "two", Some(token))
    });
    let mut release = gate.wait_until_seam();
    assert!(
        gate.hit_path().is_file(),
        "seam must write {:?}",
        gate.hit_path()
    );
    let lines_at_seam = version_lines_for_key(&cluster, writer, &redis_id, key_json.clone());
    assert_eq!(
        lines_at_seam.len(),
        1,
        "durable commit must be visible before reply: {lines_at_seam:?}"
    );
    let op_id = lines_at_seam[0]["op_id"].as_str().unwrap().to_string();
    cluster.sigkill(writer);
    let set_result = set_thread.join().expect("join set thread");
    assert!(
        set_result.is_err(),
        "client must not observe OK before kill: {set_result:?}"
    );
    drop(release);
    wait_for_quorum_read(&mut cluster, survivor, key, "payload");
    redis::set_with_consistency_and_token(
        cluster.redis_addr(survivor),
        key,
        "payload",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("redis retry on survivor: {e}")));
    let after = version_lines_for_key(&cluster, survivor, &redis_id, key_json);
    assert_eq!(
        after.len(),
        1,
        "idempotent replay after mid-reply kill: {after:?}"
    );
    assert_eq!(after[0]["op_id"].as_str().unwrap(), op_id.as_str());

    let s3_root = tempfile::tempdir().expect("s3 root");
    let gate = CommitFailpointGate::new(s3_root.path());
    let mut s3_cluster = boot_three_objects(&s3_root);
    gate.arm_node(
        &mut s3_cluster,
        writer,
        CommitFailpointGate::after_durable_commit_before_reply(),
    );
    s3_cluster.restart(writer);
    s3_cluster.wait_ready(writer);
    let bucket = "obj";
    let s3_key = "mid-reply";
    let body = b"s3-mid-reply";
    let obj_id = spacestorage_types::container_id_for("demo", "obj").to_string();
    let s3_key_json = serde_json::json!([109, 105, 100, 45, 114, 101, 112, 108, 121]);
    let s3_addr = s3_cluster.s3_addr(writer);
    let put_thread = std::thread::spawn(move || {
        s3::put_object_with_idempotency(s3_addr, bucket, s3_key, body, "TWO", Some(token))
    });
    let mut _release = gate.wait_until_seam();
    let s3_lines = version_lines_for_key(&s3_cluster, writer, &obj_id, s3_key_json.clone());
    assert_eq!(s3_lines.len(), 1, "S3 durable commit before reply: {s3_lines:?}");
    let s3_op = s3_lines[0]["op_id"].as_str().unwrap().to_string();
    s3_cluster.sigkill(writer);
    let put_result = put_thread.join().expect("join s3 put");
    match &put_result {
        Err(_) => {}
        Ok(resp) => panic!(
            "S3 client must not observe 200 before kill: status={}",
            resp.status
        ),
    }
    wait_for_s3_object(&mut s3_cluster, survivor, bucket, s3_key, body, "QUORUM");
    let retry = s3::put_object_with_idempotency(
        s3_cluster.s3_addr(survivor),
        bucket,
        s3_key,
        body,
        "TWO",
        Some(token),
    )
    .unwrap_or_else(|e| s3_cluster.panic_with_logs(&format!("s3 retry: {e}")));
    assert_eq!(retry.status, 200, "idempotent PUT replay: {:?}", retry.body());
    let s3_after = version_lines_for_key(&s3_cluster, survivor, &obj_id, s3_key_json);
    assert_eq!(s3_after.len(), 1);
    assert_eq!(s3_after[0]["op_id"].as_str().unwrap(), s3_op.as_str());
}

/// P9-14: coordinator dies before durable commit; retry must not false-success.
#[test]
fn coordinator_sigkill_before_durable_commit_retry_is_not_false_success() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let token = IDEM_HEX;
    let key = "pre-commit";
    let key_json = serde_json::json!([112, 114, 101, 45, 99, 111, 109, 109, 105, 116]);

    let root = tempfile::tempdir().expect("redis root");
    let gate = CommitFailpointGate::new(root.path());
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    gate.arm_node(
        &mut cluster,
        writer,
        CommitFailpointGate::before_durable_commit(),
    );
    cluster.restart(writer);
    cluster.wait_ready(writer);
    let addr = cluster.redis_addr(writer);
    let set_thread = std::thread::spawn(move || {
        redis::set_with_consistency_and_token(addr, key, "payload", "two", Some(token))
    });
    let _release = gate.wait_until_seam();
    let lines_at_seam = version_lines_for_key(&cluster, writer, &redis_id, key_json.clone());
    assert!(
        lines_at_seam.is_empty(),
        "no version-log line before durable commit: {lines_at_seam:?}"
    );
    assert_eq!(
        redis::get_with_consistency(cluster.redis_addr(survivor), key, "quorum")
            .unwrap()
            .as_deref(),
        None,
        "value must be absent at quorum before kill"
    );
    cluster.sigkill(writer);
    let set_result = set_thread.join().expect("join set thread");
    assert!(set_result.is_err(), "client must not see OK: {set_result:?}");
    assert_eq!(
        redis::get_with_consistency(cluster.redis_addr(survivor), key, "quorum")
            .unwrap()
            .as_deref(),
        None,
        "kill before commit must not leave a quorum-visible value"
    );
  let lines_before_retry =
        version_lines_for_key(&cluster, survivor, &redis_id, key_json.clone());
    assert!(
        lines_before_retry.is_empty(),
        "no durable version before retry: {lines_before_retry:?}"
    );
    redis::set_with_consistency_and_token(
        cluster.redis_addr(survivor),
        key,
        "payload",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("retry after pre-commit kill: {e}")));
    wait_for_quorum_read(&mut cluster, survivor, key, "payload");
    let lines_after = version_lines_for_key(&cluster, survivor, &redis_id, key_json);
    assert_eq!(
        lines_after.len(),
        1,
        "retry after failed first attempt appends once: {lines_after:?}"
    );
}

/// Coordinator died after the client saw success; bytes survive at QUORUM and
/// the same idempotency token replays without a new version log line.
#[test]
fn coordinator_sigkill_after_ack_idempotent_retry_redis_and_s3() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let token = IDEM_HEX;

    let redis_root = tempfile::tempdir().expect("redis root");
    let mut redis_cluster = boot_three(&redis_root);
    let writer = 0usize;
    let survivor = 1usize;
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    redis::set_with_consistency_and_token(
        redis_cluster.redis_addr(writer),
        "after-kill",
        "payload",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| redis_cluster.panic_with_logs(&format!("redis SET: {e}")));
    let lines = version_lines_for_key(
        &redis_cluster,
        writer,
        &redis_id,
        serde_json::json!([
            97, 102, 116, 101, 114, 45, 107, 105, 108, 108
        ]),
    );
    assert_eq!(lines.len(), 1, "one commit before kill: {lines:?}");
    let op_id = lines[0]["op_id"].as_str().unwrap().to_string();
    redis_cluster.sigkill(writer);
    wait_for_quorum_read(&mut redis_cluster, survivor, "after-kill", "payload");
    redis::set_with_consistency_and_token(
        redis_cluster.redis_addr(survivor),
        "after-kill",
        "payload",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| redis_cluster.panic_with_logs(&format!("redis retry on survivor: {e}")));
    let after = version_lines_for_key(
        &redis_cluster,
        survivor,
        &redis_id,
        serde_json::json!([97, 102, 116, 101, 114, 45, 107, 105, 108, 108]),
    );
    assert_eq!(
        after.len(),
        1,
        "cross-coordinator idempotent replay after coordinator kill: {after:?}"
    );
    assert_eq!(after[0]["op_id"].as_str().unwrap(), op_id.as_str());
    redis_cluster.restart(writer);
    redis_cluster.wait_ready(writer);
    wait_for_quorum_read(&mut redis_cluster, writer, "after-kill", "payload");

    let s3_root = tempfile::tempdir().expect("s3 root");
    let mut s3_cluster = boot_three_objects(&s3_root);
    let bucket = "obj";
    let key = "after-kill";
    let body = b"s3-payload";
    let put = s3::put_object_with_idempotency(
        s3_cluster.s3_addr(writer),
        bucket,
        key,
        body,
        "TWO",
        Some(token),
    )
    .unwrap_or_else(|e| s3_cluster.panic_with_logs(&format!("s3 PUT: {e}")));
    assert_eq!(put.status, 200);
    s3_cluster.sigkill(writer);
    wait_for_s3_object(&mut s3_cluster, survivor, bucket, key, body, "QUORUM");
    let retry = s3::put_object_with_idempotency(
        s3_cluster.s3_addr(survivor),
        bucket,
        key,
        body,
        "TWO",
        Some(token),
    )
    .unwrap_or_else(|e| s3_cluster.panic_with_logs(&format!("s3 retry: {e}")));
    assert_eq!(retry.status, 200, "idempotent PUT replay: {:?}", retry.body());
}

#[test]
fn idempotency_superseded_token_is_a_new_operation() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let token = IDEM_HEX;
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    let redis_id = spacestorage_types::container_id_for("demo", "redis").to_string();
    redis::set_with_consistency_and_token(
        cluster.redis_addr(writer),
        "seq",
        "v1",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET v1: {e}")));
    redis::set_with_consistency(cluster.redis_addr(writer), "seq", "v2", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET v2: {e}")));
    let lines = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([115, 101, 113]),
    );
    assert_eq!(lines.len(), 2, "supersession appends a second version");
    redis::set_with_consistency_and_token(
        cluster.redis_addr(writer),
        "seq",
        "v3",
        "two",
        Some(token),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET v3 retry: {e}")));
    let after = version_lines_for_key(
        &cluster,
        writer,
        &redis_id,
        serde_json::json!([115, 101, 113]),
    );
    assert_eq!(after.len(), 3, "old token after supersession is a new op");
    assert_ne!(
        after[2]["op_id"].as_str(),
        after[0]["op_id"].as_str(),
        "new op_id after token loss"
    );
    let (a_hlc, b_hlc) = (
        after[0]["physical_micros"].as_u64().unwrap(),
        after[2]["physical_micros"].as_u64().unwrap(),
    );
    assert!(
        b_hlc >= a_hlc,
        "superseded-token retry must not resurrect an older HLC"
    );
}

// ---------------------------------------------------------------------------
// Phase 7 — S3 and WebDAV (the same `object_layer`, two header render sites)
// ---------------------------------------------------------------------------

#[test]
fn three_process_s3() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_objects(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let bucket = "obj";
    let key = "probe";
    let payload = b"committed-by-quorum";

    let put = s3::put_object(cluster.s3_addr(writer), bucket, key, payload, "TWO")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("S3 PUT: {e}")));
    assert!(
        put.status == 200,
        "PUT must acknowledge after commit: status={} body={:?}",
        put.status,
        put.body()
    );
    let applied = put
        .header("x-spacestorage-applied-quorum")
        .unwrap_or("");
    assert!(
        applied.contains("durable_acks=2"),
        "Applied-Quorum must count TWO durable acks, got {applied:?}"
    );

    cluster.sigkill(writer);
    wait_for_s3_object(&mut cluster, survivor, bucket, key, payload, "QUORUM");

    cluster.restart(writer);
    cluster.wait_ready(writer);
    wait_for_s3_object(&mut cluster, writer, bucket, key, payload, "QUORUM");
    wait_for_s3_object(&mut cluster, survivor, bucket, key, payload, "QUORUM");
}

#[test]
fn three_process_webdav() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_objects(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let path = "obj/probe";
    let payload = b"webdav-quorum-payload";

    let put = webdav::put_resource(cluster.webdav_addr(writer), path, payload, "TWO")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("WebDAV PUT: {e}")));
    assert!(put.status == 201 || put.status == 200, "PUT status {}", put.status);
    let applied = put
        .header("x-spacestorage-applied-quorum")
        .unwrap_or("");
    assert!(
        applied.contains("durable_acks=2"),
        "header must count acks: {applied:?}"
    );

    cluster.sigkill(writer);
    wait_for_webdav_object(&mut cluster, survivor, path, payload, "QUORUM");

    cluster.restart(writer);
    cluster.wait_ready(writer);
    wait_for_webdav_object(&mut cluster, writer, path, payload, "QUORUM");
}

#[test]
fn s3_quorum_read_honesty_with_one_alive() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_objects(&root);
    let _ = s3::put_object(cluster.s3_addr(0), "obj", "k", b"v", "TWO")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("seed put: {e}")));
    cluster.sigkill(1);
    cluster.sigkill(2);
    let resp = s3::get_object(cluster.s3_addr(0), "obj", "k", "QUORUM")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("GET: {e}")));
    assert_eq!(
        resp.status, 503,
        "QUORUM read with one alive must not return local bytes (status {})",
        resp.status
    );
    assert!(
        resp.header("x-spacestorage-applied-quorum").is_none(),
        "error responses must not carry Applied-Quorum"
    );
}

#[test]
fn webdav_applied_quorum_one_write_reports_counted_acks() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three_objects(&root);
    let put = webdav::put_resource(cluster.webdav_addr(0), "obj/one-level", b"x", "ONE")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("WebDAV PUT ONE: {e}")));
    assert!(put.status == 201 || put.status == 200);
    let applied = put
        .header("x-spacestorage-applied-quorum")
        .expect("applied header");
    assert!(
        applied.starts_with("one;"),
        "applied level must be `one`, not the request label TWO: {applied}"
    );
    assert!(
        applied.contains("durable_acks=1"),
        "ONE must not report three acks: {applied}"
    );
    assert!(
        !applied.contains("durable_acks=3"),
        "must not equate request satisfaction with replica count: {applied}"
    );
}

#[test]
fn webdav_quorum_read_honesty_with_one_alive() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_objects(&root);
    let _ = webdav::put_resource(cluster.webdav_addr(0), "obj/k", b"v", "TWO")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("seed put: {e}")));
    cluster.sigkill(1);
    cluster.sigkill(2);
    let resp = webdav::get_resource(cluster.webdav_addr(0), "obj/k", "QUORUM")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("GET: {e}")));
    assert_eq!(
        resp.status, 503,
        "QUORUM read with one alive must not return local bytes (status {})",
        resp.status
    );
    assert!(
        resp.header("x-spacestorage-applied-quorum").is_none(),
        "error responses must not carry Applied-Quorum"
    );
}

#[test]
fn s3_applied_quorum_one_write_reports_counted_acks() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_objects(&root);
    let put = s3::put_object(cluster.s3_addr(0), "obj", "one-level", b"x", "ONE")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("PUT ONE: {e}")));
    assert_eq!(put.status, 200);
    let applied = put
        .header("x-spacestorage-applied-quorum")
        .expect("applied header");
    assert!(
        applied.starts_with("one;"),
        "applied level must be `one`, not the request label TWO: {applied}"
    );
    assert!(
        applied.contains("durable_acks=1"),
        "ONE must not report three acks: {applied}"
    );
    assert!(
        !applied.contains("durable_acks=3"),
        "must not equate request satisfaction with replica count: {applied}"
    );
}

fn boot_three_objects(root: &tempfile::TempDir) -> Cluster {
    let mut cluster = boot_three_bare(root);
    cluster.create_committed_container("demo", "obj", "object_collection", &[0, 1, 2]);
    cluster
}

fn wait_for_s3_object(
    cluster: &mut Cluster,
    node: usize,
    bucket: &str,
    key: &str,
    expected: &[u8],
    quorum: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = String::new();
    loop {
        match s3::get_object(cluster.s3_addr(node), bucket, key, quorum) {
            Ok(resp) if resp.status == 200 => {
                let body = s3::decode_object_body(resp.body());
                if body == expected {
                    return;
                }
                last = format!("body {body:?}");
            }
            Ok(resp) => last = format!("status {}", resp.status),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} S3 GET /{bucket}/{key} at {quorum}: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_for_webdav_object(
    cluster: &mut Cluster,
    node: usize,
    path: &str,
    expected: &[u8],
    quorum: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = String::new();
    loop {
        match webdav::get_resource(cluster.webdav_addr(node), path, quorum) {
            Ok(resp) if resp.status == 200 => {
                let body = webdav::decode_object_body(resp.body());
                if body == expected {
                    return;
                }
                last = format!("body {body:?}");
            }
            Ok(resp) => last = format!("status {}", resp.status),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} WebDAV GET /{path} at {quorum}: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ---------------------------------------------------------------------------
// Phase 8 — MongoDB write/read concern
// ---------------------------------------------------------------------------

#[test]
fn three_process_mongodb() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_docs(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let id = Bson::String("probe".into());
    let payload = Bson::String("quorum-committed".into());

    let insert = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(writer),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": payload.clone() },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("insert: {e}")));
    assert_eq!(insert.get_f64("ok").unwrap(), 1.0, "insert: {insert:?}");
  let w = mongodb::effective_w(&insert).expect("effective w");
    assert_eq!(w, 2, "majority on RF 3 reports effective_w=2, got {insert:?}");

    cluster.sigkill(writer);
    mongodb::wait_find_by_id(
        cluster.mongodb_addr(survivor),
        "demo",
        "probe",
        id.clone(),
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must majority-read the committed document: {e}",
            cluster.name(survivor)
        ))
    });

    cluster.restart(writer);
    cluster.wait_ready(writer);
    for node in [writer, survivor] {
        mongodb::wait_find_by_id(
            cluster.mongodb_addr(node),
            "demo",
            "probe",
            id.clone(),
            Some(doc! { "level": "majority" }),
            "payload",
            &payload,
            Duration::from_secs(60),
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("{}: {e}", cluster.name(node))));
    }
}

#[test]
fn mongodb_write_concern_honesty() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three_docs(&root);
    let insert = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        doc! { "_id": "w-majority", "v": 1i32 },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(mongodb::effective_w(&insert), Some(2));

    let too_many = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        doc! { "_id": "w-too-many", "v": 2i32 },
        doc! { "w": 4i32 },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(too_many.get_f64("ok").unwrap_or(0.0), 0.0);
    assert_eq!(
        too_many.get_str("errmsg").unwrap_or(""),
        "quorum_unsatisfiable:4",
        "{too_many:?}"
    );
    assert!(mongodb::effective_w(&too_many).is_none());
}

#[test]
fn mongodb_write_concern_two_with_two_replicas_dead() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_docs(&root);
    cluster.sigkill(1);
    cluster.sigkill(2);
    let reply = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        doc! { "_id": "w-two-alone", "v": 1i32 },
        doc! { "w": 2i32 },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(reply.get_i32("n").unwrap_or(-1), 0, "{reply:?}");
    let err = reply
        .get_array("writeErrors")
        .ok()
        .and_then(|errors| errors.first())
        .and_then(|entry| entry.as_document())
        .and_then(|doc| doc.get_str("errmsg").ok())
        .unwrap_or("");
    assert!(
        err.contains("quorum_unsatisfiable") || err.contains("not_enough_replicas"),
        "{reply:?}"
    );
    assert!(
        reply.get("writeConcern").is_none(),
        "named errors must not report effective w: {reply:?}"
    );
}

/// `030` durability audit: update/delete commit at the requested level but only
/// `insert` carries `crashDurable` / `spacestorageReport` from `Committed`.
#[test]
fn mongodb_update_acks_effective_w_without_crash_durable_metadata() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three_docs(&root);
    let seed = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        doc! { "_id": "upd-scope", "v": 1i32 },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(mongodb::effective_w(&seed), Some(2));
    let update = mongodb::update_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        doc! { "_id": "upd-scope" },
        doc! { "$set": { "v": 2i32 } },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(update.get_f64("ok").unwrap_or(0.0), 1.0, "{update:?}");
    let concern = update
        .get_document("writeConcern")
        .expect("writeConcern on successful update");
    assert_eq!(mongodb::effective_w(&update), Some(2));
    assert!(
        concern.get("crashDurable").is_none() && concern.get("spacestorageReport").is_none(),
        "update path reports effective w only: {concern:?}"
    );
}

#[test]
fn mongodb_read_concern_majority_honesty_with_one_alive() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_docs(&root);
    let id = Bson::String("seed".into());
    let _ = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": "x" },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    cluster.sigkill(1);
    cluster.sigkill(2);
    let reply = mongodb::find_by_id(
        cluster.mongodb_addr(0),
        "demo",
        "probe",
        id,
        Some(doc! { "level": "majority" }),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 0.0);
    assert!(
        reply
            .get_str("errmsg")
            .unwrap_or("")
            .contains("quorum_unsatisfiable"),
        "{reply:?}"
    );
}

/// `w: 2` insert on A, rename on B — quorum inventory must re-commit every row (`030` T137).
#[test]
fn mongodb_rename_collection_on_peer_after_w_two_insert() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_docs(&root);
    let writer = 0usize;
    let renamer = 1usize;
    let survivor = 2usize;
    let id = Bson::String("w2-rename".into());
    let payload = Bson::String("quorum-inventory".into());

    let insert = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(writer),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": payload.clone() },
        doc! { "w": 2i32 },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("insert: {e}")));
    assert_eq!(insert.get_f64("ok").unwrap_or(0.0), 1.0, "{insert:?}");

    let renamed = mongodb::rename_collection_with_retry(
        &[cluster.mongodb_addr(renamer)],
        "demo.probe",
        "demo.renamed_probe",
        false,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("rename: {e}")));
    assert_eq!(renamed.get_f64("ok").unwrap_or(0.0), 1.0, "{renamed:?}");

    mongodb::wait_find_by_id(
        cluster.mongodb_addr(survivor),
        "demo",
        "renamed_probe",
        id.clone(),
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must majority-read renamed document: {e}",
            cluster.name(survivor)
        ))
    });

    cluster.sigkill(renamer);
    cluster.wait_container_described(survivor, "demo", "renamed_probe");
    mongodb::wait_find_by_id(
        cluster.mongodb_addr(survivor),
        "demo",
        "renamed_probe",
        id,
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must read the row after renaming process kill: {e}",
            cluster.name(survivor)
        ))
    });
}

/// Rename blocked mid-recommitclean must not drop source rows (`030` T138).
#[test]
fn mongodb_rename_sigkill_mid_recommit_source_still_majority_readable() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let gate = CommitFailpointGate::new(root.path());
    let mut cluster = boot_three_docs(&root);
    let writer = 0usize;
    let renamer = 1usize;
    let survivor = 2usize;
    let id = Bson::String("mid-recommit".into());
    let payload = Bson::String("before-source-drop".into());

    let insert = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(writer),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": payload.clone() },
        doc! { "w": 2i32 },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("insert: {e}")));
    assert_eq!(insert.get_f64("ok").unwrap_or(0.0), 1.0, "{insert:?}");

    gate.arm_node(
        &mut cluster,
        renamer,
        CommitFailpointGate::before_durable_commit(),
    );
    cluster.restart(renamer);
    cluster.wait_ready(renamer);
    let rename_addr = cluster.mongodb_addr(renamer);
    let rename_thread = std::thread::spawn(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            mongodb::rename_collection(rename_addr, "demo.probe", "demo.renamed_probe", false)
        }))
    });
    let _release = gate.wait_until_seam();
    assert!(
        gate.hit_path().is_file(),
        "rename recommit must reach durable seam: {:?}",
        gate.hit_path()
    );
    cluster.sigkill(renamer);
    let rename_joined = rename_thread.join().expect("join rename thread");
    let rename_succeeded = match rename_joined {
        Ok(Ok(reply)) => reply.get_f64("ok").unwrap_or(0.0) == 1.0,
        Ok(Err(_)) | Err(_) => false,
    };
    assert!(
        !rename_succeeded,
        "rename must not succeed when killed mid-recommit"
    );

    mongodb::wait_find_by_id(
        cluster.mongodb_addr(survivor),
        "demo",
        "probe",
        id,
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must still majority-read source collection: {e}",
            cluster.name(survivor)
        ))
    });
}

/// Committed `drop` removes cluster metadata; survivors lose the collection (`030` T139).
#[test]
fn mongodb_drop_collection_survives_sigkill_metadata_gone() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_docs(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let dropped = mongodb::drop_collection(cluster.mongodb_addr(writer), "demo", "probe")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("drop: {e}")));
    assert_eq!(dropped.get_f64("ok").unwrap_or(0.0), 1.0, "{dropped:?}");
    cluster.sigkill(writer);
    cluster.wait_container_absent(survivor, "demo", "probe");
}

/// MongoDB `renameCollection` re-commits document rows under the new container id.
#[test]
fn mongodb_rename_collection_documents_survive_sigkill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_docs(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let id = Bson::String("rename-row".into());
    let payload = Bson::String("after-rename-commit".into());

    let insert = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(writer),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": payload.clone() },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("insert: {e}")));
    assert_eq!(insert.get_f64("ok").unwrap_or(0.0), 1.0, "{insert:?}");

    let renamed = mongodb::rename_collection(
        cluster.mongodb_addr(writer),
        "demo.probe",
        "demo.renamed_probe",
        false,
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("rename: {e}")));
    assert_eq!(renamed.get_f64("ok").unwrap_or(0.0), 1.0, "{renamed:?}");

    mongodb::wait_find_by_id(
        cluster.mongodb_addr(writer),
        "demo",
        "renamed_probe",
        id.clone(),
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must majority-read renamed document on writer: {e}",
            cluster.name(writer)
        ))
    });

    cluster.sigkill(writer);
    cluster.wait_container_described(survivor, "demo", "renamed_probe");
    mongodb::wait_find_by_id(
        cluster.mongodb_addr(survivor),
        "demo",
        "renamed_probe",
        id,
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must read the row from the renamed collection: {e}",
            cluster.name(survivor)
        ))
    });
}

/// MongoDB `create` commits cluster metadata; a survivor describes the collection after SIGKILL.
#[test]
fn mongodb_protocol_create_survives_sigkill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    let writer = 0usize;
    let survivor = 1usize;
    let created = mongodb::create_collection(
        cluster.mongodb_addr(writer),
        "demo",
        "runtime",
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("create: {e}")));
    assert_eq!(created.get_f64("ok").unwrap_or(0.0), 1.0, "{created:?}");
    for node in [writer, survivor, 2usize] {
        cluster.wait_container_described(node, "demo", "runtime");
    }
    let id = Bson::String("after-create".into());
    let inserted = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(writer),
        "demo",
        "runtime",
        doc! { "_id": id.clone(), "payload": "committed-create-path" },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("insert: {e}")));
    assert_eq!(inserted.get_f64("ok").unwrap_or(0.0), 1.0, "{inserted:?}");

    cluster.sigkill(writer);
    cluster.wait_container_described(survivor, "demo", "runtime");
    mongodb::wait_find_by_id(
        cluster.mongodb_addr(survivor),
        "demo",
        "runtime",
        id.clone(),
        Some(doc! { "level": "majority" }),
        "payload",
        &Bson::String("committed-create-path".into()),
        Duration::from_secs(60),
    )
    .unwrap_or_else(|e| {
        cluster.panic_with_logs(&format!(
            "{} must read the row from the MongoDB-created collection: {e}",
            cluster.name(survivor)
        ))
    });
}

/// CQL `CREATE TABLE` commits metadata without a prior console create.
#[test]
fn cassandra_native_create_table_without_admin_create() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    let writer = 0usize;
    let survivor = 1usize;

    let mut client = CqlClient::connect(cluster.cassandra_addr(writer))
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("cql connect: {e}")));
    for ddl in [
        "CREATE KEYSPACE IF NOT EXISTS demo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}",
        "CREATE TABLE IF NOT EXISTS demo.t (id text PRIMARY KEY, v text)",
    ] {
        client
            .query(ddl, CONSISTENCY_QUORUM)
            .unwrap_or_else(|e| cluster.panic_with_logs(&format!("ddl `{ddl}`: {e}")));
    }
    for node in [writer, survivor, 2usize] {
        cluster.wait_container_described(node, "demo", "t");
    }
    client
        .query(
            "INSERT INTO demo.t (id, v) VALUES ('native-ddl', 'ok')",
            CONSISTENCY_QUORUM,
        )
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("INSERT: {e}")));

    cluster.sigkill(writer);
    cql_ensure_schema(&mut cluster, survivor);
    cluster.wait_container_described(survivor, "demo", "t");
    cql_select_row(
        &mut cluster,
        survivor,
        "SELECT id, v FROM demo.t WHERE id = 'native-ddl'",
        &[Some("native-ddl".into()), Some("ok".into())],
    );
}

fn boot_three_docs(root: &tempfile::TempDir) -> Cluster {
    let mut cluster = boot_three_bare(root);
    cluster.create_committed_container("demo", "probe", "document_store", &[0, 1, 2]);
    cluster
}

// ---------------------------------------------------------------------------
// Phase 10 — observability and fsync retention
// ---------------------------------------------------------------------------

fn poll_replica_drain_complete(
    admin: &support::cluster::Admin,
    cluster: &Cluster,
    container: &str,
    timeout: std::time::Duration,
) {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = String::new();
    loop {
        match admin.replica_drain_status("demo", container) {
            Ok(st) => {
                if st["plan"]["replica_phase"].as_str() == Some("complete") {
                    return;
                }
                last = st.to_string();
            }
            Err(error) => last = error,
        }
        if std::time::Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "drain for {container} did not reach complete; last: {last}"
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

fn prometheus_sample_ge(body: &str, metric: &str, label_fragments: &[&str], min: u64) -> bool {
    body.lines()
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            line.starts_with(metric)
                && label_fragments.iter().all(|fragment| line.contains(fragment))
        })
        .filter_map(|line| line.split_whitespace().last())
        .filter_map(|value| value.parse::<u64>().ok())
        .any(|value| value >= min)
}

fn prometheus_sample_absent(body: &str, metric: &str, label_fragments: &[&str]) -> bool {
    !body.lines().any(|line| {
        !line.starts_with('#')
            && line.starts_with(metric)
            && label_fragments.iter().all(|fragment| line.contains(fragment))
    })
}

#[test]
fn a_two_of_three_quorum_failure_is_counted_with_its_level() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let survivor = 0usize;
    let key = "quorum-metric-probe";
    let _ = redis::set_with_consistency(cluster.redis_addr(survivor), key, "seed", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("seed TWO: {e}")));
    let before = cluster.admin(survivor).metrics_text();
    assert!(
        prometheus_sample_absent(
            &before,
            "spacestorage_quorum_failures_total",
            &[r#"level="two""#],
        ),
        "counter absent before the deliberate miss: {before}"
    );

    cluster.sigkill(1);
    cluster.sigkill(2);
    let err = redis::set_with_consistency(cluster.redis_addr(survivor), key, "after-kill", "two")
        .expect_err("TWO with one live replica must fail");
    assert!(
        err.contains("quorum") || err.contains("miss"),
        "failure must name the miss: {err}"
    );
    let after = cluster.admin(survivor).metrics_text();
    assert!(
        prometheus_sample_ge(
            &after,
            "spacestorage_quorum_failures_total",
            &[r#"op="write""#, r#"level="two""#],
            1,
        ),
        "write TWO failure must increment the level=two counter: {after}"
    );
    assert!(
        prometheus_sample_absent(
            &after,
            "spacestorage_quorum_failures_total",
            &[r#"level="quorum""#],
        ),
        "requested level two must not be counted as quorum: {after}"
    );
}

#[test]
fn an_all_request_on_a_mixed_set_is_counted_as_all() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_bare(&root);
    let a = 0usize;
    let admin_a = cluster.admin(a);
    let member_id = |members: &[(String, String, String)], name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, node_id, _)| node_id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    let d = cluster.spawn(&NodePlan {
        name: "cc-d".into(),
        az: "d".into(),
        bootstrap: false,
        seed: Some("cc-a".into()),
        join_token: Some(admin_a.mint_join_token("cc-d")),
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
    limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
    });
    cluster.wait_ready(d);
    let members = roster_members(&admin_a.membership());
    let id_d = member_id(&members, "cc-d");
    admin_a.admit_member_with_labels(
        &id_d,
        "cc-d",
        &cluster.internode_address(d).to_string(),
        &cluster.replication_address(d).to_string(),
        "lab",
        Some(&serde_json::json!({ "storage_mode": "memory" })),
    );
    cluster.create_committed_container("demo", "obj", "bucket", &[0, 1, 2]);
    let id_a = member_id(&roster_members(&admin_a.membership()), "cc-a");
    let id_b = member_id(&roster_members(&admin_a.membership()), "cc-b");
    let id_c = member_id(&roster_members(&admin_a.membership()), "cc-c");
    admin_a
        .replica_drain("demo", "obj", &id_c)
        .expect("drain removed replica before set change");
    poll_replica_drain_complete(&admin_a, &cluster, "obj", std::time::Duration::from_secs(120));
    admin_a
        .replica_set_change("demo", "obj", &[id_a, id_b, id_d])
        .expect("mixed replica set");
    for &index in &[0usize, 1, 2, 3] {
        cluster.wait_container_described(index, "demo", "obj");
    }

    let put = s3::put_object(cluster.s3_addr(a), "obj", "mixed-all", b"x", "ALL")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("S3 PUT ALL: {e}")));
    assert!(
        put.status >= 400,
        "ALL over two durable and one memory pin must fail, got {}",
        put.status
    );
    let metrics = cluster.admin(a).metrics_text();
    assert!(
        prometheus_sample_ge(
            &metrics,
            "spacestorage_quorum_failures_total",
            &[r#"op="write""#, r#"level="all""#],
            1,
        ),
        "ALL refusal must increment level=all: {metrics}"
    );
}

#[test]
fn the_fsync_timing_still_moves() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three(&root);
    let writer = 0usize;
    let before = cluster.admin(writer).metrics_text();
    let before_count = fsync_total(&before);
    redis::set_with_consistency(cluster.redis_addr(writer), "fsync-probe", "v", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("TWO commit: {e}")));
    let after = cluster.admin(writer).metrics_text();
    let after_count = fsync_total(&after);
    assert!(
        after_count >= before_count.saturating_add(1),
        "db_wal_fsync_total must advance across a TWO commit (before={before_count} after={after_count})"
    );
    assert!(
        after.contains("db_wal_fsync_duration_seconds"),
        "frozen durability histogram name must survive on /metrics"
    );
}

fn fsync_total(body: &str) -> u64 {
    body.lines()
        .filter(|line| !line.starts_with('#') && line.starts_with("db_wal_fsync_total"))
        .filter_map(|line| line.split_whitespace().last())
        .filter_map(|value| value.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// Poll until a survivor among the two nodes that stayed alive holds `expected`.
fn wait_for_any_survivor(
    cluster: &mut Cluster,
    surface: &str,
    expected: &str,
    mut read: impl FnMut(std::net::SocketAddr) -> Result<Option<String>, String>,
) {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        for node in [1usize, 2usize] {
            match read(cluster.redis_addr(node)) {
                Ok(Some(value)) if value == expected => return,
                Ok(other) => last = format!("{} returned {other:?}", cluster.name(node)),
                Err(error) => last = format!("{}: {error}", cluster.name(node)),
            }
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{surface} must replicate the encoded entry to a survivor: {last}"
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Poll a local `GET` until the key is absent after a restart.
fn wait_for_local_absent(cluster: &mut Cluster, node: usize, key: &str) {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        match redis::get_with_consistency(cluster.redis_addr(node), key, "one") {
            Ok(None) => return,
            Ok(Some(value)) => last = format!("still {value:?}"),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} must not retain {key} after restart: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Poll a `QUORUM` read on one survivor until it returns the acknowledged bytes.
/// A failure prints the daemon logs, because the interesting line is in them.
fn wait_for_quorum_read(cluster: &mut Cluster, node: usize, key: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last;
    loop {
        match redis::get_with_consistency(cluster.redis_addr(node), key, "quorum") {
            Ok(Some(value)) if value == expected => return,
            Ok(other) => last = format!("got {other:?}"),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} must QUORUM-read {key}={expected} from the committed version: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Three daemons, RF 3, one quorum domain: the acceptance size for 030.
fn boot_three(root: &tempfile::TempDir) -> Cluster {
    let mut cluster = boot_three_bare(root);
    // `030` phase 3: the destination container and its generation-1 placement
    // are committed cluster metadata, never fabricated by `pin_replicas`.
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    cluster
}

/// Three daemons and their committed membership, without a data container.
fn boot_three_bare(root: &tempfile::TempDir) -> Cluster {
    let mut cluster = Cluster::create(root.path());
    let plans = vec![
        NodePlan {
            name: "cc-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "cc-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("cc-a".into()),
            join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "cc-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("cc-a".into()),
            join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
    ];
    let a = cluster.spawn(&plans[0]);
    cluster.wait_ready(a);
    let admin_a = cluster.admin(a);

    let mut joiners = Vec::new();
    for plan in &plans[1..] {
        joiners.push(NodePlan {
            join_token: Some(admin_a.mint_join_token(&plan.name)),
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
            limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
            ..plan.clone()
        });
    }
    for index in cluster.spawn_all(&joiners) {
        cluster.wait_ready(index);
    }

    let roster = admin_a.membership();
    let members = roster_members(&roster);
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, id, _)| id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    let ids = [id("cc-a"), id("cc-b"), id("cc-c")];
    for (index, plan) in plans.iter().enumerate() {
        admin_a.admit_member(
            &ids[index],
            &plan.name,
            &cluster.internode_address(index),
            &cluster.replication_address(index),
            "lab",
        );
    }
    admin_a.set_voters(&ids);
    assert_eq!(
        BTreeSet::from_iter(admin_a.voter_ids()),
        BTreeSet::from(ids),
        "the acceptance cluster is three voters"
    );
    cluster
}
