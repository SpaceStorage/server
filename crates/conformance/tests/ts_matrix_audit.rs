#![cfg(feature = "complete-product")]
//! FR-113 / SC-012 / DoD 13: the published capability table matches the
//! implementation and the test status row by row, the 77-construct fence has no
//! gap and no duplicate, and the release-profile shape is unchanged.
//!
//! The audit is deliberately independent of the generator's own unit tests:
//! it reads the committed artifact, the shipped constants and the conformance
//! sources. A descriptor, encoding, data kind or operation that overstates what
//! the code does fails here (`021` T206/T212/T216).

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use spacestorage_compat::profile::DialectProfile;
use spacestorage_release_profile::{
    CP_ONLY_REQUIRED, HC_REQUIRED, HandlerBuildSet, ReleaseProfile,
};
use spacestorage_timeseries::TimeseriesError;
use spacestorage_timeseries::capability::{
    ADDITIVE_AGGREGATIONS, ADDITIVE_CONSTRUCT_COUNT, ADDITIVE_FUNCTIONS, BASELINE_AGGREGATIONS,
    BASELINE_CONSTRUCT_COUNT, BASELINE_FUNCTIONS, CAPABILITY_TABLE_JSON, CAPABILITY_TABLE_MD,
    CONTRACT_SUPPORTED_GROUPS, CONTRACT_SUPPORTED_ROWS, CapabilityOrigin, CapabilityStatus,
    CapabilityTable, DOD_REQUIRED_CASES, DOD_TRACEABILITY, FENCE_CONSTRUCT_COUNT, NAMED_REFUSALS,
    OUT_OF_SCOPE_PROBES, PROMQL_AGGREGATIONS, PROMQL_FUNCTIONS, PROMQL_OPERATOR_CLASSES,
    PROTOCOL_SURFACES_MAPPED, PROTOCOL_SURFACES_SUPPORTED, STORAGE_CAPABILITIES,
    capability_artifact, probe_for, render_json, render_markdown, request_capability,
    write_artifacts,
};

use support::ts_live::{
    FENCE_AGGREGATION_CASES, FENCE_FUNCTION_CASES, FENCE_OPERATOR_CASES, FENCE_REFUSAL_CASES,
};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

/// Assert the referenced conformance case really exists in its test module.
fn assert_case_exists(reference: &str) {
    let (module, case) = reference.split_once("::").unwrap_or_else(|| {
        panic!("conformance_ref {reference:?} must name `module::case`, not a bare task id")
    });
    let path = tests_dir().join(format!("{module}.rs"));
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{reference}: missing module {module}.rs ({error})"));
    assert!(
        source.contains(&format!("fn {case}(")),
        "{reference}: `{module}.rs` has no `fn {case}`"
    );
}

