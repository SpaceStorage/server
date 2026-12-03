//! The compiled capability-matrix source table — Increment 1 step 16.
//!
//! Owned by `T069`/`T070` and `T113`: the four-status row model
//! (`implemented`/`partial`/`unsupported`/`not_applicable`), the Inc-1 row set,
//! and evidence that resolves to real `os_*` conformance case names
//! (`contracts/capability-matrix.md` §2).
//!
//! The table is the single source for the release artifact. The generator
//! (`os-capability-matrix`) and the unit tests below read [`ROWS`]; nobody edits
//! `specs/023-opensearch/artifacts/capability-matrix.{json,md}` by hand
//! (`FR-OS-010`, `FR-OS-1810`).
//!
//! ## What Inc-1 ships
//!
//! Only rows this build can evidence: the named Inc-1 acceptance tests in
//! `contracts/http-surface-increment1.md` §8 back the `implemented` rows, and a
//! dedicated named refusal probe backs every `unsupported`/`partial`/
//! `not_applicable` row so no capability borrows another capability's evidence.
//! The remaining inventory of the pinned 3.0 documentation tree is completed in
//! Increment 13 (`T113`); this step does
//! not invent rows for features it has no test for.
//!
//! ## `doc_ref` resolution
//!
//! `doc_ref` names an anchor in the pinned OpenSearch `3.0` documentation tree.
//! This step enforces the syntactic rule (non-empty, `3.0/`-rooted, no
//! whitespace); resolving anchors against a checked-out tree is the inventory
//! manifest of Increment 13 (`contracts/capability-matrix.md` §5).
//!
//! ## Evidence resolution
//!
//! [`INC1_NAMED_TESTS`] mirrors the named-test table of
//! `contracts/http-surface-increment1.md` §8. Every `evidence` and `probe`
//! entry must appear in it, so a typo, a renamed test or an invented name is a
//! generator failure (`FR-OS-1810`) instead of a silent lie. When Step 15 lands
//! the conformance crate's generated `TEST_INDEX`, that index becomes the
//! authoritative registry and this table is reconciled against it — the two
//! must agree, so the check never gets weaker.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

/// Schema version of the generated artifact (`contracts/capability-matrix.md` §2).
pub const SCHEMA_VERSION: u32 = 1;
/// Feature id carried by the artifact.
pub const FEATURE: &str = "023-opensearch";
/// Compatibility band the rows describe.
pub const BAND: &str = "3.0.x";
/// The source file named in the artifact.
pub const GENERATED_FROM: &str = "crates/search/src/capability/mod.rs";
/// Committed machine-readable artifact, relative to the workspace root.
pub const ARTIFACT_JSON: &str = "specs/023-opensearch/artifacts/capability-matrix.json";
/// Committed human-readable artifact, relative to the workspace root.
pub const ARTIFACT_MARKDOWN: &str = "specs/023-opensearch/artifacts/capability-matrix.md";
/// The `since` value every Inc-1 row carries.
pub const SINCE_INC1: &str = "023-inc1";
/// The `since` value of a row whose status last changed in Increment 13.
pub const SINCE_INC13: &str = "023-inc13";

/// The committed differential report (`FR-OS-013`, `FR-OS-1803`).
///
/// Its **presence and content** are what turn a row's
/// `differential: unverified` note into `differential: verified`; the
/// generator never reads the environment, so `--check` stays deterministic.
pub const DIFFERENTIAL_REPORT: &str = "specs/023-opensearch/artifacts/os-differential-v1.json";

/// The differential evidence state recorded in every differential-capable row's
/// `notes` (`FR-OS-013`: `unverified` without a configured reference).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DifferentialState {
    /// No committed report: the row's semantic parity is not proven against a
    /// reference server and the note says so.
    Unverified,
    /// A committed report records every case passing.
    Verified { cases: usize, passed: usize },
}

impl DifferentialState {
    /// The exact note suffix this state contributes.
    pub fn note(self) -> String {
        match self {
            Self::Unverified => "differential: unverified".to_string(),
            Self::Verified { cases, passed } => {
                format!("differential: verified ({passed}/{cases} cases)")
            }
        }
    }
}

/// Read the committed differential report, relative to the workspace root.
///
/// Cached: the state cannot change inside one process run.
pub fn differential_state() -> DifferentialState {
    static STATE: OnceLock<DifferentialState> = OnceLock::new();
    *STATE.get_or_init(|| read_differential_state(workspace_root().as_deref()))
}

/// Parse a report body; anything short of "every case passed" stays unverified.
pub fn parse_differential_report(body: &str) -> DifferentialState {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return DifferentialState::Unverified;
    };
    let cases = value["cases"].as_array().map(Vec::len).unwrap_or(0);
    let failed = value["failed"].as_u64().unwrap_or(u64::MAX);
    let passed = value["passed"].as_u64().unwrap_or(0);
    if cases == 0 || failed != 0 || passed as usize != cases {
        return DifferentialState::Unverified;
    }
    DifferentialState::Verified {
        cases,
        passed: passed as usize,
    }
}

fn read_differential_state(root: Option<&Path>) -> DifferentialState {
    let Some(root) = root else {
        return DifferentialState::Unverified;
    };
    match std::fs::read_to_string(root.join(DIFFERENTIAL_REPORT)) {
        Ok(body) => parse_differential_report(&body),
        Err(_) => DifferentialState::Unverified,
    }
}

/// The workspace root (`server/`), derived from this crate's manifest dir.
fn workspace_root() -> Option<std::path::PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
}

/// Rows whose documented semantics a reference server can be compared against:
/// analysis, query DSL, aggregations and vector ordering (`FR-OS-1803`).
pub fn differential_capable(row: &CapabilityRow) -> bool {
    matches!(row.domain, "D5" | "D6" | "D7" | "D8")
        && row.status != Status::NotApplicable
}

/// One requirement group of `spec.md` (`0xx` … `19xx`).
///
/// `T223` requires the row set to represent every group, not only every
/// domain: a group that no row's `notes` mentions would be a silently
/// undocumented slice of the feature.
#[derive(Debug, Clone, Copy)]
pub struct RequirementGroup {
    /// The hundred-group (`7` for `FR-OS-701` … `FR-OS-714`).
    pub group: u32,
    pub name: &'static str,
    /// Why no capability row can carry this group, when that is the case.
    pub external: Option<&'static str>,
}

/// The `FR-OS-0xx` … `FR-OS-19xx` groups, every one accounted for (`T223`).
pub const REQUIREMENT_GROUPS: &[RequirementGroup] = &[
    RequirementGroup {
        group: 0,
        name: "Feature identity, reuse and governance",
        external: Some(
            "the matrix and its generator are the artifact these requirements govern; \
             the generator validates them, and no client-facing route exists to carry a row",
        ),
    },
    RequirementGroup { group: 1, name: "HTTP/REST core and error semantics", external: None },
    RequirementGroup { group: 2, name: "Index and template management", external: None },
    RequirementGroup { group: 3, name: "Documents", external: None },
    RequirementGroup { group: 4, name: "Mappings and field types", external: None },
    RequirementGroup { group: 5, name: "Text analysis", external: None },
    RequirementGroup { group: 6, name: "Search — DSL", external: None },
    RequirementGroup { group: 7, name: "Aggregations", external: None },
    RequirementGroup { group: 8, name: "Vector search", external: None },
    RequirementGroup { group: 9, name: "Time series", external: None },
    RequirementGroup { group: 10, name: "Data streams and lifecycle", external: None },
    RequirementGroup { group: 11, name: "Ingest and pipelines", external: None },
    RequirementGroup { group: 12, name: "SQL and PPL", external: None },
    RequirementGroup { group: 13, name: "Cluster, node, cat, task and snapshot APIs", external: None },
    RequirementGroup { group: 14, name: "Security and audit", external: None },
    RequirementGroup { group: 15, name: "Search pipelines, transforms and federation", external: None },
    RequirementGroup {
        group: 16,
        name: "Web UI",
        external: Some(
            "the console has no `os_*` case and no D1..D14 capability domain: \
             `crates/conformance/tests/opensearch_ui.rs` and `crates/admin-ui/tests/*` \
             prove it, and the capability-row evidence rule (FR-OS-1813) does not reach it",
        ),
    },
    RequirementGroup { group: 17, name: "Non-functional requirements", external: None },
    RequirementGroup {
        group: 18,
        name: "Testing and conformance",
        external: Some(
            "the gate itself (`opensearch_capability`, `os_perf`, `os_blocking_audit`, \
             `os_sc_audit`, the segment and HTTP fuzz suites); these govern the suite, \
             not a client capability",
        ),
    },
    RequirementGroup { group: 19, name: "External dependencies and documented boundaries", external: None },
];

/// Every `FR-OS-<n>` token in a note, reduced to its hundred-group.
fn referenced_groups(notes: &str) -> Vec<u32> {
    let mut groups = Vec::new();
    let mut rest = notes;
    while let Some(at) = rest.find("FR-OS-") {
        rest = &rest[at + "FR-OS-".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(number) = digits.parse::<u32>() {
            groups.push(number / 100);
        }
    }
    groups
}

/// The four documented row statuses (`contracts/capability-matrix.md` §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Implemented,
    Partial,
    Unsupported,
    NotApplicable,
}

impl Status {
    /// The artifact token; the JSON and the markdown both carry exactly this.
    pub const fn token(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Partial => "partial",
            Self::Unsupported => "unsupported",
            Self::NotApplicable => "not_applicable",
        }
    }

    /// Every status, in the order the summary table prints them.
    pub const ALL: [Self; 4] = [
        Self::Implemented,
        Self::Partial,
        Self::Unsupported,
        Self::NotApplicable,
    ];

    /// Number of rows carrying this status.
    pub fn count(self, rows: &[CapabilityRow]) -> usize {
        rows.iter().filter(|row| row.status == self).count()
    }
}

/// One domain of the registry (`contracts/capability-matrix.md` §2.2).
#[derive(Debug, Clone, Copy)]
pub struct Domain {
    pub id: &'static str,
    pub name: &'static str,
    pub owner_increments: &'static [u32],
}

/// The domain registry, mirroring `artifacts/capability-matrix.source.json`.
pub const DOMAINS: &[Domain] = &[
    Domain { id: "D1", name: "HTTP/REST core", owner_increments: &[1, 4, 10] },
    Domain { id: "D2", name: "Index & template management", owner_increments: &[1, 4] },
    Domain { id: "D3", name: "Documents", owner_increments: &[1, 5] },
    Domain { id: "D4", name: "Mappings", owner_increments: &[1, 2] },
    Domain { id: "D5", name: "Text analysis", owner_increments: &[1, 2] },
    Domain { id: "D6", name: "Search — DSL", owner_increments: &[1, 2, 3] },
    Domain { id: "D7", name: "Aggregations", owner_increments: &[1, 3] },
    Domain { id: "D8", name: "Vector search", owner_increments: &[6] },
    Domain { id: "D9", name: "Time series", owner_increments: &[7] },
    Domain { id: "D10", name: "Data streams & lifecycle", owner_increments: &[8] },
    Domain { id: "D11", name: "Ingest & pipelines", owner_increments: &[9] },
    Domain { id: "D12", name: "SQL & PPL", owner_increments: &[9] },
    Domain { id: "D13", name: "Security & cluster ops", owner_increments: &[4, 5, 10] },
    Domain { id: "D14", name: "Extensibility", owner_increments: &[9, 11] },
];

/// One documented capability row (`contracts/capability-matrix.md` §2.1).
///
/// Field order is the artifact key order; do not reorder.
#[derive(Debug, Clone, Copy)]
pub struct CapabilityRow {
    pub feature_id: &'static str,
    pub domain: &'static str,
    pub capability: &'static str,
    pub doc_ref: &'static str,
    pub status: Status,
    pub evidence: &'static [&'static str],
    pub probe: Option<&'static str>,
    pub limitations: &'static [&'static str],
    pub rationale: Option<&'static str>,
    pub since: &'static str,
    pub notes: Option<&'static str>,
}

const NO_EVIDENCE: &[&str] = &[];
const NO_LIMITATIONS: &[&str] = &[];

/// A row whose named test works end to end.
const fn implemented(
    feature_id: &'static str,
    domain: &'static str,
    capability: &'static str,
    doc_ref: &'static str,
    evidence: &'static [&'static str],
    notes: Option<&'static str>,
) -> CapabilityRow {
    CapabilityRow {
        feature_id,
        domain,
        capability,
        doc_ref,
        status: Status::Implemented,
        evidence,
        probe: None,
        limitations: NO_LIMITATIONS,
        rationale: None,
        since: SINCE_INC1,
        notes,
    }
}

