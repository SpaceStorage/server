//! `023` T231: the blocking-pool audit (constitution II, `FR-OS-1716`).
//!
//! Two layers, because a promise about *where* IO runs is only worth as much as
//! the two halves that can break it:
//!
//! 1. **Runtime.** Every durability entry point the request path reaches —
//!    segment write, mmap open, fsync, WAL append, manifest publication, flush,
//!    merge rewrite/commit/delete and snapshot copy/meta, plus recovery replay —
//!    must record [`ExecContext::OffWorker`] while a live lab serves real HTTP
//!    requests. The seam's own log is the observation; this case fails naming
//!    the site that ran on a Tokio worker.
//! 2. **Source.** A new inline `std::fs` write/fsync/whole-file read on a
//!    request-path module fails by name even if no test happens to exercise it.
//!    The seam files are the explicit allow-list; nothing else may touch the
//!    filesystem from a request path.
//!
//! ```text
//! cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_blocking_audit
//! ```

#![cfg(all(feature = "opensearch", unix))]

mod support;

use std::path::{Path, PathBuf};

use serde_json::json;
use spacestorage_search::store::blocking::{self, ExecContext, SiteClass, DURABILITY_SITES};

use support::os_live::OsLab;

// ---------------------------------------------------------------------------
// 1. Runtime: every durability entry point records OffWorker
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_durability_entry_points_record_off_worker() {
    let log = blocking::global_log();
    log.clear();

    let mut lab = OsLab::boot().await;
    assert_eq!(
        lab.json(
            "PUT",
            "/blocking",
            &json!({"mappings": {"properties": {
                "n": {"type": "integer"},
                "label": {"type": "keyword"}
            }}})
        )
        .await
        .status,
        200
    );

    // The deterministic fixture is multi-segment on purpose: a one-segment shard
    // cannot exercise a merge, and a merge is the IO this audit guards.
    let corpus = spacestorage_search::perf_corpus::OsPerfCorpus::small()
        .install(&lab.engine)
        .await
        .expect("install os_perf_v1 at the small scale");
    assert!(corpus.segments > corpus.shards, "the fixture must be multi-segment");

    for ordinal in 0..6 {
        let reply = lab
            .json(
                "PUT",
                &format!("/blocking/_doc/{ordinal}?refresh=true"),
                &json!({"n": ordinal, "label": format!("l{ordinal}")}),
            )
            .await;
        assert_eq!(reply.status, 201, "{}", reply.text());
    }
    let deleted = lab.request("DELETE", "/blocking/_doc/0?refresh=true").await;
    assert_eq!(deleted.status, 200, "{}", deleted.text());

    // Refreshing the fixture would rebuild it as one segment per shard and hide
    // the merge; the refresh below therefore touches only the plain index.
    let refreshed = lab.request("POST", "/blocking/_refresh").await;
    assert_eq!(refreshed.status, 200, "{}", refreshed.text());
    let flushed = lab.request("POST", "/blocking/_flush").await;
    assert_eq!(flushed.status, 200, "{}", flushed.text());
    let merged = lab
        .request(
            "POST",
            "/os_perf_0/_forcemerge?max_num_segments=1&flush=true",
        )
        .await;
    assert_eq!(merged.status, 200, "{}", merged.text());
    let merges = merged
        .json()
        .pointer("/indices")
        .and_then(serde_json::Value::as_object)
        .map(|indices| {
            indices
                .values()
                .filter_map(|index| index.get("shards").and_then(serde_json::Value::as_object))
                .flat_map(|shards| shards.values())
                .filter_map(serde_json::Value::as_array)
                .flatten()
                .filter_map(|report| report.get("merges").and_then(serde_json::Value::as_u64))
                .sum::<u64>()
        })
        .unwrap_or(0);
    assert!(
        merges > 0,
        "the forcemerge must report at least one real merge, not a no-op: {}",
        merged.text()
    );

    // Snapshot copy + snapshot metadata.
    assert_eq!(
        lab.json(
            "PUT",
            "/_snapshot/blocking-repo",
            &json!({"type": "fs", "settings": {"location": "blocking-snapshots"}})
        )
        .await
        .status,
        200
    );
    let snapshot = lab
        .json(
            "PUT",
            "/_snapshot/blocking-repo/snap1?wait_for_completion=true",
            &json!({"indices": "blocking"}),
        )
        .await;
    assert_eq!(snapshot.status, 200, "{}", snapshot.text());

    // Reopen: recovery replay is a blocking entry point too. The write below is
    // deliberately not flushed, so the tail really is recovered from the WAL.
    let tail = lab
        .json(
            "PUT",
            "/blocking/_doc/tail?refresh=false",
            &json!({"n": 99, "label": "tail"}),
        )
        .await;
    assert_eq!(tail.status, 201, "{}", tail.text());
    lab.restart().await;
    let answered = lab
        .json(
            "POST",
            "/blocking/_search",
            &json!({"size": 10, "query": {"match_all": {}}}),
        )
        .await;
    assert_eq!(answered.status, 200, "{}", answered.text());

    // Every recorded observation in this binary is off the worker pool.
    let violations = log.violations();
    assert!(
        violations.is_empty(),
        "blocking work ran on a Tokio worker: {violations:#?}"
    );

    // The workload reached each class, so an unobserved class is a real hole
    // rather than a quiet skip.
    let counts = log.class_counts();
    for class in [
        SiteClass::Segment,
        SiteClass::Flush,
        SiteClass::Merge,
        SiteClass::Snapshot,
        SiteClass::Recovery,
        SiteClass::Manifest,
        SiteClass::Wal,
    ] {
        assert!(
            counts.get(&class).copied().unwrap_or(0) > 0,
            "the live workload never reached a `{}` site; counts: {counts:?}",
            class.as_str()
        );
    }

    // Every engineered durability site that ran is OffWorker by name.
    for site in DURABILITY_SITES {
        let entries = log.by_site(site);
        if entries.is_empty() {
            continue;
        }
        assert!(
            entries
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "durability site `{site}` ran on a worker: {entries:#?}"
        );
    }

    // The seam's own aggregate assertion agrees.
    if let Err(offenders) = blocking::assert_all_off_worker(log) {
        panic!("durability sites on the worker pool: {offenders:#?}");
    }

    // An inline filesystem call placed on the request path is still reported by
    // name — the detector is live, not a constant `Ok`.
    let probe = std::env::temp_dir().join(format!("os-blocking-probe-{}", std::process::id()));
    blocking::observe_inline("raw_std_fs_write", || {
        std::fs::write(&probe, b"x").expect("probe write");
        std::fs::read(&probe).expect("probe read");
        std::fs::remove_file(&probe).expect("probe remove");
    });
    assert_eq!(
        log.violation_sites(),
        vec!["raw_std_fs_write"],
        "an inline request-path filesystem call must be reported by name"
    );
    log.clear();
}

