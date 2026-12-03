# OpenSearch capability matrix — band 3.0.x

Generated from crates/search/src/capability/mod.rs. Do not edit.

| Status | Count |
|---|---|
| implemented | 96 |
| partial | 11 |
| unsupported | 33 |
| not_applicable | 3 |

## D1 — HTTP/REST core

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D1-001 | Cluster info (`GET /`, `HEAD /`) | implemented | `os_http_root_info_band` | FR-OS-101 |
| OS-D1-002 | `HEAD` matches `GET` with an empty body | implemented | `os_http_head_matches_get` | FR-OS-102 |
| OS-D1-003 | Chunked request bodies | implemented | `os_http_chunked_bulk` | — |
| OS-D1-004 | gzip request bodies | implemented | `os_http_gzip_request` | — |
| OS-D1-005 | gzip response bodies | implemented | `os_http_gzip_response` | — |
| OS-D1-006 | `Expect: 100-continue` | implemented | `os_http_expect_100_continue` | — |
| OS-D1-007 | HTTP pipelining order | implemented | `os_http_pipelining_order` | — |
| OS-D1-008 | `405` with `Allow` | implemented | `os_http_method_not_allowed_allow` | — |
| OS-D1-009 | `415` naming the accepted media types | implemented | `os_http_unsupported_media_type` | — |
| OS-D1-010 | `413` at the configured body limit | implemented | `os_http_body_too_large` | — |
| OS-D1-011 | Documented reason phrases (`429` is `Too Many Requests`) | implemented | `os_http_error_reason_phrase` | — |
| OS-D1-012 | `filter_path` response filtering | implemented | `os_http_filter_path` | FR-OS-103 |
| OS-D1-013 | `_cat/indices` with real counts | implemented | `os_cat_indices_real_counts` | — |
| OS-D1-014 | `_cat` tables outside the eighteen FR-OS-1308 names (for example `_cat/ml`) | unsupported | `os_probe_cat_other` | FR-OS-1308/1310; the eighteen served tables are OS-D13-009, and an unlisted one is refused by name |

## D2 — Index & template management

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D2-001 | Create index (`PUT /{index}`) | implemented | `os_index_create_get_delete` | FR-OS-201 |
| OS-D2-002 | Existing index is `409 resource_already_exists_exception` | implemented | `os_index_create_conflict` | — |
| OS-D2-003 | Get index (`GET /{index}`) | implemented | `os_index_create_get_delete` | — |
| OS-D2-004 | Delete index (`DELETE /{index}`) | implemented | `os_index_create_get_delete` | — |
| OS-D2-005 | Multi-shard index creation (`number_of_shards > 1`) | partial | `os_health_multishard_levels`, limits: The shard count is fixed per node by `search.number_of_shards`: a create request naming any other count is refused with `[number_of_shards] is [N]`, so the count is cluster-configured rather than per-index. | FR-OS-204/1301; per-shard health, primary counts and one forced-red primary out of two are all computed from the real shard table |
| OS-D2-006 | Composable index templates (`/_index_template`) | implemented | `os_index_template_api`, `os_index_templates_simulate_and_apply` | FR-OS-210; component composition, priority and `_simulate` match the create result |
| OS-D2-007 | Index settings, mappings and aliases survive a restart | implemented | `os_index_metadata_restart` | FR-OS-205 |
| OS-D2-008 | Alias management APIs (`_alias`, `_aliases`, `/{index}/_alias`) | implemented | `os_alias_api`, `os_alias_atomicity` | FR-OS-208; a multi-action request is all-or-nothing |
| OS-D2-009 | Legacy `_template` API | unsupported | `os_probe_legacy_template` | superseded by composable `_index_template` |
| OS-D2-010 | Index settings read/update (`GET\|PUT /_settings`, `/{index}/_settings`) | implemented | `os_index_settings_static_and_dynamic` | FR-OS-206; static settings require a closed index, dynamic settings apply at once |
| OS-D2-011 | Open/close index (`POST /{index}/_open`, `/_close`) | implemented | `os_index_open_close_refusal` | FR-OS-212/213; a closed index refuses reads with `index_closed_exception` |
| OS-D2-012 | Force merge (`POST /{index}/_forcemerge`) | implemented | `os_forcemerge_rewrites_segments` | FR-OS-216; the rewrite runs on the blocking seam and reports real counts |
| OS-D2-013 | Index stats and segments (`GET /{index}/_stats`, `/_segments`) | implemented | `os_index_stats_segments_recovery` | FR-OS-214; counts come from the pinned generation and the durable manifest |
| OS-D2-014 | Recovery (`GET /{index}/_recovery`) | implemented | `os_index_stats_segments_recovery` | FR-OS-215; counters are the recorded recovery report, not a fabricated transfer |
| OS-D2-015 | Resolve index (`GET /_resolve/index/{expression}`) | implemented | `os_index_resolve_expressions` | FR-OS-217; one resolver serves wildcards, aliases, exclusions and `expand_wildcards` |
| OS-D2-016 | `_refresh`, `_flush` and `_cache/clear` at index and cluster scope | implemented | `os_refresh_flush_cache_scope` | FR-OS-219/1314; every call reports the real affected shard count, and `_cache/clear` acknowledges that shard set because this build keeps no request or query cache |
| OS-D2-017 | `_clone`, `_split` and `_shrink` | unsupported | `os_probe_clone_split_shrink` | FR-OS-211; each one needs a second physical shard set and a placement decision this single-process build does not have, so the route is refused naming the unmet precondition instead of copying a shard it cannot allocate |

