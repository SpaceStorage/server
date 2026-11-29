#![cfg(feature = "complete-product")]
//! T072 (FR-011/FR-086; DoD 10–11; SC-009): the published WebDAV capability
//! table is complete and honest against
//! `specs/022-webdav-protocol/contracts/capability-matrix.md`:
//!
//! - every **Supported and tested** row carries `suite_a: true` when Suite A is
//!   green (and never an unsupported row),
//! - every **Unsupported by design** row carries a probe for a real refusal,
//! - every **Not yet implemented** row is listed,
//! - each row's status matches the contract, and the JSON twin exposes
//!   `suite_a_pass`, `suite_b_rows[]`, and the tag.
//!
//! Regenerate with `rustc scripts/webdav-capability-gen.rs -o target/webdav-capability-gen && ./target/webdav-capability-gen`.

use serde_json::Value;
use std::path::{Path, PathBuf};

const CONTRACT: &str = "specs/022-webdav-protocol/contracts/capability-matrix.md";
const TABLE_JSON: &str = "docs/webdav-capability-table.json";
const TABLE_MD: &str = "docs/webdav-capability-table.md";
const ARTIFACT_JSON: &str = "specs/022-webdav-protocol/artifacts/webdav-capability-table.json";
const ARTIFACT_MD: &str = "specs/022-webdav-protocol/artifacts/webdav-capability-table.md";

/// The Suite A probes that exercise the Unsupported-by-design rows.
const KNOWN_PROBES: &[&str] = &[
    "ACL",
    "VERSIONING",
    "SEARCH",
    "CALDAV",
    "BIND",
    "CLASS3",
    "DISTRIBUTED_LOCK",
    "WEBSOCKET",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    capability: String,
    status: &'static str,
}

/// Parse the contract's three-status tables (mirrors the generator).
fn parse_contract(text: &str) -> Vec<Row> {
    let mut status: Option<&'static str> = None;
    let mut rows = Vec::new();
    for line in text.lines() {
        if line.starts_with("## Supported and tested") {
            status = Some("supported");
        } else if line.starts_with("## Unsupported by design") {
            status = Some("unsupported_by_design");
        } else if line.starts_with("## Not yet implemented") {
            status = Some("not_yet_implemented");
        } else if line.starts_with("## ") {
            status = None;
        }
        let Some(st) = status else { continue };
        if !line.starts_with("| ") || line.contains("---") {
            continue;
        }
        let cells: Vec<String> = line
            .trim_matches('|')
            .split('|')
            .map(|c| c.trim().to_string())
            .collect();
        let Some(first) = cells.first() else { continue };
        if first.is_empty()
            || matches!(
                first.as_str(),
                "Method" | "Class" | "Behaviour" | "Capability" | "Status" | "Row"
            )
        {
            continue;
        }
        rows.push(Row {
            capability: first.clone(),
            status: st,
        });
    }
    rows
}

#[test]
fn capability_table_is_complete_and_matches_the_contract() {
    let root = workspace_root();
    let text = std::fs::read_to_string(root.join(CONTRACT)).expect("read capability contract");
    let expected = parse_contract(&text);

    // The contract itself must describe all three status classes.
    let supported = expected.iter().filter(|r| r.status == "supported").count();
    let unsupported = expected
        .iter()
        .filter(|r| r.status == "unsupported_by_design")
        .count();
    let nyi = expected
        .iter()
        .filter(|r| r.status == "not_yet_implemented")
        .count();
    assert!(supported >= 20, "Supported set must be fully listed: {supported}");
    assert_eq!(unsupported, KNOWN_PROBES.len(), "Unsupported-by-design set");
    assert_eq!(nyi, 2, "the Not-yet-implemented set is exactly two rows");

    // Every Unsupported-by-design capability must map to a real Suite A probe.
    for r in expected.iter().filter(|r| r.status == "unsupported_by_design") {
        let c = r.capability.to_ascii_lowercase();
        let covered = KNOWN_PROBES.iter().any(|p| {
            let p = p.to_ascii_lowercase();
            match p.as_str() {
                "acl" => c.contains("acl") || c.contains("access-control"),
                "versioning" => c.contains("versioning") || c.contains("deltav"),
                "search" => c.contains("search"),
                "caldav" => c.contains("caldav") || c.contains("carddav"),
                "bind" => c.contains("bind"),
                "class3" => c.contains("class 3"),
                "distributed_lock" => c.contains("distributed-lock"),
                "websocket" => c.contains("websocket") || c.contains("non-http"),
                _ => false,
            }
        });
        assert!(covered, "Unsupported row {:?} has no Suite A probe", r.capability);
    }
    // The documented Not-yet-implemented capabilities are present.
    assert!(expected.iter().any(|r| r.capability.contains("expand-property")));
    assert!(expected.iter().any(|r| r.capability.contains("auth-int")));

    // The committed generated artifacts must exist (regenerate on drift).
    let json = std::fs::read_to_string(root.join(TABLE_JSON))
        .expect("docs/webdav-capability-table.json (run scripts/webdav-capability-gen.rs)");
    let table: Value = serde_json::from_str(&json).expect("valid capability-table json");

    // Machine-readable twin keys (FR-086).
    assert!(table["suite_a_pass"].is_boolean(), "suite_a_pass key");
    assert!(table["suite_b_rows"].is_array(), "suite_b_rows[] key");
    assert!(table["tag"].is_string(), "tag key");

    let rows = table["rows"].as_array().expect("rows array");
    assert_eq!(
        rows.len(),
        expected.len(),
        "generated table must list every contract row"
    );

    // Statuses match the contract, row for row.
    for (got, want) in rows.iter().zip(expected.iter()) {
        assert_eq!(
            got["capability"].as_str(),
            Some(want.capability.as_str()),
            "row capability/order drift"
        );
        assert_eq!(got["status"].as_str(), Some(want.status), "status mismatch");
    }

    let suite_a_pass = table["suite_a_pass"].as_bool().unwrap();
    for row in rows {
        match row["status"].as_str().unwrap() {
            "supported" => {
                assert!(row["probe"].is_null(), "Supported row must not carry a probe");
                if suite_a_pass {
                    // Every Supported row is true when Suite A is green.
                    assert_eq!(row["suite_a"].as_bool(), Some(true), "suite_a when green");
                }
            }
            "unsupported_by_design" => {
                let probe = row["probe"].as_str().unwrap_or("");
                assert!(
                    KNOWN_PROBES.contains(&probe),
                    "Unsupported row {:?} has probe {probe:?} outside the registered set",
                    row["capability"]
                );
                assert_eq!(row["suite_a"].as_bool(), Some(false), "unsupported ⇒ suite_a false");
            }
            "not_yet_implemented" => {
                assert!(row["probe"].is_null(), "NYI row must not carry a probe");
                assert_eq!(row["suite_a"].as_bool(), Some(false), "NYI ⇒ suite_a false");
            }
            other => panic!("unexpected status {other}"),
        }
    }
}

#[test]
fn generated_table_is_copied_into_the_release_artifacts() {
    let root = workspace_root();
    let docs_md = std::fs::read_to_string(root.join(TABLE_MD)).expect("docs markdown");
    let docs_json = std::fs::read_to_string(root.join(TABLE_JSON)).expect("docs json");
    let art_md = std::fs::read_to_string(root.join(ARTIFACT_MD)).expect("artifact markdown");
    let art_json = std::fs::read_to_string(root.join(ARTIFACT_JSON)).expect("artifact json");
    assert_eq!(docs_md, art_md, "artifacts markdown drifted from docs");
    assert_eq!(docs_json, art_json, "artifacts json drifted from docs");
}