/// A row whose capability a request is refused by name.
const fn unsupported(
    feature_id: &'static str,
    domain: &'static str,
    capability: &'static str,
    doc_ref: &'static str,
    probe: &'static str,
    notes: Option<&'static str>,
) -> CapabilityRow {
    CapabilityRow {
        feature_id,
        domain,
        capability,
        doc_ref,
        status: Status::Unsupported,
        evidence: NO_EVIDENCE,
        probe: Some(probe),
        limitations: NO_LIMITATIONS,
        rationale: None,
        since: SINCE_INC1,
        notes,
    }
}

/// A row whose named subset works and whose remainder is refused by name.
const fn partial(
    feature_id: &'static str,
    domain: &'static str,
    capability: &'static str,
    doc_ref: &'static str,
    evidence: &'static [&'static str],
    probe: &'static str,
    limitations: &'static [&'static str],
    notes: Option<&'static str>,
) -> CapabilityRow {
    CapabilityRow {
        feature_id,
        domain,
        capability,
        doc_ref,
        status: Status::Partial,
        evidence,
        probe: Some(probe),
        limitations,
        rationale: None,
        since: SINCE_INC1,
        notes,
    }
}

/// A row that is structurally impossible in this product.
const fn not_applicable(
    feature_id: &'static str,
    domain: &'static str,
    capability: &'static str,
    doc_ref: &'static str,
    probe: &'static str,
    rationale: &'static str,
    notes: Option<&'static str>,
) -> CapabilityRow {
    CapabilityRow {
        feature_id,
        domain,
        capability,
        doc_ref,
        status: Status::NotApplicable,
        evidence: NO_EVIDENCE,
        probe: Some(probe),
        limitations: NO_LIMITATIONS,
        rationale: Some(rationale),
        since: SINCE_INC1,
        notes,
    }
}

/// Override the `since` of a row whose status last changed after Increment 1.
const fn since(mut row: CapabilityRow, value: &'static str) -> CapabilityRow {
    row.since = value;
    row
}

/// The named Inc-1 acceptance tests (`contracts/http-surface-increment1.md` §8).
///
/// The registry an `evidence` or `probe` entry must resolve against.
pub const INC1_NAMED_TESTS: &[&str] = &[
    "os_http_root_info_band",
    "os_http_head_matches_get",
    "os_http_chunked_bulk",
    "os_http_gzip_request",
    "os_http_gzip_response",
    "os_http_expect_100_continue",
    "os_http_pipelining_order",
    "os_http_method_not_allowed_allow",
    "os_http_unsupported_media_type",
    "os_http_body_too_large",
    "os_http_error_reason_phrase",
    "os_http_filter_path",
    "os_index_create_get_delete",
    "os_index_create_conflict",
    "os_index_shards_refused",
    "os_index_metadata_restart",
    "os_mapping_additive_update",
    "os_mapping_field_get",
    "os_doc_index_get_delete",
    "os_doc_create_conflict",
    "os_doc_create_only",
    "os_doc_auto_id_unique",
    "os_doc_version_external_conflict",
    "os_mget_per_doc_found",
    "os_bulk_per_item_status",
    "os_search_match_all_from_size",
    "os_search_term_keyword",
    "os_search_match_phrase",
    "os_search_constant_score",
    "os_search_bool_must_filter",
    "os_search_range_date",
    "os_search_unknown_clause_pointer",
    "os_search_refresh_visibility",
    "os_cat_indices_real_counts",
    "os_cluster_health_computed",
    "os_cluster_health_red_is_computed",
    "os_cluster_state_agrees_with_health",
    "os_cluster_settings_persist_and_validate",
    "os_cluster_stats_real_counters",
    "os_nodes_stats_real_counters",
    "os_cat_format_parity",
    "os_cat_all_eighteen_tables",
    "os_tasks_list_and_cancel",
    "os_probe_hot_threads",
    "os_delete_by_query_params",
    "os_probe_field_caps",
    "os_probe_cat_other",
    "os_refresh_flush_cache_scope",
    "os_probe_clone_split_shrink",
    "os_update_script_and_upsert",
    "os_reindex_script_slices_and_conflicts",
    "os_probe_reindex_remote",
    "os_validate_query_agrees_with_execution",
    "os_search_shards_real_set",
    "os_probe_search_templates",
    "os_probe_rank_eval",
    "os_probe_search_point_in_time_path",
    "os_slowlog_threshold_records_real_request",
    "os_probe_cluster_pending_tasks",
    "os_nodes_plugins_native_subsystems",
    "os_analyze_language_stemmers",
    "os_probe_language_stemmer_gap",
    "os_snapshot_repository_list_and_verify",
    "os_alias_api",
    "os_index_template_api",
    "os_index_settings_static_and_dynamic",
    "os_alias_atomicity",
    "os_index_templates_simulate_and_apply",
    "os_index_open_close_refusal",
    "os_index_stats_segments_recovery",
    "os_forcemerge_rewrites_segments",
    "os_index_resolve_expressions",
    "os_health_multishard_levels",
    "os_probe_legacy_template",
    "os_probe_termvectors",
    "os_probe_msearch",
    "os_pit_scroll_roundtrip",
    "os_scroll_pages_and_pit_snapshot",
    "os_scroll_context_limit_and_expiry",
    "os_cluster_reroute_allocates_a_real_primary",
    "os_cluster_reroute_refuses_impossible_actions",
    "os_cluster_allocation_explain_names_decisors",
    "os_probe_script_query",
    "os_probe_suggester",
    "os_probe_unsupported_agg",
    "os_tsds_create_validate",
    "os_tsds_date_histogram_matches_native",
    "os_tsds_dimension_metric_refusals",
    "os_date_nanos_roundtrip",
    "os_date_nanos_millisecond_equivalence",
    "os_tsds_search_envelope",
    "os_tsds_manifest_generation",
    "os_probe_tsds_downsample",
    "os_data_stream_create_write_and_read",
    "os_data_stream_generation_and_write_index",
    "os_data_stream_write_only_to_write_index",
    "os_rollover_conditions_are_real",
    "os_ism_policy_crud_attach_and_explain",
    "os_ilm_policy_parity_and_status",
    "os_lifecycle_unsupported_action_refused",
    "os_lifecycle_delete_write_index_refused",
    "os_lifecycle_hidden_expansion",
    "os_lifecycle_single_executor_zero_duplicates",
    "os_lifecycle_definition_survives_restart",
    "os_data_stream_delete_removes_backing_indices",
    "os_data_stream_named_rollover_and_stats_agree",
    "os_ilm_start_stop_controls_the_executor",
    "os_ism_retry_repeats_the_failed_step",
    "os_probe_security",
    "os_security_denial_on_every_route_class",
    "os_security_basic_and_bearer_resolve_through_authz",
    "os_audit_events_per_domain",
    "os_probe_slm",
    "os_snapshot_create_restore",
    "os_durability_merge_reclaim",
    "os_durability_ack_survives_crash",
    "os_probe_plugin_routes",
    "os_probe_plugin_zip",
    "os_analyze_tokens_positions_offsets",
    "os_analyze_custom_analyzer",
    "os_analyze_refuses_unknown_analyzer",
    "os_probe_mapping_type_depth",
    "os_search_terms_agg",
    "os_search_metrics_agg",
    "os_aggs_terms_sub_agg_nesting",
    "os_aggs_histogram_range_filters_missing",
    "os_aggs_pipeline_bucket_math",
    "os_aggs_pipeline_derivative_cumulative_moving",
    "os_aggs_pipeline_bucket_script_selector",
    "os_aggs_cardinality_and_percentiles_are_approximate",
    "os_aggs_text_field_without_doc_values_is_named",
    "os_aggs_unknown_scripted_and_named_zone_are_refused",
    "os_aggs_depth_and_bucket_bounds_are_enforced",
    "os_aggs_breaker_returns_429_with_retry_after",
    "os_aggs_profile_is_refused_by_name",
    "os_count_matches_the_query",
    "os_probe_msearch_template",
    // Increment 2 — lexical query depth and collection depth
    "os_search_multi_match_best_fields",
    "os_search_query_string_operators",
    "os_search_query_string_phrase_and_range",
    "os_search_simple_query_string",
    "os_search_match_bool_prefix",
    "os_search_match_phrase_prefix",
    "os_search_wildcard",
    "os_search_regexp_anchored",
    "os_search_fuzzy_levenshtein",
    "os_search_dis_max_tie_breaker",
    "os_search_boosting_negative",
    "os_search_minimum_should_match",
    "os_search_bm25_similarity_settings",
    "os_search_sort_modes_and_missing",
    "os_search_search_after_pagination",
    "os_search_track_total_hits",
    "os_search_terminate_after",
    "os_search_update_by_query_full_query",
    "os_search_update_by_query_source_filter",
    "os_probe_function_score",
    "os_probe_parent_id",
    "os_probe_geo_query",
    "os_probe_span_query",
    "os_probe_more_like_this",
    "os_probe_nested_query",
    "os_probe_collapse",
    "os_probe_rescore",
    "os_probe_highlight",
    "os_probe_profile",
    "os_probe_runtime_mappings",
    "os_probe_search_pipeline",
    // Increment 9 — ingest, stored scripts and SQL/PPL
    "os_ingest_pipeline_crud_and_listing",
    "os_ingest_simulate_matches_the_stored_source",
    "os_ingest_unknown_processor_and_grok_pattern_are_refused",
    "os_ingest_pipeline_runs_on_bulk_and_reindex",
    "os_ingest_missing_pipeline_is_refused_by_name",
    "os_ingest_definition_and_nodes_listing_survive_restart",
    "os_ingest_script_processor_is_bounded_at_write_time",
    "os_ingest_on_failure_recovers_and_traces_each_processor",
    "os_probe_ingest_external",
    "os_scripts_crud_and_restart",
    "os_probe_painless_execute",
    "os_sql_dsl_and_ppl_return_identical_rows",
    "os_sql_explain_renders_the_dsl_plan",
    "os_sql_group_by_having_matches_dsl_aggs",
    "os_sql_request_filter_lowers_onto_the_same_ast",
    "os_sql_cursor_paginates_the_same_statement_and_closes",
    "os_sql_unsupported_constructs_are_named",
    "os_sql_unknown_index_and_missing_statement_are_refused",
    // Increment 2 — vector projection over the `020` engine
    "os_vector_mapping_dense_and_knn",
    "os_vector_dims_mismatch_refused",
    "os_vector_knn_search_single_clause",
    "os_vector_filtered_ann_exact_set",
    "os_vector_score_monotonic",
    "os_vector_hybrid_arithmetic",
    "os_vector_multi_clause_knn",
    "os_vector_engine_ordering_unchanged",
    "os_vector_unsupported_space_type_probe",
    // Increment 11 — search pipelines, transforms and federation
    "os_search_pipeline_crud_and_apply",
    "os_search_pipeline_processors_are_named",
    "os_search_pipeline_normalization_matches_hybrid",
    "os_search_pipeline_search_and_msearch_agree",
    "os_transform_crud_batch_and_continuous",
    "os_transform_resume_after_restart_zero_duplicates",
    "os_transform_checkpoint_conflict_refused",
    "os_transform_destination_aliasing_source_refused",
    "os_transform_unexpressible_refused",
    "os_ccs_peer_search_and_clusters_metadata",
    "os_probe_ccs_foreign_remote_is_a_boundary",
    "os_ccr_remote_transform_copies_and_resumes",
    "os_probe_ccr_foreign_remote_is_a_boundary",
    "os_probe_ml_boundary",
    "os_probe_alerting_boundary",
    "os_probe_anomaly_detection_boundary",
    "os_probe_notifications_boundary",
    "os_probe_asynchronous_search_boundary",
    "os_probe_replication_boundary",
    "os_probe_remote_info_surface",
];