## D3 — Documents

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D3-001 | Index document (`PUT\|POST /{index}/_doc/{id}`) | implemented | `os_doc_index_get_delete` | FR-OS-301 |
| OS-D3-002 | Get document (`GET /{index}/_doc/{id}`) | implemented | `os_doc_index_get_delete` | FR-OS-303 |
| OS-D3-003 | Delete document (`DELETE /{index}/_doc/{id}`) | implemented | `os_doc_index_get_delete` | — |
| OS-D3-004 | Create-only document (`PUT\|POST /{index}/_create/{id}`) | implemented | `os_doc_create_only`, `os_doc_create_conflict` | FR-OS-302 |
| OS-D3-005 | Auto-generated document ids | implemented | `os_doc_auto_id_unique` | — |
| OS-D3-006 | Multi-get (`GET\|POST /_mget`, `/{index}/_mget`) | implemented | `os_mget_per_doc_found` | FR-OS-307 |
| OS-D3-007 | Bulk (`POST /_bulk`) | implemented | `os_bulk_per_item_status` | FR-OS-306 |
| OS-D3-008 | Optimistic concurrency (`version_type=external\|external_gte`) | implemented | `os_doc_version_external_conflict` | FR-OS-312 |
| OS-D3-009 | Delete by query with `conflicts`/`refresh`/`max_docs` | implemented | `os_delete_by_query_params` | — |
| OS-D3-010 | Update by query with the full lexical query set and `_source` filtering | implemented | `os_search_update_by_query_full_query`, `os_search_update_by_query_source_filter` | FR-OS-318; `script` is refused by name, `_source: false` is refused by name |
| OS-D3-011 | Update document (`POST /{index}/_update/{id}`) with `doc`, `script`, `upsert`, `doc_as_upsert`, `detect_noop` and `retry_on_conflict` | implemented | `os_update_script_and_upsert` | FR-OS-305/308; `doc` is a real deep merge, `script` runs the bounded expression engine and its object result is merged into `_source`, and a conflict is retried from a fresh read up to `retry_on_conflict` |
| OS-D3-012 | `POST /_reindex` with `script`, `slices`, `version_type` and `conflicts` | partial | `os_reindex_script_slices_and_conflicts`, limits: a `remote` source and `wait_for_completion=false` are refused by name; the copy always completes before the response; limits: the source is read as one bounded page (default 1000 documents), so a larger source needs the documented `max_docs`/`size` to be named explicitly | FR-OS-210; per-document failures and `version_conflicts` are counted from the real copy |

## D4 — Mappings

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D4-001 | Additive mapping update (`PUT /{index}/_mapping`) | implemented | `os_mapping_additive_update` | FR-OS-401 |
| OS-D4-002 | Field mapping get (`GET /{index}/_mapping/field/{field}`) | implemented | `os_mapping_field_get` | FR-OS-414 |
| OS-D4-003 | Field capabilities (`GET /_field_caps`) | implemented | `os_probe_field_caps` | FR-OS-411; capabilities come from the real mapping table, not a constant |
| OS-D4-004 | Later-increment field types (match_only_text, short, byte, half_float, scaled_float, unsigned_long, geo_point, geo_shape, join, rank_feature(s), completion, token_count, percolator, flat_object, ip_range, search_as_you_type, histogram) | unsupported | `os_probe_mapping_type_depth` | FR-OS-401; the mapped set accepted end to end is text, keyword, constant_keyword, wildcard, long, integer, double, float, date, boolean, ip, object, nested, alias and binary |