// ---------------------------------------------------------------------------
// 2. Source: no inline `std::fs` on a request path outside the seam
// ---------------------------------------------------------------------------

/// Files that *are* the blocking seam and may call the filesystem directly.
///
/// - `store/blocking.rs` owns `spawn_blocking`, fsync, atomic write and every
///   leaf syscall; that is the seam.
/// - `http/compression.rs` reads a gzip *decoder* buffer (`read_to_end` on an
///   in-memory `flate2` reader), not a file.
const ALLOWED: &[&str] = &[
    "crates/search/src/store/blocking.rs",
    "crates/handler-elasticsearch/src/http/compression.rs",
];

/// Request-path module trees that must never touch the filesystem inline.
const REQUEST_PATH_DIRS: &[&str] = &[
    "crates/search/src/index",
    "crates/search/src/query",
    "crates/search/src/aggs",
    "crates/search/src/seg",
    "crates/search/src/store",
    "crates/search/src/vector",
    "crates/search/src/timeseries",
    "crates/search/src/lifecycle",
    "crates/search/src/ingest",
    "crates/search/src/script",
    "crates/search/src/sql",
    "crates/search/src/cluster",
    "crates/search/src/security",
    "crates/search/src/pipeline",
    "crates/search/src/transform",
    "crates/search/src/federation",
    "crates/handler-elasticsearch/src/routes",
    "crates/handler-elasticsearch/src/http",
    "crates/handler-elasticsearch/src/dispatch.rs",
];

/// Tokens that mean an inline filesystem call. `write_all(` is deliberately
/// absent: it is a socket write in the peer client, not a file write.
const FORBIDDEN: &[(&str, &str)] = &[
    ("std::fs::", "inline std::fs call"),
    ("OpenOptions", "inline file open options"),
    ("sync_all(", "inline fsync"),
    ("read_to_end(", "whole-file read"),
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

/// `#[cfg(test)] mod …` and `tests.rs` are not request paths. Test modules in
/// this tree live at the bottom of the file, so truncating at the attribute
/// keeps the scan honest and simple.
fn strip_test_module(text: &str) -> String {
    let mut offset = 0usize;
    for line in text.lines() {
        let start = offset;
        offset += line.len() + 1;
        if line.trim() != "#[cfg(test)]" {
            continue;
        }
        let tail: String = text[offset..].lines().take(2).collect::<Vec<_>>().join("\n");
        if tail.contains("mod ") {
            return text[..start].to_string();
        }
    }
    text.to_string()
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    files
}

#[test]
fn no_inline_filesystem_write_on_a_request_path() {
    let root = workspace_root();
    let mut scanned = 0usize;
    let mut defects: Vec<String> = Vec::new();
    for entry in REQUEST_PATH_DIRS {
        let path = root.join(entry);
        let files = if path.is_file() {
            vec![path]
        } else {
            rust_files(&path)
        };
        assert!(
            !files.is_empty(),
            "request-path tree `{entry}` does not exist; the scan would pass vacuously"
        );
        for file in files {
            let relative = file
                .strip_prefix(&root)
                .expect("inside workspace")
                .to_string_lossy()
                .replace('\\', "/");
            if relative.ends_with("tests.rs") || ALLOWED.contains(&relative.as_str()) {
                continue;
            }
            let text = std::fs::read_to_string(&file)
                .unwrap_or_else(|error| panic!("cannot read {relative}: {error}"));
            let source = strip_test_module(&text);
            for (number, line) in source.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("//") {
                    continue;
                }
                for (token, what) in FORBIDDEN {
                    if line.contains(token) {
                        defects.push(format!(
                            "{relative}:{}: {what} (`{token}`) on a request path: {}",
                            number + 1,
                            trimmed
                        ));
                    }
                }
            }
            scanned += 1;
        }
    }
    assert!(scanned > 50, "only {scanned} request-path files were scanned");
    assert!(
        defects.is_empty(),
        "inline filesystem work on a request path (use `store::blocking`):\n{}",
        defects.join("\n")
    );
}

#[test]
fn the_seam_itself_is_where_the_filesystem_calls_live() {
    let root = workspace_root();
    let seam = std::fs::read_to_string(root.join("crates/search/src/store/blocking.rs"))
        .expect("the blocking seam exists");
    for token in ["spawn_blocking", "fsync_path", "write_atomic", "ExecContext::OffWorker"] {
        assert!(
            seam.contains(token),
            "the seam no longer exposes `{token}`"
        );
    }
}