/// T206 (FR-113/SC-012/DoD 13): every Supported and Mapped row links a real
/// test module/case, every Out-of-scope row links its probe, and every probe is
/// refused by name. A row that overstates what the code does has no case and
/// fails here.
#[test]
fn t206_every_supported_row_has_a_case_and_every_probe_a_refusal() {
    let table = CapabilityTable::canonical();

    let mut supported = 0usize;
    let mut mapped = 0usize;
    let mut out_of_scope = 0usize;
    for row in table.rows() {
        // Every row, whatever its status, must name a real conformance case.
        assert_case_exists(&row.conformance_ref);

        match row.status {
            CapabilityStatus::Supported => {
                supported += 1;
                assert!(
                    matches!(
                        row.group.as_str(),
                        "function"
                            | "aggregation"
                            | "operator"
                            | "storage"
                            | "distribution"
                            | "protocol"
                    ),
                    "unexpected Supported group: {row:?}"
                );
            }
            CapabilityStatus::Mapped => {
                mapped += 1;
                assert_eq!(
                    row.group, "protocol",
                    "Mapped is protocol-surface only: {row:?}"
                );
            }
            CapabilityStatus::OutOfScopeForNow => {
                out_of_scope += 1;
                match row.group.as_str() {
                    "out_of_scope" => {
                        let probe = probe_for(&row.construct).unwrap_or_else(|| {
                            panic!("no probe registered for capability {:?}", row.construct)
                        });
                        assert_eq!(
                            probe.conformance_ref, row.conformance_ref,
                            "{}: the row and its probe must name the same case",
                            row.construct
                        );
                        assert_eq!(
                            row.note.as_deref(),
                            Some(probe.request),
                            "{}: the row publishes the probe's request",
                            row.construct
                        );
                    }
                    // The closed named-refusal rows and the distribution
                    // limitation are refused by the T213 case, not by a probe of
                    // the Out-of-scope table (contracts/capability-table §2).
                    "refusal" | "distribution" => {}
                    other => panic!("unexpected Out-of-scope group {other}: {row:?}"),
                }
            }
        }
    }

    // The advertised partitions are exhaustive and match the shipped constants.
    assert_eq!(
        supported,
        FENCE_CONSTRUCT_COUNT + STORAGE_CAPABILITIES.len() + 5 + PROTOCOL_SURFACES_SUPPORTED.len(),
        "77 fence + the storage rows + five distribution rows + the Supported protocol surfaces"
    );
    assert_eq!(
        mapped,
        PROTOCOL_SURFACES_MAPPED.len(),
        "Mapped is exactly the two SQL dialects"
    );

    // The `contracts/capability-table.md` §2 Supported enumeration is fully
    // represented, row for row: every listed construct is a Supported row, and
    // every Supported storage/protocol row is listed. A Supported row can
    // therefore never disappear silently again (T227).
    let mut contract = CONTRACT_SUPPORTED_ROWS.to_vec();
    contract.sort_unstable();
    let mut unique_contract = contract.clone();
    unique_contract.dedup();
    assert_eq!(
        contract, unique_contract,
        "the contract enumeration repeats a construct"
    );
    let mut published: Vec<&str> = table
        .rows()
        .iter()
        .filter(|row| row.status == CapabilityStatus::Supported)
        .filter(|row| matches!(row.group.as_str(), "storage" | "protocol"))
        .map(|row| row.construct.as_str())
        .collect();
    published.sort_unstable();
    assert_eq!(
        published, contract,
        "the published Supported storage/protocol rows drifted from contracts/capability-table.md §2"
    );
    assert_eq!(
        out_of_scope,
        OUT_OF_SCOPE_PROBES.len() + NAMED_REFUSALS.len() + 1,
        "ten probes + the named refusals + one distribution limitation"
    );

    // Every advertised Out-of-scope capability has exactly one row and refuses.
    for probe in OUT_OF_SCOPE_PROBES {
        let rows: Vec<_> = table
            .rows()
            .iter()
            .filter(|row| row.group == "out_of_scope" && row.construct == probe.capability)
            .collect();
        assert_eq!(rows.len(), 1, "{} must appear exactly once", probe.slug);
        match request_capability(probe.capability) {
            Err(TimeseriesError::UnimplementedConstruct { dialect, construct }) => {
                assert_eq!(dialect, "capability");
                assert_eq!(construct, probe.capability);
            }
            other => panic!(
                "{}: expected UnimplementedConstruct, got {other:?}",
                probe.slug
            ),
        }
    }
}

