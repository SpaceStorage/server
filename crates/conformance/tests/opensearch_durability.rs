//! `023` T126: durability, merge reclamation and snapshot restore.
//!
//! The three claims this module proves against the shipped engine and the live
//! HTTP endpoint:
//!
//! - an acknowledged write survives a real `SIGKILL` (the child process is
//!   killed by the T124 harness, so recovery reads the durable WAL, not memory);
//! - `_forcemerge` on the deterministic `os_perf_v1` fixture rewrites live
//!   documents only and reports real before/after segment and byte numbers;
//! - a snapshot restores read-back-identical documents, the repository survives
//!   a restart, and the capability matrix no longer advertises the pre-durability
//!   crash limitation.
//!
//! Run: `cargo test -p spacestorage-conformance --features complete-product \
//!       --test opensearch_durability`

#![cfg(all(feature = "opensearch", unix))]

mod support;

use std::io::Write;

use serde_json::{json, Value};

use spacestorage_search::capability::{Status, ROWS};
use spacestorage_search::index::IndexEngine;
use spacestorage_search::perf_corpus::{OsPerfCorpus, OsPerfProfile};

use support::os_live::{spawn_killed_live, OsLab};

/// The crash child: three acked writes over loopback HTTP, then `SIGKILL`.
const ACK_CHILD: &str = "os_durability_ack_crash_child";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_durability_ack_crash_child() {
    if std::env::var("OS_CRASH_E2E").as_deref() != Ok("1") {
        return;
    }
    let Ok(_scenario) = std::env::var("OS_CRASH_SCENARIO") else {
        return;
    };
    let root = std::env::var("OS_CRASH_ROOT").expect("OS_CRASH_ROOT");
    let lab = OsLab::boot_shared(root.as_str()).await;
    println!("PORT {}", lab.port);

    let created = lab
        .json(
            "PUT",
            "/durable_ack",
            &json!({
                "settings": { "number_of_shards": 1 },
                "mappings": { "properties": { "n": { "type": "integer" } } }
            }),
        )
        .await;
    assert_eq!(created.status, 200, "create: {}", created.text());

    let body = concat!(
        "{\"index\":{\"_index\":\"durable_ack\",\"_id\":\"a\"}}\n{\"n\":1}\n",
        "{\"index\":{\"_index\":\"durable_ack\",\"_id\":\"b\"}}\n{\"n\":2}\n",
        "{\"index\":{\"_index\":\"durable_ack\",\"_id\":\"c\"}}\n{\"n\":3}\n",
    );
    let bulk = lab.ndjson("/_bulk", body).await;
    assert_eq!(bulk.status, 200, "bulk: {}", bulk.text());
    let response = bulk.json();
    assert_eq!(response["errors"], json!(false), "bulk: {response}");
    for item in response["items"].as_array().expect("bulk items") {
        let index = &item["index"];
        println!(
            "ACKED {} {} {} {}",
            index["_id"].as_str().expect("bulk _id"),
            index["_version"].as_u64().expect("bulk _version"),
            index["_seq_no"].as_u64().expect("bulk _seq_no"),
            index["_primary_term"].as_u64().expect("bulk _primary_term"),
        );
    }
    // No refresh and no flush: only the durable ack exists when the process dies.
    std::io::stdout().flush().expect("flush ACKED lines");

    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-9", pid.as_str()])
        .status();
    panic!("SIGKILL did not terminate the durability child");
}

/// An acknowledged write is recovered after a real `SIGKILL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_durability_ack_survives_crash() {
    let run = spawn_killed_live(ACK_CHILD, "ack");
    assert_eq!(
        run.acks.len(),
        3,
        "the child must ack three writes; stdout:\n{}",
        run.stdout
    );
    let lab = run.reboot().await;

    for acked in &run.acks {
        let reply = lab
            .request("GET", &format!("/durable_ack/_doc/{}", acked.id))
            .await;
        assert_eq!(
            reply.status,
            200,
            "acked document [{}] is missing after SIGKILL: {}",
            acked.id,
            reply.text()
        );
        let document = reply.json();
        assert_eq!(document["_version"].as_u64(), Some(acked.version));
        assert_eq!(document["_seq_no"].as_u64(), Some(acked.seq_no));
        assert_eq!(document["_primary_term"].as_u64(), Some(acked.primary_term));
    }

    let counted = lab.request("GET", "/durable_ack/_count").await;
    assert_eq!(counted.status, 200, "{}", counted.text());
    assert_eq!(
        counted.json()["count"].as_u64(),
        Some(3),
        "every acked write must be searchable after recovery"
    );
    // The sequence numbers continued from zero, so recovery did not renumber or
    // re-create the documents.
    let mut seq_nos: Vec<u64> = run.acks.iter().map(|ack| ack.seq_no).collect();
    seq_nos.sort_unstable();
    assert_eq!(seq_nos, vec![0, 1, 2]);

    // A later write is accepted, so the recovered shard is writable, not a
    // read-only replay.
    let next = lab
        .json("PUT", "/durable_ack/_doc/d", &json!({ "n": 4 }))
        .await;
    assert_eq!(next.status, 201, "{}", next.text());
    assert_eq!(next.json()["_seq_no"].as_u64(), Some(3));
}

