//! `025` T215 gate: the compatibility sweep is classified, every deviation is
//! named, and the matrix agrees with the `015` compatibility ceiling
//! (`FR-CH-272`, `FR-CH-276`, `FR-CH-279`, `SC-CH-012`).
//!
//! The artifact under test is
//! [`specs/025-clickhouse-analytics/artifacts/compatibility-report.md`], rendered
//! by `spacestorage_conformance::ch_matrix::render` from the checked-in
//! `feature-matrix.json`. No ClickHouse server and no differential run is used:
//! the gate proves the *classification*, not a ClickHouse result, and the report
//! states that absence (§7) instead of hiding it.
//!
//! What a green run proves:
//!
//! - each of the 386 rows is classified exactly once as implemented,
//!   partial-with-deviation, unsupported or not-applicable;
//! - the class is a function of the row alone, and the rendered artifact is
//!   byte-identical for any input row order (no hand-written verdict drifts);
//! - every partial row carries a non-empty named deviation, every unsupported
//!   row a reason, every not-applicable row an exclusion marker;
//! - every `015` MUST NOT area stays unimplemented and every `015` MUST area is
//!   graded, with any MUST area that has no implemented row recorded as debt.

#![cfg(feature = "ch-complete")]

use std::collections::BTreeSet;
use std::process::Command;

use spacestorage_conformance::ch_matrix::{
    self, CompatibilityClass, MIN_ROWS,
};

/// The checked-in matrix rows, parsed once per test.
fn rows() -> Vec<ch_matrix::MatrixRow> {
    let json = std::fs::read_to_string(ch_matrix::matrix_json_path()).expect("matrix JSON");
    ch_matrix::rows_from_json(&json).expect("parse matrix rows")
}

/// The checked-in report, classified and validated.
fn report() -> ch_matrix::CompatibilityReport {
    ch_matrix::compatibility_report().unwrap_or_else(|errors| panic!("{errors:#?}"))
}

/// Count rendered table rows in one `## N. Title` section.
fn section_rows(rendered: &str, heading: &str) -> usize {
    let mut in_section = false;
    let mut count = 0;
    for line in rendered.lines() {
        if line.starts_with("## ") {
            in_section = line.starts_with(heading);
            continue;
        }
        if in_section && line.starts_with("| CH-") {
            count += 1;
        }
    }
    count
}

/// T215: every row lands in exactly one of the four `FR-CH-279` classes.
#[test]
fn t215_every_row_is_classified_exactly_once() {
    let report = report();
    let rows = rows();
    assert_eq!(
        report.rows.len(),
        rows.len(),
        "the report dropped or duplicated a matrix row"
    );
    assert!(
        report.rows.len() >= MIN_ROWS,
        "the report has only {} rows",
        report.rows.len()
    );

    let ids: BTreeSet<&str> = report.rows.iter().map(|row| row.row.id.as_str()).collect();
    assert_eq!(ids.len(), report.rows.len(), "duplicate classified id");

    let mut sum = 0;
    for class in CompatibilityClass::ALL {
        let count = report
            .rows
            .iter()
            .filter(|row| row.class == class)
            .count();
        assert_eq!(
            report.counts[class.index()],
            count,
            "{} count drifted from the rows",
            class.as_str()
        );
        sum += count;
    }
    assert_eq!(sum, report.rows.len(), "the four classes do not cover every row");

    let problems = ch_matrix::validate_compatibility(&report);
    assert!(problems.is_empty(), "{problems:#?}");
}