/// T216 (FR-063/FR-113/SC-008/SC-012): the three group tables sum to exactly
/// 77 constructs, keys are unique per group and disambiguated by construct
/// class, the artifact's Supported rows cover the same 77 keys, and the pinned
/// refusal list has one case per name with no fence overlap.
#[test]
fn t216_the_fence_has_no_gap_and_no_duplicate() {
    // The test-side tables and the catalog constants are the same lists.
    let function_names: Vec<&str> = FENCE_FUNCTION_CASES.iter().map(|(name, _)| *name).collect();
    let mut sorted_functions = function_names.clone();
    sorted_functions.sort_unstable();
    let mut catalog_functions = PROMQL_FUNCTIONS.to_vec();
    catalog_functions.sort_unstable();
    assert_eq!(
        sorted_functions, catalog_functions,
        "the function fence and the catalog disagree"
    );
    assert_eq!(function_names.len(), 40);

    let aggregation_names: Vec<&str> = FENCE_AGGREGATION_CASES
        .iter()
        .map(|(name, _)| *name)
        .collect();
    let mut sorted_aggregations = aggregation_names.clone();
    sorted_aggregations.sort_unstable();
    let mut catalog_aggregations = PROMQL_AGGREGATIONS.to_vec();
    catalog_aggregations.sort_unstable();
    assert_eq!(
        sorted_aggregations, catalog_aggregations,
        "the aggregation fence and the catalog disagree"
    );
    assert_eq!(aggregation_names.len(), 18);

    let operator_classes: Vec<(&str, &str)> = FENCE_OPERATOR_CASES
        .iter()
        .map(|(name, class, _)| (*name, *class))
        .collect();
    assert_eq!(
        operator_classes,
        PROMQL_OPERATOR_CLASSES.to_vec(),
        "the operator fence and the catalog disagree"
    );
    assert_eq!(operator_classes.len(), 19);

    assert_eq!(FENCE_CONSTRUCT_COUNT, 77);
    assert_eq!(BASELINE_FUNCTIONS.len(), 24);
    assert_eq!(ADDITIVE_FUNCTIONS.len(), 16);
    assert_eq!(BASELINE_AGGREGATIONS.len(), 12);
    assert_eq!(ADDITIVE_AGGREGATIONS.len(), 6);

    // Fence keys: 77 unique, class-disambiguated.
    let mut keys: Vec<String> = table_keys();
    keys.sort();
    let unique = keys.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(unique.len(), 77, "duplicate fence key: {keys:?}");
    assert!(unique.contains("op:!="));
    assert!(unique.contains("matcher:!="));
    assert!(unique.contains("fn:rate"));
    assert!(unique.contains("agg:sum"));

    // The artifact's Supported function/aggregation/operator rows cover exactly
    // the same 77 keys, and no other Supported row claims a fence group.
    let table = CapabilityTable::canonical();
    let artifact_keys: Vec<String> = table.fence_rows().iter().map(|row| row.key()).collect();
    assert_eq!(
        artifact_keys.iter().cloned().collect::<BTreeSet<_>>(),
        unique,
        "the artifact's Supported rows do not cover the fence"
    );
    for row in table.rows() {
        if matches!(row.group.as_str(), "function" | "aggregation" | "operator") {
            assert_eq!(
                row.status,
                CapabilityStatus::Supported,
                "a fence group row must be Supported: {row:?}"
            );
            assert_eq!(
                row.origin == CapabilityOrigin::Additive,
                ADDITIVE_FUNCTIONS.contains(&row.construct.as_str())
                    || ADDITIVE_AGGREGATIONS.contains(&row.construct.as_str()),
                "{} carries the wrong origin",
                row.construct
            );
        }
    }

    // The pinned refusal list: one case per name, disjoint from the fence.
    let refusal_names: Vec<&str> = FENCE_REFUSAL_CASES.iter().map(|(name, _)| *name).collect();
    let mut sorted_refusals = refusal_names.clone();
    sorted_refusals.sort_unstable();
    let mut advertised = NAMED_REFUSALS.to_vec();
    advertised.sort_unstable();
    assert_eq!(
        sorted_refusals, advertised,
        "the refusal cases and the catalog disagree"
    );
    let fence_names: BTreeSet<&str> = function_names
        .iter()
        .copied()
        .chain(aggregation_names.iter().copied())
        .chain(operator_classes.iter().map(|(name, _)| *name))
        .collect();
    for name in &refusal_names {
        assert!(
            !fence_names.contains(name),
            "{name} appears in both the fence and the refusal list"
        );
    }

    // The group-level `contracts/capability-table.md` §2 entries the fence
    // publishes name by name are all still represented (T227): the baseline and
    // additive layers, the rollup/aggregation row, and the four label matchers.
    assert_eq!(CONTRACT_SUPPORTED_GROUPS.len(), 4);
    assert_eq!(BASELINE_CONSTRUCT_COUNT, 55);
    assert_eq!(ADDITIVE_CONSTRUCT_COUNT, 22);
    assert!(
        table
            .rows()
            .iter()
            .any(|row| row.construct == "storage:rollups_and_aggregations"
                && row.status == CapabilityStatus::Supported)
    );
    for matcher in ["=", "!=", "=~", "!~"] {
        let row = table
            .rows()
            .iter()
            .find(|row| {
                row.group == "operator"
                    && row.construct == matcher
                    && row.class.as_deref() == Some("matcher")
            })
            .unwrap_or_else(|| panic!("matcher {matcher} is not a Supported operator row"));
        assert_eq!(row.status, CapabilityStatus::Supported);
    }
}