/// `(segments, bytes, live documents)` of an index's pinned generation.
fn generation(engine: &IndexEngine, index: &str) -> (usize, u64, u32) {    let handle = engine.index(index).expect("the fixture index exists");
    let set = handle.generation();
    let bytes = set
        .segments
        .iter()
        .map(|reader| reader.metadata(set.level_of(reader.segment_id())).bytes)
        .sum();
    (set.len(), bytes, set.num_docs())
}

/// Sum one `_forcemerge` shard field across every index and shard.
fn sum_shard_field(indices: &Value, field: &str) -> u64 {
    let mut total = 0u64;
    if let Some(indices) = indices.as_object() {
        for index in indices.values() {
            if let Some(shards) = index["shards"].as_object() {
                for rows in shards.values() {
                    if let Some(rows) = rows.as_array() {
                        for row in rows {
                            total = total.saturating_add(row[field].as_u64().unwrap_or(0));
                        }
                    }
                }
            }
        }
    }
    total
}

/// A real merge rewrites live documents only and reports the real reclamation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_durability_merge_reclaim() {
    let lab = OsLab::boot().await;
    let corpus = OsPerfCorpus::new(OsPerfProfile::scaled(400, 4));
    let report = corpus.install(&lab.engine).await.expect("install os_perf_v1");
    assert_eq!(report.indices, 2);
    assert_eq!(report.documents, 800);
    assert_eq!(report.segments, 40, "20 segments per index");

    // Mark the first half of every input segment of `os_perf_0` deleted. This
    // writes a real durable `.del` delta through the same store path recovery
    // reads, so the merge has genuine deleted documents to expunge. A plain
    // `_delete_by_query` only removes table rows: with no refresh it leaves the
    // segments clean, and with a refresh it rebuilds the fixture as one segment
    // per shard, either way hiding the reclamation the merge is measured on.
    let target = lab
        .engine
        .index("os_perf_0")
        .expect("the fixture index exists");
    let mut deleted = 0u64;
    for entry in target.shard_table() {
        let store = std::sync::Arc::clone(&entry.store);
        let segments: Vec<_> = store
            .pin()
            .segments
            .iter()
            .map(|reader| (reader.segment_id(), reader.max_doc()))
            .collect();
        let checkpoint = store.wal().durable_lsn();
        for (segment, max_doc) in segments {
            let half = max_doc / 2;
            if half == 0 {
                continue;
            }
            let docs: Vec<u32> = (0..half).collect();
            spacestorage_storage::run_blocking(|| {
                store
                    .apply_delete_delta(
                        segment,
                        spacestorage_search::seg::DeleteDelta::from_docs(docs),
                        checkpoint,
                        1,
                    )
                    .expect("write the delete delta");
            });
            deleted += u64::from(half);
        }
    }
    assert_eq!(deleted, 200, "half of os_perf_0's 400 documents");

    let before_0 = generation(&lab.engine, "os_perf_0");
    let before_1 = generation(&lab.engine, "os_perf_1");
    assert_eq!(before_0.0, 20);
    assert_eq!(before_1.0, 20);

    let merged = lab
        .request("POST", "/os_perf_0/_forcemerge?max_num_segments=1&flush=true")
        .await;
    assert_eq!(merged.status, 200, "forcemerge: {}", merged.text());
    let body = merged.json();
    assert_eq!(body["_shards"]["failed"].as_u64(), Some(0));
    let merged_1 = lab
        .request("POST", "/os_perf_1/_forcemerge?max_num_segments=1&flush=true")
        .await;
    assert_eq!(merged_1.status, 200, "forcemerge: {}", merged_1.text());

    let after_0 = generation(&lab.engine, "os_perf_0");
    let after_1 = generation(&lab.engine, "os_perf_1");
    assert_eq!(after_0.0, 5, "one segment per shard after the merge");
    assert_eq!(after_1.0, 5, "one segment per shard after the merge");
    assert_eq!(
        after_0.2,
        400 - deleted as u32,
        "the merge must keep exactly the live documents"
    );
    assert_eq!(after_1.2, 400, "the untouched index keeps every document");

    let reclaimed = sum_shard_field(&body["indices"], "reclaimed_bytes");
    let expunged = sum_shard_field(&body["indices"], "deleted_docs_expunged");
    assert!(reclaimed > 0, "a merge with deletes must reclaim bytes");
    assert_eq!(
        expunged, deleted,
        "every deleted document of os_perf_0 must be expunged from the merged segments"
    );
    let before_bytes = before_0.1 + before_1.1;
    let after_bytes = after_0.1 + after_1.1;
    println!(
        "MERGE os_perf_0 segments {}->{} live {}->{} bytes {}->{}; \
         os_perf_1 segments {}->{} live {}->{} bytes {}->{}; reclaimed {} expunged {}",
        before_0.0,
        after_0.0,
        before_0.2,
        after_0.2,
        before_0.1,
        after_0.1,
        before_1.0,
        after_1.0,
        before_1.2,
        after_1.2,
        before_1.1,
        after_1.1,
        reclaimed,
        expunged
    );
    assert!(
        after_bytes <= before_bytes + 4096,
        "the merged set must not grow beyond a fixed footer overhead: {before_bytes} -> {after_bytes}"
    );

    let counted = lab.request("GET", "/os_perf_0/_count").await;
    assert_eq!(
        counted.json()["count"].as_u64(),
        Some(400 - deleted),
        "the count after the merge must be the live count"
    );
}

