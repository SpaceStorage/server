//! `025` T221/T222 gate: known-limitations closure and the final ledger
//! (`FR-CH-278`; `contracts/feature-matrix.md`, `contracts/conformance-profiles.md`).
//!
//! T221 does not delete limitations: every residual is either closed with a
//! gate or recorded with its exact scope. This gate proves that the milestone
//! ledger and the context graph say what the matrix says — the W7 rows carry a
//! gate binary or a named boundary, the `ch-complete` profile is the recorded
//! merge gate, and the two user-visible refusals that are *not* implementations
//! (`CH-PROTO-007/008`, native compression) stay at `INVESTIGATED`.
//!
//! T222 advances the matrix only where a gate exists, and the rendered
//! compatibility report must agree with the rows byte for byte.

#![cfg(feature = "ch-complete")]

use std::path::{Path, PathBuf};

use spacestorage_conformance::ch_matrix;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(relative: &str) -> String {
    let path = workspace_root().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn rows() -> Vec<ch_matrix::MatrixRow> {
    let json = std::fs::read_to_string(ch_matrix::matrix_json_path()).expect("matrix JSON");
    ch_matrix::rows_from_json(&json).expect("parse matrix rows")
}

fn row(id: &str) -> ch_matrix::MatrixRow {
    rows()
        .into_iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("matrix is missing {id}"))
}

/// T221: the ledger records the W7 wave, the `ch-complete` gate and every
/// residual with its exact scope instead of dropping the row.
#[test]
fn t221_ledger_records_ch_complete_and_the_honest_residuals() {
    let ledger = read("docs/milestones/009-full-product.md");
    for needle in [
        "ch-complete",
        "--features ch-complete",
        "ch_complete_backup",
        "ch_complete_operability",
        "ch_complete_errors",
        "ch_complete_gate",
        "twice",
    ] {
        assert!(
            ledger.contains(needle),
            "the milestone ledger does not record `{needle}`"
        );
    }
    assert!(
        !ledger.contains("W7 is not started") && !ledger.contains("W7 not started"),
        "the ledger still claims W7 did not start"
    );

    // Residuals survive the wave close; each keeps its owner/scope.
    for needle in [
        "T235",
        "LZ4/ZSTD",
        "projection",
        "grant table",
        "audit",
        "backup",
        "encryption",
    ] {
        assert!(
            ledger.to_lowercase().contains(&needle.to_lowercase()),
            "the ledger dropped the residual `{needle}`"
        );
    }
}

/// T221: the context graph names the W7 wave and each gate, so an agent can
/// find the evidence without reading `tasks.md` first.
#[test]
fn t221_context_graph_names_the_w7_gates() {
    let graph = read("docs/agent-context-graph.md");
    for needle in [
        "W7",
        "ch-complete",
        "ch_complete_backup",
        "ch_complete_operability",
        "ch_complete_errors",
        "ch_complete_gate",
    ] {
        assert!(
            graph.contains(needle),
            "the context graph does not name `{needle}`"
        );
    }

    let json = read("docs/agent-context-graph.json");
    let _: serde_json::Value = serde_json::from_str(&json).expect("context graph JSON parses");
    assert!(
        json.contains("W7") && json.contains("ch-complete"),
        "the machine outline does not record the W7 wave"
    );
}

/// T221: every W7 row is either advanced with a gate or held at an honest rung
/// with a non-empty boundary. The two native-compression rows stay refusals.
#[test]
fn t221_every_w7_row_has_evidence_or_a_named_boundary() {
    let w7: Vec<ch_matrix::MatrixRow> = rows()
        .into_iter()
        .filter(|row| row.wave == "W7")
        .collect();
    assert!(!w7.is_empty(), "the matrix has no W7 rows");

    for row in &w7 {
        assert!(
            !row.notes.trim().is_empty(),
            "{} has no evidence or boundary note",
            row.id
        );
        if row.status == "INTEGRATION TESTED" {
            assert!(
                row.notes.contains("ch_complete_"),
                "{} is INTEGRATION TESTED without naming a ch_complete_ gate: {}",
                row.id,
                row.notes
            );
        } else {
            assert!(
                row.notes.len() >= 12,
                "{} stays at {} with a one-word note",
                row.id,
                row.status
            );
        }
    }

    // `T216` resolved stock-client compression as a stated refusal, never as a
    // codec. These two rows must not move past the honest rung.
    for id in ["CH-PROTO-007", "CH-PROTO-008"] {
        let row = row(id);
        assert_eq!(row.wave, "W7", "{id} left W7");
        assert_eq!(row.status, "INVESTIGATED", "{id} claims a codec");
        assert!(
            row.notes.to_lowercase().contains("refus"),
            "{id} does not record the refusal: {}",
            row.notes
        );
    }

    // Optional differential parity remains deliberately unmeasured.
    let differential = row("CH-OPS-018");
    assert_eq!(differential.status, "NOT INVESTIGATED");
    assert!(differential.notes.to_lowercase().contains("optional"));
}

/// T222: the matrix advance is gate-backed, and the rendered compatibility
/// report is the same classification the rows describe.
#[test]
fn t222_the_w7_advance_and_the_compatibility_report_agree() {
    for id in [
        "CH-STORAGE-028",
        "CH-SEC-017",
        "CH-OPS-003",
        "CH-OPS-008",
        "CH-OPS-010",
        "CH-OPS-011",
        "CH-OPS-019",
    ] {
        let row = row(id);
        assert_eq!(
            ch_matrix::classify(&row),
            ch_matrix::CompatibilityClass::Implemented,
            "{id} did not advance to implemented: {} / {}",
            row.status,
            row.notes
        );
    }

    let report = ch_matrix::compatibility_report().unwrap_or_else(|errors| panic!("{errors:#?}"));
    let problems = ch_matrix::check_compatibility_artifact(&report);
    assert!(problems.is_empty(), "{problems:#?}");
    assert_eq!(report.rows.len(), 386, "the matrix lost or gained a row");

    let rendered = read("specs/025-clickhouse-analytics/artifacts/compatibility-report.md");
    assert_eq!(rendered, ch_matrix::render(&report), "report drifted");
    assert!(
        rendered.contains("CH-OPS-003") && rendered.contains("CH-STORAGE-028"),
        "the report omits the W7 rows"
    );

    // The performance method/result is recorded, not just asserted in a row.
    let perf = read("docs/clickhouse-performance.md");
    assert!(perf.contains("T214"), "the performance method is not recorded");
    assert!(perf.contains("Not measured"), "the unmeasured list is missing");
}