fn table_keys() -> Vec<String> {
    let table = CapabilityTable::canonical();
    table.fence_rows().iter().map(|row| row.key()).collect()
}

/// T212 (FR-075/R22; contracts/prometheus-http §1): the release-profile shape is
/// unchanged — `HandlersComplete` still has its eight protocol handlers and an
/// empty `cp_only_required`, `CompleteProduct` adds `prometheus` only through
/// the complete-product-only slice, `HC_REQUIRED` still has twelve entries, and
/// `FirstBinary` forbids `prometheus` and links neither `crates/timeseries` nor
/// `crates/codec`.
#[test]
fn t212_the_release_profile_shape_is_unchanged() {
    // 8 vs 12 vs 9 are three different constants.
    assert_eq!(
        DialectProfile::HandlersComplete.protocol_handlers().len(),
        8
    );
    assert_eq!(
        DialectProfile::CompleteProduct.protocol_handlers().len(),
        10,
        "026 T016 appends mongodb after prometheus"
    );
    assert!(
        DialectProfile::CompleteProduct
            .protocol_handlers()
            .contains(&"mongodb")
    );
    assert!(
        !DialectProfile::HandlersComplete
            .protocol_handlers()
            .contains(&"mongodb")
    );
    assert!(
        DialectProfile::CompleteProduct
            .protocol_handlers()
            .contains(&"prometheus")
    );
    assert!(
        !DialectProfile::HandlersComplete
            .protocol_handlers()
            .contains(&"prometheus")
    );
    assert!(
        DialectProfile::HandlersComplete
            .protocol_handlers()
            .iter()
            .all(|name| DialectProfile::CompleteProduct
                .protocol_handlers()
                .contains(name))
    );

    assert_eq!(HC_REQUIRED.len(), 12);
    assert_eq!(CP_ONLY_REQUIRED, &["prometheus", "mongodb"]);

    let handlers_complete = HandlerBuildSet::for_profile(ReleaseProfile::HandlersComplete);
    assert_eq!(handlers_complete.required, HC_REQUIRED);
    assert!(
        handlers_complete.cp_only_required.is_empty(),
        "HandlersComplete must stay byte-identical"
    );
    assert!(!handlers_complete.is_required("prometheus"));

    let complete = HandlerBuildSet::for_profile(ReleaseProfile::CompleteProduct);
    assert_eq!(complete.required, HC_REQUIRED);
    assert_eq!(complete.cp_only_required, CP_ONLY_REQUIRED);
    assert!(complete.is_required("prometheus"));
    assert!(complete.is_complete_product_only("prometheus"));
    assert!(!complete.is_shared_required("prometheus"));

    let first = HandlerBuildSet::for_profile(ReleaseProfile::FirstBinary);
    assert!(first.is_forbidden("prometheus"));
    assert!(!first.is_required("prometheus"));
    assert!(first.cp_only_required.is_empty());

    // `HANDLER_NAMES` gained the name additively: exactly one entry, and the
    // pinned baseline is untouched.
    let baseline = [
        "admin",
        "admin-http",
        "internode",
        "replication",
        "postgresql",
        "redis",
        "echo",
        "cassandra",
        "elasticsearch",
        "clickhouse",
        "clickhouse-http",
        "s3",
        "webdav",
        "syslog",
    ];
    assert_eq!(spacestorage_node::HANDLER_NAMES.len(), baseline.len() + 2);
    assert_eq!(
        spacestorage_node::HANDLER_NAMES
            .iter()
            .filter(|name| **name == "prometheus")
            .count(),
        1,
        "the name is added exactly once"
    );
    assert_eq!(
        spacestorage_node::HANDLER_NAMES
            .iter()
            .filter(|name| **name == "mongodb")
            .count(),
        1,
        "the name is added exactly once"
    );
    for name in baseline {
        assert!(
            spacestorage_node::HANDLER_NAMES.contains(&name),
            "baseline handler {name} disappeared"
        );
    }

    // FirstBinary's dependency closure excludes the complete-product engine.
    let root = workspace_root()
        .canonicalize()
        .expect("canonicalize the workspace root");
    let closure = path_dependency_closure(&root.join("crates/spacestorage"));
    for forbidden in [
        "crates/timeseries",
        "crates/codec",
        "crates/handler-prometheus",
    ] {
        let forbidden_path = root.join(forbidden);
        assert!(
            !closure.contains(&forbidden_path),
            "FirstBinary links {forbidden}: {:?}",
            closure
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
        );
    }
    // The walker really walked: the closure holds the first binary and config.
    assert!(closure.contains(&root.join("crates/spacestorage")));
    assert!(closure.contains(&root.join("crates/config")));
}