/// Snapshot create/get/delete/restore with engine read-back.
#[tokio::test]
async fn os_snapshot_create_restore() {
    let mut lab = OsLab::boot().await;
    let created = lab
        .json(
            "PUT",
            "/snap_src",
            &json!({
                "settings": { "number_of_shards": 1 },
                "mappings": {
                    "properties": {
                        "n": { "type": "integer" },
                        "label": { "type": "keyword" }
                    }
                }
            }),
        )
        .await;
    assert_eq!(created.status, 200, "create: {}", created.text());

    let body = concat!(
        "{\"index\":{\"_index\":\"snap_src\",\"_id\":\"d1\"}}\n{\"n\":1,\"label\":\"one\"}\n",
        "{\"index\":{\"_index\":\"snap_src\",\"_id\":\"d2\"}}\n{\"n\":2,\"label\":\"two\"}\n",
        "{\"index\":{\"_index\":\"snap_src\",\"_id\":\"d3\"}}\n{\"n\":3,\"label\":\"three\"}\n",
        "{\"index\":{\"_index\":\"snap_src\",\"_id\":\"d4\"}}\n{\"n\":4,\"label\":\"four\"}\n",
        "{\"index\":{\"_index\":\"snap_src\",\"_id\":\"d5\"}}\n{\"n\":5,\"label\":\"five\"}\n",
    );
    let bulk = lab.ndjson("/_bulk?refresh=true", body).await;
    assert_eq!(bulk.status, 200, "bulk: {}", bulk.text());
    assert_eq!(bulk.json()["errors"], json!(false));

    let repo = lab
        .json(
            "PUT",
            "/_snapshot/fs",
            &json!({ "type": "fs", "settings": { "location": "snapshots" } }),
        )
        .await;
    assert_eq!(repo.status, 200, "repository: {}", repo.text());

    let snapshot = lab
        .json(
            "PUT",
            "/_snapshot/fs/snap1?wait_for_completion=true",
            &json!({ "indices": "snap_src" }),
        )
        .await;
    assert_eq!(snapshot.status, 200, "snapshot: {}", snapshot.text());
    let created_snapshot = &snapshot.json()["snapshot"];
    assert_eq!(created_snapshot["snapshot"], "snap1");
    assert_eq!(created_snapshot["state"], "SUCCESS");
    assert_eq!(created_snapshot["indices"], json!(["snap_src"]));
    assert!(
        created_snapshot["shards"]["total"].as_u64().unwrap_or(0) >= 1,
        "the snapshot must report its real shard count: {created_snapshot}"
    );
    assert!(
        created_snapshot["duration_in_millis"].as_u64().is_some(),
        "the snapshot must report a real duration"
    );

    // Mutate the source after the snapshot: the restore must not see the change.
    let deleted = lab
        .json(
            "DELETE",
            "/snap_src/_doc/d5?refresh=true",
            &Value::Null,
        )
        .await;
    assert_eq!(deleted.status, 200, "delete: {}", deleted.text());
    let counted = lab.request("GET", "/snap_src/_count").await;
    assert_eq!(counted.json()["count"].as_u64(), Some(4));

    let restored = lab
        .json(
            "POST",
            "/_snapshot/fs/snap1/_restore?wait_for_completion=true",
            &json!({
                "indices": "snap_src",
                "rename_pattern": "snap_src",
                "rename_replacement": "snap_restored"
            }),
        )
        .await;
    assert_eq!(restored.status, 200, "restore: {}", restored.text());
    let restored_body = restored.json();
    println!(
        "SNAPSHOT state={} shards={}/{} docs_after_delete={} restored_docs={} restored_segments={}",
        created_snapshot["state"].as_str().unwrap_or("?"),
        created_snapshot["shards"]["successful"].as_u64().unwrap_or(0),
        created_snapshot["shards"]["total"].as_u64().unwrap_or(0),
        counted.json()["count"].as_u64().unwrap_or(0),
        restored_body["restored"][0]["documents"].as_u64().unwrap_or(0),
        restored_body["restored"][0]["segments"].as_u64().unwrap_or(0),
    );
    assert_eq!(restored_body["accepted"], json!(true));
    assert_eq!(
        restored_body["restored"][0]["documents"].as_u64(),
        Some(5),
        "the restored index must read back every captured document"
    );
    assert!(
        restored_body["restored"][0]["segments"].as_u64().unwrap_or(0) >= 1,
        "the restore must report real segment counts: {restored_body}"
    );

    let counted = lab.request("GET", "/snap_restored/_count").await;
    assert_eq!(
        counted.json()["count"].as_u64(),
        Some(5),
        "the restored index must be searchable"
    );
    for (id, n, label) in [
        ("d1", 1, "one"),
        ("d2", 2, "two"),
        ("d3", 3, "three"),
        ("d4", 4, "four"),
        ("d5", 5, "five"),
    ] {
        let document = lab.request("GET", &format!("/snap_restored/_doc/{id}")).await;
        assert_eq!(document.status, 200, "restored [{id}]: {}", document.text());
        assert_eq!(
            document.json()["_source"],
            json!({ "n": n, "label": label }),
            "restored [{id}] source differs from the captured document"
        );
    }

    // Restoring onto the existing source name is refused, never overwritten.
    let conflict = lab
        .json(
            "POST",
            "/_snapshot/fs/snap1/_restore?wait_for_completion=true",
            &json!({ "indices": "snap_src" }),
        )
        .await;
    assert_eq!(
        conflict.status, 409,
        "a restore onto an existing index must be refused: {}",
        conflict.text()
    );
    // `include_global_state` is refused by name (index data only).
    let global = lab
        .json(
            "POST",
            "/_snapshot/fs/snap1/_restore",
            &json!({ "include_global_state": true }),
        )
        .await;
    assert_eq!(global.status, 400, "{}", global.text());
    assert!(
        global.text().contains("include_global_state"),
        "the refusal must name the setting: {}",
        global.text()
    );

    // The repository is a registry row and survives a restart.
    lab.restart().await;
    let repositories = lab.request("GET", "/_snapshot/fs").await;
    assert_eq!(
        repositories.status, 200,
        "the repository must reload after restart: {}",
        repositories.text()
    );
    assert_eq!(repositories.json()["fs"]["type"], "fs");
    let info = lab.request("GET", "/_snapshot/fs/snap1").await;
    assert_eq!(info.status, 200, "the snapshot must survive restart: {}", info.text());
    assert_eq!(info.json()["snapshots"][0]["state"], "SUCCESS");

    let removed = lab.request("DELETE", "/_snapshot/fs/snap1").await;
    assert_eq!(removed.status, 200, "delete: {}", removed.text());
    let missing = lab.request("GET", "/_snapshot/fs/snap1").await;
    assert_eq!(missing.status, 404, "{}", missing.text());
}

