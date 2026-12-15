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
use std::time::{Duration, Instant};

use support::cluster::{Cluster, NodePlan, boot_two_eligible, roster_members};
use support::redis;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    redis::set_with_consistency(cluster.redis_addr(writer), "probe", "one", "two")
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
    // The same-token replay half lands with the token in phase 9 (T091).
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

#[ignore = "un-ignored in phase 6: three_process_cassandra"]
#[test]
fn three_process_cassandra() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three(&root);
    todo!(
        "phase 6 (T064): INSERT at CONSISTENCY QUORUM on {}, SIGKILL it, SELECT at QUORUM \
         on a survivor, restart, SELECT again",
        cluster.name(0)
    );
}

// ---------------------------------------------------------------------------
// Phase 7 — S3 and WebDAV (the same `object_layer`, two header render sites)
// ---------------------------------------------------------------------------

#[ignore = "un-ignored in phase 7: three_process_s3"]
#[test]
fn three_process_s3() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three(&root);
    todo!(
        "phase 7 (T073): PUT with X-SpaceStorage-Quorum: TWO on {}, SIGKILL it, \
         GET at QUORUM on a survivor, restart, GET again; \
         X-SpaceStorage-Applied-Quorum equals the counted acks",
        cluster.name(0)
    );
}

#[ignore = "un-ignored in phase 7: three_process_webdav"]
#[test]
fn three_process_webdav() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three(&root);
    todo!(
        "phase 7 (T073): PUT + X-SpaceStorage-Quorum: TWO on {}, SIGKILL it, \
         GET at QUORUM on a survivor, restart, GET again; the header equals the counted acks",
        cluster.name(0)
    );
}

// ---------------------------------------------------------------------------
// Phase 8 — MongoDB write/read concern
// ---------------------------------------------------------------------------

#[ignore = "un-ignored in phase 8: three_process_mongodb"]
#[test]
fn three_process_mongodb() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three(&root);
    todo!(
        "phase 8 (T081): insert with writeConcern {{w:\"majority\"}} on {}, SIGKILL it, \
         find on a survivor with readConcern {{level:\"majority\"}}, restart, find again",
        cluster.name(0)
    );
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
        },
        NodePlan {
            name: "cc-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("cc-a".into()),
            join_token: None,
        },
        NodePlan {
            name: "cc-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("cc-a".into()),
            join_token: None,
        },
    ];
    let a = cluster.spawn(&plans[0]);
    cluster.wait_ready(a);
    let admin_a = cluster.admin(a);

    let mut joiners = Vec::new();
    for plan in &plans[1..] {
        joiners.push(NodePlan {
            join_token: Some(admin_a.mint_join_token(&plan.name)),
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
