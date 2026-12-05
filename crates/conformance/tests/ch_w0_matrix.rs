//! `025` W0: the feature matrix is machine-checkable (`T040`;
//! `contracts/conformance-profiles.md` §3.1, `contracts/feature-matrix.md`).
//!
//! The `ch-matrix --check` binary is the single validator: this test runs it,
//! then grades the rows it just validated. A row that claims a tested rung must
//! name a test binary that actually exists, so a wave cannot tick the tracker
//! without a test under `crates/conformance/tests/`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

/// Statuses above `INVESTIGATED`: a row at one of these rungs claims a test.
const TESTED_STATUSES: &[&str] = &[
    "UNIT TESTED",
    "INTEGRATION TESTED",
    "FAULT TESTED",
    "COMPATIBILITY VERIFIED",
    "COMPLETE",
];

/// Test binaries that exist today, by file stem (top-level `.rs` only; the
/// `support/` module is not a binary).
fn test_binaries() -> BTreeSet<String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("tests directory") {
        let entry = entry.expect("tests entry");
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                out.insert(stem.to_string());
            }
        }
    }
    out
}

/// Does `row` name at least one existing test binary?
fn names_existing_binary(row: &serde_json::Value, binaries: &BTreeSet<String>) -> bool {
    let mut text = String::new();
    for key in ["feature", "reference", "product_mapping", "notes"] {
        if let Some(value) = row.get(key).and_then(serde_json::Value::as_str) {
            text.push_str(value);
            text.push(' ');
        }
    }
    binaries
        .iter()
        .any(|binary| text.to_ascii_lowercase().contains(&binary.to_ascii_lowercase()))
}

/// T040: `ch-matrix --check` is green, every row has a wave, and every W0/W1
/// row that claims a tested rung names a test binary that exists.
#[test]
fn wave0_matrix_is_consistent_and_rows_are_graded() {
    let output = Command::new(env!("CARGO_BIN_EXE_ch-matrix"))
        .arg("--check")
        .output()
        .expect("run ch-matrix --check");
    assert!(
        output.status.success(),
        "ch-matrix --check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let (json_path, _) = spacestorage_conformance::ch_matrix::matrix_paths();
    let json = std::fs::read_to_string(&json_path).expect("matrix JSON");
    let value: serde_json::Value = serde_json::from_str(&json).expect("matrix JSON parses");
    let rows = value
        .get("rows")
        .and_then(serde_json::Value::as_array)
        .expect("matrix rows");

    let binaries = test_binaries();
    assert!(
        binaries.contains("ch_w0_matrix") && binaries.contains("ch_w0_refusals"),
        "test-binary inventory is wrong: {binaries:?}"
    );

    let mut waves = BTreeSet::new();
    for row in rows {
        let id = row
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<missing id>");
        let wave = row
            .get("wave")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        assert!(
            spacestorage_conformance::ch_matrix::WAVES.contains(&wave),
            "{id}: missing or invalid wave {wave:?}"
        );
        waves.insert(wave.to_string());

        if wave == "W0" || wave == "W1" {
            let status = row
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if TESTED_STATUSES.contains(&status) {
                assert!(
                    names_existing_binary(row, &binaries),
                    "{id}: status {status} claims a test but names no existing test binary"
                );
            }
        }
    }

    for wave in ["W0", "W1"] {
        assert!(waves.contains(wave), "matrix has no {wave} rows");
    }
}