/// The machine-checked retirement of the pre-durability crash limitation.
#[test]
fn os_durability_matrix_reports_no_pre_durability_gap() {
    let row = |feature_id: &str| {
        ROWS.iter()
            .find(|row| row.feature_id == feature_id)
            .unwrap_or_else(|| panic!("capability row [{feature_id}] is missing"))
    };

    // Snapshots are no longer advertised as absent: the fs repository works and
    // only SLM (and the S3 backend) is refused by name.
    let snapshots = row("OS-D13-003");
    assert_eq!(snapshots.status, Status::Partial);
    assert!(
        snapshots.evidence.contains(&"os_snapshot_create_restore"),
        "the snapshot row must cite the restore read-back test"
    );
    assert_eq!(snapshots.probe, Some("os_probe_slm"));

    let merge = row("OS-D13-005");
    assert_eq!(merge.status, Status::Implemented);
    assert!(merge.evidence.contains(&"os_durability_merge_reclaim"));

    let durability = row("OS-D13-006");
    assert_eq!(durability.status, Status::Implemented);
    assert!(durability
        .evidence
        .contains(&"os_durability_ack_survives_crash"));

    for row in ROWS {
        for limitation in row.limitations {
            assert!(
                !limitation.contains("pre-durability")
                    && !limitation.contains("until the durability increment"),
                "[{}] still advertises the retired limitation: {limitation}",
                row.feature_id
            );
        }
    }
}