## D5 — Text analysis

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D5-001 | Standard analyzer for phrase matching with `slop` | implemented | `os_search_match_phrase` | differential: unverified |
| OS-D5-002 | Analyze API (`GET\|POST /_analyze`, `GET\|POST /{index}/_analyze`) | partial | `os_analyze_tokens_positions_offsets`, `os_analyze_custom_analyzer`, `os_analyze_refuses_unknown_analyzer`, `os_analyze_language_stemmers`, limits: the six documented languages stem through a bounded Snowball subset: English runs the full Porter (1980) algorithm; German runs steps 1–2 and the `-ig`/`-ik`/`-isch` rows of step 3; Spanish runs step 1a–1d and the `-amente`/`-mente`/`-idad`/`-ivo` rows of step 1; Italian runs the step-1 suffix rows plus the step-3a final-vowel removal; French runs step 1 with a bounded regular verb-ending group; and Russian runs the step-1 noun/adjective/verb/gerund suffixes plus the final soft sign. The rows outside those bounded sets are not applied: German `-end`/`-ung` and the trailing `-e` of step 3, the Spanish step-2a verb suffixes and step-2b/3 residual suffixes, the Italian and French verb-suffix steps, the French step-3/4 residual rules and the Russian steps 2–4; limits: a language outside the six documented sets (for example `swedish`) is refused by name rather than silently analyzed as English | FR-OS-503/505/508; thirteen built-in analyzers, and the five non-English sets now run a real stemmer; differential: unverified |
| OS-D5-003 | Term vectors (`_termvectors`, `_mtermvectors`) | unsupported | `os_probe_termvectors` | differential: unverified |