/// T215: the class is a function of the row alone (`FR-CH-279`) and the
/// rendered artifact cannot drift from the matrix.
#[test]
fn t215_classification_and_artifact_are_deterministic() {
    let report = report();
    let checked_in = std::fs::read_to_string(ch_matrix::compatibility_report_path())
        .expect("compatibility report");
    assert_eq!(
        ch_matrix::render(&report),
        checked_in,
        "the artifact differs from the rendered report; run `ch-matrix --write-compatibility-report`"
    );
    assert!(
        ch_matrix::check_compatibility_artifact(&report).is_empty(),
        "artifact check failed"
    );

    // Reverse order and an even/odd interleave must render byte-identically: the
    // report is a function of the row set, not of file order.
    let forward: Vec<ch_matrix::MatrixRow> = rows();
    let mut reversed = forward.clone();
    reversed.reverse();
    let mut interleaved: Vec<ch_matrix::MatrixRow> = Vec::with_capacity(forward.len());
    interleaved.extend(forward.iter().step_by(2).cloned());
    interleaved.extend(forward.iter().skip(1).step_by(2).cloned());

    let base = ch_matrix::render(&ch_matrix::report_from_rows(&forward));
    assert_eq!(
        base,
        ch_matrix::render(&ch_matrix::report_from_rows(&reversed)),
        "row order changed the rendered report"
    );
    assert_eq!(
        base,
        ch_matrix::render(&ch_matrix::report_from_rows(&interleaved)),
        "row order changed the rendered report"
    );

    for classified in &report.rows {
        assert_eq!(
            ch_matrix::classify(&classified.row),
            classified.class,
            "{}: class is not a function of the row",
            classified.row.id
        );
    }
}

/// T215: each class agrees with the status vocabulary the matrix records.
#[test]
fn t215_class_agrees_with_the_status_rung() {
    let report = report();
    let rank = |status: &str| {
        ch_matrix::STATUS_VOCABULARY
            .iter()
            .position(|rung| *rung == status)
            .unwrap_or_else(|| panic!("unknown status {status}"))
    };
    for classified in &report.rows {
        let status = classified.row.status.as_str();
        assert!(
            classified.class.allowed_statuses().contains(&status),
            "{}: '{}' cannot be '{}'",
            classified.row.id,
            status,
            classified.class.as_str()
        );
        match classified.class {
            CompatibilityClass::Implemented => assert!(
                rank(status) >= rank("INTEGRATION TESTED"),
                "{}: implemented below INTEGRATION TESTED",
                classified.row.id
            ),
            CompatibilityClass::PartialWithDeviation => assert!(
                status != "NOT INVESTIGATED" && rank(status) < rank("INTEGRATION TESTED"),
                "{}: partial must be a named sub-integration rung",
                classified.row.id
            ),
            CompatibilityClass::Unsupported => {
                assert_eq!(status, "NOT INVESTIGATED", "{}", classified.row.id)
            }
            CompatibilityClass::NotApplicable => {
                assert!(
                    ch_matrix::exclusion_marker(&classified.row).is_some(),
                    "{}: not-applicable without a documented exclusion marker",
                    classified.row.id
                );
            }
        }
    }
}

/// T215 (`FR-CH-272`): every deviation is named, and the artifact lists the
/// same number of rows per class as the classification counted.
#[test]
fn t215_every_deviation_is_named_in_the_artifact() {
    let report = report();
    let rendered = std::fs::read_to_string(ch_matrix::compatibility_report_path())
        .expect("compatibility report");

    for classified in &report.rows {
        assert!(
            !classified.detail.trim().is_empty(),
            "{}: '{}' row names nothing",
            classified.row.id,
            classified.class.as_str()
        );
        assert!(
            rendered.contains(&classified.row.id),
            "{}: missing from the artifact",
            classified.row.id
        );
    }

    assert_eq!(
        section_rows(&rendered, "## 3."),
        report.counts[CompatibilityClass::Implemented.index()],
        "implemented section disagrees with the count"
    );
    assert_eq!(
        section_rows(&rendered, "## 4."),
        report.counts[CompatibilityClass::PartialWithDeviation.index()],
        "partial section disagrees with the count"
    );
    assert_eq!(
        section_rows(&rendered, "## 5."),
        report.counts[CompatibilityClass::Unsupported.index()],
        "unsupported section disagrees with the count"
    );
    assert_eq!(
        section_rows(&rendered, "## 6."),
        report.counts[CompatibilityClass::NotApplicable.index()],
        "not-applicable section disagrees with the count"
    );

    // The four sections are a partition: no row is rendered twice.
    let total = section_rows(&rendered, "## 3.")
        + section_rows(&rendered, "## 4.")
        + section_rows(&rendered, "## 5.")
        + section_rows(&rendered, "## 6.");
    assert_eq!(total, report.rows.len(), "a row is in zero or two sections");
}

