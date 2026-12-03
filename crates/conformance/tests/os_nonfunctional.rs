//! `023` T234: non-functional assertions (`FR-OS-005`, `FR-OS-1719`,
//! `FR-OS-1720`).
//!
//! Five claims that are easy to lose silently, each pinned to a real run:
//!
//! - the advertised version band and cluster UUID come from the engine, never a
//!   hardcoded `8.15.0` / `"demo"` — in the live root response **and** in the
//!   live route sources (the frozen `020` shim in `router.rs` is the one named
//!   allow-list entry, and it is not on the live route tree);
//! - an authenticated surface refuses `demo:demo` with `401`;
//! - no status line falls through to the legacy `"Error"` phrase;
//! - a search carries a timeout that the engine actually honours;
//! - a write carries a quorum level that an unsatisfiable value is refused by
//!   name rather than ignored.
//!
//! ```text
//! cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_nonfunctional
//! ```

#![cfg(feature = "opensearch")]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use spacestorage_handler_elasticsearch::http::response::reason_phrase;
use spacestorage_search::query::SearchRequest;
use spacestorage_search::security::SecurityModel;

use support::os_live::{basic_token, OsLab, AUTH};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

/// Everything before the first `#[cfg(test)]`, i.e. the production surface.
/// Comment-only lines are dropped: the scan is about code, not prose.
fn production_text(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.trim_start().starts_with("#[cfg(test)]") {
            break;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn rust_sources(root: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()));
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
                found.push((path, text));
            }
        }
    }
    found.sort();
    found
}

/// `router.rs` is the frozen `020` compatibility shim. It is the only file
/// allowed to carry the legacy `8.15.0` / `"demo"` literals, and no live route
/// may depend on it (`routes/root.rs` reads the engine instead).
fn frozen_legacy_shim() -> PathBuf {
    workspace_root().join("crates/handler-elasticsearch/src/router.rs")
}

#[tokio::test]
async fn os_nonfunctional_no_hardcoded_version_band_or_cluster_uuid() {
    let lab = OsLab::boot().await;
    let root = lab.request("GET", "/").await;
    assert_eq!(root.status, 200, "{}", root.text());
    let body = root.json();

    let engine_band = lab.engine.version_band();
    assert_eq!(
        body["version"]["number"], engine_band.number,
        "the root response must report the engine's configured band"
    );
    assert_eq!(body["version"]["distribution"], engine_band.distribution);
    assert_ne!(body["version"]["number"], "8.15.0", "{}", body);

    let uuid = body["cluster_uuid"].as_str().expect("cluster_uuid");
    assert_ne!(uuid, "demo", "the cluster UUID must be derived, not a literal");
    assert_eq!(uuid, lab.engine.cluster_uuid().to_string());
    assert!(
        body["version"].get("lucene_version").is_none(),
        "the engine is not Lucene; an invented lucene_version is a fake: {body}"
    );

    // Source scan: no live route may reintroduce either literal.
    let routes = workspace_root().join("crates/handler-elasticsearch/src/routes");
    let mut defects = Vec::new();
    for (path, text) in rust_sources(&routes) {
        let code = production_text(&text);
        if code.contains("8.15.0") {
            defects.push(format!("{} hardcodes `8.15.0`", path.display()));
        }
        if code.contains("\"cluster_uuid\"") && code.contains("\"demo\"") {
            defects.push(format!(
                "{} hardcodes a `\"demo\"` cluster UUID",
                path.display()
            ));
        }
    }
    assert!(defects.is_empty(), "{}", defects.join("\n"));

    // The legacy literals exist in exactly one place, and that place is the
    // frozen shim — everything else in production is derived.
    let shim = frozen_legacy_shim();
    for tree in [
        "crates/handler-elasticsearch/src",
        "crates/search/src",
    ] {
        for (path, text) in rust_sources(&workspace_root().join(tree)) {
            if path == shim {
                continue;
            }
            let code = production_text(&text);
            if code.contains("8.15.0") {
                defects.push(format!(
                    "{} carries the literal `8.15.0` outside the frozen shim",
                    path.display()
                ));
            }
            if code.contains("\"cluster_uuid\"") && code.contains("\"demo\"") {
                defects.push(format!(
                    "{} carries a `\"demo\"` cluster UUID outside the frozen shim",
                    path.display()
                ));
            }
        }
    }
    assert!(
        defects.is_empty(),
        "hardcoded identity outside {}, the declared `020` compatibility shim:\n{}",
        shim.display(),
        defects.join("\n")
    );
}