## D6 — Search — DSL

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D6-001 | `match_all` with `from`/`size` | implemented | `os_search_match_all_from_size`, `os_count_matches_the_query` | differential: unverified |
| OS-D6-002 | `term` query on a keyword field | implemented | `os_search_term_keyword` | differential: unverified |
| OS-D6-003 | `match_phrase` with `slop` | implemented | `os_search_match_phrase` | differential: unverified |
| OS-D6-004 | `constant_score` (score equals `boost`) | implemented | `os_search_constant_score` | differential: unverified |
| OS-D6-005 | `bool` with `must`/`filter` composition | implemented | `os_search_bool_must_filter` | differential: unverified |
| OS-D6-006 | `range` query on dates | implemented | `os_search_range_date` | differential: unverified |
| OS-D6-007 | `refresh=true\|false` search visibility | implemented | `os_search_refresh_visibility` | differential: unverified |
| OS-D6-008 | Unknown clause refused with a JSON pointer | implemented | `os_search_unknown_clause_pointer` | FR-OS-601; differential: unverified |
| OS-D6-009 | Script and `script_score` queries | unsupported | `os_probe_script_query` | FR-OS-1909; differential: unverified |
| OS-D6-010 | Suggesters | unsupported | `os_probe_suggester` | differential: unverified |
| OS-D6-011 | Multi-search (`_msearch`) | implemented | `os_probe_msearch` | FR-OS-605; `_msearch/template` has its own unsupported row (OS-D6-053); differential: unverified |
| OS-D6-012 | Point-in-time and scroll (`_pit`, `_search/scroll`) | implemented | `os_pit_scroll_roundtrip`, `os_scroll_pages_and_pit_snapshot`, `os_scroll_context_limit_and_expiry` | a scroll page is materialized over one pinned generation; contexts are bounded by `search.max_open_scroll_context` and expire at their `keep_alive` deadline; differential: unverified |
| OS-D6-024 | `function_score` and score functions | unsupported | `os_probe_function_score` | FR-OS-618; differential: unverified |
| OS-D6-025 | `parent_id` query | unsupported | `os_probe_parent_id` | differential: unverified |
| OS-D6-026 | `geo_*` queries and geo distances | unsupported | `os_probe_geo_query` | differential: unverified |
| OS-D6-027 | `span_*` and `intervals` queries | unsupported | `os_probe_span_query` | differential: unverified |
| OS-D6-028 | `more_like_this`, `percolate`, rank features, `pinned`, `distance_feature`, `wrapper` | unsupported | `os_probe_more_like_this` | FR-OS-614; differential: unverified |
| OS-D6-029 | `multi_match` (`best_fields`, `most_fields`, `cross_fields`, `phrase`, `phrase_prefix`) | implemented | `os_search_multi_match_best_fields` | FR-OS-601; `tie_breaker` blends the non-best field scores; differential: unverified |
| OS-D6-030 | `query_string` mini-parser | implemented | `os_search_query_string_operators`, `os_search_query_string_phrase_and_range` | FR-OS-602; the text lowers to bool/match/match_phrase/wildcard/range/fuzzy at parse time and an unparsable term names the byte offset; differential: unverified |
| OS-D6-031 | `simple_query_string` | implemented | `os_search_simple_query_string` | flags are ALL\|NONE; `+`/`\|`/`-`, quotes, `*` and `~N`; differential: unverified |
| OS-D6-032 | `match_bool_prefix` | implemented | `os_search_match_bool_prefix` | differential: unverified |
| OS-D6-033 | `wildcard` query | implemented | `os_search_wildcard` | score is the clause `boost` (constant score); the dictionary scan starts at the pattern's literal prefix; differential: unverified |
| OS-D6-034 | `regexp` query (anchored) | implemented | `os_search_regexp_anchored` | the pattern is anchored `^(?:…)$`; `ALL`/`NONE` flags work and COMPLEMENT/INTERSECTION/ANYSTRING/EMPTY/INTERVAL are refused by name; differential: unverified |
| OS-D6-035 | `fuzzy` query (bounded Levenshtein automaton) | implemented | `os_search_fuzzy_levenshtein` | bounded Damerau-Levenshtein over the term dictionary; score = bm25 × (1 - distance/len) × boost; differential: unverified |
| OS-D6-036 | `dis_max` query | implemented | `os_search_dis_max_tie_breaker` | score = best + tie_breaker × sum(other clause scores); differential: unverified |
| OS-D6-037 | `boosting` query | implemented | `os_search_boosting_negative` | a matching negative clause multiplies the positive score by `negative_boost`; differential: unverified |
| OS-D6-038 | `match_phrase_prefix` | implemented | `os_search_match_phrase_prefix` | the last token expands as a bounded dictionary prefix (`max_expansions`) and the phrase adjacency is still checked; differential: unverified |
| OS-D6-039 | `minimum_should_match` and BM25 similarity parameters | implemented | `os_search_minimum_should_match`, `os_search_bm25_similarity_settings` | FR-OS-601/610; integer, negative integer, percentage and conditional forms; `index.similarity.default.bm25.{k1,b}` is honoured and any other similarity is refused by name; differential: unverified |
| OS-D6-040 | Sort depth (`order`, `missing`, `mode`) and `search_after` | implemented | `os_search_sort_modes_and_missing`, `os_search_search_after_pagination` | FR-OS-603/608; `mode` reduces the stored values (one per document in this build); `search_after` appends an implicit `_doc` tie-breaker when the sort does not end with it; differential: unverified |
| OS-D6-041 | `track_total_hits` | implemented | `os_search_track_total_hits` | FR-OS-616; `true` is exact (`eq`), `false` and an integer cap may report `gte`; differential: unverified |
| OS-D6-042 | `terminate_after` | implemented | `os_search_terminate_after` | the scan stops after N matches and reports `terminated_early: true`; differential: unverified |
| OS-D6-043 | `nested`, `has_child` and `has_parent` queries | unsupported | `os_probe_nested_query` | parsed as typed nodes and refused with `unsupported_operation`; differential: unverified |
| OS-D6-044 | `collapse` field collapsing | unsupported | `os_probe_collapse` | differential: unverified |
| OS-D6-045 | `rescore` and query rescorers | unsupported | `os_probe_rescore` | differential: unverified |
| OS-D6-046 | `highlight` | unsupported | `os_probe_highlight` | differential: unverified |
| OS-D6-047 | `profile` and the search profiler | unsupported | `os_probe_profile` | differential: unverified |
| OS-D6-048 | `runtime_mappings` | unsupported | `os_probe_runtime_mappings` | differential: unverified |
| OS-D6-053 | Multi-search templates (`_msearch/template`, `_msearch_template`) | unsupported | `os_probe_msearch_template` | needs the search-template registry, a separate documented surface from plain `_msearch`; differential: unverified |
| OS-D6-054 | Count (`GET\|POST /{index}/_count`) | implemented | `os_count_matches_the_query` | FR-OS-606; the count is the same executor's match set, not a separate estimate; differential: unverified |
| OS-D6-055 | Validate query (`GET\|POST /{index}/_validate/query`) | implemented | `os_validate_query_agrees_with_execution` | FR-OS-613; the body is parsed and lowered against the real mapping but never executed, and a body a search refuses is reported `valid: false` with the same reason; differential: unverified |
| OS-D6-056 | Search shards (`GET /{index}/_search_shards`) | implemented | `os_search_shards_real_set` | FR-OS-615; the shard set is the real shard table — one `STARTED` primary copy and one `UNASSIGNED` copy per configured replica; differential: unverified |
| OS-D6-057 | Search templates (`_search/template`, `_render/template`, `_search_template`) | unsupported | `os_probe_search_templates` | FR-OS-612; the stored/inline template registry with its parameter escaping is a separate documented surface that is not implemented, so every spelling is refused by name instead of being routed as a plain `_search`; differential: unverified |
| OS-D6-058 | Rank eval (`GET\|POST /_rank_eval`) | unsupported | `os_probe_rank_eval` | FR-OS-614; the route is a documented boundary — the documented rating metrics have no independent judgment set here, so it refuses by name rather than returning fabricated metrics; differential: unverified |
| OS-D6-059 | PIT opened through `_search/point_in_time` | unsupported | `os_probe_search_point_in_time_path` | FR-OS-604; the served form is `POST /_pit` and `DELETE /_pit` (OS-D6-012), so the older `_search/point_in_time` path is refused by name instead of a silent 404; differential: unverified |

