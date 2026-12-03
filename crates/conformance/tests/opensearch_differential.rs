//! `023` T226: the differential gate (`FR-OS-013`, `FR-OS-1803`).
//!
//! Two behaviours, both on purpose:
//!
//! * **No reference configured** (the default, and the only state CI can reach
//!   without network): the run is a *skip*, not a pass. Before skipping it
//!   proves that the committed capability matrix says so out loud — every
//!   differential-capable row's rendered `notes` still reads
//!   `differential: unverified`. A report that claims `verified` without an
//!   endpoint behind it fails here.
//! * **Reference configured** (`OS_DIFFERENTIAL_ENDPOINT`): the documented
//!   comparison set runs against the real local engine and the reference, and
//!   a difference is a failure carrying the measurement (ids, scores, buckets
//!   or tokens), never a warning. `OS_DIFFERENTIAL_WRITE=1` also writes the
//!   committed report the generator reads.
//!
//! Run: `cargo test -p spacestorage-conformance --features complete-product \
//!       --test opensearch_differential`
//!
//! With a reference: `OS_DIFFERENTIAL_ENDPOINT=http://127.0.0.1:9200 \
//!       cargo test … --test opensearch_differential -- --nocapture`

#![cfg(feature = "opensearch")]

mod support;

use support::os_differential::{self, Endpoint, Outcome, Report, CASES, ENDPOINT_ENV, WRITE_ENV};
use support::os_live::OsLab;

use spacestorage_search::capability::{
    self, differential_capable, matrix_json_with, DifferentialState, ROWS,
};

/// Rows whose semantics a reference server can compare (`FR-OS-1803`).
fn differential_rows() -> Vec<&'static capability::CapabilityRow> {
    ROWS.iter().filter(|row| differential_capable(row)).collect()
}

/// Every differential-capable row names its parity state, and the rendered
/// matrix agrees with the committed report state.
///
/// With no report on disk this is exactly the "nothing is verified without a
/// reference" contract; with a report it is the inverse, so a stale report
/// cannot hide a regression.
#[test]
fn differential_rows_record_their_parity_state() {
    let rows = differential_rows();
    assert!(
        !rows.is_empty(),
        "no differential-capable row: D5/D6/D7/D8 vanished from the matrix"
    );

    let state = capability::differential_state();
    let rendered = matrix_json_with(ROWS, state);
    let report: serde_json::Value =
        serde_json::from_str(&rendered).expect("matrix JSON parses");
    let matrix_rows = report["rows"]
        .as_array()
        .expect("matrix has a rows array");

    let mut unverified = 0usize;
    let mut verified = 0usize;
    for row in &rows {
        let entry = matrix_rows
            .iter()
            .find(|entry| entry["feature_id"] == row.feature_id)
            .unwrap_or_else(|| panic!("{} is missing from the matrix", row.feature_id));
        let notes = entry["notes"].as_str().unwrap_or("");
        if notes.contains("differential: verified") {
            verified += 1;
        } else {
            assert!(
                notes.contains("differential: unverified"),
                "{} is differential-capable but its notes say neither verified nor unverified: {notes:?}",
                row.feature_id
            );
            unverified += 1;
        }
    }
    assert_eq!(unverified + verified, rows.len());

    match state {
        DifferentialState::Unverified => {
            assert_eq!(
                verified, 0,
                "{} rows claim differential verification but no committed report backs it",
                verified
            );
        }
        DifferentialState::Verified { .. } => {
            assert_eq!(
                unverified, 0,
                "a committed report verifies every case but {} rows still say unverified",
                unverified
            );
        }
    }
}

/// The documented comparison set is internally consistent: finite, unique ids,
/// each one pointing at a real differential-capable row and at a real test.
#[test]
fn differential_case_set_is_well_formed() {
    let mut ids = std::collections::BTreeSet::new();
    for case in CASES {
        assert!(ids.insert(case.id), "duplicate case id {}", case.id);
        assert!(
            !case.request.trim().is_empty(),
            "{} has no request body",
            case.id
        );
        let row = ROWS
            .iter()
            .find(|row| row.feature_id == case.row)
            .unwrap_or_else(|| panic!("{} names unknown row {}", case.id, case.row));
        assert!(
            differential_capable(row),
            "{} compares a row ({}) that is not differential-capable",
            case.id,
            case.row
        );
        assert!(
            !case.test.trim().is_empty(),
            "{} does not name the local case it stands on",
            case.id
        );
    }
    assert!(
        CASES.len() >= 6,
        "the documented comparison set shrank to {} cases",
        CASES.len()
    );
}

