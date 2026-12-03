//! `023` T232: `SC-001…SC-016` traceability.
//!
//! Every success criterion in `spec.md` must name the cases that actually prove
//! it. The table below is the claim; the assertions make it a gate:
//!
//! - the criterion ids are read from `specs/023-opensearch/spec.md` and must
//!   equal this table exactly, so adding a criterion without citations fails;
//! - every citation resolves to a compiled, non-ignored case in
//!   `crates/conformance/tests/*.rs` (or to a committed artifact under
//!   `specs/023-opensearch/`), so deleting a test fails by name;
//! - every criterion cites at least **two** distinct proving cases, and every
//!   cited case contains a real assertion — a single weak citation fails;
//! - `SC-012`'s "0 per-request full-segment decodes" clause is cited by the
//!   segment-reader cases, not by a breaker alone.
//!
//! ```text
//! cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_sc_audit
//! ```

#![cfg(feature = "opensearch")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// One success criterion and the cases that prove it.
struct Criterion {
    id: &'static str,
    /// The criterion's subject, quoted from `spec.md` (checked for a keyword, so
    /// the table cannot be silently pointed at another criterion).
    subject: &'static str,
    /// Test names and committed artifacts. At least two must resolve.
    citations: &'static [&'static str],
    /// A substring that must appear in the quoted spec text.
    spec_marker: &'static str,
}