/// The Inc-1 row set, sorted by `(domain numeric, feature id numeric)`.
///
/// Capabilities outside Inc-1 are `unsupported` with a named-refusal probe;
/// promoted rows cite the exact Inc-1 acceptance test that proves them.
pub const ROWS: &[CapabilityRow] = &[
    // D1 — HTTP/REST core
    implemented(
        "OS-D1-001",
        "D1",
        "Cluster info (`GET /`, `HEAD /`)",
        "3.0/api-reference/cluster-api/cluster-info.md",
        &["os_http_root_info_band"],
        Some("FR-OS-101"),
    ),
    implemented(
        "OS-D1-002",
        "D1",
        "`HEAD` matches `GET` with an empty body",
        "3.0/api-reference/http-conventions.md",
        &["os_http_head_matches_get"],
        Some("FR-OS-102"),
    ),
    implemented(
        "OS-D1-003",
        "D1",
        "Chunked request bodies",
        "3.0/api-reference/http-conventions.md",
        &["os_http_chunked_bulk"],
        None,
    ),
    implemented(
        "OS-D1-004",
        "D1",
        "gzip request bodies",
        "3.0/api-reference/http-conventions.md",
        &["os_http_gzip_request"],
        None,
    ),
    implemented(
        "OS-D1-005",
        "D1",
        "gzip response bodies",
        "3.0/api-reference/http-conventions.md",
        &["os_http_gzip_response"],
        None,
    ),
    implemented(
        "OS-D1-006",
        "D1",
        "`Expect: 100-continue`",
        "3.0/api-reference/http-conventions.md",
        &["os_http_expect_100_continue"],
        None,
    ),
    implemented(
        "OS-D1-007",
        "D1",
        "HTTP pipelining order",
        "3.0/api-reference/http-conventions.md",
        &["os_http_pipelining_order"],
        None,
    ),
    implemented(
        "OS-D1-008",
        "D1",
        "`405` with `Allow`",
        "3.0/api-reference/http-conventions.md",
        &["os_http_method_not_allowed_allow"],
        None,
    ),
    implemented(
        "OS-D1-009",
        "D1",
        "`415` naming the accepted media types",
        "3.0/api-reference/http-conventions.md",
        &["os_http_unsupported_media_type"],
        None,
    ),
    implemented(
        "OS-D1-010",
        "D1",
        "`413` at the configured body limit",
        "3.0/api-reference/http-conventions.md",
        &["os_http_body_too_large"],
        None,
    ),
    implemented(
        "OS-D1-011",
        "D1",
        "Documented reason phrases (`429` is `Too Many Requests`)",
        "3.0/api-reference/http-conventions.md",
        &["os_http_error_reason_phrase"],
        None,
    ),
    implemented(
        "OS-D1-012",
        "D1",
        "`filter_path` response filtering",
        "3.0/api-reference/http-conventions.md",
        &["os_http_filter_path"],
        Some("FR-OS-103"),
    ),
    implemented(
        "OS-D1-013",
        "D1",
        "`_cat/indices` with real counts",
        "3.0/api-reference/cat/cat-indices.md",
        &["os_cat_indices_real_counts"],
        None,
    ),
    unsupported(
        "OS-D1-014",
        "D1",
        "`_cat` tables outside the eighteen FR-OS-1308 names (for example `_cat/ml`)",
        "3.0/api-reference/cat/cat-nodes.md",
        "os_probe_cat_other",
        Some("FR-OS-1308/1310; the eighteen served tables are OS-D13-009, and an unlisted one is refused by name"),
    ),
    // D2 — Index & template management
    implemented(
        "OS-D2-001",
        "D2",
        "Create index (`PUT /{index}`)",
        "3.0/api-reference/index-apis/create-index.md",
        &["os_index_create_get_delete"],
        Some("FR-OS-201"),
    ),
    implemented(
        "OS-D2-002",
        "D2",
        "Existing index is `409 resource_already_exists_exception`",
        "3.0/api-reference/index-apis/create-index.md",
        &["os_index_create_conflict"],
        None,
    ),
    implemented(
        "OS-D2-003",
        "D2",
        "Get index (`GET /{index}`)",
        "3.0/api-reference/index-apis/get-index.md",
        &["os_index_create_get_delete"],
        None,
    ),
    implemented(
        "OS-D2-004",
        "D2",
        "Delete index (`DELETE /{index}`)",
        "3.0/api-reference/index-apis/delete-index.md",
        &["os_index_create_get_delete"],
        None,
    ),
    since(
        partial(
            "OS-D2-005",
            "D2",
            "Multi-shard index creation (`number_of_shards > 1`)",
            "3.0/api-reference/index-apis/create-index.md",
            &["os_health_multishard_levels"],
            "os_index_shards_refused",
            &[
                "The shard count is fixed per node by `search.number_of_shards`: a create request naming any other count is refused with `[number_of_shards] is [N]`, so the count is cluster-configured rather than per-index.",
            ],
            Some("FR-OS-204/1301; per-shard health, primary counts and one forced-red primary out of two are all computed from the real shard table"),
        ),
        SINCE_INC13,
    ),
    implemented(
        "OS-D2-006",
        "D2",
        "Composable index templates (`/_index_template`)",
        "3.0/api-reference/index-apis/index-templates.md",
        &["os_index_template_api", "os_index_templates_simulate_and_apply"],
        Some("FR-OS-210; component composition, priority and `_simulate` match the create result"),
    ),
    implemented(
        "OS-D2-007",
        "D2",
        "Index settings, mappings and aliases survive a restart",
        "3.0/api-reference/index-apis/get-index.md",
        &["os_index_metadata_restart"],
        Some("FR-OS-205"),
    ),
    implemented(
        "OS-D2-008",
        "D2",
        "Alias management APIs (`_alias`, `_aliases`, `/{index}/_alias`)",
        "3.0/api-reference/index-apis/alias.md",
        &["os_alias_api", "os_alias_atomicity"],
        Some("FR-OS-208; a multi-action request is all-or-nothing"),
    ),
    unsupported(
        "OS-D2-009",
        "D2",
        "Legacy `_template` API",
        "3.0/api-reference/index-apis/template.md",
        "os_probe_legacy_template",
        Some("superseded by composable `_index_template`"),
    ),
    implemented(
        "OS-D2-010",
        "D2",
        "Index settings read/update (`GET|PUT /_settings`, `/{index}/_settings`)",
        "3.0/api-reference/index-apis/update-settings.md",
        &["os_index_settings_static_and_dynamic"],
        Some("FR-OS-206; static settings require a closed index, dynamic settings apply at once"),
    ),
    implemented(
        "OS-D2-011",
        "D2",
        "Open/close index (`POST /{index}/_open`, `/_close`)",
        "3.0/api-reference/index-apis/open-index.md",
        &["os_index_open_close_refusal"],
        Some("FR-OS-212/213; a closed index refuses reads with `index_closed_exception`"),
    ),
    implemented(
        "OS-D2-012",
        "D2",
        "Force merge (`POST /{index}/_forcemerge`)",
        "3.0/api-reference/index-apis/force-merge.md",
        &["os_forcemerge_rewrites_segments"],
        Some("FR-OS-216; the rewrite runs on the blocking seam and reports real counts"),
    ),
    implemented(
        "OS-D2-013",
        "D2",
        "Index stats and segments (`GET /{index}/_stats`, `/_segments`)",
        "3.0/api-reference/index-apis/index-stats.md",
        &["os_index_stats_segments_recovery"],
        Some("FR-OS-214; counts come from the pinned generation and the durable manifest"),
    ),
    implemented(
        "OS-D2-014",
        "D2",
        "Recovery (`GET /{index}/_recovery`)",
        "3.0/api-reference/index-apis/recovery.md",
        &["os_index_stats_segments_recovery"],
        Some("FR-OS-215; counters are the recorded recovery report, not a fabricated transfer"),
    ),
    implemented(
        "OS-D2-015",
        "D2",
        "Resolve index (`GET /_resolve/index/{expression}`)",
        "3.0/api-reference/index-apis/resolve-index.md",
        &["os_index_resolve_expressions"],
        Some("FR-OS-217; one resolver serves wildcards, aliases, exclusions and `expand_wildcards`"),
    ),
    implemented(
        "OS-D2-016",
        "D2",
        "`_refresh`, `_flush` and `_cache/clear` at index and cluster scope",
        "3.0/api-reference/index-apis/refresh.md",
        &["os_refresh_flush_cache_scope"],
        Some(
            "FR-OS-219/1314; every call reports the real affected shard count, and `_cache/clear` \
             acknowledges that shard set because this build keeps no request or query cache",
        ),
    ),
    unsupported(
        "OS-D2-017",
        "D2",
        "`_clone`, `_split` and `_shrink`",
        "3.0/api-reference/index-apis/clone-index.md",
        "os_probe_clone_split_shrink",
        Some(
            "FR-OS-211; each one needs a second physical shard set and a placement decision this \
             single-process build does not have, so the route is refused naming the unmet \
             precondition instead of copying a shard it cannot allocate",
        ),
    ),
    // D3 — Documents
    implemented(
        "OS-D3-001",
        "D3",
        "Index document (`PUT|POST /{index}/_doc/{id}`)",
        "3.0/api-reference/document-apis/index-document.md",
        &["os_doc_index_get_delete"],
        Some("FR-OS-301"),
    ),
    implemented(
        "OS-D3-002",
        "D3",
        "Get document (`GET /{index}/_doc/{id}`)",
        "3.0/api-reference/document-apis/get-document.md",
        &["os_doc_index_get_delete"],
        Some("FR-OS-303"),
    ),
    implemented(
        "OS-D3-003",
        "D3",
        "Delete document (`DELETE /{index}/_doc/{id}`)",
        "3.0/api-reference/document-apis/delete-document.md",
        &["os_doc_index_get_delete"],
        None,
    ),
    implemented(
        "OS-D3-004",
        "D3",
        "Create-only document (`PUT|POST /{index}/_create/{id}`)",
        "3.0/api-reference/document-apis/index-document.md",
        &["os_doc_create_only", "os_doc_create_conflict"],
        Some("FR-OS-302"),
    ),
    implemented(
        "OS-D3-005",
        "D3",
        "Auto-generated document ids",
        "3.0/api-reference/document-apis/index-document.md",
        &["os_doc_auto_id_unique"],
        None,
    ),
    implemented(
        "OS-D3-006",
        "D3",
        "Multi-get (`GET|POST /_mget`, `/{index}/_mget`)",
        "3.0/api-reference/document-apis/multi-get.md",
        &["os_mget_per_doc_found"],
        Some("FR-OS-307"),
    ),
    implemented(
        "OS-D3-007",
        "D3",
        "Bulk (`POST /_bulk`)",
        "3.0/api-reference/document-apis/bulk.md",
        &["os_bulk_per_item_status"],
        Some("FR-OS-306"),
    ),
    implemented(
        "OS-D3-008",
        "D3",
        "Optimistic concurrency (`version_type=external|external_gte`)",
        "3.0/api-reference/document-apis/index-document.md",
        &["os_doc_version_external_conflict"],
        Some("FR-OS-312"),
    ),
    implemented(
        "OS-D3-009",
        "D3",
        "Delete by query with `conflicts`/`refresh`/`max_docs`",
        "3.0/api-reference/document-apis/delete-by-query.md",
        &["os_delete_by_query_params"],
        None,
    ),
    implemented(
        "OS-D3-010",
        "D3",
        "Update by query with the full lexical query set and `_source` filtering",
        "3.0/api-reference/document-apis/update-by-query.md",
        &[
            "os_search_update_by_query_full_query",
            "os_search_update_by_query_source_filter",
        ],
        Some("FR-OS-318; `script` is refused by name, `_source: false` is refused by name"),
    ),
    implemented(
        "OS-D3-011",
        "D3",
        "Update document (`POST /{index}/_update/{id}`) with `doc`, `script`, `upsert`, `doc_as_upsert`, `detect_noop` and `retry_on_conflict`",
        "3.0/api-reference/document-apis/update-document.md",
        &["os_update_script_and_upsert"],
        Some(
            "FR-OS-305/308; `doc` is a real deep merge, `script` runs the bounded expression \
             engine and its object result is merged into `_source`, and a conflict is retried \
             from a fresh read up to `retry_on_conflict`",
        ),
    ),
    partial(
        "OS-D3-012",
        "D3",
        "`POST /_reindex` with `script`, `slices`, `version_type` and `conflicts`",
        "3.0/api-reference/document-apis/reindex.md",
        &["os_reindex_script_slices_and_conflicts"],
        "os_probe_reindex_remote",
        &[
            "a `remote` source and `wait_for_completion=false` are refused by name; the copy \
             always completes before the response",
            "the source is read as one bounded page (default 1000 documents), so a larger source \
             needs the documented `max_docs`/`size` to be named explicitly",
        ],
        Some("FR-OS-210; per-document failures and `version_conflicts` are counted from the real copy"),
    ),
    // D4 — Mappings
    implemented(
        "OS-D4-001",
        "D4",
        "Additive mapping update (`PUT /{index}/_mapping`)",
        "3.0/api-reference/mapping-apis/put-mapping.md",
        &["os_mapping_additive_update"],
        Some("FR-OS-401"),
    ),
    implemented(
        "OS-D4-002",
        "D4",
        "Field mapping get (`GET /{index}/_mapping/field/{field}`)",
        "3.0/api-reference/mapping-apis/get-field-mapping.md",
        &["os_mapping_field_get"],
        Some("FR-OS-414"),
    ),
    implemented(
        "OS-D4-003",
        "D4",
        "Field capabilities (`GET /_field_caps`)",
        "3.0/api-reference/mapping-apis/field-caps.md",
        &["os_probe_field_caps"],
        Some("FR-OS-411; capabilities come from the real mapping table, not a constant"),
    ),
    unsupported(
        "OS-D4-004",
        "D4",
        "Later-increment field types (match_only_text, short, byte, half_float, scaled_float, unsigned_long, geo_point, geo_shape, join, rank_feature(s), completion, token_count, percolator, flat_object, ip_range, search_as_you_type, histogram)",
        "3.0/api-reference/mapping-apis/put-mapping.md",
        "os_probe_mapping_type_depth",
        Some("FR-OS-401; the mapped set accepted end to end is text, keyword, constant_keyword, wildcard, long, integer, double, float, date, boolean, ip, object, nested, alias and binary"),
    ),
    // D5 — Text analysis
    implemented(
        "OS-D5-001",
        "D5",
        "Standard analyzer for phrase matching with `slop`",
        "3.0/api-reference/analyze-apis/analyze.md",
        &["os_search_match_phrase"],
        None,
    ),
    partial(
        "OS-D5-002",
        "D5",
        "Analyze API (`GET|POST /_analyze`, `GET|POST /{index}/_analyze`)",
        "3.0/api-reference/analyze-apis/analyze.md",
        &[
            "os_analyze_tokens_positions_offsets",
            "os_analyze_custom_analyzer",
            "os_analyze_refuses_unknown_analyzer",
            "os_analyze_language_stemmers",
        ],
        "os_probe_language_stemmer_gap",
        &[
            "the six documented languages stem through a bounded Snowball subset: English runs \
             the full Porter (1980) algorithm; German runs steps 1–2 and the `-ig`/`-ik`/`-isch` \
             rows of step 3; Spanish runs step 1a–1d and the `-amente`/`-mente`/`-idad`/`-ivo` \
             rows of step 1; Italian runs the step-1 suffix rows plus the step-3a final-vowel \
             removal; French runs step 1 with a bounded regular verb-ending group; and Russian \
             runs the step-1 noun/adjective/verb/gerund suffixes plus the final soft sign. The \
             rows outside those bounded sets are not applied: German `-end`/`-ung` and the \
             trailing `-e` of step 3, the Spanish step-2a verb suffixes and step-2b/3 residual \
             suffixes, the Italian and French verb-suffix steps, the French step-3/4 residual \
             rules and the Russian steps 2–4",
            "a language outside the six documented sets (for example `swedish`) is refused by \
             name rather than silently analyzed as English",
        ],
        Some("FR-OS-503/505/508; thirteen built-in analyzers, and the five non-English sets now run a real stemmer"),
    ),
    unsupported(
        "OS-D5-003",
        "D5",
        "Term vectors (`_termvectors`, `_mtermvectors`)",
        "3.0/api-reference/document-apis/term-vectors.md",
        "os_probe_termvectors",
        None,
    ),
    // D6 — Search: DSL
    implemented(
        "OS-D6-001",
        "D6",
        "`match_all` with `from`/`size`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_match_all_from_size", "os_count_matches_the_query"],
        None,
    ),
    implemented(
        "OS-D6-002",
        "D6",
        "`term` query on a keyword field",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_term_keyword"],
        None,
    ),
    implemented(
        "OS-D6-003",
        "D6",
        "`match_phrase` with `slop`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_match_phrase"],
        None,
    ),
    implemented(
        "OS-D6-004",
        "D6",
        "`constant_score` (score equals `boost`)",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_constant_score"],
        None,
    ),
    implemented(
        "OS-D6-005",
        "D6",
        "`bool` with `must`/`filter` composition",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_bool_must_filter"],
        None,
    ),
    implemented(
        "OS-D6-006",
        "D6",
        "`range` query on dates",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_range_date"],
        None,
    ),
    implemented(
        "OS-D6-007",
        "D6",
        "`refresh=true|false` search visibility",
        "3.0/api-reference/search-apis/refresh.md",
        &["os_search_refresh_visibility"],
        None,
    ),
    implemented(
        "OS-D6-008",
        "D6",
        "Unknown clause refused with a JSON pointer",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_unknown_clause_pointer"],
        Some("FR-OS-601"),
    ),
    unsupported(
        "OS-D6-009",
        "D6",
        "Script and `script_score` queries",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_script_query",
        Some("FR-OS-1909"),
    ),
    unsupported(
        "OS-D6-010",
        "D6",
        "Suggesters",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_suggester",
        None,
    ),
    implemented(
        "OS-D6-011",
        "D6",
        "Multi-search (`_msearch`)",
        "3.0/api-reference/search-apis/multi-search.md",
        &["os_probe_msearch"],
        Some("FR-OS-605; `_msearch/template` has its own unsupported row (OS-D6-053)"),
    ),
    implemented(
        "OS-D6-012",
        "D6",
        "Point-in-time and scroll (`_pit`, `_search/scroll`)",
        "3.0/api-reference/search-apis/point-in-time.md",
        &[
            "os_pit_scroll_roundtrip",
            "os_scroll_pages_and_pit_snapshot",
            "os_scroll_context_limit_and_expiry",
        ],
        Some(
            "a scroll page is materialized over one pinned generation; contexts are bounded by \
             `search.max_open_scroll_context` and expire at their `keep_alive` deadline",
        ),
    ),
    unsupported(
        "OS-D6-024",
        "D6",
        "`function_score` and score functions",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_function_score",
        Some("FR-OS-618"),
    ),
    unsupported(
        "OS-D6-025",
        "D6",
        "`parent_id` query",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_parent_id",
        None,
    ),
    unsupported(
        "OS-D6-026",
        "D6",
        "`geo_*` queries and geo distances",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_geo_query",
        None,
    ),
    unsupported(
        "OS-D6-027",
        "D6",
        "`span_*` and `intervals` queries",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_span_query",
        None,
    ),
    unsupported(
        "OS-D6-028",
        "D6",
        "`more_like_this`, `percolate`, rank features, `pinned`, `distance_feature`, `wrapper`",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_more_like_this",
        Some("FR-OS-614"),
    ),
    implemented(
        "OS-D6-029",
        "D6",
        "`multi_match` (`best_fields`, `most_fields`, `cross_fields`, `phrase`, `phrase_prefix`)",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_multi_match_best_fields"],
        Some("FR-OS-601; `tie_breaker` blends the non-best field scores"),
    ),
    implemented(
        "OS-D6-030",
        "D6",
        "`query_string` mini-parser",
        "3.0/api-reference/search-apis/search.md",
        &[
            "os_search_query_string_operators",
            "os_search_query_string_phrase_and_range",
        ],
        Some("FR-OS-602; the text lowers to bool/match/match_phrase/wildcard/range/fuzzy at parse time and an unparsable term names the byte offset"),
    ),
    implemented(
        "OS-D6-031",
        "D6",
        "`simple_query_string`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_simple_query_string"],
        Some("flags are ALL|NONE; `+`/`|`/`-`, quotes, `*` and `~N`"),
    ),
    implemented(
        "OS-D6-032",
        "D6",
        "`match_bool_prefix`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_match_bool_prefix"],
        None,
    ),
    implemented(
        "OS-D6-033",
        "D6",
        "`wildcard` query",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_wildcard"],
        Some("score is the clause `boost` (constant score); the dictionary scan starts at the pattern's literal prefix"),
    ),
    implemented(
        "OS-D6-034",
        "D6",
        "`regexp` query (anchored)",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_regexp_anchored"],
        Some("the pattern is anchored `^(?:…)$`; `ALL`/`NONE` flags work and COMPLEMENT/INTERSECTION/ANYSTRING/EMPTY/INTERVAL are refused by name"),
    ),
    implemented(
        "OS-D6-035",
        "D6",
        "`fuzzy` query (bounded Levenshtein automaton)",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_fuzzy_levenshtein"],
        Some("bounded Damerau-Levenshtein over the term dictionary; score = bm25 × (1 - distance/len) × boost"),
    ),
    implemented(
        "OS-D6-036",
        "D6",
        "`dis_max` query",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_dis_max_tie_breaker"],
        Some("score = best + tie_breaker × sum(other clause scores)"),
    ),
    implemented(
        "OS-D6-037",
        "D6",
        "`boosting` query",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_boosting_negative"],
        Some("a matching negative clause multiplies the positive score by `negative_boost`"),
    ),
    implemented(
        "OS-D6-038",
        "D6",
        "`match_phrase_prefix`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_match_phrase_prefix"],
        Some("the last token expands as a bounded dictionary prefix (`max_expansions`) and the phrase adjacency is still checked"),
    ),
    implemented(
        "OS-D6-039",
        "D6",
        "`minimum_should_match` and BM25 similarity parameters",
        "3.0/api-reference/search-apis/search.md",
        &[
            "os_search_minimum_should_match",
            "os_search_bm25_similarity_settings",
        ],
        Some("FR-OS-601/610; integer, negative integer, percentage and conditional forms; `index.similarity.default.bm25.{k1,b}` is honoured and any other similarity is refused by name"),
    ),
    implemented(
        "OS-D6-040",
        "D6",
        "Sort depth (`order`, `missing`, `mode`) and `search_after`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_sort_modes_and_missing", "os_search_search_after_pagination"],
        Some("FR-OS-603/608; `mode` reduces the stored values (one per document in this build); `search_after` appends an implicit `_doc` tie-breaker when the sort does not end with it"),
    ),
    implemented(
        "OS-D6-041",
        "D6",
        "`track_total_hits`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_track_total_hits"],
        Some("FR-OS-616; `true` is exact (`eq`), `false` and an integer cap may report `gte`"),
    ),
    implemented(
        "OS-D6-042",
        "D6",
        "`terminate_after`",
        "3.0/api-reference/search-apis/search.md",
        &["os_search_terminate_after"],
        Some("the scan stops after N matches and reports `terminated_early: true`"),
    ),
    unsupported(
        "OS-D6-043",
        "D6",
        "`nested`, `has_child` and `has_parent` queries",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_nested_query",
        Some("parsed as typed nodes and refused with `unsupported_operation`"),
    ),
    unsupported(
        "OS-D6-044",
        "D6",
        "`collapse` field collapsing",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_collapse",
        None,
    ),
    unsupported(
        "OS-D6-045",
        "D6",
        "`rescore` and query rescorers",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_rescore",
        None,
    ),
    unsupported(
        "OS-D6-046",
        "D6",
        "`highlight`",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_highlight",
        None,
    ),
    unsupported(
        "OS-D6-047",
        "D6",
        "`profile` and the search profiler",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_profile",
        None,
    ),
    unsupported(
        "OS-D6-048",
        "D6",
        "`runtime_mappings`",
        "3.0/api-reference/search-apis/search.md",
        "os_probe_runtime_mappings",
        None,
    ),
    unsupported(
        "OS-D6-053",
        "D6",
        "Multi-search templates (`_msearch/template`, `_msearch_template`)",
        "3.0/api-reference/search-apis/multi-search-template.md",
        "os_probe_msearch_template",
        Some("needs the search-template registry, a separate documented surface from plain `_msearch`"),
    ),
    implemented(
        "OS-D6-054",
        "D6",
        "Count (`GET|POST /{index}/_count`)",
        "3.0/api-reference/search-apis/count.md",
        &["os_count_matches_the_query"],
        Some("FR-OS-606; the count is the same executor's match set, not a separate estimate"),
    ),
    implemented(
        "OS-D6-055",
        "D6",
        "Validate query (`GET|POST /{index}/_validate/query`)",
        "3.0/api-reference/search-apis/validate-query.md",
        &["os_validate_query_agrees_with_execution"],
        Some(
            "FR-OS-613; the body is parsed and lowered against the real mapping but never \
             executed, and a body a search refuses is reported `valid: false` with the same reason",
        ),
    ),
    implemented(
        "OS-D6-056",
        "D6",
        "Search shards (`GET /{index}/_search_shards`)",
        "3.0/api-reference/search-apis/search-shards.md",
        &["os_search_shards_real_set"],
        Some(
            "FR-OS-615; the shard set is the real shard table — one `STARTED` primary copy and one \
             `UNASSIGNED` copy per configured replica",
        ),
    ),
    unsupported(
        "OS-D6-057",
        "D6",
        "Search templates (`_search/template`, `_render/template`, `_search_template`)",
        "3.0/api-reference/search-apis/search-template.md",
        "os_probe_search_templates",
        Some(
            "FR-OS-612; the stored/inline template registry with its parameter escaping is a \
             separate documented surface that is not implemented, so every spelling is refused by \
             name instead of being routed as a plain `_search`",
        ),
    ),
    unsupported(
        "OS-D6-058",
        "D6",
        "Rank eval (`GET|POST /_rank_eval`)",
        "3.0/api-reference/search-apis/rank-eval.md",
        "os_probe_rank_eval",
        Some(
            "FR-OS-614; the route is a documented boundary — the documented rating metrics have no \
             independent judgment set here, so it refuses by name rather than returning fabricated \
             metrics",
        ),
    ),
    unsupported(
        "OS-D6-059",
        "D6",
        "PIT opened through `_search/point_in_time`",
        "3.0/api-reference/search-apis/point-in-time-api.md",
        "os_probe_search_point_in_time_path",
        Some(
            "FR-OS-604; the served form is `POST /_pit` and `DELETE /_pit` (OS-D6-012), so the \
             older `_search/point_in_time` path is refused by name instead of a silent 404",
        ),
    ),
    // D7 — Aggregations
    partial(
        "OS-D7-001",
        "D7",
        "Aggregations (`terms`, `histogram`, `date_histogram`, `range`, `filter`, `filters`, `missing`, `composite`, metrics, `top_hits`, pipelines)",
        "3.0/api-reference/search-apis/search.md",
        &[
            "os_search_terms_agg",
            "os_search_metrics_agg",
            "os_aggs_terms_sub_agg_nesting",
            "os_aggs_histogram_range_filters_missing",
            "os_aggs_pipeline_bucket_math",
            "os_aggs_pipeline_derivative_cumulative_moving",
            "os_aggs_pipeline_bucket_script_selector",
            "os_aggs_cardinality_and_percentiles_are_approximate",
            "os_aggs_text_field_without_doc_values_is_named",
            "os_aggs_unknown_scripted_and_named_zone_are_refused",
            "os_aggs_depth_and_bucket_bounds_are_enforced",
            "os_aggs_breaker_returns_429_with_retry_after",
            "os_aggs_profile_is_refused_by_name",
        ],
        "os_probe_unsupported_agg",
        &[
            "nested and reverse_nested parsing is refused because segments carry no nested scope",
            "significant_terms, rare_terms, auto_date_histogram, date_range, ip_range, multi_terms, sampler, scripted_metric, rate, extended_stats_bucket, percentiles_bucket, bucket_sort, serial_diff, moving_avg, median_absolute_deviation, weighted_avg, geo aggregations and geo grids are refused by name",
            "a named IANA time_zone is refused; fixed offsets such as +03:00 and UTC are exact",
        ],
        Some("FR-OS-701…714; exact `doc_count`, declared tolerances for approximate cardinality and percentiles"),
    ),
    // D8 — Vector search
    implemented(
        "OS-D8-001",
        "D8",
        "k-NN and vector field search",
        "3.0/api-reference/search-apis/knn-query.md",
        &[
            "os_vector_mapping_dense_and_knn",
            "os_vector_dims_mismatch_refused",
            "os_vector_knn_search_single_clause",
            "os_vector_filtered_ann_exact_set",
            "os_vector_score_monotonic",
            "os_vector_hybrid_arithmetic",
            "os_vector_multi_clause_knn",
            "os_vector_engine_ordering_unchanged",
        ],
        Some("FR-OS-801/803/807; the `020` vector engine supplies HNSW/quantization, this build only projects its native metric onto the documented `[0,1]` score"),
    ),
    unsupported(
        "OS-D8-002",
        "D8",
        "Vector `method.name` / `space_type` / `data_type` / `compression` combinations the native `020` engine does not address (ivf, pq, disk_ann, scann, hamming, l1, binary data_type) and `sparse_vector`",
        "3.0/api-reference/search-apis/knn-query.md",
        "os_vector_unsupported_space_type_probe",
        Some("FR-OS-802; refused naming the combination and this row, never approximated"),
    ),
    // D9 — Time series
    implemented(
        "OS-D9-001",
        "D9",
        "Time-series indices and metrics (`index.mode: time_series`, `date_nanos`, dimension/metric mapping, `date_histogram` projection)",
        "3.0/api-reference/index-apis/create-index.md",
        &[
            "os_tsds_create_validate",
            "os_tsds_date_histogram_matches_native",
            "os_tsds_dimension_metric_refusals",
            "os_date_nanos_roundtrip",
            "os_date_nanos_millisecond_equivalence",
            "os_tsds_search_envelope",
            "os_tsds_manifest_generation",
        ],
        Some("FR-OS-901…908; the TSDS search path is a projection onto the `021` engine, not a second time-series store"),
    ),
    unsupported(
        "OS-D9-002",
        "D9",
        "Histogram metric payloads and TSDS rollup materialization",
        "3.0/api-reference/index-apis/create-index.md",
        "os_probe_tsds_downsample",
        Some("FR-OS-905/FR-OS-906; a histogram payload cannot be projected onto the scalar native path, and `021` rollup is not re-exposed as a TSDS rollup API"),
    ),
    // D10 — Data streams & lifecycle
    partial(
        "OS-D10-001",
        "D10",
        "Data streams and index lifecycle management",
        "3.0/api-reference/index-apis/data-streams.md",
        &[
            "os_data_stream_create_write_and_read",
            "os_data_stream_generation_and_write_index",
            "os_data_stream_write_only_to_write_index",
            "os_rollover_conditions_are_real",
            "os_ism_policy_crud_attach_and_explain",
            "os_ilm_policy_parity_and_status",
            "os_lifecycle_delete_write_index_refused",
            "os_lifecycle_hidden_expansion",
            "os_lifecycle_single_executor_zero_duplicates",
            "os_lifecycle_definition_survives_restart",
            "os_data_stream_delete_removes_backing_indices",
            "os_data_stream_named_rollover_and_stats_agree",
            "os_ilm_start_stop_controls_the_executor",
            "os_ism_retry_repeats_the_failed_step",
        ],
        "os_lifecycle_unsupported_action_refused",
        &[
            "One search or write request targets one concrete index: a data stream with more than one backing index is refused with `data_stream_search` rather than merged.",
            "The documented `shrink`, `allocate`/`allocation`, `set_priority`, `freeze`, `searchable_snapshot` and `downsample` actions are refused by name at policy-write time.",
        ],
        Some("FR-OS-1001…1012/213; durable `.os-lifecycle` rows, real rollover generations and one leader-elected executor"),
    ),
    // D11 — Ingest & pipelines
    implemented(
        "OS-D11-001",
        "D11",
        "Ingest pipelines and processors",
        "3.0/api-reference/ingest-apis/index.md",
        &[
            "os_ingest_pipeline_crud_and_listing",
            "os_ingest_simulate_matches_the_stored_source",
            "os_ingest_unknown_processor_and_grok_pattern_are_refused",
            "os_ingest_pipeline_runs_on_bulk_and_reindex",
            "os_ingest_missing_pipeline_is_refused_by_name",
            "os_ingest_definition_and_nodes_listing_survive_restart",
        ],
        Some("FR-OS-1101…1108; durable `.os-ingest` rows, 32 native processors, one executor shared by index, `_bulk`, `_reindex` and `_simulate`"),
    ),
    implemented(
        "OS-D11-002",
        "D11",
        "Search pipelines (`_search/pipeline/{id}`, `?search_pipeline=`)",
        "3.0/api-reference/search-apis/search-pipeline.md",
        &[
            "os_search_pipeline_crud_and_apply",
            "os_search_pipeline_processors_are_named",
            "os_search_pipeline_search_and_msearch_agree",
            "os_probe_search_pipeline",
        ],
        Some("FR-OS-1501/1502; durable `.os-pipeline` rows, request/response processors, and `_search` and `_msearch` share the one pipelined executor; an unknown id is a 404 that names the id"),
    ),
    implemented(
        "OS-D11-003",
        "D11",
        "`_simulate` parity with a real ingest write",
        "3.0/api-reference/ingest-apis/simulate-pipeline.md",
        &["os_ingest_simulate_matches_the_stored_source"],
        Some("FR-OS-1107/SC-004; `_simulate` runs the same executor, and its `_source` is byte-identical to the stored one"),
    ),
    unsupported(
        "OS-D11-004",
        "D11",
        "External-data processors (`enrich`, `geoip`, `user_agent`)",
        "3.0/api-reference/ingest-apis/processors.md",
        "os_probe_ingest_external",
        Some("FR-OS-1108/1910; each is refused by name at pipeline-write time because this build ships no external data source"),
    ),
    implemented(
        "OS-D11-005",
        "D11",
        "Processor `on_failure`, `ignore_failure` and per-processor trace",
        "3.0/api-reference/ingest-apis/processors.md",
        &["os_ingest_on_failure_recovers_and_traces_each_processor"],
        Some("FR-OS-1102/1106; a handled failure continues the pipeline, an unhandled one names the processor tag, and `verbose` reports each step"),
    ),
    implemented(
        "OS-D11-006",
        "D11",
        "`GET /_nodes/ingest` processor and pipeline inventory",
        "3.0/api-reference/ingest-apis/index.md",
        &["os_ingest_definition_and_nodes_listing_survive_restart"],
        Some("FR-OS-1105; both lists come from the live registry and the definition survives a restart"),
    ),
    implemented(
        "OS-D11-007",
        "D11",
        "Phase-results normalization and hybrid combination",
        "3.0/api-reference/search-apis/search-pipeline.md",
        &["os_search_pipeline_normalization_matches_hybrid"],
        Some("FR-OS-1503; min-max/L2 normalization and arithmetic/geometric/harmonic combination over the `[lexical, knn]` phases, computed by the engine so `_search` and `_msearch` agree"),
    ),
    implemented(
        "OS-D11-008",
        "D11",
        "Transforms (`_plugins/_transform/{id}`)",
        "3.0/api-reference/transform-apis/index.md",
        &[
            "os_transform_crud_batch_and_continuous",
            "os_transform_resume_after_restart_zero_duplicates",
            "os_transform_checkpoint_conflict_refused",
            "os_transform_destination_aliasing_source_refused",
            "os_transform_unexpressible_refused",
        ],
        Some("FR-OS-1504; durable `.os-transform` rows, `_seq_no` checkpoint persisted after write+refresh, one page per leader-elected tick, `_id` copy makes a replay harmless"),
    ),
    partial(
        "OS-D11-009",
        "D11",
        "Cross-cluster search and replication",
        "3.0/api-reference/remote-clusters/index.md",
        &[
            "os_ccs_peer_search_and_clusters_metadata",
            "os_ccr_remote_transform_copies_and_resumes",
            "os_probe_ccr_foreign_remote_is_a_boundary",
        ],
        "os_probe_ccs_foreign_remote_is_a_boundary",
        &[
            "Only a SpaceStorage peer over internode frames is federated; an `http(s)://` OpenSearch endpoint is refused with `[foreign_federation]` before any query runs, so a cross-cluster page is never partial.",
            "Replication is an idempotent `_id` copy driven by a transform over the peer page API, not the `012` log-follower.",
        ],
        Some("FR-OS-1505…1508; `cluster.remote.<name>.seeds`, `MSG_SEARCH_QUERY`, `_clusters` metadata"),
    ),
    // D12 — SQL & PPL
    implemented(
        "OS-D12-001",
        "D12",
        "SQL and PPL query endpoints",
        "3.0/api-reference/sql/index.md",
        &[
            "os_sql_dsl_and_ppl_return_identical_rows",
            "os_sql_group_by_having_matches_dsl_aggs",
            "os_sql_request_filter_lowers_onto_the_same_ast",
            "os_sql_unknown_index_and_missing_statement_are_refused",
        ],
        Some("FR-OS-1201…1209; both front ends lower onto the DSL `QueryAst` + `SearchRequest` and one executor, never a second planner"),
    ),
    implemented(
        "OS-D12-002",
        "D12",
        "SQL/PPL pagination cursors and `_sql/close`",
        "3.0/api-reference/sql/index.md",
        &["os_sql_cursor_paginates_the_same_statement_and_closes"],
        Some("FR-OS-1203/1209; a bounded (1024), TTL-expiring (60 s), namespace-scoped registry; the last page and `close` remove the handle"),
    ),
    partial(
        "OS-D12-003",
        "D12",
        "SQL/PPL construct subset with named refusals",
        "3.0/api-reference/sql/index.md",
        &[
            "os_sql_unsupported_constructs_are_named",
            "os_sql_unknown_index_and_missing_statement_are_refused",
        ],
        "os_sql_unsupported_constructs_are_named",
        &[
            "`JOIN`, `UNION`, `DISTINCT`, subqueries and scalar functions are refused by name with their source position.",
            "Prepared-statement `parameters` and a session `time_zone` are refused by name; statements are lowered in UTC with literal values.",
            "Only the native `schema`/`datarows` envelope is implemented; the `jdbc` and `csv` response formats are refused by name.",
            "`ORDER BY` on a `GROUP BY` result is limited to the outer group key, `COUNT(*)` and a projected metric.",
        ],
        Some("FR-OS-1202/1206/1209; the pinned subset is explicit and every excluded construct names itself"),
    ),
    implemented(
        "OS-D12-004",
        "D12",
        "`_explain` renders the lowered DSL plan",
        "3.0/api-reference/sql/index.md",
        &["os_sql_explain_renders_the_dsl_plan"],
        Some("FR-OS-1205/1207; `root.query`/`sort`/`size` are the same tree the DSL executes, not a source-text echo"),
    ),
    // D13 — Security & cluster ops
    implemented(
        "OS-D13-001",
        "D13",
        "`_cluster/health` computed from real shard state",
        "3.0/api-reference/cluster-api/cluster-health.md",
        &["os_cluster_health_computed", "os_cluster_health_red_is_computed", "os_health_multishard_levels"],
        Some("FR-OS-1301/1317; `level=cluster|indices|shards`, per-shard state and `wait_for_status`"),
    ),
    partial(
        "OS-D13-002",
        "D13",
        "Authorization model (`_security`, roles, index patterns, audit)",
        "3.0/security/index.md",
        &[
            "os_security_denial_on_every_route_class",
            "os_security_basic_and_bearer_resolve_through_authz",
        ],
        "os_probe_security",
        &[
            "Document-level and field-level security are not implemented; authorization is index-pattern scoped.",
            "The read-only security pages expose the native stores; user, role and security-config mutation is refused by name.",
            "TLS for the listener is owned by the transport layer, not this surface.",
        ],
        Some("FR-OS-1401/1402/1403/1404/1405/1410; Basic, bearer and API-key credentials resolve through the 014 stores, a denial is a 403 security_exception naming the privilege, and the audit sink carries fourteen domains"),
    ),
    partial(
        "OS-D13-003",
        "D13",
        "Snapshots and SLM (`_snapshot`, `_slm`)",
        "3.0/api-reference/snapshots/index.md",
        &[
            "os_snapshot_create_restore",
            "os_snapshot_repository_list_and_verify",
        ],
        "os_probe_slm",
        &[
            "SLM policies (`_slm`) are refused by name; this build snapshots through the filesystem repository only — the S3 repository needs the `019` object-store library API.",
        ],
        Some("FR-OS-1314/1718; fs snapshot create/get/delete/restore with real shard, file and document counts"),
    ),
    implemented(
        "OS-D13-004",
        "D13",
        "Routed cluster state (`_cluster/state`) and dynamic `_cluster/settings`",
        "3.0/api-reference/cluster-api/cluster-state.md",
        &[
            "os_cluster_state_agrees_with_health",
            "os_cluster_settings_persist_and_validate",
        ],
        Some("FR-OS-1302/1304; the metadata/routing table reads the real shard table and the persistent/transient settings store validates every dynamic key"),
    ),
    implemented(
        "OS-D13-005",
        "D13",
        "Merge and delete reclamation (`_forcemerge`)",
        "3.0/api-reference/index-apis/forcemerge.md",
        &["os_durability_merge_reclaim", "os_forcemerge_rewrites_segments"],
        Some("FR-OS-1704/1311; a live-doc rewrite with real before/after segments and bytes and an expunged delete delta"),
    ),
    implemented(
        "OS-D13-006",
        "D13",
        "Group-commit durability and crash recovery",
        "3.0/api-reference/index-apis/index.md",
        &["os_durability_ack_survives_crash"],
        Some("FR-OS-317/1711/1720; an ack waits for the `013` durable contract, and the SIGKILL matrix covers every lifecycle stage"),
    ),
    implemented(
        "OS-D13-007",
        "D13",
        "`_cluster/stats` real counters",
        "3.0/api-reference/cluster-api/cluster-stats.md",
        &["os_cluster_stats_real_counters"],
        Some("FR-OS-1303; index, document, segment and store counters come from the engine; the JVM section is absent, never fabricated"),
    ),
    implemented(
        "OS-D13-008",
        "D13",
        "`_nodes`, `_nodes/{id}`, `_nodes/stats`, `_nodes/{id}/stats`",
        "3.0/api-reference/cluster-api/cluster-nodes-stats.md",
        &["os_nodes_stats_real_counters"],
        Some("FR-OS-1303/1309; process, OS and blocking-pool counters map from the real runtime"),
    ),
    implemented(
        "OS-D13-009",
        "D13",
        "`_cat` tables with `?format=json|yaml|text`, `?h=`, `?v`, `?help`",
        "3.0/api-reference/cat/index.md",
        &["os_cat_format_parity", "os_cat_all_eighteen_tables"],
        Some("FR-OS-1308/1309; eighteen tables, each row from the same accessor the JSON API uses"),
    ),
    implemented(
        "OS-D13-010",
        "D13",
        "`_tasks`, `_tasks/{id}`, `_tasks/{id}/_cancel` over in-flight work",
        "3.0/api-reference/tasks/index.md",
        &["os_tasks_list_and_cancel"],
        Some("FR-OS-1307/1315; the registry holds real running requests and cancellation flips the route's token"),
    ),
    implemented(
        "OS-D13-011",
        "D13",
        "Fourteen-domain audit trail, queryable through `_plugins/_security/api/audit`",
        "3.0/security/audit-logs/index.md",
        &["os_audit_events_per_domain"],
        Some("FR-OS-1404/1405/1407; authentication, authorization denial, index/document mutation and settings change each have their own domain"),
    ),
    not_applicable(
        "OS-D13-012",
        "D13",
        "`_nodes/hot_threads` JVM thread dump",
        "3.0/api-reference/cluster-api/cluster-nodes-hot-threads.md",
        "os_probe_hot_threads",
        "SpaceStorage runs on Tokio, not the JVM: there is no JVM thread state to dump and Tokio does not expose a per-thread dump, so the route is refused by name.",
        Some("FR-OS-1307/1905"),
    ),
    implemented(
        "OS-D13-013",
        "D13",
        "`POST /_cluster/reroute` with `move`/`allocate_replica`/`allocate_empty_primary`/`cancel`, `dry_run` and `explain`",
        "3.0/api-reference/cluster-api/cluster-reroute.md",
        &[
            "os_cluster_reroute_allocates_a_real_primary",
            "os_cluster_reroute_refuses_impossible_actions",
        ],
        Some(
            "FR-OS-1305/1606/1607; `allocate_empty_primary` is applied to the shard manifest, while \
             `move`/`allocate_replica`/`cancel` are refused by name with the `010` planner's decision",
        ),
    ),
    implemented(
        "OS-D13-014",
        "D13",
        "`GET|POST /_cluster/allocation/explain`",
        "3.0/api-reference/cluster-api/cluster-allocation-explain.md",
        &["os_cluster_allocation_explain_names_decisors"],
        Some("FR-OS-1306/1615; the decider is the real `010` planner plus the durable shard manifest"),
    ),
    implemented(
        "OS-D13-015",
        "D13",
        "Slow logs (`index.search.slowlog.*`, `index.indexing.slowlog.*`)",
        "3.0/install-and-configure/configuring-opensearch/logs.md",
        &["os_slowlog_threshold_records_real_request"],
        Some(
            "FR-OS-1721/1714; each executed search or index write above its threshold is recorded \
             with the real took time, index and shard set, logged at the configured level and \
             counted in `opensearch_slowlog_records_total`; the default `-1` keeps it off like the \
             real product",
        ),
    ),
    not_applicable(
        "OS-D13-016",
        "D13",
        "`GET /_cluster/pending_tasks`",
        "3.0/api-reference/cluster-api/cluster-pending-tasks.md",
        "os_probe_cluster_pending_tasks",
        "SpaceStorage runs one process with no separate master election, so there is no pending-task queue to report. `_tasks` reports the real in-flight work instead.",
        Some("FR-OS-1307"),
    ),
    implemented(
        "OS-D13-017",
        "D13",
        "`_nodes/plugins` and `_nodes/{id}/plugins`",
        "3.0/api-reference/cluster-api/cluster-nodes-info.md",
        &["os_nodes_plugins_native_subsystems"],
        Some(
            "FR-OS-112; the list is built from the native subsystems that really exist and shares \
             its source with `GET /_plugins`, so a plugin with no route is never advertised",
        ),
    ),
    // D14 — Extensibility
    not_applicable(
        "OS-D14-001",
        "D14",
        "JVM plugin ZIP installation and classloading",
        "3.0/install-and-configure/install-opensearch/plugins.md",
        "os_probe_plugin_zip",
        "SpaceStorage has no JVM: there is no classloader, no plugin ZIP format and no JVM bytecode to execute. Native subsystems replace plugin features and are listed by `_plugins` under their documented names.",
        Some("FR-OS-1905"),
    ),
    unsupported(
        "OS-D14-002",
        "D14",
        "Plugin-provided REST routes (`_plugins/*` beyond `GET /_plugins`)",
        "3.0/install-and-configure/install-opensearch/plugins.md",
        "os_probe_plugin_routes",
        None,
    ),
    implemented(
        "OS-D14-003",
        "D14",
        "Stored scripts (`_scripts/{id}` CRUD)",
        "3.0/api-reference/script-apis/create-stored-script.md",
        &["os_scripts_crud_and_restart"],
        Some("FR-OS-1208; a script compiles at `PUT` time, survives a restart in the durable `.os-scripts` container and is removed by `DELETE`"),
    ),
    implemented(
        "OS-D14-004",
        "D14",
        "Bounded Painless subset with byte-offset parse refusals",
        "3.0/api-reference/script-apis/index.md",
        &["os_ingest_script_processor_is_bounded_at_write_time"],
        Some("FR-OS-1209/1909; loops, definitions, IO and unlisted calls are not expressible, and a refusal carries its byte offset"),
    ),
    unsupported(
        "OS-D14-005",
        "D14",
        "`POST /_scripts/painless/_execute` (standalone script execution)",
        "3.0/api-reference/script-apis/execute-painless-script.md",
        "os_probe_painless_execute",
        Some("FR-OS-1911; arbitrary Painless outside a query/aggregation/ingest/update context is refused by name"),
    ),
    partial(
        "OS-D14-006",
        "D14",
        "Cross-cluster search plugin",
        "3.0/api-reference/remote-clusters/index.md",
        &[
            "os_ccs_peer_search_and_clusters_metadata",
            "os_probe_remote_info_surface",
        ],
        "os_probe_remote_info_surface",
        &[
            "Only SpaceStorage peers are federated; a foreign `http(s)://` OpenSearch endpoint is refused with `[foreign_federation]` before any query runs, and the `_plugins/_cross_cluster_search` namespace is a named boundary.",
        ],
        Some("FR-OS-1505/1506; internode `MSG_SEARCH_QUERY`, `cluster:index` expressions and `_clusters` metadata"),
    ),
    partial(
        "OS-D14-007",
        "D14",
        "Cross-cluster replication plugin",
        "3.0/api-reference/remote-clusters/index.md",
        &["os_ccr_remote_transform_copies_and_resumes"],
        "os_probe_ccr_foreign_remote_is_a_boundary",
        &[
            "Replication is an idempotent initial+incremental `_id` copy driven by a transform over the peer page API; it is not the `012` log-follower.",
        ],
        Some("FR-OS-1508; `PUT /_plugins/_transform/{id}` with `remote`"),
    ),
    unsupported(
        "OS-D14-008",
        "D14",
        "Machine learning plugin (`_plugins/_ml/*`)",
        "3.0/api-reference/ml-apis/index.md",
        "os_probe_ml_boundary",
        Some("FR-OS-1507; no model runtime exists, so the surface is a named boundary"),
    ),
    unsupported(
        "OS-D14-009",
        "D14",
        "Alerting plugin (`_plugins/_alerting/*`)",
        "3.0/api-reference/alerting-apis/index.md",
        "os_probe_alerting_boundary",
        Some("FR-OS-1507; monitors and destinations are a named boundary"),
    ),
    unsupported(
        "OS-D14-010",
        "D14",
        "Anomaly detection plugin (`_plugins/_anomaly_detection/*`)",
        "3.0/api-reference/anomaly-detection-apis/index.md",
        "os_probe_anomaly_detection_boundary",
        Some("FR-OS-1507; detectors and forecasts are a named boundary"),
    ),
    unsupported(
        "OS-D14-011",
        "D14",
        "Notifications plugin (`_plugins/_notifications/*`)",
        "3.0/api-reference/notifications-apis/index.md",
        "os_probe_notifications_boundary",
        Some("FR-OS-1507; channels and configs are a named boundary"),
    ),
    unsupported(
        "OS-D14-012",
        "D14",
        "Asynchronous search plugin (`_plugins/_asynchronous_search/*`)",
        "3.0/api-reference/asynchronous-search-apis/index.md",
        "os_probe_asynchronous_search_boundary",
        Some("FR-OS-1507; `_tasks` is the only asynchronous surface, so the plugin route is a named boundary"),
    ),
    unsupported(
        "OS-D14-013",
        "D14",
        "Replication plugin routes (`_plugins/_replication/*`)",
        "3.0/api-reference/replication-apis/index.md",
        "os_probe_replication_boundary",
        Some("FR-OS-1507/1508; `_replication/*` is refused while replication is expressed as a remote transform"),
    ),
];

