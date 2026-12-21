//! `023` T068/T125: the SIGKILL crash matrix.
//!
//! Two layers share one `OS_CRASH_E2E` gate:
//!
//! - the engine child writes through the real engine and dies by `SIGKILL`
//!   (ack, translog append, refresh, flush);
//! - the live child boots the real HTTP endpoint on the parent's root, acks two
//!   documents over loopback HTTP, runs one lifecycle stage (refresh, flush,
//!   merge, snapshot) and dies by `SIGKILL`; the parent reopens the directory and
//!   reconnects over TCP (`T124`, `T125`). Every [`CrashPoint`] name has a
//!   scenario here.
//!
//! Run: `OS_CRASH_E2E=1 cargo test -p spacestorage-conformance \
//!       --features opensearch --test os_crash`

#![cfg(all(feature = "opensearch", unix))]

mod support;

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;

use serde_json::{Value, json};
use spacestorage_conformance::boot_one_node;
use spacestorage_search::SearchError;
use spacestorage_search::index::{VersionType, WriteParams};
use spacestorage_search::perf_corpus::{OsPerfCorpus, OsPerfProfile};
use spacestorage_search::query::SearchRequest;
use spacestorage_search::store::CrashPoint;

use support::os_live::{OsLab, encode_request, spawn_killed_live};
use support::wal_reboot::commit_container;

/// The engine-level scenarios (the live child covers the same names plus merge
/// and snapshot).
const ENGINE_SCENARIOS: &[&str] = &["pre_refresh", "post_refresh_pre_flush", "during_flush"];

/// Every [`CrashPoint`], mapped to the live scenario that exercises it. The
/// live child implements exactly these names, so a new crash point cannot be
/// added without a scenario and a parent case here.
const LIVE_SCENARIOS: &[(&str, CrashPoint)] = &[
    ("pre_refresh", CrashPoint::Acknowledged),
    ("post_refresh_pre_flush", CrashPoint::TranslogAppend),
    ("during_refresh", CrashPoint::Refresh),
    ("during_flush", CrashPoint::Flush),
    ("during_merge", CrashPoint::Merge),
    ("after_merge", CrashPoint::Merge),
    ("during_snapshot", CrashPoint::Snapshot),
    ("after_snapshot", CrashPoint::Snapshot),
];

/// One `ACKED <id> <version> <seq_no> <primary_term>` line from the child.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Acked {
    id: String,
    version: u64,
    seq_no: u64,
    primary_term: u64,
}

fn parse_acked(stdout: &[u8]) -> Vec<Acked> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("ACKED ")?;
            let mut fields = rest.split_whitespace();
            let id = fields.next()?.to_string();
            let version = fields.next()?.parse().ok()?;
            let seq_no = fields.next()?.parse().ok()?;
            let primary_term = fields.next()?.parse().ok()?;
            Some(Acked {
                id,
                version,
                seq_no,
                primary_term,
            })
        })
        .collect()
}