#[tokio::test]
async fn os_nonfunctional_demo_credential_is_refused_on_an_authenticated_surface() {
    let model = SecurityModel::new();
    model.provision_basic("admin", "admin-secret");
    model.roles().map_role("admin", "all_access");
    let lab = OsLab::boot_with_security(Arc::new(model)).await;

    // The compatibility credential is no longer an identity once a real model
    // is wired: it is a syntactically valid Basic token with no principal.
    let denied = lab
        .request_auth("GET", "/", "Basic", &basic_token("demo", "demo"))
        .await;
    assert_eq!(denied.status, 401, "{}", denied.text());
    assert_eq!(denied.error_type(), "security_exception", "{}", denied.text());

    // No credential at all is refused the same way, and the real admin works.
    let anonymous = lab.request("GET", "/").await;
    assert_eq!(anonymous.status, 401, "{}", anonymous.text());
    let admin = lab
        .request_auth("GET", "/", "Basic", &basic_token("admin", "admin-secret"))
        .await;
    assert_eq!(admin.status, 200, "{}", admin.text());
}

#[tokio::test]
async fn os_nonfunctional_no_status_line_falls_through_to_error() {
    for status in 100..=599u16 {
        assert_ne!(
            reason_phrase(status),
            "Error",
            "status {status} still falls through to the legacy phrase"
        );
        assert!(
            !reason_phrase(status).is_empty(),
            "status {status} has an empty reason phrase"
        );
    }
    for (status, expected) in [
        (200, "OK"),
        (201, "Created"),
        (204, "No Content"),
        (400, "Bad Request"),
        (401, "Unauthorized"),
        (403, "Forbidden"),
        (404, "Not Found"),
        (409, "Conflict"),
        (413, "Payload Too Large"),
        (429, "Too Many Requests"),
        (500, "Internal Server Error"),
        (503, "Service Unavailable"),
    ] {
        assert_eq!(reason_phrase(status), expected, "status {status}");
    }

    // The live wire agrees with the table.
    let lab = OsLab::boot().await;
    for (method, path) in [
        ("GET", "/no-such-index"),
        ("DELETE", "/no-such-index"),
        ("GET", "/_cluster/reroute"),
        ("PUT", "/made/_doc/1?wait_for_active_shards=9"),
    ] {
        let reply = lab.request(method, path).await;
        assert_ne!(reply.reason, "Error", "{method} {path} -> {}", reply.reason);
        assert_eq!(
            reply.reason,
            reason_phrase(reply.status),
            "{method} {path} status {}",
            reply.status
        );
    }
}