/// A violated row rule, tagged with the exit code it maps to
/// (`contracts/capability-matrix.md` §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Defect {
    pub feature_id: Option<&'static str>,
    pub kind: DefectKind,
    pub message: String,
}

/// Why a row failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefectKind {
    /// §2.1 field or status/evidence consistency rule.
    Schema,
    /// An `evidence`/`probe` name that does not resolve in the registry.
    Evidence,
}

impl DefectKind {
    /// Generator exit code: `2` schema, `3` unresolved evidence (§4).
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Schema => 2,
            Self::Evidence => 3,
        }
    }
}

/// Parse the numeric part of a domain id (`D7` → `7`).
fn domain_number(domain: &str) -> Option<u32> {
    domain.strip_prefix('D')?.parse().ok()
}

/// Parse the numeric suffix of a feature id (`OS-D1-013` → `13`).
fn feature_number(feature_id: &str) -> Option<u32> {
    feature_id.rsplit('-').next()?.parse().ok()
}

/// The domain a feature id claims (`OS-D1-013` → `D1`).
fn feature_domain(feature_id: &str) -> Option<&str> {
    let mut parts = feature_id.split('-');
    (parts.next()? == "OS").then_some(())?;
    parts.next()
}

/// Validate one row against §2.1, including its evidence registry.
///
/// Returns every defect, not just the first, so one generator run names them all.
pub fn validate_row(row: &CapabilityRow) -> Vec<Defect> {
    let mut defects = Vec::new();

    macro_rules! schema {
        ($($arg:tt)*) => {
            defects.push(Defect {
                feature_id: Some(row.feature_id),
                kind: DefectKind::Schema,
                message: format!($($arg)*),
            })
        };
    }

    if !row.feature_id.starts_with("OS-") || feature_number(row.feature_id).is_none() {
        schema!(
            "feature_id `{}` is not `OS-<domain>-<n>`",
            row.feature_id
        );
    }
    if !DOMAINS.iter().any(|domain| domain.id == row.domain) {
        schema!("domain `{}` is not D1..D14", row.domain);
    }
    if feature_domain(row.feature_id) != Some(row.domain) {
        schema!(
            "domain `{}` disagrees with feature_id `{}`",
            row.domain,
            row.feature_id
        );
    }
    if row.capability.trim().is_empty() {
        schema!("capability is empty");
    }
    if !row.doc_ref.starts_with("3.0/") || row.doc_ref.contains(char::is_whitespace) {
        schema!(
            "doc_ref `{}` must be a whitespace-free `3.0/` anchor",
            row.doc_ref
        );
    }
    if row.since.trim().is_empty() {
        schema!("since is empty");
    }

    match row.status {
        Status::Implemented => {
            if row.evidence.is_empty() {
                schema!("implemented requires at least one evidence test");
            }
            if row.probe.is_some() {
                schema!("implemented forbids `probe`");
            }
            if !row.limitations.is_empty() {
                schema!("implemented forbids `limitations`");
            }
            if row.rationale.is_some() {
                schema!("implemented forbids `rationale`");
            }
        }
        Status::Partial => {
            if row.evidence.is_empty() {
                schema!("partial requires at least one evidence test");
            }
            if row.limitations.is_empty() {
                schema!("partial requires non-empty `limitations`");
            }
            if row.probe.is_none() {
                schema!("partial requires a `probe` per excluded part");
            }
        }
        Status::Unsupported => {
            if !row.evidence.is_empty() {
                schema!("unsupported forbids `evidence`");
            }
            if !row.limitations.is_empty() {
                schema!("unsupported forbids `limitations`");
            }
            if row.probe.is_none() {
                schema!("unsupported requires a `probe` asserting the refusal");
            }
            if row.rationale.is_some() {
                schema!("unsupported forbids `rationale` (use `partial` for a seam)");
            }
        }
        Status::NotApplicable => {
            if !row.evidence.is_empty() {
                schema!("not_applicable forbids `evidence`");
            }
            if !row.limitations.is_empty() {
                schema!("not_applicable forbids `limitations`");
            }
            if row.probe.is_none() {
                schema!("not_applicable requires a `probe`");
            }
            if row.rationale.is_none_or(|text| text.trim().is_empty()) {
                schema!("not_applicable requires a non-empty `rationale`");
            }
        }
    }

    for name in row.evidence {
        if !resolves(name) {
            defects.push(Defect {
                feature_id: Some(row.feature_id),
                kind: DefectKind::Evidence,
                message: format!("evidence `{name}` is not a registered test or artifact"),
            });
        }
    }
    if let Some(probe) = row.probe {
        if !is_test_name(probe) {
            schema!("probe `{probe}` is not an `os_*` test name");
        } else if !resolves(probe) {
            defects.push(Defect {
                feature_id: Some(row.feature_id),
                kind: DefectKind::Evidence,
                message: format!("probe `{probe}` is not a registered test"),
            });
        }
    }

    defects
}