/// A malformed endpoint is a hard error, not a silent `unverified`.
#[test]
fn differential_endpoint_refuses_malformed_configuration() {
    assert_eq!(os_differential::BAND, "3.0.x");
    assert_eq!(
        os_differential::REPORT,
        "specs/023-opensearch/artifacts/os-differential-v1.json"
    );

    // Absent or blank: the documented "no reference" state, not an error.
    assert!(Endpoint::parse(None, None, None).unwrap().is_none());
    assert!(Endpoint::parse(Some("   "), None, None).unwrap().is_none());

    // Configured but unusable: a refusal with a reason, never `unverified`.
    assert!(Endpoint::parse(Some("https://127.0.0.1:9200"), None, None)
        .unwrap_err()
        .contains("no TLS client"));
    assert!(Endpoint::parse(Some("127.0.0.1:9200"), None, None)
        .unwrap_err()
        .contains("must be http://host:port"));
    assert!(
        Endpoint::parse(Some("http://127.0.0.1:not-a-port"), None, None)
            .unwrap_err()
            .contains("is not a number")
    );
    assert!(Endpoint::parse(Some("http://:9200"), None, None)
        .unwrap_err()
        .contains("no host"));

    // Usable: default port, path prefix and optional Basic credential.
    let plain = Endpoint::parse(Some("http://127.0.0.1"), None, None)
        .unwrap()
        .expect("a plain endpoint parses");
    assert_eq!(plain.label(), "127.0.0.1:9200");
    let prefixed = Endpoint::parse(Some("http://ref:9201/os"), None, None)
        .unwrap()
        .expect("a prefixed endpoint parses");
    assert_eq!(prefixed.label(), "ref:9201");
}

/// The gate itself: skip without a reference, compare with one.
#[tokio::test]
async fn differential_comparison_set() {
    let endpoint = match Endpoint::from_env() {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => {
            assert_unconfigured_skip();
            return;
        }
        Err(error) => panic!("{ENDPOINT_ENV} is set but unusable: {error}"),
    };

    let lab = OsLab::boot().await;
    let report = os_differential::run(&lab, &endpoint).await;

    if std::env::var(WRITE_ENV).ok().as_deref() == Some("1") {
        let path = os_differential::write_report(&report)
            .expect("the differential report is writable");
        eprintln!("wrote {}", path.display());
    }

    assert_report_is_complete(&report);
    assert!(
        report.failed() == 0,
        "differential comparison failed against {}:{} case(s) did not match — {:#?}",
        report.endpoint.as_deref().unwrap_or("<unknown>"),
        report.failed(),
        report
            .results
            .iter()
            .filter(|result| result.outcome == Outcome::Fail)
            .collect::<Vec<_>>()
    );
}

/// No reference: every row must say unverified, and the run must not pretend
/// to have compared anything.
fn assert_unconfigured_skip() {
    for row in differential_rows() {
        assert!(
            !(row.notes.unwrap_or("").contains("differential: verified")),
            "{} claims a verified differential without {ENDPOINT_ENV}",
            row.feature_id
        );
    }
    let report = Report::unverified();
    assert_eq!(
        report.results.len(),
        CASES.len(),
        "the unverified report must still name every case"
    );
    assert_eq!(report.passed(), 0);
    assert_eq!(report.failed(), 0);
    for result in &report.results {
        assert_eq!(
            result.outcome,
            Outcome::Unverified,
            "{} was compared without a reference",
            result.id
        );
    }
    eprintln!(
        "skipped: {ENDPOINT_ENV} is not set, so {} differential case(s) are unverified",
        CASES.len()
    );
}

/// A configured run must produce one verdict per case, and every passing case
/// must carry the measurement that decided it.
fn assert_report_is_complete(report: &Report) {
    assert_eq!(
        report.results.len(),
        CASES.len(),
        "a configured run must answer every documented case"
    );
    assert_eq!(
        report.results.iter().filter(|r| r.outcome == Outcome::Pass).count()
            + report.results.iter().filter(|r| r.outcome == Outcome::Fail).count(),
        CASES.len(),
        "a configured run may not leave a case unverified"
    );
    for result in &report.results {
        assert!(
            !result.detail.trim().is_empty(),
            "{} has no measurement",
            result.id
        );
    }
}