/// The child half: write, print, `SIGKILL`. It is a no-op unless the parent
/// opted in, so the test binary is safe to run without `OS_CRASH_E2E`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_child_process() {
    if std::env::var("OS_CRASH_E2E").as_deref() != Ok("1") {
        return;
    }
    let Ok(scenario) = std::env::var("OS_CRASH_SCENARIO") else {
        // Running the whole binary (e.g. `OS_CRASH_E2E=1 cargo test`): the
        // parent cases spawn this test with both variables set; without them
        // this half is intentionally inert.
        return;
    };
    let root = std::env::var("OS_CRASH_ROOT").expect("OS_CRASH_ROOT");

    let lab = boot_one_node(Path::new(&root)).await;
    // Committed container metadata must exist before catalog-backed index open
    // (`030` FR-012); creating the on-disk index first orphans segment metadata.
    commit_container(&lab, "demo", "crash", "search_index").await;
    let engine = lab
        .node
        .search
        .as_ref()
        .expect("the node must wire the search engine")
        .clone();
    engine
        .create_index(
            "crash",
            &json!({
                "mappings": {
                    "properties": {
                        "n": { "type": "integer" },
                        "label": { "type": "keyword" }
                    }
                }
            }),
        )
        .await
        .expect("create the crash index");

    let stable = engine
        .index_document(
            "crash",
            Some("stable"),
            &json!({ "n": 1, "label": "stable" }),
            &WriteParams::default(),
        )
        .await
        .expect("write stable doc");
    let external = engine
        .index_document(
            "crash",
            Some("external"),
            &json!({ "n": 2, "label": "external" }),
            &WriteParams {
                version: Some(3),
                version_type: Some(VersionType::External),
                ..Default::default()
            },
        )
        .await
        .expect("write external doc");

    for result in [&stable, &external] {
        println!(
            "ACKED {} {} {} {}",
            result.id, result.version, result.seq_no, result.primary_term
        );
    }
    std::io::stdout().flush().expect("flush ACKED lines");

    match scenario.as_str() {
        "pre_refresh" => {}
        "post_refresh_pre_flush" => {
            engine
                .refresh_index("crash")
                .await
                .expect("refresh before the kill");
        }
        "during_flush" => {
            let flushing = engine.clone();
            let _task = tokio::spawn(async move { flushing.flush_index("crash").await });
            // Let the flush start (offloaded fsync) and kill it mid-flight; the
            // flush may or may not finish, and recovery must still be exact.
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        other => panic!("unknown OS_CRASH_SCENARIO [{other}]"),
    }

    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-9", pid.as_str()])
        .status();
    // SIGKILL does not return; reaching here means the child did not die.
    panic!("SIGKILL did not terminate the child");
}

/// The live child half of T124/T125: boot the real HTTP endpoint on the
/// parent's root, ack two documents over loopback HTTP, run one lifecycle
/// stage, then die by a real `SIGKILL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_child() {
    if std::env::var("OS_CRASH_E2E").as_deref() != Ok("1") {
        return;
    }
    let Ok(scenario) = std::env::var("OS_CRASH_SCENARIO") else {
        return;
    };
    let root = std::env::var("OS_CRASH_ROOT").expect("OS_CRASH_ROOT");

    let lab = OsLab::boot_shared(root.as_str()).await;
    println!("PORT {}", lab.port);

    let created = lab
        .json(
            "PUT",
            "/crash_live",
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

    let bulk = lab
        .ndjson(
            "/_bulk",
            concat!(
                "{\"index\":{\"_index\":\"crash_live\",\"_id\":\"stable\"}}\n",
                "{\"n\":1,\"label\":\"stable\"}\n",
                "{\"index\":{\"_index\":\"crash_live\",\"_id\":\"external\",",
                "\"_version\":3,\"version_type\":\"external\"}}\n",
                "{\"n\":2,\"label\":\"external\"}\n"
            ),
        )
        .await;
    assert_eq!(bulk.status, 200, "bulk: {}", bulk.text());
    let body = bulk.json();
    assert_eq!(body["errors"], json!(false), "bulk reported errors: {body}");
    for item in body["items"].as_array().expect("bulk items") {
        let index = &item["index"];
        println!(
            "ACKED {} {} {} {}",
            index["_id"].as_str().expect("bulk _id"),
            index["_version"].as_u64().expect("bulk _version"),
            index["_seq_no"].as_u64().expect("bulk _seq_no"),
            index["_primary_term"].as_u64().expect("bulk _primary_term"),
        );
    }
    std::io::stdout().flush().expect("flush ACKED lines");

    match scenario.as_str() {
        // `CrashPoint::Acknowledged`: the acked write is the state under test.
        "pre_refresh" => {}
        // `CrashPoint::TranslogAppend`: a refresh happened, the flush did not.
        "post_refresh_pre_flush" => {
            let refreshed = lab.request("POST", "/crash_live/_refresh").await;
            assert_eq!(refreshed.status, 200, "refresh: {}", refreshed.text());
        }
        // `CrashPoint::Refresh`: kill while the new segment is being committed.
        "during_refresh" => {
            kill_while(lab.client().await, "POST", "/crash_live/_refresh", &[]).await;
        }
        // `CrashPoint::Flush`: kill while the flush fsyncs.
        "during_flush" => {
            kill_while(lab.client().await, "POST", "/crash_live/_flush", &[]).await;
        }
        // `CrashPoint::Merge`: a real multi-segment fixture, then a real merge.
        "during_merge" | "after_merge" => {
            let corpus = OsPerfCorpus::new(OsPerfProfile::scaled(20, 4));
            let report = corpus
                .install(&lab.engine)
                .await
                .expect("install the merge fixture");
            assert_eq!(
                report.segments, 40,
                "fixture must be multi-segment (20 per index)"
            );
            if scenario == "after_merge" {
                let merged = lab
                    .request("POST", "/os_perf_0/_forcemerge?max_num_segments=1")
                    .await;
                assert_eq!(merged.status, 200, "forcemerge: {}", merged.text());
            } else {
                kill_while(
                    lab.client().await,
                    "POST",
                    "/os_perf_0/_forcemerge?max_num_segments=1",
                    &[],
                )
                .await;
            }
        }
        // `CrashPoint::Snapshot`: kill during the copy, or after the commit.
        "during_snapshot" | "after_snapshot" => {
            // A snapshot captures committed segments: refresh first so the
            // acked documents are in the captured generation.
            let refreshed = lab.request("POST", "/crash_live/_refresh").await;
            assert_eq!(
                refreshed.status,
                200,
                "snapshot refresh: {}",
                refreshed.text()
            );
            let repo = lab
                .json(
                    "PUT",
                    "/_snapshot/fs",
                    &json!({ "type": "fs", "settings": { "location": "snapshots" } }),
                )
                .await;
            assert_eq!(repo.status, 200, "repository: {}", repo.text());
            if scenario == "after_snapshot" {
                let snap = lab
                    .json(
                        "PUT",
                        "/_snapshot/fs/snap1?wait_for_completion=true",
                        &json!({ "indices": "crash_live" }),
                    )
                    .await;
                assert_eq!(snap.status, 200, "snapshot: {}", snap.text());
            } else {
                kill_while(
                    lab.client().await,
                    "PUT",
                    "/_snapshot/fs/snap1",
                    br#"{"indices":"crash_live"}"#,
                )
                .await;
            }
        }
        other => panic!("unknown OS_CRASH_SCENARIO [{other}]"),
    }

    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-9", pid.as_str()])
        .status();
    panic!("SIGKILL did not terminate the live child");
}