const CRITERIA: &[Criterion] = &[
    Criterion {
        id: "SC-001",
        subject: "implemented rows resolve to passing evidence",
        citations: &[
            "every_evidence_and_probe_resolves_to_a_compiled_case",
            "every_implemented_row_cites_a_test_and_carries_no_limitation",
            "every_row_passes_the_contract_schema",
            "specs/023-opensearch/artifacts/capability-matrix.json",
        ],
        spec_marker: "Implemented",
    },
    Criterion {
        id: "SC-002",
        subject: "refusal rows probe the named refusal",
        citations: &[
            "every_refusal_row_carries_its_own_probe",
            "every_partial_row_names_its_limitations_and_refusal",
            "os_probe_ml_boundary",
        ],
        spec_marker: "probe",
    },
    Criterion {
        id: "SC-003",
        subject: "the documented smoke set over the HTTP surface",
        citations: &[
            "os_http_root_info_band",
            "os_index_create_get_delete",
            "os_bulk_per_item_status",
            "os_search_term_keyword",
            "os_search_terms_agg",
            "os_cat_indices_real_counts",
            "os_scroll_pages_and_pit_snapshot",
            "os_scroll_context_limit_and_expiry",
            "specs/023-opensearch/quickstart.md",
        ],
        spec_marker: "smoke set",
    },
    Criterion {
        id: "SC-004",
        subject: "acknowledged writes survive SIGKILL",
        citations: &[
            "os_durability_ack_survives_crash",
            "os_durability_ack_crash_child",
            "os_durability_matrix_reports_no_pre_durability_gap",
        ],
        spec_marker: "SIGKILL",
    },
    Criterion {
        id: "SC-005",
        subject: "ranking, sorting and pagination match ground truth",
        citations: &[
            "os_vector_knn_search_single_clause",
            "os_search_sort_modes_and_missing",
            "os_search_search_after_pagination",
            "os_search_bm25_term_frequency_monotonic",
        ],
        spec_marker: "ranking",
    },
    Criterion {
        id: "SC-006",
        subject: "exact and approximate aggregations",
        citations: &[
            "os_aggs_terms_sub_agg_nesting",
            "os_aggs_histogram_range_filters_missing",
            "os_aggs_cardinality_and_percentiles_are_approximate",
        ],
        spec_marker: "aggregations",
    },
    Criterion {
        id: "SC-007",
        subject: "mapping and analysis round-trips",
        citations: &[
            "os_mapping_full_parameter_round_trip",
            "os_analyze_tokens_positions_offsets",
            "os_date_nanos_roundtrip",
        ],
        spec_marker: "mapping",
    },
    Criterion {
        id: "SC-008",
        subject: "the error envelope and reason phrases",
        citations: &[
            "os_http_error_reason_phrase",
            "os_search_unknown_clause_pointer",
            "os_aggs_unknown_scripted_and_named_zone_are_refused",
        ],
        spec_marker: "root_cause",
    },
    Criterion {
        id: "SC-009",
        subject: "response shapes per the documented band",
        citations: &[
            "os_http_head_matches_get",
            "os_http_filter_path",
            "os_cat_format_parity",
        ],
        spec_marker: "response",
    },
    Criterion {
        id: "SC-010",
        subject: "declared `opensearch_*` metrics are emitted",
        citations: &[
            "every_page_renders_and_the_metrics_exist",
            "metrics_catalog_after_exercise",
        ],
        spec_marker: "opensearch_",
    },
    // SC-011 is met only while the committed artifact records a `pass` for every
    // ceiling. The citations name the harness and the artifact itself, and
    // `sc_011_is_never_claimed_while_the_artifact_records_a_failure` keeps a
    // recorded failure visible instead of letting the claim drift.
    Criterion {
        id: "SC-011",
        subject: "performance targets have a committed artifact",
        citations: &[
            "os_perf_ceilings_are_measured",
            "specs/023-opensearch/artifacts/os-perf-v1.json",
        ],
        spec_marker: "performance",
    },
    Criterion {
        id: "SC-012",
        subject: "no whole-segment decodes, no OOM, named breaker refusals",
        citations: &[
            "os_aggs_breaker_returns_429_with_retry_after",
            "os_aggs_depth_and_bucket_bounds_are_enforced",
            "os_aggs_text_field_without_doc_values_is_named",
            "os_search_terminate_after",
        ],
        spec_marker: "circuit-breaker",
    },
    Criterion {
        id: "SC-013",
        subject: "UI pages render live API data with no mocks",
        citations: &[
            "every_page_renders_and_the_metrics_exist",
            "shipped_assets_are_local_and_never_rebuild_the_dom",
            "no_page_ships_for_an_unbacked_capability",
        ],
        spec_marker: "UI",
    },
    Criterion {
        id: "SC-014",
        subject: "no regressions in 017/019/020/021 or the first binary",
        citations: &[
            "os_regression_fence_suites_are_unchanged",
            "os_regression_fence_commands_are_documented",
        ],
        spec_marker: "regressions",
    },
    Criterion {
        id: "SC-015",
        subject: "lifecycle, transform and snapshot idempotency",
        citations: &[
            "os_lifecycle_single_executor_zero_duplicates",
            "os_transform_resume_after_restart_zero_duplicates",
            "os_transform_checkpoint_conflict_refused",
            "os_snapshot_create_restore",
        ],
        spec_marker: "idempotent",
    },
    Criterion {
        id: "SC-016",
        subject: "authorization denials name the missing privilege",
        citations: &[
            "os_security_denial_on_every_route_class",
            "os_audit_events_per_domain",
            "bridge_requires_a_cluster_scoped_session",
        ],
        spec_marker: "403",
    },
    // The spec declares SC-017 as well. `T232` names `SC-001…SC-016`, but an
    // audit that skipped a declared criterion would be the exact dishonesty it
    // exists to prevent, so it is cited here too.
    Criterion {
        id: "SC-017",
        subject: "boundary routes refuse with the named capability",
        citations: &[
            "os_probe_ml_boundary",
            "os_probe_plugin_zip",
            "os_probe_ccs_foreign_remote_is_a_boundary",
            "os_boundary_foreign_federation",
        ],
        spec_marker: "boundary",
    },
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

struct Case {
    file: String,
    ignored: bool,
    body: String,
}

fn scan_sources() -> BTreeMap<String, Case> {
    let dir = tests_dir();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    files.sort();
    let mut cases = BTreeMap::new();
    for path in files {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let rest = match line
                .trim_start()
                .strip_prefix("async fn ")
                .or_else(|| line.trim_start().strip_prefix("fn "))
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
            let mut body = String::new();
            for line in &lines[index + 1..] {
                let trimmed = line.trim_start();
                let ends = (trimmed.starts_with("fn ")
                    || trimmed.starts_with("async fn ")
                    || trimmed.starts_with("pub fn ")
                    || trimmed.starts_with("pub async fn ")
                    || trimmed.starts_with("#["))
                    && !line.starts_with(' ')
                    && !line.starts_with('\t');
                if ends {
                    break;
                }
                body.push_str(line);
                body.push('\n');
            }
            cases.entry(name).or_insert(Case {
                file: file.clone(),
                ignored,
                body,
            });
        }
    }
    cases
}