/// Every workspace crate reachable from `crate_dir` through normal/build `path`
/// dependencies (dev-dependencies excluded: a test-only dependency is not
/// linked into the binary).
fn path_dependency_closure(crate_dir: &Path) -> BTreeSet<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![crate_dir.to_path_buf()];
    while let Some(dir) = queue.pop() {
        let dir = dir
            .canonicalize()
            .unwrap_or_else(|error| panic!("canonicalize {}: {error}", dir.display()));
        if !seen.insert(dir.clone()) {
            continue;
        }
        let manifest = dir.join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let mut section = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(header) = trimmed
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            {
                section = header.to_string();
                continue;
            }
            let linked = section == "dependencies"
                || section == "build-dependencies"
                || section.starts_with("dependencies.")
                || section.starts_with("build-dependencies.");
            if !linked {
                continue;
            }
            if let Some(path) = quoted_value(trimmed, "path") {
                queue.push(dir.join(path));
            }
        }
    }
    seen
}

/// The value of `key = "value"` inside one manifest line, if present.
fn quoted_value(line: &str, key: &str) -> Option<String> {
    let at = line.find(&format!("{key} = \""))?;
    let rest = &line[at + key.len() + 4..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// T213/T216 (SC-012): the committed markdown and JSON artifacts are
/// byte-identical to a fresh render. Set `SPACESTORAGE_REGEN_ARTIFACTS=1` to
/// regenerate them here, then the read back is still asserted equal.
#[test]
fn capability_table_artifacts_match_the_generator() {
    let root = workspace_root();
    if std::env::var("SPACESTORAGE_REGEN_ARTIFACTS").is_ok() {
        write_artifacts(&root).expect("regenerate artifacts");
    }
    let md = std::fs::read_to_string(root.join(CAPABILITY_TABLE_MD))
        .expect("committed markdown artifact (regen with SPACESTORAGE_REGEN_ARTIFACTS=1)");
    let json = std::fs::read_to_string(root.join(CAPABILITY_TABLE_JSON))
        .expect("committed json artifact (regen with SPACESTORAGE_REGEN_ARTIFACTS=1)");
    let table = CapabilityTable::canonical();
    assert_eq!(
        md,
        render_markdown(&table),
        "artifact markdown drifted from the generator"
    );
    assert_eq!(
        json,
        render_json(&table),
        "artifact json drifted from the generator"
    );

    // The published DoD table is complete and every item is honestly marked.
    let artifact = capability_artifact(&table);
    assert_eq!(artifact.fence_total, 77);
    assert_eq!(artifact.baseline_total, 55);
    assert_eq!(artifact.additive_total, 22);
    assert_eq!(artifact.probes.len(), 10);
    for line in md.lines() {
        if line.starts_with("| ") && line.matches('|').count() == 5 {
            assert!(
                !line.contains("| UNMET |"),
                "the published DoD table records an unmet item: {line}"
            );
        }
    }
}

/// Resolve one DoD proof entry: a `module::case` conformance reference, or a
/// workspace-relative artifact path (the regression fence that DoD 12 cites).
fn assert_proof_exists(id: &str, proof: &str) {
    if proof.ends_with(".md") || proof.ends_with(".json") {
        let path = workspace_root().join(proof);
        assert!(
            path.is_file(),
            "DoD {id}: cited artifact {proof} does not exist at {}",
            path.display()
        );
        return;
    }
    assert_case_exists(proof);
}

/// T219 (SC-001; T229): the Definition-of-Done table is exactly DoD 1-18, every
/// row names **all** the cases its requirement text demands, and every cited
/// case or artifact resolves — a renamed test or a single weak citation fails
/// here instead of overclaiming a compound row.
#[test]
fn t219_every_dod_row_names_an_existing_case() {
    assert_eq!(DOD_TRACEABILITY.len(), 18, "DoD 1-18");
    for (index, (id, requirement, proofs, _met)) in DOD_TRACEABILITY.iter().enumerate() {
        assert_eq!(
            *id,
            (index + 1).to_string(),
            "DoD rows are numbered 1..18 in order"
        );
        assert!(
            !requirement.trim().is_empty(),
            "DoD {id} has no requirement text"
        );
        assert!(!proofs.is_empty(), "DoD {id} names no proving case");
        let mut deduped = proofs.to_vec();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(
            deduped.len(),
            proofs.len(),
            "DoD {id} cites the same case twice"
        );
        for proof in *proofs {
            assert_proof_exists(id, proof);
        }
    }

    // Each compound row carries at least the cases its own text demands: the
    // minimum list is a subset of the row's proofs, so dropping one of them
    // fails here even if the remaining citations still resolve.
    for (id, required) in DOD_REQUIRED_CASES {
        let (_, requirement, proofs, _met) = DOD_TRACEABILITY
            .iter()
            .find(|(row_id, ..)| row_id == id)
            .unwrap_or_else(|| panic!("DOD_REQUIRED_CASES names DoD {id}, which has no row"));
        assert!(
            !requirement.trim().is_empty(),
            "DoD {id} has no requirement text"
        );
        assert!(!required.is_empty(), "DoD {id} lists no required case");
        for case in *required {
            assert!(
                proofs.contains(case),
                "DoD {id} must cite {case}; it cites {proofs:?}"
            );
        }
    }

    // The requirement text of the compound rows names the evidence classes the
    // minimum list encodes, so the two cannot drift apart silently.
    let row = |id: &str| {
        DOD_TRACEABILITY
            .iter()
            .find(|(row_id, ..)| *row_id == id)
            .expect("row")
            .2
    };
    assert!(
        row("5").iter().any(|proof| proof.contains("t128")),
        "DoD 5 out-of-order"
    );
    assert!(
        row("5").iter().any(|proof| proof.contains("t144")),
        "DoD 5 scheduled rollup"
    );
    assert!(
        row("5").iter().any(|proof| proof.contains("t145")),
        "DoD 5 on-demand rollup"
    );
    assert!(
        row("7").iter().any(|proof| proof.contains("t165")),
        "DoD 7 CQL"
    );
    assert!(
        row("7").iter().any(|proof| proof.contains("t170")),
        "DoD 7 ClickHouse refusal"
    );
    assert!(
        row("9").iter().any(|proof| proof.contains("t044")),
        "DoD 9 appends"
    );
    assert!(
        row("9").iter().any(|proof| proof.contains("t139_t140")),
        "DoD 9 retention/tombstones"
    );
    assert!(
        row("11").iter().any(|proof| proof.contains("t198")),
        "DoD 11 emission"
    );
    assert!(
        row("11").iter().any(|proof| proof.contains("t199")),
        "DoD 11 accounting"
    );
    assert!(
        row("12")
            .iter()
            .any(|proof| proof.contains("regression-fence.md")),
        "DoD 12 regression fence"
    );
    assert!(
        row("18").iter().any(|proof| proof.contains("t155")),
        "DoD 18 delete"
    );
    assert!(
        row("18").iter().any(|proof| proof.contains("t156")),
        "DoD 18 cleanup"
    );
    assert!(
        row("18").iter().any(|proof| proof.contains("t158")),
        "DoD 18 authorization"
    );
}
