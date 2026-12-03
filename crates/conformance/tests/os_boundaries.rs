//! `023` T235: documented boundaries (`FR-OS-1901`, `FR-OS-1905`,
//! `FR-OS-1910`, `FR-OS-1912`).
//!
//! Four dependencies this product deliberately does not fake. Each test does
//! two things: it drives the real refusal over the live HTTP surface and checks
//! that the wording names the capability and its matrix row, and it checks that
//! the row itself exists in [`ROWS`] with a `unsupported` status, that exact
//! probe, and a note saying what is not provided. A boundary that exists only
//! as prose fails here.
//!
//! ```text
//! cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_boundaries
//! ```

#![cfg(feature = "opensearch")]

mod support;

use serde_json::json;
use spacestorage_search::capability::{CapabilityRow, Status, ROWS};

use support::os_live::{OsLab, Reply};

fn row(feature_id: &str) -> &'static CapabilityRow {
    ROWS.iter()
        .find(|row| row.feature_id == feature_id)
        .unwrap_or_else(|| panic!("capability row {feature_id} is missing"))
}

/// The row must be a refused boundary with this exact probe and a note saying
/// what is not provided. `not_applicable` is allowed (a JVM plugin model is
/// structurally absent) and `partial` is allowed (peer federation works while
/// the foreign endpoint is refused), each with its required documentation.
fn assert_boundary_row(feature_id: &str, probe: &str, needle: &str) {
    let row = row(feature_id);
    assert!(
        matches!(
            row.status,
            Status::Unsupported | Status::NotApplicable | Status::Partial
        ),
        "{feature_id} claims a status its boundary probe cannot prove: {:?}",
        row.status
    );
    if row.status == Status::NotApplicable {
        assert!(
            row.rationale.is_some_and(|text| !text.trim().is_empty()),
            "{feature_id} is `not_applicable` without a rationale"
        );
    }
    if row.status == Status::Partial {
        assert!(
            !row.limitations.is_empty(),
            "{feature_id} is `partial` without a documented limitation"
        );
    }
    assert_eq!(row.probe, Some(probe), "{feature_id} probe drifted");
    let mut documented = String::new();
    documented.push_str(row.notes.unwrap_or_default());
    documented.push(' ');
    documented.push_str(row.rationale.unwrap_or_default());
    documented.push(' ');
    documented.push_str(&row.limitations.join(" "));
    assert!(
        documented.contains(needle),
        "{feature_id} must say what is not provided or why: {documented}"
    );
}

fn assert_named_refusal(reply: &Reply, row_id: &str, needles: &[&str]) {
    assert_eq!(reply.status, 400, "{}", reply.text());
    let reason = reply.error_reason();
    for needle in needles.iter().chain(std::iter::once(&row_id)) {
        assert!(
            reason.contains(needle),
            "the refusal must name `{needle}`: {reason}"
        );
    }
}

#[tokio::test]
async fn os_boundary_ml_model_serving() {
    let lab = OsLab::boot().await;
    let reply = lab.request("GET", "/_plugins/_ml/models").await;
    assert_named_refusal(&reply, "OS-D14-008", &["[unsupported_plugin]", "_ml"]);
    assert_eq!(reply.error_type(), "unsupported_operation", "{}", reply.text());

    // The refusal is a boundary, not a fake model list.
    assert!(
        reply.json().get("models").is_none(),
        "a boundary must not return a fabricated model list: {}",
        reply.text()
    );
    assert_boundary_row("OS-D14-008", "os_probe_ml_boundary", "no model runtime");
}

#[tokio::test]
async fn os_boundary_geoip_database() {
    let lab = OsLab::boot().await;
    let reply = lab
        .json(
            "PUT",
            "/_ingest/pipeline/geo",
            &json!({ "processors": [{ "geoip": { "field": "ip" } }] }),
        )
        .await;
    assert_eq!(reply.status, 400, "{}", reply.text());
    let reason = reply.error_reason();
    assert!(
        reason.contains("geoip"),
        "the refusal must name the missing data source: {reason}"
    );

    // Nothing was stored: the pipeline write is refused, not degraded.
    let stored = lab.request("GET", "/_ingest/pipeline/geo").await;
    assert_eq!(stored.status, 404, "{}", stored.text());

    assert_boundary_row("OS-D11-004", "os_probe_ingest_external", "external data source");
}

#[tokio::test]
async fn os_boundary_plugin_binary_compatibility() {
    let lab = OsLab::boot().await;
    let reply = lab.json("POST", "/_plugins/_install", &json!({})).await;
    assert_named_refusal(
        &reply,
        "OS-D14-001",
        &["POST /_plugins/_install"],
    );
    assert_eq!(reply.error_type(), "unsupported_operation", "{}", reply.text());

    // The packaging model is named: there is no JVM, no ZIP and no
    // classloader, so an install cannot silently succeed.
    assert!(
        reply.error_reason().to_lowercase().contains("plugin"),
        "the refusal must name the packaging boundary: {}",
        reply.error_reason()
    );
    assert_boundary_row("OS-D14-001", "os_probe_plugin_zip", "JVM");
}

#[tokio::test]
async fn os_boundary_foreign_federation() {
    let lab = OsLab::boot().await;
    assert_eq!(lab.request("PUT", "/foreign-src").await.status, 200);
    lab.add_foreign_remote("west", "https://opensearch.example:9200")
        .await;

    let reply = lab
        .json(
            "POST",
            "/west:foreign-src/_search",
            &json!({ "query": { "match_all": {} } }),
        )
        .await;
    assert_named_refusal(&reply, "OS-D11-009", &["[foreign_federation]"]);
    assert!(
        reply.json().get("hits").is_none(),
        "a refused federation never returns hits: {}",
        reply.text()
    );

    assert_boundary_row(
        "OS-D11-009",
        "os_probe_ccs_foreign_remote_is_a_boundary",
        "foreign",
    );
}

#[tokio::test]
async fn os_boundaries_are_not_silently_reachable() {
    // Every boundary row named by this suite is reached through a real request,
    // and every live refusal names its own row — a boundary cannot be prose.
    let lab = OsLab::boot().await;
    for (path, row_id) in [
        ("/_plugins/_ml/models", "OS-D14-008"),
        ("/_plugins/_alerting/monitors", "OS-D14-009"),
        ("/_plugins/_anomaly_detection/detectors", "OS-D14-010"),
        ("/_plugins/_notifications/channels", "OS-D14-011"),
        ("/_plugins/_asynchronous_search", "OS-D14-012"),
        ("/_plugins/_replication", "OS-D14-013"),
    ] {
        let reply = lab.request("GET", path).await;
        assert_eq!(reply.status, 400, "{path}: {}", reply.text());
        assert!(
            reply.error_reason().contains(row_id),
            "{path} must name {row_id}: {}",
            reply.error_reason()
        );
    }
}
