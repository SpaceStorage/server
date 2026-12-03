//! `023` T224: capability-row evidence resolution.
//!
//! The matrix is only honest if every row's promise is checked against the
//! suite that actually ships. This module resolves each row against the **test
//! source** (`crates/conformance/tests/*.rs`, parsed for `fn <name>(`), not
//! against a hand-maintained list: a renamed, deleted, `#[ignore]`d or
//! feature-gated-away `os_*` case fails the gate here, naming the row
//! (`FR-OS-1801`, `FR-OS-1813`).
//!
//! The rules it enforces, per `contracts/capability-matrix.md` §1:
//!
//! | Status | Required | Forbidden |
//! |---|---|---|
//! | `implemented` | ≥ 1 resolving, compiled `os_*` evidence | `limitations`, `probe`, `rationale` |
//! | `partial` | evidence **and** non-empty `limitations` **and** a refusal probe | empty `limitations` |
//! | `unsupported` | a refusal probe | `evidence`, `limitations` |
//! | `not_applicable` | a refusal probe and a `rationale` | `evidence` |
//!
//! Run: `cargo test -p spacestorage-conformance --features complete-product \
//!       --test opensearch_capability`

#![cfg(feature = "opensearch")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use spacestorage_search::capability::{
    self, CapabilityRow, DifferentialState, Status, DOMAINS, REQUIREMENT_GROUPS, ROWS,
};

/// One test case found in the conformance sources.
#[derive(Debug, Clone)]
struct Case {
    file: String,
    /// The file's inner `cfg` gate names the `opensearch` feature.
    gated: bool,
    /// An `#[ignore]` attribute precedes the `fn`.
    ignored: bool,
    /// The function body, used to check that a probe asserts a refusal.
    body: String,
}

impl Case {
    /// Compiled into the `opensearch` profile and run by default.
    fn runs(&self) -> bool {
        self.gated && !self.ignored
    }
}

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// Parse every `fn <name>(` of every `*.rs` in `tests/`.
///
/// A test name is unique across the suite; a duplicate is itself a defect, so
/// the map keeps the first and the duplicate is recorded by the caller.
fn scan_sources() -> (BTreeMap<String, Case>, Vec<String>) {
    let mut cases: BTreeMap<String, Case> = BTreeMap::new();
    let mut duplicates = Vec::new();
    let dir = tests_dir();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    files.sort();

    for path in files {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let head: String = text.lines().take(40).collect::<Vec<_>>().join("\n");
        let gated = head.contains("feature = \"opensearch\"");
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            let rest = match trimmed
                .strip_prefix("async fn ")
                .or_else(|| trimmed.strip_prefix("fn "))
            {
                Some(rest) => rest,
                None => continue,
            };
            let name: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect();
            if name.is_empty() {
                continue;
            }
            let ignored = lines[index.saturating_sub(4)..index]
                .iter()
                .any(|attribute| attribute.trim_start().starts_with("#[ignore"));
            let body = body_of(&lines, index);
            if name.starts_with("os_") {
                if let Some(existing) = cases.get(&name) {
                    if existing.file == file {
                        duplicates.push(format!("{name} ({file})"));
                    }
                }
            }
            cases.entry(name).or_insert(Case {
                file: file.clone(),
                gated,
                ignored,
                body,
            });
        }
    }
    (cases, duplicates)
}