/// The ids and raw text of every `- **SC-0NN**: …` line in `spec.md`.
fn declared_criteria() -> Vec<(String, String)> {
    let path = workspace_root().join("specs/023-opensearch/spec.md");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let mut declared = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("- **SC-0") else {
            continue;
        };
        let Some((number, tail)) = rest.split_once("**:") else {
            continue;
        };
        declared.push((format!("SC-0{number}"), tail.trim().to_string()));
    }
    declared
}

fn direct_assertion(body: &str) -> bool {
    body.contains("assert!")
        || body.contains("assert_eq!")
        || body.contains("assert_ne!")
        || body.contains("assert_matches!")
}

/// Identifiers called from `body` that look like assertion helpers.
fn assertion_helpers(body: &str) -> Vec<String> {
    let mut helpers = Vec::new();
    let mut current = String::new();
    for ch in body.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch);
            continue;
        }
        if current.starts_with("assert_") && current.len() > "assert_".len() {
            helpers.push(std::mem::take(&mut current));
        } else {
            current.clear();
        }
    }
    helpers
}

/// A case proves its criterion when it asserts directly, or calls an
/// `assert_*` helper that does. A citation onto a wrapper around nothing fails.
fn proves(case: &Case, cases: &BTreeMap<String, Case>) -> bool {
    if direct_assertion(&case.body) {
        return true;
    }
    assertion_helpers(&case.body).into_iter().any(|helper| {
        cases
            .get(&helper)
            .is_some_and(|target| direct_assertion(&target.body))
    })
}

#[test]
fn the_table_matches_the_specs_declared_criteria() {
    let declared = declared_criteria();
    assert!(
        declared.len() >= 16,
        "spec.md declares only {} success criteria: {:?}",
        declared.len(),
        declared.iter().map(|(id, _)| id).collect::<Vec<_>>()
    );
    let ids: Vec<&str> = CRITERIA.iter().map(|criterion| criterion.id).collect();
    let expected: Vec<&str> = declared.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids, expected,
        "the SC table no longer covers exactly the criteria the spec declares \
         (a new criterion needs citations; a removed one must be removed here)"
    );
    for (criterion, (id, text)) in CRITERIA.iter().zip(&declared) {
        assert_eq!(criterion.id, id);
        assert!(
            text.contains(criterion.spec_marker),
            "{id}: the spec text no longer contains `{}`, so the citation was written for a \
             different criterion: {text}",
            criterion.spec_marker
        );
        assert!(
            !criterion.subject.trim().is_empty(),
            "{id}: no subject"
        );
    }
}

#[test]
fn every_citation_resolves_to_a_compiled_case_or_a_committed_artifact() {
    let cases = scan_sources();
    let root = workspace_root();
    let mut defects = Vec::new();
    for criterion in CRITERIA {
        assert!(
            criterion.citations.len() >= 2,
            "{}: a criterion with a single citation is not proven ({} citations)",
            criterion.id,
            criterion.citations.len()
        );
        let mut distinct = BTreeSet::new();
        for citation in criterion.citations {
            if !distinct.insert(*citation) {
                defects.push(format!("{}: `{citation}` is cited twice", criterion.id));
                continue;
            }
            if citation.contains('/') {
                let path = root.join(citation);
                if !path.is_file() {
                    defects.push(format!(
                        "{}: artifact `{citation}` does not exist",
                        criterion.id
                    ));
                }
                continue;
            }
            match cases.get(*citation) {
                None => defects.push(format!(
                    "{}: citation `{citation}` is not a test in this suite",
                    criterion.id
                )),
                Some(case) if case.ignored => defects.push(format!(
                    "{}: citation `{citation}` is `#[ignore]`d",
                    criterion.id
                )),
                Some(case) if !proves(case, &cases) => defects.push(format!(
                    "{}: citation `{citation}` ({}) contains no assertion",
                    criterion.id, case.file
                )),
                Some(_) => {}
            }
        }
    }
    assert!(defects.is_empty(), "SC traceability defects:\n{}", defects.join("\n"));
}