## D7 — Aggregations

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D7-001 | Aggregations (`terms`, `histogram`, `date_histogram`, `range`, `filter`, `filters`, `missing`, `composite`, metrics, `top_hits`, pipelines) | partial | `os_search_terms_agg`, `os_search_metrics_agg`, `os_aggs_terms_sub_agg_nesting`, `os_aggs_histogram_range_filters_missing`, `os_aggs_pipeline_bucket_math`, `os_aggs_pipeline_derivative_cumulative_moving`, `os_aggs_pipeline_bucket_script_selector`, `os_aggs_cardinality_and_percentiles_are_approximate`, `os_aggs_text_field_without_doc_values_is_named`, `os_aggs_unknown_scripted_and_named_zone_are_refused`, `os_aggs_depth_and_bucket_bounds_are_enforced`, `os_aggs_breaker_returns_429_with_retry_after`, `os_aggs_profile_is_refused_by_name`, limits: nested and reverse_nested parsing is refused because segments carry no nested scope; limits: significant_terms, rare_terms, auto_date_histogram, date_range, ip_range, multi_terms, sampler, scripted_metric, rate, extended_stats_bucket, percentiles_bucket, bucket_sort, serial_diff, moving_avg, median_absolute_deviation, weighted_avg, geo aggregations and geo grids are refused by name; limits: a named IANA time_zone is refused; fixed offsets such as +03:00 and UTC are exact | FR-OS-701…714; exact `doc_count`, declared tolerances for approximate cardinality and percentiles; differential: unverified |

## D8 — Vector search

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D8-001 | k-NN and vector field search | implemented | `os_vector_mapping_dense_and_knn`, `os_vector_dims_mismatch_refused`, `os_vector_knn_search_single_clause`, `os_vector_filtered_ann_exact_set`, `os_vector_score_monotonic`, `os_vector_hybrid_arithmetic`, `os_vector_multi_clause_knn`, `os_vector_engine_ordering_unchanged` | FR-OS-801/803/807; the `020` vector engine supplies HNSW/quantization, this build only projects its native metric onto the documented `[0,1]` score; differential: unverified |
| OS-D8-002 | Vector `method.name` / `space_type` / `data_type` / `compression` combinations the native `020` engine does not address (ivf, pq, disk_ann, scann, hamming, l1, binary data_type) and `sparse_vector` | unsupported | `os_vector_unsupported_space_type_probe` | FR-OS-802; refused naming the combination and this row, never approximated; differential: unverified |

## D9 — Time series

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D9-001 | Time-series indices and metrics (`index.mode: time_series`, `date_nanos`, dimension/metric mapping, `date_histogram` projection) | implemented | `os_tsds_create_validate`, `os_tsds_date_histogram_matches_native`, `os_tsds_dimension_metric_refusals`, `os_date_nanos_roundtrip`, `os_date_nanos_millisecond_equivalence`, `os_tsds_search_envelope`, `os_tsds_manifest_generation` | FR-OS-901…908; the TSDS search path is a projection onto the `021` engine, not a second time-series store |
| OS-D9-002 | Histogram metric payloads and TSDS rollup materialization | unsupported | `os_probe_tsds_downsample` | FR-OS-905/FR-OS-906; a histogram payload cannot be projected onto the scalar native path, and `021` rollup is not re-exposed as a TSDS rollup API |

## D10 — Data streams & lifecycle

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D10-001 | Data streams and index lifecycle management | partial | `os_data_stream_create_write_and_read`, `os_data_stream_generation_and_write_index`, `os_data_stream_write_only_to_write_index`, `os_rollover_conditions_are_real`, `os_ism_policy_crud_attach_and_explain`, `os_ilm_policy_parity_and_status`, `os_lifecycle_delete_write_index_refused`, `os_lifecycle_hidden_expansion`, `os_lifecycle_single_executor_zero_duplicates`, `os_lifecycle_definition_survives_restart`, `os_data_stream_delete_removes_backing_indices`, `os_data_stream_named_rollover_and_stats_agree`, `os_ilm_start_stop_controls_the_executor`, `os_ism_retry_repeats_the_failed_step`, limits: One search or write request targets one concrete index: a data stream with more than one backing index is refused with `data_stream_search` rather than merged.; limits: The documented `shrink`, `allocate`/`allocation`, `set_priority`, `freeze`, `searchable_snapshot` and `downsample` actions are refused by name at policy-write time. | FR-OS-1001…1012/213; durable `.os-lifecycle` rows, real rollover generations and one leader-elected executor |