/// The lines of one function, up to the next top-level `fn`.
fn body_of(lines: &[&str], start: usize) -> String {
    let mut out = String::new();
    for line in &lines[start + 1..] {
        let trimmed = line.trim_start();
        let is_fn = trimmed.starts_with("fn ")
            || trimmed.starts_with("async fn ")
            || trimmed.starts_with("pub fn ")
            || trimmed.starts_with("pub async fn ")
            || trimmed.starts_with("#[");
        if is_fn && !line.starts_with(' ') && !line.starts_with('\t') {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Tokens that only appear where a case asserts a refusal.
const REFUSAL_MARKERS: [&str; 17] = [
    "assert_refusal(",
    "assert_route_refusal(",
    "assert_row_refusal(",
    "assert_boundary(",
    "refused_query(",
    "refused_body(",
    "assert_rejected(",
    "error_type()",
    ".status, 400",
    ".status, 404",
    ".status, 409",
    ".status, 413",
    ".status, 415",
    ".status, 429",
    ".status, 431",
    "unsupported_operation",
    "refused by name",
];

fn asserts_a_refusal(body: &str) -> bool {
    REFUSAL_MARKERS.iter().any(|marker| body.contains(marker))
}

fn row<'a>(rows: &'a [CapabilityRow], id: &str) -> &'a CapabilityRow {
    rows.iter()
        .find(|row| row.feature_id == id)
        .unwrap_or_else(|| panic!("row {id} is missing"))
}

fn is_test_name(name: &str) -> bool {
    name.starts_with("os_") && !name.contains('/')
}

// ---------------------------------------------------------------------------
// T224 — schema and evidence resolution
// ---------------------------------------------------------------------------

#[test]
fn every_row_passes_the_contract_schema() {
    let defects = capability::validate(ROWS);
    assert!(
        defects.is_empty(),
        "capability table defects: {defects:#?}"
    );
    assert_eq!(ROWS.len(), 143, "the row count is part of the release artifact");
    for status in Status::ALL {
        assert!(
            status.count(ROWS) > 0,
            "status {} is declared but no row uses it",
            status.token()
        );
    }
}

#[test]
fn every_domain_and_requirement_group_is_represented() {
    for domain in DOMAINS {
        assert!(
            ROWS.iter().any(|row| row.domain == domain.id),
            "domain {} has no row",
            domain.id
        );
    }
    let declared: Vec<u32> = REQUIREMENT_GROUPS.iter().map(|group| group.group).collect();
    assert_eq!(
        declared,
        (0..=19).collect::<Vec<u32>>(),
        "FR-OS-0xx … FR-OS-19xx must each be accounted for"
    );
    for group in REQUIREMENT_GROUPS {
        if group.external.is_some() {
            continue;
        }
        let referenced = ROWS.iter().filter_map(|row| row.notes).any(|notes| {
            let mut rest = notes;
            let mut found = false;
            while let Some(at) = rest.find("FR-OS-") {
                rest = &rest[at + "FR-OS-".len()..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                if digits
                    .parse::<u32>()
                    .is_ok_and(|number| number / 100 == group.group)
                {
                    found = true;
                    break;
                }
            }
            found
        });
        assert!(
            referenced,
            "requirement group {}xx ({}) has no row and no external owner",
            group.group, group.name
        );
    }
}

#[test]
fn every_test_name_in_the_registry_exists_in_the_sources() {
    let (cases, duplicates) = scan_sources();
    assert!(duplicates.is_empty(), "duplicate os_* cases: {duplicates:?}");
    let missing: Vec<&str> = capability::INC1_NAMED_TESTS
        .iter()
        .copied()
        .filter(|name| !cases.contains_key(*name))
        .collect();
    assert!(
        missing.is_empty(),
        "the capability registry names cases the suite no longer defines: {missing:?}"
    );
}

#[test]
fn every_evidence_and_probe_resolves_to_a_compiled_case() {
    let (cases, _) = scan_sources();
    let mut defects: Vec<String> = Vec::new();
    for row in ROWS {
        for name in row.evidence {
            if !is_test_name(name) {
                assert!(
                    name.starts_with("specs/023-opensearch/"),
                    "{}: evidence `{name}` is neither a test nor a feature artifact",
                    row.feature_id
                );
                continue;
            }
            match cases.get(*name) {
                None => defects.push(format!("{}: evidence `{name}` does not exist", row.feature_id)),
                Some(case) if !case.runs() => defects.push(format!(
                    "{}: evidence `{name}` is not compiled and run in this profile ({} gated={} ignored={})",
                    row.feature_id, case.file, case.gated, case.ignored
                )),
                Some(_) => {}
            }
        }
        if let Some(probe) = row.probe {
            match cases.get(probe) {
                None => defects.push(format!("{}: probe `{probe}` does not exist", row.feature_id)),
                Some(case) if !case.runs() => defects.push(format!(
                    "{}: probe `{probe}` is not compiled and run in this profile ({} gated={} ignored={})",
                    row.feature_id, case.file, case.gated, case.ignored
                )),
                Some(case) if !asserts_a_refusal(&case.body) => defects.push(format!(
                    "{}: probe `{probe}` never asserts a refusal",
                    row.feature_id
                )),
                Some(_) => {}
            }
        }
    }
    assert!(defects.is_empty(), "evidence defects: {defects:#?}");
}

#[test]
fn every_implemented_row_cites_a_test_and_carries_no_limitation() {
    for row in ROWS.iter().filter(|row| row.status == Status::Implemented) {
        assert!(
            !row.evidence.is_empty(),
            "{}: implemented with no evidence",
            row.feature_id
        );
        assert!(
            row.evidence.iter().any(|name| is_test_name(name)),
            "{}: implemented rows must cite a named test, not only an artifact",
            row.feature_id
        );
        assert!(
            row.limitations.is_empty(),
            "{}: implemented forbids `limitations`",
            row.feature_id
        );
        assert!(
            row.probe.is_none(),
            "{}: implemented forbids `probe`",
            row.feature_id
        );
        assert!(
            row.rationale.is_none(),
            "{}: implemented forbids `rationale`",
            row.feature_id
        );
    }
}

#[test]
fn every_partial_row_names_its_limitations_and_refusal() {
    for row in ROWS.iter().filter(|row| row.status == Status::Partial) {
        assert!(
            !row.evidence.is_empty(),
            "{}: partial without evidence",
            row.feature_id
        );
        assert!(
            !row.limitations.is_empty(),
            "{}: partial without `limitations`",
            row.feature_id
        );
        assert!(
            row.limitations.iter().all(|text| !text.trim().is_empty()),
            "{}: a `limitations` entry is empty",
            row.feature_id
        );
        assert!(
            row.probe.is_some(),
            "{}: partial without a refusal probe",
            row.feature_id
        );
    }
}

#[test]
fn every_refusal_row_carries_its_own_probe() {
    let mut probes: BTreeSet<&str> = BTreeSet::new();
    for row in ROWS
        .iter()
        .filter(|row| matches!(row.status, Status::Unsupported | Status::NotApplicable))
    {
        let probe = row
            .probe
            .unwrap_or_else(|| panic!("{}: refusal row without a probe", row.feature_id));
        assert!(
            probes.insert(probe),
            "{}: probe `{probe}` is shared with another row",
            row.feature_id
        );
        assert!(
            row.evidence.is_empty(),
            "{}: a refusal row must not cite evidence",
            row.feature_id
        );
        if row.status == Status::NotApplicable {
            assert!(
                row.rationale.is_some_and(|text| !text.trim().is_empty()),
                "{}: not_applicable without a rationale",
                row.feature_id
            );
        } else {
            assert!(
                row.rationale.is_none(),
                "{}: unsupported forbids `rationale`",
                row.feature_id
            );
        }
    }
}

#[test]
fn the_row_set_is_stable_sorted_and_unique() {
    let ids: Vec<&str> = ROWS.iter().map(|row| row.feature_id).collect();
    let unique: BTreeSet<&str> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "duplicate feature_id");
    let keys: Vec<(u32, u32)> = ROWS
        .iter()
        .map(|row| {
            (
                row.domain
                    .trim_start_matches('D')
                    .parse::<u32>()
                    .expect("domain id"),
                row.feature_id
                    .rsplit('-')
                    .next()
                    .and_then(|number| number.parse::<u32>().ok())
                    .expect("feature number"),
            )
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted, "rows must be sorted by (domain, feature id)");
    // Spot-check that a row is reachable by id, so a silent renumber is caught.
    assert_eq!(row(ROWS, "OS-D1-001").domain, "D1");
}

// ---------------------------------------------------------------------------
// T226 — differential evidence, from the capability side
// ---------------------------------------------------------------------------

#[test]
fn differential_evidence_is_recorded_and_never_promotes_an_absent_endpoint() {
    let state = capability::differential_state();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf();
    let report = root.join(capability::DIFFERENTIAL_REPORT);

    // The artifact — not the raw table — is what a reader sees, so the note is
    // checked where it is emitted.
    let rendered: serde_json::Value =
        serde_json::from_str(&capability::matrix_json(ROWS)).expect("matrix JSON");
    let mut differential_rows = 0usize;
    for emitted in rendered["rows"].as_array().expect("rows") {
        let id = emitted["feature_id"].as_str().expect("id");
        let source = row(ROWS, id);
        let notes = emitted["notes"].as_str().unwrap_or_default();
        if capability::differential_capable(source) {
            differential_rows += 1;
            match state {
                DifferentialState::Unverified => assert!(
                    notes.contains("differential: unverified"),
                    "{id}: differential-capable row hides its unverified parity"
                ),
                DifferentialState::Verified { .. } => assert!(
                    notes.contains("differential: verified"),
                    "{id}: a verified state must say so"
                ),
            }
        } else {
            assert!(
                !notes.contains("differential:"),
                "{id}: a non-differential row carries a differential note"
            );
        }
        // A row may never borrow the differential report as evidence while that
        // report is absent (`FR-OS-013`).
        for name in source.evidence {
            if *name == capability::DIFFERENTIAL_REPORT {
                assert!(
                    report.is_file(),
                    "{id}: cites the differential report but none is committed"
                );
            }
        }
    }
    assert!(
        differential_rows > 0,
        "no differential-capable row: the differential set silently shrank"
    );
}