/// A test name is an `os_*` identifier; anything with a `/` is an artifact path.
fn is_test_name(name: &str) -> bool {
    name.starts_with("os_") && !name.contains('/')
}

/// Whether an evidence/probe entry resolves: a registered test, or an
/// artifact path rooted in this feature's specs directory.
fn resolves(name: &str) -> bool {
    if is_test_name(name) {
        INC1_NAMED_TESTS.contains(&name)
    } else {
        name.starts_with("specs/023-opensearch/")
    }
}

/// Validate the Inc-1 table: every row plus the table-level rules of §2.1
/// (unique id, stable sort order).
pub fn validate(rows: &[CapabilityRow]) -> Vec<Defect> {
    let mut defects: Vec<Defect> = rows.iter().flat_map(validate_row).collect();

    let mut seen = BTreeSet::new();
    for row in rows {
        if !seen.insert(row.feature_id) {
            defects.push(Defect {
                feature_id: Some(row.feature_id),
                kind: DefectKind::Schema,
                message: "feature_id is not unique".to_string(),
            });
        }
    }

    for pair in rows.windows(2) {
        if sort_key(&pair[0]).is_none() || sort_key(&pair[1]).is_none() {
            continue;
        }
        if sort_key(&pair[0]) > sort_key(&pair[1]) {
            defects.push(Defect {
                feature_id: Some(pair[1].feature_id),
                kind: DefectKind::Schema,
                message: format!(
                    "rows are not sorted: `{}` precedes `{}`",
                    pair[0].feature_id, pair[1].feature_id
                ),
            });
        }
    }

    // `T223`: every requirement group of the spec must be represented by a row
    // reference, or be declared as owning no capability row with a reason.
    let mut groups: BTreeSet<u32> = BTreeSet::new();
    for group in REQUIREMENT_GROUPS {
        if !groups.insert(group.group) {
            defects.push(Defect {
                feature_id: None,
                kind: DefectKind::Schema,
                message: format!("requirement group {}xx is declared twice", group.group),
            });
        }
        if group.external.is_some() {
            continue;
        }
        let referenced = rows.iter().any(|row| {
            row.notes
                .is_some_and(|notes| referenced_groups(notes).contains(&group.group))
        });
        if !referenced {
            defects.push(Defect {
                feature_id: None,
                kind: DefectKind::Schema,
                message: format!(
                    "requirement group {}xx ({}) is not referenced by any row's `notes` \
                     and has no declared external owner",
                    group.group, group.name
                ),
            });
        }
    }

    defects.sort_by(|left, right| {
        (left.feature_id, left.kind as u8, &left.message).cmp(&(
            right.feature_id,
            right.kind as u8,
            &right.message,
        ))
    });
    defects
}