/// T215 (`FR-CH-276`, `FR-CH-279`): the `015` ceiling is checked against the
/// classification, and an unimplemented MUST area is recorded as debt.
#[test]
fn t215_015_ceiling_is_consistent_with_the_classification() {
    let report = report();
    let (must, must_not) = ch_matrix::ceiling_verdicts(&report);
    assert!(!must.is_empty() && !must_not.is_empty());

    for verdict in &must {
        assert!(
            verdict.rows > 0,
            "MUST area has no matrix row: {}",
            verdict.statement
        );
        assert_eq!(
            verdict.counts.iter().sum::<usize>(),
            verdict.rows,
            "MUST area counts disagree: {}",
            verdict.statement
        );
    }

    for verdict in &must_not {
        assert!(
            verdict.rows > 0,
            "MUST NOT area has no matrix row: {}",
            verdict.statement
        );
        assert_eq!(
            verdict.counts[CompatibilityClass::Implemented.index()],
            0,
            "MUST NOT area is implemented: {}",
            verdict.statement
        );
        assert_eq!(
            verdict.counts[CompatibilityClass::Unsupported.index()]
                + verdict.counts[CompatibilityClass::PartialWithDeviation.index()]
                + verdict.counts[CompatibilityClass::NotApplicable.index()],
            verdict.rows,
            "MUST NOT area has an unclassified row: {}",
            verdict.statement
        );
    }

    // The named MUST NOT rows specifically: a zookeeper client, a second
    // storage-engine product, and the file/URL escape hatch.
    for id in ["CH-REPL-018", "CH-ENGINES-026", "CH-ENGINES-020"] {
        let row = report
            .rows
            .iter()
            .find(|classified| classified.row.id == id)
            .unwrap_or_else(|| panic!("{id} is missing"));
        assert_ne!(
            row.class,
            CompatibilityClass::Implemented,
            "{id} must not be implemented"
        );
    }

    let rendered = std::fs::read_to_string(ch_matrix::compatibility_report_path())
        .expect("compatibility report");
    for verdict in must.iter().filter(|verdict| verdict.is_debt()) {
        assert!(
            rendered.contains("ceiling debt"),
            "the artifact hides a ceiling debt"
        );
        assert!(
            rendered.contains(verdict.statement),
            "debt area is unnamed: {}",
            verdict.statement
        );
    }
    assert!(
        rendered.contains("No differential run against a ClickHouse server"),
        "the artifact must state the missing differential run (FR-CH-276)"
    );
    let ops = report
        .rows
        .iter()
        .find(|classified| classified.row.id == "CH-OPS-018")
        .expect("CH-OPS-018");
    assert_eq!(
        ops.class,
        CompatibilityClass::Unsupported,
        "the differential gap row must stay unsupported"
    );
}

/// T215: the standalone validator enforces the same report as this gate.
#[test]
fn t215_validator_bin_checks_the_compatibility_report() {
    let output = Command::new(env!("CARGO_BIN_EXE_ch-matrix"))
        .arg("--check")
        .output()
        .expect("run ch-matrix --check");
    assert!(
        output.status.success(),
        "ch-matrix --check failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report = report();
    assert!(
        stdout.contains(&format!(
            "compatibility-report: {} rows classified",
            report.rows.len()
        )),
        "{stdout}"
    );
}