## D11 — Ingest & pipelines

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D11-001 | Ingest pipelines and processors | implemented | `os_ingest_pipeline_crud_and_listing`, `os_ingest_simulate_matches_the_stored_source`, `os_ingest_unknown_processor_and_grok_pattern_are_refused`, `os_ingest_pipeline_runs_on_bulk_and_reindex`, `os_ingest_missing_pipeline_is_refused_by_name`, `os_ingest_definition_and_nodes_listing_survive_restart` | FR-OS-1101…1108; durable `.os-ingest` rows, 32 native processors, one executor shared by index, `_bulk`, `_reindex` and `_simulate` |
| OS-D11-002 | Search pipelines (`_search/pipeline/{id}`, `?search_pipeline=`) | implemented | `os_search_pipeline_crud_and_apply`, `os_search_pipeline_processors_are_named`, `os_search_pipeline_search_and_msearch_agree`, `os_probe_search_pipeline` | FR-OS-1501/1502; durable `.os-pipeline` rows, request/response processors, and `_search` and `_msearch` share the one pipelined executor; an unknown id is a 404 that names the id |
| OS-D11-003 | `_simulate` parity with a real ingest write | implemented | `os_ingest_simulate_matches_the_stored_source` | FR-OS-1107/SC-004; `_simulate` runs the same executor, and its `_source` is byte-identical to the stored one |
| OS-D11-004 | External-data processors (`enrich`, `geoip`, `user_agent`) | unsupported | `os_probe_ingest_external` | FR-OS-1108/1910; each is refused by name at pipeline-write time because this build ships no external data source |
| OS-D11-005 | Processor `on_failure`, `ignore_failure` and per-processor trace | implemented | `os_ingest_on_failure_recovers_and_traces_each_processor` | FR-OS-1102/1106; a handled failure continues the pipeline, an unhandled one names the processor tag, and `verbose` reports each step |
| OS-D11-006 | `GET /_nodes/ingest` processor and pipeline inventory | implemented | `os_ingest_definition_and_nodes_listing_survive_restart` | FR-OS-1105; both lists come from the live registry and the definition survives a restart |
| OS-D11-007 | Phase-results normalization and hybrid combination | implemented | `os_search_pipeline_normalization_matches_hybrid` | FR-OS-1503; min-max/L2 normalization and arithmetic/geometric/harmonic combination over the `[lexical, knn]` phases, computed by the engine so `_search` and `_msearch` agree |
| OS-D11-008 | Transforms (`_plugins/_transform/{id}`) | implemented | `os_transform_crud_batch_and_continuous`, `os_transform_resume_after_restart_zero_duplicates`, `os_transform_checkpoint_conflict_refused`, `os_transform_destination_aliasing_source_refused`, `os_transform_unexpressible_refused` | FR-OS-1504; durable `.os-transform` rows, `_seq_no` checkpoint persisted after write+refresh, one page per leader-elected tick, `_id` copy makes a replay harmless |
| OS-D11-009 | Cross-cluster search and replication | partial | `os_ccs_peer_search_and_clusters_metadata`, `os_ccr_remote_transform_copies_and_resumes`, `os_probe_ccr_foreign_remote_is_a_boundary`, limits: Only a SpaceStorage peer over internode frames is federated; an `http(s)://` OpenSearch endpoint is refused with `[foreign_federation]` before any query runs, so a cross-cluster page is never partial.; limits: Replication is an idempotent `_id` copy driven by a transform over the peer page API, not the `012` log-follower. | FR-OS-1505…1508; `cluster.remote.<name>.seeds`, `MSG_SEARCH_QUERY`, `_clusters` metadata |

## D12 — SQL & PPL

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D12-001 | SQL and PPL query endpoints | implemented | `os_sql_dsl_and_ppl_return_identical_rows`, `os_sql_group_by_having_matches_dsl_aggs`, `os_sql_request_filter_lowers_onto_the_same_ast`, `os_sql_unknown_index_and_missing_statement_are_refused` | FR-OS-1201…1209; both front ends lower onto the DSL `QueryAst` + `SearchRequest` and one executor, never a second planner |
| OS-D12-002 | SQL/PPL pagination cursors and `_sql/close` | implemented | `os_sql_cursor_paginates_the_same_statement_and_closes` | FR-OS-1203/1209; a bounded (1024), TTL-expiring (60 s), namespace-scoped registry; the last page and `close` remove the handle |
| OS-D12-003 | SQL/PPL construct subset with named refusals | partial | `os_sql_unsupported_constructs_are_named`, `os_sql_unknown_index_and_missing_statement_are_refused`, limits: `JOIN`, `UNION`, `DISTINCT`, subqueries and scalar functions are refused by name with their source position.; limits: Prepared-statement `parameters` and a session `time_zone` are refused by name; statements are lowered in UTC with literal values.; limits: Only the native `schema`/`datarows` envelope is implemented; the `jdbc` and `csv` response formats are refused by name.; limits: `ORDER BY` on a `GROUP BY` result is limited to the outer group key, `COUNT(*)` and a projected metric. | FR-OS-1202/1206/1209; the pinned subset is explicit and every excluded construct names itself |
| OS-D12-004 | `_explain` renders the lowered DSL plan | implemented | `os_sql_explain_renders_the_dsl_plan` | FR-OS-1205/1207; `root.query`/`sort`/`size` are the same tree the DSL executes, not a source-text echo |