/// `(domain numeric, feature id numeric)` — the artifact sort order (§2.1).
fn sort_key(row: &CapabilityRow) -> Option<(u32, u32)> {
    Some((
        domain_number(row.domain)?,
        feature_number(row.feature_id)?,
    ))
}

/// The serde projection of one row; field order is the artifact key order.
#[derive(serde::Serialize)]
struct RowOut<'a> {
    feature_id: &'a str,
    domain: &'a str,
    capability: &'a str,
    doc_ref: &'a str,
    status: &'a str,
    evidence: &'a [&'a str],
    probe: Option<&'a str>,
    limitations: &'a [&'a str],
    rationale: Option<&'a str>,
    since: &'a str,
    notes: Option<String>,
}

/// The serde projection of the artifact.
#[derive(serde::Serialize)]
struct MatrixOut<'a> {
    schema_version: u32,
    feature: &'a str,
    band: &'a str,
    generated_from: &'a str,
    domains: Vec<&'a str>,
    rows: Vec<RowOut<'a>>,
}

/// The `notes` a row carries in the artifact: the row's own note plus the
/// differential evidence sentence (`FR-OS-013`).
fn notes_with_differential(row: &CapabilityRow, state: DifferentialState) -> Option<String> {
    if !differential_capable(row) {
        return row.notes.map(str::to_string);
    }
    let suffix = state.note();
    Some(match row.notes {
        Some(notes) if !notes.is_empty() => format!("{notes}; {suffix}"),
        _ => suffix,
    })
}