/// Send one request on a client that the parent process will kill mid-flight.
async fn kill_while(mut client: support::os_live::OsClient, method: &str, path: &str, body: &[u8]) {
    let bytes = encode_request(method, path, &[], body);
    let _task = tokio::spawn(async move {
        client.write(&bytes).await;
        let _ = client.read_reply().await;
    });
    // Let the stage start (offloaded fsync / merge / snapshot copy) and kill it.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
}

/// `T125`: every crash point has a live scenario; the mapping cannot drift.
#[test]
fn every_crash_point_has_a_live_scenario() {
    for point in CrashPoint::ALL {
        assert!(
            LIVE_SCENARIOS.iter().any(|(_, mapped)| *mapped == point),
            "crash point [{point}] has no live scenario"
        );
    }
    for scenario in ENGINE_SCENARIOS {
        assert!(
            LIVE_SCENARIOS.iter().any(|(name, _)| name == scenario),
            "engine scenario [{scenario}] has no live counterpart"
        );
    }
}

async fn live_matrix(scenario: &str) {
    let run = spawn_killed_live("os_crash_live_child", scenario);
    for expected in ["stable", "external"] {
        assert!(
            run.acks.iter().any(|ack| ack.id == expected),
            "[{scenario}] the child did not ack [{expected}]; stdout:\n{}",
            run.stdout
        );
    }
    let lab = run.reboot().await;

    // Restart half: every read is a fresh TCP connection to the reopened port.
    for acked in &run.acks {
        let mut client = lab.client().await;
        client
            .write(&encode_request(
                "GET",
                &format!("/crash_live/_doc/{}", acked.id),
                &[],
                &[],
            ))
            .await;
        let reply = client.read_reply().await;
        assert_eq!(
            reply.status,
            200,
            "[{scenario}] acked document [{}] is missing after reboot: {}",
            acked.id,
            reply.text()
        );
        let body = reply.json();
        assert_eq!(
            body["_version"].as_u64(),
            Some(acked.version),
            "[{scenario}] [{}] _version changed",
            acked.id
        );
        assert_eq!(
            body["_seq_no"].as_u64(),
            Some(acked.seq_no),
            "[{scenario}] [{}] _seq_no changed",
            acked.id
        );
        assert_eq!(
            body["_primary_term"].as_u64(),
            Some(acked.primary_term),
            "[{scenario}] [{}] _primary_term changed",
            acked.id
        );
        let expected = if acked.id == "stable" {
            json!({ "n": 1, "label": "stable" })
        } else {
            json!({ "n": 2, "label": "external" })
        };
        assert_eq!(
            body["_source"], expected,
            "[{scenario}] [{}] _source changed",
            acked.id
        );
    }

    let refreshed = lab.request("POST", "/crash_live/_refresh").await;
    assert_eq!(
        refreshed.status,
        200,
        "[{scenario}] refresh: {}",
        refreshed.text()
    );
    let counted = lab.request("GET", "/crash_live/_count").await;
    assert_eq!(
        counted.json()["count"].as_u64(),
        Some(2),
        "[{scenario}] both documents must be searchable"
    );

    // The external version gate still refuses a stale write after recovery.
    let stale = lab
        .json(
            "PUT",
            "/crash_live/_doc/external?version=3&version_type=external",
            &json!({ "n": 2, "label": "stale" }),
        )
        .await;
    assert_eq!(
        stale.status,
        409,
        "[{scenario}] a stale external version must be refused: {}",
        stale.text()
    );

    match scenario {
        "during_merge" | "after_merge" => {
            let refreshed = lab.request("POST", "/os_perf_0/_refresh").await;
            assert_eq!(
                refreshed.status,
                200,
                "merge corpus refresh: {}",
                refreshed.text()
            );
            let counted = lab.request("GET", "/os_perf_0/_count").await;
            assert_eq!(
                counted.json()["count"].as_u64(),
                Some(20),
                "[{scenario}] the merge fixture lost or duplicated documents"
            );
            let segments = lab
                .engine
                .index("os_perf_0")
                .expect("the merge fixture index")
                .generation()
                .len();
            if scenario == "after_merge" {
                assert_eq!(
                    segments, 5,
                    "[{scenario}] an awaited merge must leave one segment per shard"
                );
            } else {
                assert!(
                    segments == 5 || segments == 20,
                    "[{scenario}] a killed merge must serve the pre-merge (20) or merged (5) set, got {segments}"
                );
            }
        }
        "during_snapshot" | "after_snapshot" => {
            let repo = lab
                .json(
                    "PUT",
                    "/_snapshot/fs",
                    &json!({ "type": "fs", "settings": { "location": "snapshots" } }),
                )
                .await;
            assert_eq!(repo.status, 200, "[{scenario}] repository: {}", repo.text());
            let info = lab.request("GET", "/_snapshot/fs/snap1").await;
            if scenario == "after_snapshot" {
                assert_eq!(
                    info.status,
                    200,
                    "[{scenario}] an awaited snapshot must exist: {}",
                    info.text()
                );
            } else {
                assert!(
                    info.status == 200 || info.status == 404,
                    "[{scenario}] a killed snapshot must be absent or complete, got {}: {}",
                    info.status,
                    info.text()
                );
            }
            if info.status == 200 {
                let restored = lab
                    .json(
                        "POST",
                        "/_snapshot/fs/snap1/_restore?wait_for_completion=true",
                        &json!({
                            "indices": "crash_live",
                            "rename_pattern": "crash_live",
                            "rename_replacement": "crash_live_restored"
                        }),
                    )
                    .await;
                assert_eq!(
                    restored.status,
                    200,
                    "[{scenario}] restore: {}",
                    restored.text()
                );
                assert_eq!(
                    restored.json()["restored"][0]["documents"].as_u64(),
                    Some(2),
                    "[{scenario}] the restored index must read back both documents"
                );
            } else {
                assert_eq!(scenario, "during_snapshot");
            }
        }
        _ => {}
    }

    // A subsequent write is accepted, so recovery left a writable index.
    let next = lab
        .json(
            "PUT",
            "/crash_live/_doc/external?version=4&version_type=external",
            &json!({ "n": 2, "label": "rewritten" }),
        )
        .await;
    assert_eq!(
        next.status,
        200,
        "[{scenario}] the next external version must be accepted: {}",
        next.text()
    );
    assert_eq!(next.json()["_version"].as_u64(), Some(4));
}