## D13 — Security & cluster ops

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D13-001 | `_cluster/health` computed from real shard state | implemented | `os_cluster_health_computed`, `os_cluster_health_red_is_computed`, `os_health_multishard_levels` | FR-OS-1301/1317; `level=cluster\|indices\|shards`, per-shard state and `wait_for_status` |
| OS-D13-002 | Authorization model (`_security`, roles, index patterns, audit) | partial | `os_security_denial_on_every_route_class`, `os_security_basic_and_bearer_resolve_through_authz`, limits: Document-level and field-level security are not implemented; authorization is index-pattern scoped.; limits: The read-only security pages expose the native stores; user, role and security-config mutation is refused by name.; limits: TLS for the listener is owned by the transport layer, not this surface. | FR-OS-1401/1402/1403/1404/1405/1410; Basic, bearer and API-key credentials resolve through the 014 stores, a denial is a 403 security_exception naming the privilege, and the audit sink carries fourteen domains |
| OS-D13-003 | Snapshots and SLM (`_snapshot`, `_slm`) | partial | `os_snapshot_create_restore`, `os_snapshot_repository_list_and_verify`, limits: SLM policies (`_slm`) are refused by name; this build snapshots through the filesystem repository only — the S3 repository needs the `019` object-store library API. | FR-OS-1314/1718; fs snapshot create/get/delete/restore with real shard, file and document counts |
| OS-D13-004 | Routed cluster state (`_cluster/state`) and dynamic `_cluster/settings` | implemented | `os_cluster_state_agrees_with_health`, `os_cluster_settings_persist_and_validate` | FR-OS-1302/1304; the metadata/routing table reads the real shard table and the persistent/transient settings store validates every dynamic key |
| OS-D13-005 | Merge and delete reclamation (`_forcemerge`) | implemented | `os_durability_merge_reclaim`, `os_forcemerge_rewrites_segments` | FR-OS-1704/1311; a live-doc rewrite with real before/after segments and bytes and an expunged delete delta |
| OS-D13-006 | Group-commit durability and crash recovery | implemented | `os_durability_ack_survives_crash` | FR-OS-317/1711/1720; an ack waits for the `013` durable contract, and the SIGKILL matrix covers every lifecycle stage |
| OS-D13-007 | `_cluster/stats` real counters | implemented | `os_cluster_stats_real_counters` | FR-OS-1303; index, document, segment and store counters come from the engine; the JVM section is absent, never fabricated |
| OS-D13-008 | `_nodes`, `_nodes/{id}`, `_nodes/stats`, `_nodes/{id}/stats` | implemented | `os_nodes_stats_real_counters` | FR-OS-1303/1309; process, OS and blocking-pool counters map from the real runtime |
| OS-D13-009 | `_cat` tables with `?format=json\|yaml\|text`, `?h=`, `?v`, `?help` | implemented | `os_cat_format_parity`, `os_cat_all_eighteen_tables` | FR-OS-1308/1309; eighteen tables, each row from the same accessor the JSON API uses |
| OS-D13-010 | `_tasks`, `_tasks/{id}`, `_tasks/{id}/_cancel` over in-flight work | implemented | `os_tasks_list_and_cancel` | FR-OS-1307/1315; the registry holds real running requests and cancellation flips the route's token |
| OS-D13-011 | Fourteen-domain audit trail, queryable through `_plugins/_security/api/audit` | implemented | `os_audit_events_per_domain` | FR-OS-1404/1405/1407; authentication, authorization denial, index/document mutation and settings change each have their own domain |
| OS-D13-012 | `_nodes/hot_threads` JVM thread dump | not_applicable | SpaceStorage runs on Tokio, not the JVM: there is no JVM thread state to dump and Tokio does not expose a per-thread dump, so the route is refused by name. | FR-OS-1307/1905 |
| OS-D13-013 | `POST /_cluster/reroute` with `move`/`allocate_replica`/`allocate_empty_primary`/`cancel`, `dry_run` and `explain` | implemented | `os_cluster_reroute_allocates_a_real_primary`, `os_cluster_reroute_refuses_impossible_actions` | FR-OS-1305/1606/1607; `allocate_empty_primary` is applied to the shard manifest, while `move`/`allocate_replica`/`cancel` are refused by name with the `010` planner's decision |
| OS-D13-014 | `GET\|POST /_cluster/allocation/explain` | implemented | `os_cluster_allocation_explain_names_decisors` | FR-OS-1306/1615; the decider is the real `010` planner plus the durable shard manifest |
| OS-D13-015 | Slow logs (`index.search.slowlog.*`, `index.indexing.slowlog.*`) | implemented | `os_slowlog_threshold_records_real_request` | FR-OS-1721/1714; each executed search or index write above its threshold is recorded with the real took time, index and shard set, logged at the configured level and counted in `opensearch_slowlog_records_total`; the default `-1` keeps it off like the real product |
| OS-D13-016 | `GET /_cluster/pending_tasks` | not_applicable | SpaceStorage runs one process with no separate master election, so there is no pending-task queue to report. `_tasks` reports the real in-flight work instead. | FR-OS-1307 |
| OS-D13-017 | `_nodes/plugins` and `_nodes/{id}/plugins` | implemented | `os_nodes_plugins_native_subsystems` | FR-OS-112; the list is built from the native subsystems that really exist and shares its source with `GET /_plugins`, so a plugin with no route is never advertised |