/// Render `capability-matrix.json` exactly (`contracts/capability-matrix.md` §2)
/// with the committed differential state.
///
/// Two-space indent, `\n` line endings, trailing newline, contract key order, no
/// timestamps and no environment data, so two runs are byte-identical.
pub fn matrix_json(rows: &[CapabilityRow]) -> String {
    matrix_json_with(rows, differential_state())
}

/// [`matrix_json`] with an explicit differential state; the pure half the
/// generator and the tests share.
pub fn matrix_json_with(rows: &[CapabilityRow], state: DifferentialState) -> String {
    let matrix = MatrixOut {
        schema_version: SCHEMA_VERSION,
        feature: FEATURE,
        band: BAND,
        generated_from: GENERATED_FROM,
        domains: DOMAINS.iter().map(|domain| domain.id).collect(),
        rows: rows
            .iter()
            .map(|row| RowOut::from_row(row, state))
            .collect(),
    };
    let mut json =
        serde_json::to_string_pretty(&matrix).expect("capability matrix serializes");
    json.push('\n');
    json
}

impl<'a> RowOut<'a> {
    fn from_row(row: &'a CapabilityRow, state: DifferentialState) -> Self {
        Self {
            feature_id: row.feature_id,
            domain: row.domain,
            capability: row.capability,
            doc_ref: row.doc_ref,
            status: row.status.token(),
            evidence: row.evidence,
            probe: row.probe,
            limitations: row.limitations,
            rationale: row.rationale,
            since: row.since,
            notes: notes_with_differential(row, state),
        }
    }
}

/// Render `capability-matrix.md` (`contracts/capability-matrix.md` §6).
pub fn matrix_markdown(rows: &[CapabilityRow]) -> String {
    matrix_markdown_with(rows, differential_state())
}

/// [`matrix_markdown`] with an explicit differential state.
pub fn matrix_markdown_with(rows: &[CapabilityRow], state: DifferentialState) -> String {
    let mut out = String::new();
    out.push_str("# OpenSearch capability matrix — band ");
    out.push_str(BAND);
    out.push_str("\n\nGenerated from ");
    out.push_str(GENERATED_FROM);
    out.push_str(". Do not edit.\n\n");

    out.push_str("| Status | Count |\n|---|---|\n");
    for status in Status::ALL {
        out.push_str(&format!(
            "| {} | {} |\n",
            status.token(),
            status.count(rows)
        ));
    }

    for domain in DOMAINS {
        let mut domain_rows = rows.iter().filter(|row| row.domain == domain.id).peekable();
        if domain_rows.peek().is_none() {
            continue;
        }
        out.push_str(&format!("\n## {} — {}\n\n", domain.id, domain.name));
        out.push_str("| ID | Capability | Status | Evidence / Probe | Notes |\n");
        out.push_str("|---|---|---|---|---|\n");
        for row in domain_rows {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                row.feature_id,
                cell(row.capability),
                row.status.token(),
                evidence_cell(row),
                notes_with_differential(row, state)
                    .map_or_else(|| "—".to_string(), |notes| cell(&notes)),
            ));
        }
    }

    out.push_str("\n## Unresolved evidence\n\n");
    let unresolved: Vec<&CapabilityRow> = rows
        .iter()
        .filter(|row| validate_row(row).iter().any(|defect| defect.kind == DefectKind::Evidence))
        .collect();
    if unresolved.is_empty() {
        out.push_str("None — every `evidence` and `probe` entry resolves.\n");
    } else {
        for row in unresolved {
            out.push_str(&format!("- {}: unresolved entry\n", row.feature_id));
        }
    }

    out
}