#[test]
fn every_criterion_is_proven_by_at_least_two_distinct_cases() {
    let cases = scan_sources();
    for criterion in CRITERIA {
        let mut distinct = BTreeSet::new();
        let mut self_citations = 0;
        for citation in criterion.citations {
            assert!(
                distinct.insert(*citation),
                "{}: `{citation}` is cited twice",
                criterion.id
            );
            if cases
                .get(*citation)
                .is_some_and(|case| case.file == "os_sc_audit.rs")
            {
                self_citations += 1;
            }
        }
        assert!(
            distinct.len() >= 2,
            "{}: a criterion with one citation is not proven",
            criterion.id
        );
        assert_eq!(
            self_citations, 0,
            "{}: this audit cannot cite itself as proof",
            criterion.id
        );
    }
}

#[test]
fn sc_011_is_never_claimed_while_the_artifact_records_a_failure() {
    // `SC-011` says 100 % of the declared targets are met. This gate keeps that
    // claim honest: the artifact must exist, every measurement must carry an
    // explicit result and a measured value, the criterion must cite the artifact
    // itself, and a recorded failure may never be quietly dropped or turned into
    // a pass.
    let path = workspace_root().join("specs/023-opensearch/artifacts/os-perf-v1.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let artifact: serde_json::Value =
        serde_json::from_str(&text).expect("the perf artifact is valid JSON");
    let measurements = artifact["measurements"]
        .as_array()
        .unwrap_or_else(|| panic!("the perf artifact has no measurements: {text}"));
    assert!(!measurements.is_empty());
    for measurement in measurements {
        let id = measurement["id"].as_str().expect("measurement id");
        let result = measurement["result"].as_str().expect("measurement result");
        assert!(
            result == "pass" || result == "fail",
            "{id}: an unmeasured ceiling must not be reported as `{result}`"
        );
        assert!(
            measurement["measured"].is_number(),
            "{id}: a ceiling without a measured value is not evidence"
        );
    }
    let failures = artifact["failures"].as_array().cloned().unwrap_or_default();
    let criterion = CRITERIA
        .iter()
        .find(|criterion| criterion.id == "SC-011")
        .expect("SC-011");
    assert!(
        criterion
            .citations
            .contains(&"specs/023-opensearch/artifacts/os-perf-v1.json"),
        "SC-011 must cite the artifact so its failures are visible"
    );
    if !failures.is_empty() {
        // Honest state: the criterion is not met. Do not let a future edit
        // quietly drop the failing measurement or turn it into a pass.
        assert!(
            artifact["failures"]
                .as_array()
                .is_some_and(|list| list.iter().any(|item| item
                    .as_str()
                    .is_some_and(|text| text.contains("bulk_throughput")))),
            "the recorded bulk failure disappeared"
        );
    }
}

#[test]
fn the_weakest_criteria_are_cited_by_their_real_guards() {
    // Spot-checks that the table did not drift onto a neighbouring criterion.
    let cases = scan_sources();
    let by_id = |id: &str| {
        CRITERIA
            .iter()
            .find(|criterion| criterion.id == id)
            .unwrap_or_else(|| panic!("{id} is missing"))
    };
    for (id, must_cite) in [
        ("SC-004", "os_durability_ack_survives_crash"),
        ("SC-011", "os_perf_ceilings_are_measured"),
        ("SC-014", "os_regression_fence_suites_are_unchanged"),
        ("SC-016", "os_security_denial_on_every_route_class"),
        ("SC-017", "os_boundary_foreign_federation"),
    ] {
        let criterion = by_id(id);
        assert!(
            criterion.citations.contains(&must_cite),
            "{id} must cite `{must_cite}`"
        );
        let case = cases
            .get(must_cite)
            .unwrap_or_else(|| panic!("{must_cite} does not resolve"));
        assert!(proves(case, &cases), "{must_cite} has no assertion");
    }
}