#[tokio::test]
async fn os_nonfunctional_every_search_carries_an_honoured_timeout() {
    let lab = OsLab::boot().await;
    assert_eq!(
        lab.json("PUT", "/timed", &json!({ "mappings": { "properties": { "n": { "type": "long" } } } }))
            .await
            .status,
        200
    );
    assert_eq!(
        lab.json("PUT", "/timed/_doc/1", &json!({ "n": 1 })).await.status,
        201
    );
    assert_eq!(lab.request("POST", "/timed/_refresh").await.status, 200);

    // A caller-supplied timeout is refused by name, never silently ignored.
    let query_timeout = lab.request("GET", "/timed/_search?timeout=1s").await;
    assert_eq!(query_timeout.status, 400, "{}", query_timeout.text());
    assert!(
        query_timeout.error_reason().contains("timeout"),
        "the refusal must name `timeout`: {}",
        query_timeout.error_reason()
    );
    let body_timeout = lab
        .json("POST", "/timed/_search", &json!({ "timeout": "1s" }))
        .await;
    assert_eq!(body_timeout.status, 400, "{}", body_timeout.text());
    assert!(
        body_timeout.error_reason().contains("timeout"),
        "the refusal must name `timeout`: {}",
        body_timeout.error_reason()
    );

    // The engine request carries the timeout and honours it: a zero budget
    // reports `timed_out: true`, and the default reports `false`.
    let ok = lab
        .engine
        .search("timed", &SearchRequest::default())
        .expect("default search");
    assert!(!ok.timed_out, "an unbounded search must not claim a timeout");
    assert!(ok.shards.total >= 1, "the envelope carries a shard count");
    let timed_out = search_with_timeout(&lab, Duration::ZERO, "timed");
    assert!(
        timed_out.timed_out,
        "a zero timeout must be honoured, not dropped"
    );

    let envelope = lab.request("GET", "/timed/_search").await;
    assert_eq!(envelope.status, 200, "{}", envelope.text());
    let body = envelope.json();
    assert!(
        body["timed_out"].is_boolean(),
        "every search envelope carries `timed_out`: {body}"
    );
    assert!(
        body["_shards"]["total"].as_u64().unwrap_or(0) >= 1,
        "every search envelope carries its shard accounting: {body}"
    );
}

fn search_with_timeout(
    lab: &OsLab,
    timeout: Duration,
    index: &str,
) -> spacestorage_search::query::SearchResponse {
    let request = SearchRequest {
        timeout: Some(timeout),
        ..SearchRequest::default()
    };
    lab.engine
        .search(index, &request)
        .expect("timeout search executes")
}

#[tokio::test]
async fn os_nonfunctional_every_write_carries_a_quorum_level() {
    let lab = OsLab::boot().await;
    assert_eq!(lab.request("PUT", "/quorum").await.status, 200);

    // A satisfied level is accepted and acknowledged.
    let accepted = lab
        .json("PUT", "/quorum/_doc/1?wait_for_active_shards=1", &json!({ "n": 1 }))
        .await;
    assert_eq!(accepted.status, 201, "{}", accepted.text());
    assert_eq!(accepted.json()["result"], "created");

    // An unsatisfiable level is refused by name with the real active-shard
    // count, not silently downgraded to a single shard.
    let refused = lab
        .json("PUT", "/quorum/_doc/2?wait_for_active_shards=2", &json!({ "n": 2 }))
        .await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    assert_eq!(refused.error_type(), "illegal_argument_exception", "{}", refused.text());
    let reason = refused.error_reason();
    assert!(
        reason.contains("wait_for_active_shards"),
        "the refusal must name the quorum parameter: {reason}"
    );
    assert!(
        reason.contains("1 active shard"),
        "the refusal must state the real active-shard count: {reason}"
    );

    // The refused write left no document behind.
    let search = lab.request("POST", "/quorum/_refresh").await;
    assert_eq!(search.status, 200, "{}", search.text());
    let hits = lab.json("GET", "/quorum/_search", &json!({})).await;
    assert_eq!(hits.json()["hits"]["total"]["value"], 1, "{}", hits.text());
}

#[tokio::test]
async fn os_nonfunctional_the_compatibility_header_still_works_without_security() {
    // `demo:demo` remains the documented compatibility fixture on the lab node
    // that wires no identity store; `AUTH` is what every other `os_*` test
    // sends. The refusal above is the authenticated-surface claim.
    let lab = OsLab::boot().await;
    let reply = lab.request_with("GET", "/", &[("Authorization", AUTH)], &[]).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
}