/// Escape a markdown table cell.
fn cell(text: &str) -> String {
    text.replace('|', "\\|")
}

/// The evidence/probe cell: tests for an `implemented` row, the probe for a
/// refusal row, limitations for a `partial`, rationale for a `not_applicable`.
fn evidence_cell(row: &CapabilityRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    match row.status {
        Status::Implemented => {
            for name in row.evidence {
                parts.push(format!("`{name}`"));
            }
        }
        Status::Partial => {
            for name in row.evidence {
                parts.push(format!("`{name}`"));
            }
            let limitations = row
                .limitations
                .iter()
                .map(|text| format!("limits: {text}"))
                .collect::<Vec<_>>()
                .join("; ");
            parts.push(limitations);
        }
        Status::Unsupported => {
            if let Some(probe) = row.probe {
                parts.push(format!("`{probe}`"));
            }
        }
        Status::NotApplicable => {
            if let Some(rationale) = row.rationale {
                parts.push(rationale.to_string());
            }
        }
    }
    if parts.is_empty() {
        "—".to_string()
    } else {
        cell(&parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(feature_id: &'static str) -> &'static CapabilityRow {
        ROWS.iter()
            .find(|row| row.feature_id == feature_id)
            .expect("row exists")
    }

    #[test]
    fn capability_table_is_valid() {
        let defects = validate(ROWS);
        assert!(
            defects.is_empty(),
            "capability table defects: {defects:#?}"
        );
    }

    #[test]
    fn capability_registry_is_the_named_inc1_test_list() {
        // 215 named tests, all distinct, all `os_*`.
        assert_eq!(INC1_NAMED_TESTS.len(), 215);
        let unique: BTreeSet<_> = INC1_NAMED_TESTS.iter().collect();
        assert_eq!(unique.len(), INC1_NAMED_TESTS.len(), "duplicate named test");
        assert!(INC1_NAMED_TESTS.iter().all(|name| is_test_name(name)));
    }

    #[test]
    fn capability_every_named_test_is_cited_or_is_a_probe() {
        let cited: BTreeSet<&str> = ROWS
            .iter()
            .flat_map(|row| row.evidence.iter().copied().chain(row.probe))
            .collect();
        let uncited: Vec<&str> = INC1_NAMED_TESTS
            .iter()
            .copied()
            .filter(|name| !cited.contains(name))
            .collect();
        assert!(uncited.is_empty(), "uncited named tests: {uncited:?}");
    }

    #[test]
    fn capability_counts_match_the_inc1_row_set() {
        assert_eq!(ROWS.len(), 143);
        assert_eq!(Status::Implemented.count(ROWS), 96);
        assert_eq!(Status::Partial.count(ROWS), 11);
        assert_eq!(Status::Unsupported.count(ROWS), 33);
        assert_eq!(Status::NotApplicable.count(ROWS), 3);
    }

    #[test]
    fn capability_every_requirement_group_of_the_spec_is_represented() {
        // `T223`: 0xx–19xx, without a silent hole.
        let declared: Vec<u32> = REQUIREMENT_GROUPS.iter().map(|group| group.group).collect();
        assert_eq!(
            declared,
            (0..=19).collect::<Vec<u32>>(),
            "the requirement-group registry must cover 0xx–19xx exactly once"
        );
        for group in REQUIREMENT_GROUPS {
            let referenced = group.external.is_none();
            if referenced {
                assert!(
                    ROWS.iter().filter_map(|row| row.notes).any(|notes| {
                        referenced_groups(notes).contains(&group.group)
                    }),
                    "group {}xx ({}) is not referenced by any row",
                    group.group,
                    group.name
                );
            } else {
                assert!(
                    group.external.is_some_and(|reason| !reason.trim().is_empty()),
                    "group {}xx needs a non-empty external reason",
                    group.group
                );
            }
        }
    }

    #[test]
    fn capability_every_domain_has_rows() {
        for domain in DOMAINS {
            assert!(
                ROWS.iter().any(|row| row.domain == domain.id),
                "domain {} has no row",
                domain.id
            );
        }
    }

    #[test]
    fn capability_differential_rows_say_unverified_without_a_report() {
        let unverified = matrix_json_with(ROWS, DifferentialState::Unverified);
        let value: serde_json::Value = serde_json::from_str(&unverified).unwrap();
        let mut seen = 0usize;
        for row in value["rows"].as_array().unwrap() {
            let id = row["feature_id"].as_str().unwrap();
            let source = ROWS.iter().find(|row| row.feature_id == id).unwrap();
            let notes = row["notes"].as_str().unwrap_or_default();
            if differential_capable(source) {
                seen += 1;
                assert!(
                    notes.contains("differential: unverified"),
                    "{id} hides an unverified differential claim"
                );
            } else {
                assert!(
                    !notes.contains("differential:"),
                    "{id} is not differential-capable but carries a differential note"
                );
            }
        }
        assert!(seen > 0, "no differential-capable row at all");
        assert!(validate(ROWS).is_empty());
    }

    #[test]
    fn capability_differential_report_only_verifies_when_every_case_passed() {
        assert_eq!(
            parse_differential_report("{}"),
            DifferentialState::Unverified
        );
        assert_eq!(
            parse_differential_report("not json"),
            DifferentialState::Unverified
        );
        assert_eq!(
            parse_differential_report(r#"{"cases":[{"id":"a"}],"passed":1,"failed":1}"#),
            DifferentialState::Unverified
        );
        assert_eq!(
            parse_differential_report(r#"{"cases":[{"id":"a"}],"passed":1,"failed":0}"#),
            DifferentialState::Verified {
                cases: 1,
                passed: 1
            }
        );
        // A verified state rewrites the note, never the status.
        let verified = matrix_json_with(
            ROWS,
            DifferentialState::Verified {
                cases: 3,
                passed: 3,
            },
        );
        assert!(verified.contains("differential: verified (3/3 cases)"));
        assert!(!verified.contains("differential: unverified"));
    }

    #[test]
    fn capability_every_refusal_row_has_its_own_probe() {
        let mut probes: Vec<&str> = ROWS
            .iter()
            .filter(|row| row.status != Status::Implemented)
            .filter_map(|row| row.probe)
            .collect();
        let total = probes.len();
        probes.sort_unstable();
        probes.dedup();
        assert_eq!(
            probes.len(),
            total,
            "two refusal rows share one probe; every capability needs its own refusal evidence"
        );
    }

    #[test]
    fn capability_rows_are_sorted_by_domain_then_feature() {
        let keys: Vec<_> = ROWS.iter().filter_map(sort_key).collect();
        assert_eq!(keys.len(), ROWS.len());
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn capability_json_is_byte_stable_and_ordered() {
        let first = matrix_json(ROWS);
        let second = matrix_json(ROWS);
        assert_eq!(first, second);
        assert!(first.ends_with("}\n"));
        assert!(first.starts_with("{\n  \"schema_version\": 1,"));
        assert!(first.contains("\"feature\": \"023-opensearch\""));
        assert!(first.contains("\"generated_from\": \"crates/search/src/capability/mod.rs\""));
        // Contract key order within a row: the first row's keys, in order.
        let rows_at = first.find("\"rows\": [").expect("rows array");
        let row = &first[rows_at..];
        let keys = [
            "\"feature_id\"",
            "\"domain\"",
            "\"capability\"",
            "\"doc_ref\"",
            "\"status\"",
            "\"evidence\"",
            "\"probe\"",
            "\"limitations\"",
            "\"rationale\"",
            "\"since\"",
            "\"notes\"",
        ];
        let mut previous = 0;
        for key in keys {
            let at = row.find(key).unwrap_or_else(|| panic!("{key} missing"));
            assert!(at >= previous, "{key} is out of contract order");
            previous = at;
        }
    }

    #[test]
    fn capability_markdown_has_a_table_per_domain_and_a_status_summary() {
        let markdown = matrix_markdown(ROWS);
        assert!(markdown.starts_with("# OpenSearch capability matrix — band 3.0.x\n"));
        assert!(markdown.contains("| implemented | 96 |"));
        assert!(markdown.contains("| partial | 11 |"));
        assert!(markdown.contains("| unsupported | 33 |"));
        assert!(markdown.contains("## D1 — HTTP/REST core"));
        assert!(markdown.contains("## D14 — Extensibility"));
        assert!(markdown.contains("| OS-D1-001 | Cluster info (`GET /`, `HEAD /`) | implemented | `os_http_root_info_band` | FR-OS-101 |"));
        assert!(markdown.contains("## Unresolved evidence"));
        assert!(markdown.ends_with("resolves.\n"));
    }

    #[test]
    fn capability_implemented_row_without_evidence_is_a_schema_defect() {
        let bad = CapabilityRow {
            evidence: NO_EVIDENCE,
            ..*row("OS-D1-001")
        };
        let defects = validate_row(&bad);
        assert_eq!(defects.len(), 1);
        assert_eq!(defects[0].kind, DefectKind::Schema);
        assert_eq!(defects[0].kind.exit_code(), 2);
        assert!(defects[0].message.contains("implemented requires"));
    }

    #[test]
    fn capability_unsupported_row_with_evidence_is_a_schema_defect() {
        let bad = CapabilityRow {
            evidence: &["os_http_root_info_band"],
            ..*row("OS-D6-009")
        };
        let defects = validate_row(&bad);
        assert!(defects
            .iter()
            .any(|defect| defect.kind == DefectKind::Schema
                && defect.message.contains("unsupported forbids `evidence`")));
    }

    #[test]
    fn capability_partial_row_without_limitations_is_a_schema_defect() {
        let bad = CapabilityRow {
            status: Status::Partial,
            evidence: &["os_search_match_phrase"],
            probe: Some("os_probe_field_caps"),
            limitations: NO_LIMITATIONS,
            ..*row("OS-D5-001")
        };
        let defects = validate_row(&bad);
        assert!(defects
            .iter()
            .any(|defect| defect.message.contains("partial requires non-empty `limitations`")));
    }

    #[test]
    fn capability_not_applicable_without_rationale_is_a_schema_defect() {
        let bad = CapabilityRow {
            rationale: None,
            ..*row("OS-D14-001")
        };
        let defects = validate_row(&bad);
        assert!(defects
            .iter()
            .any(|defect| defect.message.contains("not_applicable requires a non-empty `rationale`")));
    }

    #[test]
    fn capability_unknown_evidence_name_is_an_evidence_defect() {
        let bad = CapabilityRow {
            evidence: &["os_http_root_info_band", "os_http_not_a_real_test"],
            ..*row("OS-D1-001")
        };
        let defects = validate_row(&bad);
        let evidence: Vec<&Defect> = defects
            .iter()
            .filter(|defect| defect.kind == DefectKind::Evidence)
            .collect();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].kind.exit_code(), 3);
        assert!(evidence[0].message.contains("os_http_not_a_real_test"));
    }

    #[test]
    fn capability_probe_must_be_an_os_test_name() {
        let bad = CapabilityRow {
            probe: Some("not_a_test"),
            ..*row("OS-D7-001")
        };
        let defects = validate_row(&bad);
        assert!(defects
            .iter()
            .any(|defect| defect.message.contains("not an `os_*` test name")));
    }

    #[test]
    fn capability_duplicate_and_unsorted_rows_are_schema_defects() {
        let first = *row("OS-D1-001");
        let duplicates = [first, first];
        assert!(validate(&duplicates)
            .iter()
            .any(|defect| defect.message == "feature_id is not unique"));
        let unsorted = [*row("OS-D1-002"), *row("OS-D1-001")];
        assert!(validate(&unsorted)
            .iter()
            .any(|defect| defect.message.contains("rows are not sorted")));
    }

    #[test]
    fn capability_doc_ref_rejects_a_missing_anchor() {
        let bad = CapabilityRow {
            doc_ref: "",
            ..*row("OS-D1-001")
        };
        assert!(validate_row(&bad)
            .iter()
            .any(|defect| defect.message.contains("doc_ref")));
    }
}