async fn crash_matrix(scenario: &str) {
    let root = tempfile::tempdir().expect("crash root");
    let exe = std::env::current_exe().expect("current test executable");
    let output = std::process::Command::new(exe)
        .args(["--exact", "os_crash_child_process", "--nocapture"])
        .env("OS_CRASH_E2E", "1")
        .env("OS_CRASH_SCENARIO", scenario)
        .env("OS_CRASH_ROOT", root.path())
        .output()
        .expect("run the crash child");

    assert_eq!(
        output.status.signal(),
        Some(9),
        "child [{scenario}] did not die by SIGKILL: status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let acked = parse_acked(&output.stdout);
    assert_eq!(
        acked.len(),
        2,
        "child [{scenario}] did not ack both documents; stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let lab = boot_one_node(root.path()).await;
    let engine = lab
        .node
        .search
        .as_ref()
        .expect("the rebooted node must wire the search engine")
        .clone();

    for record in &acked {
        let doc = engine
            .get_document("crash", &record.id, None)
            .expect("read the acked document after reboot");
        assert!(
            doc.found,
            "[{scenario}] document [{}] is missing after reboot",
            record.id
        );
        assert_eq!(
            doc.version, record.version,
            "[{scenario}] [{}] _version changed",
            record.id
        );
        assert_eq!(
            doc.seq_no, record.seq_no,
            "[{scenario}] [{}] _seq_no changed",
            record.id
        );
        assert_eq!(
            doc.primary_term, record.primary_term,
            "[{scenario}] [{}] _primary_term changed",
            record.id
        );
        let expected: Value = if record.id == "stable" {
            json!({ "n": 1, "label": "stable" })
        } else {
            json!({ "n": 2, "label": "external" })
        };
        assert_eq!(
            doc.source,
            Some(expected),
            "[{scenario}] [{}] _source changed",
            record.id
        );
    }

    engine
        .refresh_index("crash")
        .await
        .expect("refresh after reboot");
    let count = engine
        .count("crash", &SearchRequest::default())
        .expect("count after reboot");
    assert_eq!(count, 2, "[{scenario}] both documents must be searchable");

    let external = acked
        .iter()
        .find(|record| record.id == "external")
        .expect("external ack");
    let rewritten = engine
        .index_document(
            "crash",
            Some("external"),
            &json!({ "n": 2, "label": "rewritten" }),
            &WriteParams {
                version: Some(external.version + 1),
                version_type: Some(VersionType::External),
                ..Default::default()
            },
        )
        .await
        .expect("the next external version is accepted after recovery");
    assert_eq!(rewritten.version, external.version + 1);

    let stale = engine
        .index_document(
            "crash",
            Some("external"),
            &json!({ "n": 2, "label": "stale" }),
            &WriteParams {
                version: Some(external.version),
                version_type: Some(VersionType::External),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(stale, Err(SearchError::VersionConflict { .. })),
        "[{scenario}] a stale external version must be refused after recovery: {stale:?}"
    );

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_pre_refresh() {
    crash_matrix("pre_refresh").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_post_refresh_pre_flush() {
    crash_matrix("post_refresh_pre_flush").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_during_flush() {
    crash_matrix("during_flush").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_ack_survives_sigkill() {
    live_matrix("pre_refresh").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_post_refresh_pre_flush() {
    live_matrix("post_refresh_pre_flush").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_during_flush() {
    live_matrix("during_flush").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_during_refresh() {
    live_matrix("during_refresh").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_during_merge() {
    live_matrix("during_merge").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_after_merge() {
    live_matrix("after_merge").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_during_snapshot() {
    live_matrix("during_snapshot").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_crash_live_after_snapshot() {
    live_matrix("after_snapshot").await;
}