## D14 — Extensibility

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D14-001 | JVM plugin ZIP installation and classloading | not_applicable | SpaceStorage has no JVM: there is no classloader, no plugin ZIP format and no JVM bytecode to execute. Native subsystems replace plugin features and are listed by `_plugins` under their documented names. | FR-OS-1905 |
| OS-D14-002 | Plugin-provided REST routes (`_plugins/*` beyond `GET /_plugins`) | unsupported | `os_probe_plugin_routes` | — |
| OS-D14-003 | Stored scripts (`_scripts/{id}` CRUD) | implemented | `os_scripts_crud_and_restart` | FR-OS-1208; a script compiles at `PUT` time, survives a restart in the durable `.os-scripts` container and is removed by `DELETE` |
| OS-D14-004 | Bounded Painless subset with byte-offset parse refusals | implemented | `os_ingest_script_processor_is_bounded_at_write_time` | FR-OS-1209/1909; loops, definitions, IO and unlisted calls are not expressible, and a refusal carries its byte offset |
| OS-D14-005 | `POST /_scripts/painless/_execute` (standalone script execution) | unsupported | `os_probe_painless_execute` | FR-OS-1911; arbitrary Painless outside a query/aggregation/ingest/update context is refused by name |
| OS-D14-006 | Cross-cluster search plugin | partial | `os_ccs_peer_search_and_clusters_metadata`, `os_probe_remote_info_surface`, limits: Only SpaceStorage peers are federated; a foreign `http(s)://` OpenSearch endpoint is refused with `[foreign_federation]` before any query runs, and the `_plugins/_cross_cluster_search` namespace is a named boundary. | FR-OS-1505/1506; internode `MSG_SEARCH_QUERY`, `cluster:index` expressions and `_clusters` metadata |
| OS-D14-007 | Cross-cluster replication plugin | partial | `os_ccr_remote_transform_copies_and_resumes`, limits: Replication is an idempotent initial+incremental `_id` copy driven by a transform over the peer page API; it is not the `012` log-follower. | FR-OS-1508; `PUT /_plugins/_transform/{id}` with `remote` |
| OS-D14-008 | Machine learning plugin (`_plugins/_ml/*`) | unsupported | `os_probe_ml_boundary` | FR-OS-1507; no model runtime exists, so the surface is a named boundary |
| OS-D14-009 | Alerting plugin (`_plugins/_alerting/*`) | unsupported | `os_probe_alerting_boundary` | FR-OS-1507; monitors and destinations are a named boundary |
| OS-D14-010 | Anomaly detection plugin (`_plugins/_anomaly_detection/*`) | unsupported | `os_probe_anomaly_detection_boundary` | FR-OS-1507; detectors and forecasts are a named boundary |
| OS-D14-011 | Notifications plugin (`_plugins/_notifications/*`) | unsupported | `os_probe_notifications_boundary` | FR-OS-1507; channels and configs are a named boundary |
| OS-D14-012 | Asynchronous search plugin (`_plugins/_asynchronous_search/*`) | unsupported | `os_probe_asynchronous_search_boundary` | FR-OS-1507; `_tasks` is the only asynchronous surface, so the plugin route is a named boundary |
| OS-D14-013 | Replication plugin routes (`_plugins/_replication/*`) | unsupported | `os_probe_replication_boundary` | FR-OS-1507/1508; `_replication/*` is refused while replication is expressed as a remote transform |

## Unresolved evidence

None — every `evidence` and `probe` entry resolves.
