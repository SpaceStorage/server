# ClickHouse Compatibility Report

**Feature**: `specs/025-clickhouse-analytics` — T215 (`FR-CH-272`, `FR-CH-276`, `FR-CH-279`, `SC-CH-012`)  
**Source**: [`feature-matrix.json`](feature-matrix.json), 386 rows, each classified exactly once  
**Generated**: `spacestorage_conformance::ch_matrix::render`; checked byte-for-byte by `crates/conformance/tests/ch_complete_matrix.rs`, so this file cannot drift from the matrix  
**Ceiling**: `.specify/intent/15-compatibility-and-limits.md`, ClickHouse row

Every row is one of four classes: **297 implemented**, **70 partial-with-deviation**, **12 unsupported**, **7 not-applicable**. 0/6 ceiling MUST areas have no implemented row (recorded as debt in §8, not hidden).

## 1. Classification rule

The class is a function of the row's status and notes alone; no hand-written per-row verdict exists.

| Status rung | Class | Meaning |
| --- | --- | --- |
| `NOT INVESTIGATED` | `unsupported` | the product does not implement the surface |
| `INVESTIGATED` | `partial-with-deviation` | part of the surface ships (a subset or a named refusal) and the remaining gap is named |
| `DESIGNED` / `IMPLEMENTED` / `UNIT TESTED` | `partial-with-deviation` | less than an integration-tested surface |
| `INTEGRATION TESTED` or higher | `implemented` | a wave gate proves the surface |
| any rung whose notes carry an exclusion marker | `not-applicable` | `015` excludes the surface, so it is not a gap |

Exclusion markers (documented, not inferred per row):

- `Security escape` — CH-ENGINES-020, CH-ENGINES-021, CH-ENGINES-023
- `Use product S3 protocol instead` — CH-ENGINES-022
- `No external connectors` — CH-ENGINES-024
- `Product catalog replaces database engines` — CH-ENGINES-026
- `Enforced in review` — CH-REPL-018

## 2. Summary

### 2.1 By wave

| Wave | implemented | partial-with-deviation | unsupported | not-applicable | rows |
| --- | --- | --- | --- | --- | --- |
| W0 | 4 | 12 | 0 | 6 | 22 |
| W1 | 38 | 0 | 0 | 0 | 38 |
| W2 | 84 | 19 | 3 | 1 | 107 |
| W3 | 73 | 19 | 6 | 0 | 98 |
| W4 | 40 | 7 | 0 | 0 | 47 |
| W5 | 30 | 10 | 2 | 0 | 42 |
| W6 | 20 | 0 | 0 | 0 | 20 |
| W7 | 8 | 3 | 1 | 0 | 12 |
| **All** | 297 | 70 | 12 | 7 | **386** |

### 2.2 By family

| Family | implemented | partial-with-deviation | unsupported | not-applicable | rows |
| --- | --- | --- | --- | --- | --- |
| DICTS | 6 | 4 | 2 | 0 | 12 |
| DIST | 16 | 2 | 0 | 0 | 18 |
| ENGINES | 20 | 2 | 0 | 6 | 28 |
| EXEC | 22 | 3 | 0 | 0 | 25 |
| FORMATS | 10 | 10 | 0 | 0 | 20 |
| FUNCS | 31 | 8 | 6 | 0 | 45 |
| OPS | 14 | 6 | 1 | 0 | 21 |
| PROTO | 7 | 7 | 1 | 0 | 15 |
| REPL | 14 | 3 | 0 | 1 | 18 |
| SEC | 6 | 10 | 2 | 0 | 18 |
| SQL | 38 | 8 | 0 | 0 | 46 |
| STORAGE | 31 | 3 | 0 | 0 | 34 |
| SYSTEM | 22 | 2 | 0 | 0 | 24 |
| TYPES | 31 | 1 | 0 | 0 | 32 |
| UI | 20 | 0 | 0 | 0 | 20 |
| VIEWS | 9 | 1 | 0 | 0 | 10 |

## 3. Implemented (297)

| ID | Family | Wave | Surface | Evidence |
| --- | --- | --- | --- | --- |
| CH-DICTS-001 | DICTS | W5 | Dictionary catalog object | DICTIONARY is a real catalog object with an engine, a stored definition and canonical CREATE text; key/attributes/layout/lifetime are validated and the first load makes it visible \| test: ch_surface_dictionary_ddl::dictionary_ddl_stores_the_definition_and_loads_the_source |
| CH-DICTS-002 | DICTS | W5 | Dictionary internal table/query source | SOURCE(CLICKHOUSE(TABLE 'db.t')) is the only representable source: the descriptor records the product table, a load reads it, and a missing table is `60` \| test: ch_surface_dictionary_ddl::dictionary_ddl_stores_the_definition_and_loads_the_source; unsupported_sources_and_layouts_are_refused_by_name; ch_surface_dictget::dict_get_family_reads_real_data_defaults_and_hierarchy |
| CH-DICTS-004 | DICTS | W5 | flat layout | LAYOUT(FLAT()) is the one implemented layout: the definition stores `Flat`, the hash table loads the source and serves real keys, and a key type FLAT cannot index is refused `48` \| test: ch_surface_dictionary_ddl::dictionary_ddl_stores_the_definition_and_loads_the_source; unsupported_flat_key_type_is_refused_by_name |
| CH-DICTS-010 | DICTS | W5 | dictGet / dictHas | dictGet/dictGetOrDefault/dictHas/dictGetRoot/dictGetHierarchy/dictIsIn read real loaded data, honour the declared DEFAULT and walk the declared hierarchy; a non-dictionary, an unknown attribute and a wrong key type are refused by name \| test: ch_surface_dictget::dict_get_family_reads_real_data_defaults_and_hierarchy; dict_get_refuses_a_non_dictionary_and_an_unknown_attribute |
| CH-DICTS-011 | DICTS | W5 | Dictionary refresh/status | SYSTEM RELOAD DICTIONARY and the bounded scheduler run the same durable refresh: contents are replaced (never appended), last success/attempt/exception are live in system.dictionaries, a failed load keeps the last success and never reports `loaded`, and a restart rebuilds from durable parts \| test: ch_surface_dict_refresh::system_reload_refreshes_data_and_status; engine_refresh_replaces_dictionary_contents; failed_refresh_keeps_last_success_and_never_reports_fresh; dictionary_survives_restart_from_durable_parts; bounded_scheduler_refreshes_a_due_dictionary |
| CH-DICTS-012 | DICTS | W5 | Dictionary authorization | A dictionary read is authorized on the dictionary and on its declared source, a dictionary from another namespace is `497` naming it, and reload/refresh of a non-dictionary is `48` \| test: ch_surface_dictget::dictionary_reads_are_authorized_per_dictionary_and_tenant; ch_surface_dict_refresh::reload_refuses_objects_that_are_not_dictionaries |
| CH-DIST-001 | DIST | W4 | Shard-aware planning | The coordinator plan expands to one RelationalNode::Distributed fragment per shard, all at one IR_VERSION \| test: ch_cluster_fragments (6/6) |
| CH-DIST-002 | DIST | W4 | Cluster topology from control plane | Topology is the live control plane; a topology change is visible without a restart \| test: ch_cluster_distributed::topology_changes_are_visible_without_a_restart |
| CH-DIST-003 | DIST | W4 | Remote read | Remote read over real internode frames unions every shard; filter and projection are applied per shard \| test: ch_cluster_remote_read (8/8) |
| CH-DIST-004 | DIST | W4 | Remote insert | Per-shard quorum counts only durable replica acks and a short quorum never reports partial success \| test: ch_cluster_remote_write (6/6); ch_cluster_remote_write_failpoints (1/1) |
| CH-DIST-005 | DIST | W4 | Result merge | Aggregate/order/limit merge runs after the shards, with widening type unification and a named refusal for an ununifiable shard schema \| test: ch_cluster_merge (7/7) |
| CH-DIST-006 | DIST | W4 | Sharding-key routing | Sharding-key routing is FNV-1a-64 over the weighted map; an insert without a key is deterministic, never broadcast \| test: ch_cluster_remote_write::insert_routes_each_row_by_sharding_key; ch_cluster_remote_write::insert_without_sharding_key_is_deterministic_not_broadcast |
| CH-DIST-008 | DIST | W4 | Cancellation to shards | MSG_DISTRIBUTED_CANCEL=42 reaches a genuinely in-flight shard and the fragment never completes an execution \| test: ch_cluster_cancel::cancelling_the_coordinator_cancels_an_in_flight_shard |
| CH-DIST-009 | DIST | W4 | Retry idempotency | One retry rule: a read may retry another ready replica, a non-idempotent write is never retried \| test: ch_cluster_cancel::retry_policy_is_per_statement_class; ch_cluster_remote_write::non_idempotent_write_is_not_retried_onto_another_replica |
| CH-DIST-010 | DIST | W4 | Partial failure semantics | One failed shard fails the statement 159 by default; an opt-in partial result is explicitly marked and logged, never silently truncated \| test: ch_cluster_partial (6/6) |
| CH-DIST-011 | DIST | W4 | Shard schema mismatch | A shard schema the coordinator cannot unify is a named 53 TYPE_MISMATCH distributed_schema refusal before any rows are merged \| test: ch_cluster_merge::ununifiable_shard_schema_is_a_named_refusal |
| CH-DIST-012 | DIST | W4 | ON CLUSTER DDL | Replaying an ON CLUSTER task id is a no-op: the shard journals the id and both journal and queue survive restart \| test: ch_cluster_on_cluster::replaying_a_task_id_does_not_execute_again; ch_cluster_on_cluster::queue_and_applied_journal_survive_a_restart |
| CH-DIST-013 | DIST | W4 | distributed_ddl_queue | One durable task plus one row per target with queued -> active -> finished or failed, and an honest failed row for an unreachable shard \| test: ch_cluster_on_cluster::queue_records_one_finished_row_per_shard; ch_cluster_on_cluster::an_unreachable_shard_leaves_a_failed_row_and_fails_the_statement; ch_cluster_system (4/4) |
| CH-DIST-014 | DIST | W4 | Inter-shard backpressure | A per-fragment permit bound keeps in-flight shards bounded, so a paused shard blocks only the next fragment while the coordinator keeps answering \| test: ch_cluster_accounting::backpressure_bounds_in_flight_shards_and_the_coordinator_stays_live |
| CH-DIST-015 | DIST | W4 | Per-node accounting (no double count) | Only the coordinator is_initial_query=1 row is billable; shard fragments are detail and the same rows are never charged twice \| test: ch_cluster_accounting::a_distributed_select_is_billed_once_and_counters_sum_the_shards |
| CH-DIST-016 | DIST | W4 | Distributed read consistency | quorum waits for the group position and refuses 159 read_consistency_unsatisfied, never downgrading to a lower level \| test: ch_cluster_consistency (6/6) |
| CH-DIST-018 | DIST | W4 | Distributed plan serialization version | A plan IR version mismatch is refused before execution on both the coordinator and the fragment side \| test: ch_cluster_fragments::fragment_version_mismatch_is_refused_before_execution; ch_cluster_fragments::coordinator_version_mismatch_is_refused_at_expansion |
| CH-ENGINES-001 | ENGINES | W1 | MergeTree | W1 split: `ORDER BY`/`PARTITION BY`/`PRIMARY KEY`, granules, sparse index and plain merge are W1; `SAMPLE BY`/`TTL` are W2; skipping indexes/projections are W5 \| test: ch_core_ddl |
| CH-ENGINES-002 | ENGINES | W2 | ReplacingMergeTree | Version/is_deleted dedup on FINAL and merge \| test: ch_analytics_engines::replacing_merge_tree_deduplicates_by_version_for_final_and_merge |
| CH-ENGINES-003 | ENGINES | W2 | SummingMergeTree | Declared sum columns folded on FINAL and merge \| test: ch_analytics_engines::summing_merge_tree_sums_numeric_columns_for_final_and_merge |
| CH-ENGINES-004 | ENGINES | W3 | AggregatingMergeTree | Stored AggregateFunction states merge through AggregatingMergeTree (merge_once/FINAL fold) and survive reopen \| test: ch_types_aggstate::aggregating_merge_and_restart_survive |
| CH-ENGINES-005 | ENGINES | W2 | CollapsingMergeTree | Sign pairing on FINAL and merge \| test: ch_analytics_engines::collapsing_merge_tree_removes_paired_rows |
| CH-ENGINES-006 | ENGINES | W2 | VersionedCollapsingMergeTree | Version+sign pairing keeps the newer version \| test: ch_analytics_engines::versioned_collapsing_merge_tree_keeps_newer_versions |
| CH-ENGINES-007 | ENGINES | W2 | GraphiteMergeTree | Per-60s rollup with a validated config section and required time column \| test: ch_analytics_engines::graphite_merge_tree_rolls_up_within_a_minute_bucket |
| CH-ENGINES-008 | ENGINES | W2 | Log | Log stores rows with no sort key and no background merge \| test: ch_analytics_engines::log_engines_store_rows_without_a_sort_key_or_background_merge |
| CH-ENGINES-009 | ENGINES | W2 | TinyLog | TinyLog is its own engine, not a MergeTree alias \| test: ch_analytics_engines::log_engines_store_rows_without_a_sort_key_or_background_merge |
| CH-ENGINES-010 | ENGINES | W2 | StripeLog | StripeLog is its own engine, not a MergeTree alias \| test: ch_analytics_engines::log_engines_store_rows_without_a_sort_key_or_background_merge |
| CH-ENGINES-011 | ENGINES | W3 | Memory | Memory serves rows while the process lives, owns no parts and loses everything on restart (documented in-memory contract) \| test: ch_analytics_engines::memory_engine_serves_rows_until_restart |
| CH-ENGINES-012 | ENGINES | W3 | Null | Null accepts inserts and reads empty \| test: ch_analytics_engines::null_engine_discards_inserts_and_reads_empty |
| CH-ENGINES-013 | ENGINES | W2 | Set | Set dedupes the whole row \| test: ch_analytics_engines::set_engine_deduplicates_identical_rows |
| CH-ENGINES-014 | ENGINES | W2 | Join | Join engine keys unless ALL \| test: ch_analytics_engines::join_engine_deduplicates_by_key_unless_all |
| CH-ENGINES-015 | ENGINES | W4 | Distributed | Distributed is declared from the live control-plane topology, never a hardcoded shard list; an unknown cluster is 36 before the table is durable \| test: ch_cluster_distributed (5/5) |
| CH-ENGINES-016 | ENGINES | W5 | View | `View` is a catalog engine: the descriptor carries the output columns and stored query, and system.tables reports engine `View` with the create query \| test: ch_surface_view::view_expands_through_the_planner_and_nests; describe_show_create_and_system_tables_report_the_view |
| CH-ENGINES-017 | ENGINES | W5 | MaterializedView | `MaterializedView` is a catalog engine kept distinct from `View`: the descriptor carries source/target/canonical query/lowered plan, and SELECT/writes against it are `48` by name \| test: ch_surface_mv_trigger::catalog_metadata_and_refusals_name_the_materialized_view; ch_surface_view::view_and_materialized_view_engines_are_distinct |
| CH-ENGINES-018 | ENGINES | W2 | Buffer | Buffer forwards to its target at the declared threshold \| test: ch_analytics_engines::buffer_engine_forwards_to_target_at_threshold |
| CH-ENGINES-019 | ENGINES | W4 | ReplicatedMergeTree family | Replicated* variants parse and spell back exactly, macros expand from live topology, conflicts are 36 at DDL time, and a path is never a Keeper/filesystem path \| test: ch_cluster_replicated_ddl (9/9) |
| CH-ENGINES-025 | ENGINES | W5 | Dictionary engine | `Dictionary` is a catalog engine: the descriptor carries the stored definition, serves dictGet reads, and system.tables reports engine `Dictionary` \| test: ch_surface_dictionary_ddl::dictionary_ddl_stores_the_definition_and_loads_the_source; ch_surface_dictget::dict_get_family_reads_real_data_defaults_and_hierarchy |
| CH-EXEC-001 | EXEC | W2 | Hash aggregation | Hash aggregation over high-cardinality/composite keys \| test: ch_analytics_aggregate::aggregate_functions_produce_real_group_values |
| CH-EXEC-002 | EXEC | W2 | Parallel aggregation | Contiguous input partitions on scoped worker threads; deterministic partition order \| test: ch_analytics_aggregate::parallel_partitions_merge_exact_states |
| CH-EXEC-003 | EXEC | W2 | Two-stage aggregation | Partial states for avg/uniq/quantile/min/max/any/arg merge exactly \| test: ch_analytics_aggregate::two_stage_partial_states_merge_exactly |
| CH-EXEC-004 | EXEC | W4 | Distributed aggregation | Each shard ships its aggregate-state literal and the coordinator merges then emits once (count/sum/min/max and group-by by value) \| test: ch_cluster_merge::global_aggregates_merge_shard_states; ch_cluster_merge::group_by_merges_partial_groups |
| CH-EXEC-005 | EXEC | W2 | External aggregation spill | Aggregation spill under the memory limit with cleanup on success/cancel \| test: ch_analytics_spill::aggregation_spills_exact_and_cleans_up; cancelled_aggregation_leaves_no_spill |
| CH-EXEC-006 | EXEC | W2 | External sort spill | External sort spills runs, merges and keeps top-N exact \| test: ch_analytics_sort::external_sort_spills_runs_and_merges |
| CH-EXEC-007 | EXEC | W2 | Hash join | Hash join execution \| test: ch_analytics_join::inner_join_returns_matching_pairs |
| CH-EXEC-008 | EXEC | W2 | Partial merge join | Hash and sort-merge joins produce the same pairs; choice by side size/order \| test: ch_analytics_join::both_hash_and_sort_merge_produce_the_same_pairs |
| CH-EXEC-009 | EXEC | W2 | Predicate pushdown | Predicate pushdown feeds the scan prune \| test: ch_analytics_optimizer::predicate_pushdown_feeds_the_prune |
| CH-EXEC-010 | EXEC | W2 | Partition pruning | Partition pruning derived from the pushed predicate, counters in the profile \| test: ch_analytics_optimizer::partition_pruning_is_derived_from_the_pushed_predicate |
| CH-EXEC-012 | EXEC | W5 | Data-skipping index pruning | Declared-index probes prune granules before the scan: an absent equality reads zero granules, a present one is never pruned, across restart and later inserts \| test: ch_surface_skipping::every_consulted_type_prunes_an_absent_equality_and_never_a_present_one; an_index_survives_a_restart_and_a_later_insert; a_declared_index_is_filtered_per_tenant |
| CH-EXEC-013 | EXEC | W2 | Constant folding | Constant folding changes the plan and keeps the result \| test: ch_analytics_optimizer::constant_folding_changes_the_plan_and_keeps_the_result |
| CH-EXEC-014 | EXEC | W2 | Limit pushdown / early termination | Limit folds into the sort (top-N) with early termination \| test: ch_analytics_optimizer::limit_pushdown_folds_the_limit_into_the_sort |
| CH-EXEC-015 | EXEC | W2 | JOIN reorder | Cost-based 3-way join reorder, deterministic ties, disable switch \| test: ch_analytics_optimizer::join_reorder_picks_the_smallest_source_first; join_reorder_can_be_disabled; join_reorder_is_deterministic_for_equal_costs |
| CH-EXEC-016 | EXEC | W2 | Subquery decorrelation | Scalar/IN decorrelation plus a named refusal for the undecorrelatable case \| test: ch_analytics_subquery::scalar_subquery_is_evaluated_once; correlated_subqueries_are_refused_by_name |
| CH-EXEC-017 | EXEC | W2 | Window execution | Window execution with peer/frame semantics and a bounded 241 budget \| test: ch_analytics_window::rows_frame_is_a_running_sum; window_budget_refuses_241 |
| CH-EXEC-018 | EXEC | W2 | PREWHERE execution | PREWHERE executor stage \| test: ch_analytics_prewhere_array::prewhere_runs_before_where |
| CH-EXEC-019 | EXEC | W2 | FINAL execution | FINAL executor over engine final state \| test: ch_analytics_select::final_state_sorts_rows_in_table_order |
| CH-EXEC-020 | EXEC | W2 | SAMPLE execution | SAMPLE execution over a declared sampling key \| test: ch_analytics_select::sample_by_fraction_returns_a_deterministic_subset |
| CH-EXEC-021 | EXEC | W2 | ARRAY JOIN execution | ARRAY JOIN executes over the composite type tree with correct row multiplicity \| test: ch_types_composite::array_join_matches_the_nested_representation |
| CH-EXEC-022 | EXEC | W2 | Top-N / LIMIT WITH TIES | Top-N with LIMIT WITH TIES keeps peer rows \| test: ch_analytics_sort::limit_with_ties_keeps_peers |
| CH-EXEC-023 | EXEC | W2 | Query profile and counters | EXPLAIN ESTIMATE and PIPELINE report the executed counters \| test: ch_analytics_explain::explain_estimate_reports_the_executed_counters |
| CH-FORMATS-001 | FORMATS | W3 | Native | Native writes every W3 type; INSERT ... FORMAT is refused on the native protocol because it carries blocks, not an out-of-band payload. LowCardinality degrades to the plain wire type \| test: ch_types_scalar; ch_types_composite::native_and_rowbinary_round_trip_composites |
| CH-FORMATS-002 | FORMATS | W3 | RowBinary | RowBinary writes/reads scalars, composites and a 1-byte null flag \| test: ch_types_scalar; ch_types_composite::native_and_rowbinary_round_trip_composites; ch_types_nullable::formats_carry_null |
| CH-FORMATS-005 | FORMATS | W3 | CSV | CSV writes/reads the W3 types; NULL is \N and composite text is ClickHouse-escaped; INSERT FORMAT CSV input is refused 48 before the payload \| test: ch_types_nullable::formats_carry_null; ch_types_composite::text_and_json_formats_spell_composites |
| CH-FORMATS-008 | FORMATS | W3 | TSV | TSV writes/reads the W3 types; NULL is \N and composite text is ClickHouse-escaped; INSERT FORMAT TSV input is refused 48 before the payload \| test: ch_types_nullable::formats_carry_null; ch_types_composite::text_and_json_formats_spell_composites |
| CH-FORMATS-013 | FORMATS | W3 | JSONEachRow | JSONEachRow renders null as JSON null and the canonical enum/date/text forms; INSERT FORMAT JSONEachRow input is refused 48 before the payload \| test: ch_types_nullable::formats_carry_null; ch_types_enum::enum_text_and_json_are_the_canonical_name |
| CH-FORMATS-015 | FORMATS | W3 | XML | XML is one <result> root of <row> children; a valid column name is its own tag and any other name is <field name=…>; the same rows are accepted on input by a bounded flat-element scanner \| test: ch_types_formats::xml_output_and_input_round_trip |
| CH-FORMATS-016 | FORMATS | W3 | Parquet | Refused 48 NOT_IMPLEMENTED by name before the first output byte; no Parquet reader/writer ships \| test: ch_types_formats::binary_formats_are_refused_by_name_before_rows |
| CH-FORMATS-017 | FORMATS | W3 | ORC / Arrow / Avro / Protobuf / MsgPack | MsgPack is hand-written RFC 8949 and round-trips scalars/arrays/tuples/maps/nullable/low-cardinality/JSON/dates/wide ints (aggregate states, Variant/Dynamic and geo are refused by name). ORC/Arrow/Avro/Protobuf are refused 48 by name before a row \| test: ch_types_formats::msgpack_output_and_input_round_trip; binary_formats_are_refused_by_name_before_rows |
| CH-FORMATS-019 | FORMATS | W3 | Format input parsing errors | A bad value in a later INSERT FORMAT block returns 27 naming block/row/column; complete earlier blocks stay durable \| test: ch_types_formats::bad_row_in_second_block_keeps_the_durable_prefix |
| CH-FORMATS-020 | FORMATS | W0 | Unsupported format refusal | A recognised but unimplemented binary format is refused 48 by name before the first output byte and before an input payload is read \| test: ch_types_formats::binary_formats_are_refused_by_name_before_rows |
| CH-FUNCS-001 | FUNCS | W3 | Aggregate core (count/sum/avg/min/max) | count/sum/avg/min/max execute over real groups; the -If variants are registry-derived \| test: ch_types_functions::aggregates_and_quantiles_finish_with_real_values; ch_analytics_aggregate |
| CH-FUNCS-002 | FUNCS | W3 | any / anyLast | any/anyLast return a real row's value per group \| test: ch_analytics_aggregate::aggregate_functions_produce_real_group_values |
| CH-FUNCS-003 | FUNCS | W3 | uniq / uniqExact | uniq/uniqExact count distinct values \| test: ch_types_functions::aggregates_and_quantiles_finish_with_real_values |
| CH-FUNCS-004 | FUNCS | W3 | groupArray / groupUniqArray | groupArray/groupUniqArray return real Array values under the aggregation memory path \| test: ch_types_functions::aggregates_and_quantiles_finish_with_real_values |
| CH-FUNCS-005 | FUNCS | W3 | argMin / argMax | argMin/argMax return the value at the extremum \| test: ch_analytics_aggregate::aggregate_functions_produce_real_group_values |
| CH-FUNCS-006 | FUNCS | W3 | Aggregate -If combinator | countIf/sumIf/avgIf/minIf/… are derived from each aggregate row and HAVING sees the finished value \| test: ch_analytics_aggregate::aggregate_if_combinators_and_having |
| CH-FUNCS-007 | FUNCS | W3 | Aggregate -Array combinator | sumArray/avgArray/minArray/maxArray/anyArray/anyLastArray/countArray/uniqArray execute over Array arguments \| test: ch_analytics_aggregate::array_aggregates_produce_real_values |
| CH-FUNCS-008 | FUNCS | W3 | Aggregate -State / -Merge | -State stores the versioned state and -Merge/finalizeAggregation read it; a wrong-function state is refused 48 \| test: ch_types_aggstate (4/4); ch_analytics_aggregate::aggregate_function_states_merge_across_partitions |
| CH-FUNCS-009 | FUNCS | W3 | quantile / quantileExact | quantile/quantileExact/…Low/…High compute over real values; the level argument is not threaded (default 0.5) \| test: ch_types_functions::aggregates_and_quantiles_finish_with_real_values |
| CH-FUNCS-010 | FUNCS | W3 | median | median is the fixed 0.5 quantile \| test: ch_analytics_aggregate::aggregate_functions_produce_real_group_values |
| CH-FUNCS-011 | FUNCS | W3 | stddev / variance | stddevPop/Samp and varPop/Samp compute real moments \| test: ch_types_functions::aggregates_and_quantiles_finish_with_real_values |
| CH-FUNCS-012 | FUNCS | W3 | covar / corr | covarPop/covarSamp/corr compute real values \| test: ch_types_functions::aggregates_and_quantiles_finish_with_real_values |
| CH-FUNCS-015 | FUNCS | W3 | Array construction functions | arrayConcat/length/empty/notEmpty/arraySlice/arrayReverse/arrayPush*/range are one registry table; lambdas are absent \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-019 | FUNCS | W3 | String search/replace functions | startsWith/endsWith/position/positionUTF8/like/match/extract/replaceAll are registry rows; the gate exercises the search members \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-020 | FUNCS | W3 | String split/concat functions | concat/concatWithSeparator/substring/splitByChar/splitByString \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-021 | FUNCS | W3 | String case/trim functions | upper/lower/upperUTF8/lowerUTF8/trim* and the ucase/lcase aliases \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-023 | FUNCS | W3 | Date/time extraction | toYear/toQuarter/toMonth/toDayOf*/toHour/toMinute/toSecond/toUnixTimestamp/toYYYYMM… \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-027 | FUNCS | W3 | JSON extract functions | JSONExtract* read the bounded document; a path deeper than max_dynamic_depth is 36 naming the bound \| test: ch_types_functions::json_functions_read_the_bounded_document |
| CH-FUNCS-028 | FUNCS | W3 | JSON type/introspection functions | JSONHas/JSONLength/JSONType/JSONExtractKeys are registry rows over the bounded document \| test: ch_types_functions::json_functions_read_the_bounded_document |
| CH-FUNCS-029 | FUNCS | W3 | Math functions | abs/round/floor/ceil/trunc/exp*/log*/sqrt/pow/trig/greatest/least/isNaN… return their declared types \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-030 | FUNCS | W3 | Conditional functions | if/multiIf/nullIf/ifNull/coalesce/isNull/isNotNull/toNullable/assumeNotNull \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-031 | FUNCS | W2 | Comparison and logical functions/operators | Comparison/logical operators return Bool and share the one coerce rule table with IN/UNION \| test: ch_types_cast::implicit_rules_for_comparison_in_and_union |
| CH-FUNCS-032 | FUNCS | W3 | Encoding functions (base64/hex) | hex/unhex/base64Encode/base64Decode \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-033 | FUNCS | W3 | Hash functions | MD5/SHA1/SHA224/SHA256/SHA384/SHA512/cityHash64/sipHash64/xxHash64/crc32 with documented byte results \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-034 | FUNCS | W3 | Bitwise functions/operators | bitAnd/bitOr/bitXor/bitNot/bitShift*/bitCount/bitTest* preserve width and sign \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-035 | FUNCS | W3 | IP functions | toIPv4/toIPv6/IPv4NumToString/IPv4StringToNum/IPv6*/isIPv4String/isIPv6String/IPv4ToIPv6/IPv4CIDRToRange \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-037 | FUNCS | W2 | Window functions | Window function set executes with real frames/peers \| test: ch_analytics_window::rank_and_dense_rank_share_peer_groups |
| CH-FUNCS-038 | FUNCS | W3 | Table functions (safe subset) | numbers/numbers_mt/values/generateRandom are real row sources capped by spacestorage_max_table_function_rows (241 above the cap); external table functions are 48 by name, an unknown one 46. numbers_mt is the same single-process source; values/generateRandom take one column \| test: ch_types_functions::table_functions_are_real_row_sources; table_function_refusals_are_named |
| CH-FUNCS-040 | FUNCS | W2 | Information functions | version/currentDatabase/currentUser/hostName/uptime/timezone read real session or process state \| test: ch_types_functions::scalar_families_return_their_declared_type |
| CH-FUNCS-041 | FUNCS | W3 | Type conversion functions | CAST/::/toTypeName/accurateCast are registry rows sharing the one coerce rule table \| test: ch_types_cast (3/3) |
| CH-FUNCS-045 | FUNCS | W0 | Unknown function refusal | An unknown scalar is 46 naming it, wrong arity 36 and a wrong argument type 53 \| test: ch_types_functions::unknown_and_mistyped_calls_are_named_refusals |
| CH-OPS-001 | OPS | W1 | Common catalog lifecycle | No side-door persistence \| test: ch_core_ddl |
| CH-OPS-002 | OPS | W2 | Rename/move atomicity | Rename/exchange/move-partition atomicity on the common catalog path \| test: ch_analytics_ddl_atomic::exchange_tables_swaps_names_and_survives_restart; ch_analytics_partitions::move_partition_between_tables_survives_restart |
| CH-OPS-003 | OPS | W7 | Backup/restore | `CBAK` v1 part-level export/verify/restore: trailer written last, body CRC32, per-artifact size+CRC32 and a footer manifest with the descriptor; a truncated/bit-flipped/schema-mismatched backup is a named refusal and publishes nothing. Parts and the .sidx sidecar restore into a new table (identity is re-bound under the same key, sealed blocks and sealed sidecar re-sealed), and the wrong key fails closed \| test: ch_complete_backup::a_part_plus_sidecar_backup_restores_into_a_new_table_and_prunes; a_truncated_or_corrupt_backup_is_refused_and_leaves_no_partial_table; an_encrypted_backup_restores_with_its_key_and_the_wrong_key_fails_closed |
| CH-OPS-005 | OPS | W1 | Configuration validation | Unknown setting refused \| test: ch_core_gate |
| CH-OPS-006 | OPS | W1 | On-disk format versioning | Refuse incompatible \| test: ch_core_insert |
| CH-OPS-007 | OPS | W1 | Health/readiness | Health/readiness is a live `NodeHealth` view: `system.metrics` publishes Ready/ReadonlyNode/ReplicationPaused/DiskLow/EncryptedTables, `system.events` counts WriteRefused/MergesPaused, and a paused merge/replication scheduler is visible without pretending to run \| test: ch_core_wire; ch_complete_operability::degraded_modes_refuse_writes_and_are_visible_in_health_metrics_and_events; runbook_hooks_require_authorization_and_pause_the_real_schedulers |
| CH-OPS-008 | OPS | W2 | Degraded modes | ReadOnly/ReplicationPaused/DiskLow are explicit modes: writes refuse `164 READONLY`/`243 NOT_ENOUGH_SPACE` before acknowledgement, reads keep serving, a paused merge returns no merge and a paused puller stops replicating, and readiness drops for write-stopping modes but not for a paused puller \| test: ch_complete_operability::degraded_modes_refuse_writes_and_are_visible_in_health_metrics_and_events |
| CH-OPS-009 | OPS | W2 | Documented limits | Result rows, node/namespace concurrency, admitted memory and index_granularity are documented settings read from the enforced constants; part-size, JSON-depth and dictionary-size limits are declared deviations (no such cap/type in this build) \| test: ch_analytics_settings::enforced_admission_limits_are_documented_and_observable; system_settings_show_the_session_value |
| CH-OPS-010 | OPS | W0 | Error taxonomy | Each surface maps to a ClickHouse code plus a stable name: 164 READONLY, 243 NOT_ENOUGH_SPACE, 497 ACCESS_DENIED, 48 part_encryption, 1000 decryption_unavailable and 57 table_already_exists are asserted from the executed path, and a refusal names only the object, never the statement \| test: ch_complete_errors::each_refusal_has_its_code_and_name_and_names_only_the_object; refused_ddl_is_audited_as_a_denial |
| CH-OPS-011 | OPS | W7 | Operational controls | Runbook hooks (drain, cancel-all, pause/resume merges and replication) are callable only through a RunbookAuthorization issued by authorize_runbook; a non-operator is `497`, every call is audited, drain really flushes the memtable and a paused scheduler really stops \| test: ch_complete_operability::runbook_hooks_require_authorization_and_pause_the_real_schedulers |
| CH-OPS-015 | OPS | W7 | 017-024 non-regression | The `ch-complete` profile folds `complete-product`, so the pre-existing `017`-`024` suites run in the same twice-repeated gate; the final W7 runs are recorded in docs/milestones/009-full-product.md \| test: ch_complete_gate::t222_the_w7_advance_and_the_compatibility_report_agree |
| CH-OPS-016 | OPS | W7 | First binary non-regression | First-binary non-regression is the `check-w1-gate.sh` run plus the default-feature workspace test recorded in docs/milestones/009-full-product.md; no W7 change touches the first-binary handler matrix \| test: ch_complete_gate::t221_ledger_records_ch_complete_and_the_honest_residuals |
| CH-OPS-017 | OPS | W7 | Handler-absent fence | Handler-absent fence stays green with `ch-*` off: the default-feature workspace run executes the handlers_absent suites while the ClickHouse feature chain is unlinked, and the W7 gate proves the ledger records both profiles \| test: ch_complete_gate::t221_ledger_records_ch_complete_and_the_honest_residuals |
| CH-OPS-019 | OPS | W7 | Performance method/results | A reproducible method and recorded result exist: a fixed 36000-row/4-part/8-granule workload, six queries, deterministic counters plus an FNV-1a fingerprint, replayed twice and pinned in docs/clickhouse-performance.md; wall clock is a labelled non-gating observation \| test: ch_complete_perf::t214_*; ch_complete_gate::t222_the_w7_advance_and_the_compatibility_report_agree |
| CH-PROTO-001 | PROTO | W1 | Native handshake/Hello | Existing smoke path extended \| test: ch_core_wire |
| CH-PROTO-002 | PROTO | W1 | Native query packet | test: ch_core_wire |
| CH-PROTO-003 | PROTO | W1 | Native data blocks | test: ch_core_wire |
| CH-PROTO-009 | PROTO | W1 | HTTP query parameters | test: ch_core_wire |
| CH-PROTO-010 | PROTO | W3 | HTTP formats and streaming | HTTP carries INSERT ... FORMAT in ?query= with the rows in the body; XML/MsgPack stream both ways and per-block errors name block/row/column \| test: ch_types_formats (5/5) |
| CH-PROTO-013 | PROTO | W1 | Auth and TLS | No shadow auth store \| test: ch_core_wire |
| CH-PROTO-014 | PROTO | W2 | Prepared/parameter binding | Parameter binding before name resolution; no SQL concatenation \| test: ch_analytics_params::typed_parameters_resolve_to_the_supplied_values |
| CH-REPL-001 | REPL | W4 | Product-native replicated semantics | Product-native replication: declaration, queue and transfer never touch Keeper; system.zookeeper stays a named 48 and no ZooKeeper client is linked \| test: ch_cluster_replicated_ddl; ch_cluster_queue; ch_cluster_system::system_zookeeper_stays_not_implemented_48 |
| CH-REPL-002 | REPL | W4 | Replica discovery via membership | Replica identity resolves through live membership; an unknown replica and a member without topology are refused \| test: ch_cluster_replicated_ddl::unknown_replica_and_member_without_topology_are_refused |
| CH-REPL-003 | REPL | W4 | Part replication | Part transfer is checksummed and resumable: a corrupted footer/block/digest is refused before publish and an interrupted transfer resumes to a byte-identical part \| test: ch_cluster_part_transfer::corrupted_footer_block_and_digest_are_refused_before_publish; ch_cluster_part_transfer::interrupted_transfer_resumes_to_the_identical_part |
| CH-REPL-004 | REPL | W4 | Replication queue durability | An append-only fsynced queue journal per group survives restart, ignores only a torn final line, and a complete tombstone stops a repeat \| test: ch_cluster_queue::pending_queue_entry_survives_a_restart |
| CH-REPL-005 | REPL | W4 | Replica lag reporting | Lag is committed-applied and never reported as current; a failed pull renders a real GET_PART row with num_tries and last exception \| test: ch_cluster_queue::queue_reports_pending_rows_and_lag_until_catch_up |
| CH-REPL-006 | REPL | W4 | Replica catch-up/recovery | Catch-up is one explicit replication_tick (startup runs replication_startup); quorum reads wait for the group position or refuse 159 instead of serving stale \| test: ch_cluster_queue; ch_cluster_consistency::quorum_waits_pulls_and_serves_the_committed_rows |
| CH-REPL-008 | REPL | W4 | Replicated DDL | A replicated declaration targets every ready replica of every shard; apply_local clears on_cluster so a shard never re-fans out \| test: ch_cluster_on_cluster::every_on_cluster_ddl_form_applies_on_every_shard; ch_cluster_on_cluster::a_shard_clears_on_cluster_instead_of_refanning_out |
| CH-REPL-009 | REPL | W4 | Read consistency levels | local and current_replica serve the applied state; quorum maps to the product quorum; select_sequential_consistency 0, 1 and 2 map to local/quorum/36 \| test: ch_cluster_consistency (6/6) |
| CH-REPL-010 | REPL | W4 | Replica health state | Health is live control-plane member status in system.replicas (is_leader, is_readonly, absolute_delay, active_replicas); a draining replica refuses its own write 159 \| test: ch_cluster_failover::non_ready_member_never_acknowledges_and_reads_fail_over |
| CH-REPL-011 | REPL | W4 | Failover/promotion | A behind replica restarted after a new part catches up with byte-identical parts; split-brain is named, never last-writer-wins \| test: ch_cluster_failover::recovered_replica_catches_up_without_overwriting |
| CH-REPL-012 | REPL | W4 | Conflict resolution | Conflicts are refused by name: replica_identity_conflict, replica_part_conflict, replica_epoch_conflict, and the stored part is unchanged \| test: ch_cluster_failover::foreign_node_publish_is_refused; ch_cluster_failover::conflicting_part_identity_is_refused; ch_cluster_failover::stale_epoch_publish_is_refused |
| CH-REPL-013 | REPL | W4 | Part transfer table/partition binding | The receiver verifies table_id, part name, schema_version, partition_id, seq, level and row count before publishing; a resume after a source change is refused \| test: ch_cluster_part_transfer::identity_and_schema_mismatches_are_refused_by_name; ch_cluster_part_transfer::resume_after_a_source_change_is_refused |
| CH-REPL-015 | REPL | W4 | ReplicatedMergeTree path validation | Path conflicts are 36 BAD_ARGUMENTS naming the conflict: same path for another table, duplicate replica, malformed path or macro \| test: ch_cluster_replicated_ddl::same_path_for_another_table_is_refused; ch_cluster_replicated_ddl::duplicate_replica_bound_to_another_node_is_refused; ch_cluster_replicated_ddl::malformed_paths_and_macros_are_refused_by_name |
| CH-REPL-016 | REPL | W4 | Replica name mapping | Replica name mapping is validated against live membership; an unknown replica name is refused \| test: ch_cluster_replicated_ddl::unknown_replica_and_member_without_topology_are_refused |
| CH-SEC-001 | SEC | W1 | Tenant namespace isolation | All objects scoped \| test: ch_core_wire |
| CH-SEC-002 | SEC | W1 | RBAC on SELECT/INSERT/DDL | test: ch_core_wire |
| CH-SEC-008 | SEC | W4 | Authorization propagation to shards | Principal namespace and grant bits are forwarded; a missing or narrower grant is 497 before the shard executes and grant bits are never widened \| test: ch_cluster_remote_read::principal_namespace_and_grants_are_forwarded; ch_cluster_remote_read::missing_read_grant_is_refused_before_execution; ch_cluster_remote_read::exact_grant_bits_are_never_widened |
| CH-SEC-016 | SEC | W1 | Secret hygiene | No secrets in logs/system/logs; W7 adds credential redaction (key=value, IDENTIFIED BY, URI user-info) before a statement is stored in system.query_log/system.processes, leaving the executed SQL intact \| test: ch_core_wire; ch_complete_errors::credential_values_never_reach_the_query_log |
| CH-SEC-017 | SEC | W7 | Audit events | One bounded in-memory AuditLog with closed fields time/principal/action/object/decision: DDL allow/deny, refusal outcomes and dictionary access are recorded and no record carries SQL text or a value. The log is not durable across restart and no grant table exists (system.grants/users/roles stay `48`) \| test: ch_complete_errors::refused_ddl_is_audited_as_a_denial; dictionary_reads_are_audited_by_object |
| CH-SEC-018 | SEC | W1 | Cross-tenant metadata non-leak | No existence/schema/row count \| test: ch_core_wire |
| CH-SQL-001 | SQL | W1 | SELECT core (projection, FROM, aliases) | Replaces starts_with classifier in handler-clickhouse/src/sql.rs \| test: ch_core_select |
| CH-SQL-002 | SQL | W2 | WHERE predicate | Predicate pushdown through Filter into the scan prune \| test: ch_analytics_optimizer::predicate_pushdown_feeds_the_prune |
| CH-SQL-003 | SQL | W2 | PREWHERE | PREWHERE evaluates before WHERE, alone and with a WHERE \| test: ch_analytics_prewhere_array::prewhere_runs_before_where |
| CH-SQL-004 | SQL | W2 | GROUP BY | Hash GROUP BY over composite and string keys \| test: ch_analytics_aggregate::aggregate_functions_produce_real_group_values |
| CH-SQL-005 | SQL | W2 | GROUP BY ROLLUP/CUBE/TOTALS | ROLLUP prefix groups, every CUBE subset and WITH TOTALS \| test: ch_analytics_select::rollup_emits_prefix_groups_and_the_total; cube_emits_every_key_subset_once; totals_adds_one_grand_total_row |
| CH-SQL-006 | SQL | W2 | HAVING | HAVING filters finished group values \| test: ch_analytics_aggregate::aggregate_if_combinators_and_having |
| CH-SQL-007 | SQL | W2 | ORDER BY (ASC/DESC/NULLS) | ORDER BY expressions, ordinals, aliases and stable ties \| test: ch_analytics_sort::order_by_limit_and_offset_are_exact; ch_analytics_select::order_by_expression_uses_a_hidden_key |
| CH-SQL-008 | SQL | W2 | LIMIT / OFFSET | LIMIT/OFFSET exact over sorted and unsorted input \| test: ch_analytics_sort::order_by_limit_and_offset_are_exact |
| CH-SQL-009 | SQL | W2 | DISTINCT | DISTINCT keeps one row per projected value \| test: ch_analytics_select::distinct_keeps_one_row_per_projected_value |
| CH-SQL-010 | SQL | W2 | SAMPLE BY | SAMPLE BY fraction is a deterministic subset of the declared key \| test: ch_analytics_select::sample_by_fraction_returns_a_deterministic_subset |
| CH-SQL-011 | SQL | W2 | FINAL | FINAL reads the engine final state in table order \| test: ch_analytics_select::final_state_sorts_rows_in_table_order; ch_analytics_engines::replacing_merge_tree_deduplicates_by_version_for_final_and_merge |
| CH-SQL-012 | SQL | W2 | INNER JOIN | INNER hash join \| test: ch_analytics_join::inner_join_returns_matching_pairs |
| CH-SQL-013 | SQL | W2 | LEFT/RIGHT/FULL JOIN | LEFT/RIGHT/FULL outer joins emit ClickHouse defaults \| test: ch_analytics_join::outer_joins_emit_clickhouse_defaults |
| CH-SQL-014 | SQL | W2 | CROSS/SEMI/ANTI JOIN | CROSS product, SEMI and ANTI filtering \| test: ch_analytics_join::cross_join_is_the_full_product; semi_and_anti_joins_filter_the_left_side |
| CH-SQL-015 | SQL | W2 | ASOF JOIN | ASOF picks the nearest preceding row \| test: ch_analytics_join::asof_join_picks_the_nearest_preceding_row |
| CH-SQL-017 | SQL | W2 | ARRAY JOIN | ARRAY JOIN expands rows with ClickHouse multiplicity and alias scope over the declared Array/Nested tree \| test: ch_types_composite::array_join_matches_the_nested_representation |
| CH-SQL-018 | SQL | W2 | WITH CTE | CTE inlined as a derived source; recursive CTE refused by name \| test: ch_analytics_setop::cte_is_inlined_as_a_derived_source; recursive_cte_is_refused_by_name |
| CH-SQL-019 | SQL | W2 | Scalar subquery | Scalar subquery evaluated once; multi-row scalar refused \| test: ch_analytics_subquery::scalar_subquery_is_evaluated_once; multi_row_scalar_subquery_is_refused |
| CH-SQL-020 | SQL | W2 | IN / EXISTS subquery | IN/NOT IN become semi/anti joins; EXISTS/NOT EXISTS are predicates \| test: ch_analytics_subquery::in_and_not_in_become_semi_and_anti_joins; exists_and_not_exists_are_constant_predicates |
| CH-SQL-021 | SQL | W2 | UNION ALL / DISTINCT | UNION ALL keeps every row; UNION deduplicates; width mismatch refused \| test: ch_analytics_setop::union_all_keeps_every_row; union_deduplicates_rows; union_arm_width_mismatch_is_refused |
| CH-SQL-022 | SQL | W2 | Window functions | Window functions with PARTITION BY/ORDER BY and frames \| test: ch_analytics_window::row_number_partitions_and_orders_independently |
| CH-SQL-023 | SQL | W1 | INSERT ... VALUES | Per-block atomicity \| test: ch_core_insert |
| CH-SQL-025 | SQL | W3 | INSERT ... FORMAT | Only XML and MsgPack payloads are decoded; CSV/TSV/RowBinary/Native/JSONEachRow input is refused 48 before the payload, and the native protocol refuses an out-of-band INSERT payload. A bad row in a later block is 27 naming block/row/column while earlier blocks stay durable \| test: ch_types_formats::bad_row_in_second_block_keeps_the_durable_prefix |
| CH-SQL-027 | SQL | W1 | CREATE TABLE | catalog_exec create_table is legacy-only \| test: ch_core_ddl |
| CH-SQL-028 | SQL | W5 | CREATE VIEW | CREATE VIEW / CREATE OR REPLACE VIEW store and swap the definition durably on one identity; a plain re-CREATE is `57`, a write to a view is `48` by name \| test: ch_surface_view::view_expands_through_the_planner_and_nests; create_or_replace_view_reuses_identity_and_swaps_the_definition; writes_to_a_view_are_refused_by_name; ch_surface_lifecycle::a_view_drops_and_renames_durably |
| CH-SQL-029 | SQL | W5 | CREATE MATERIALIZED VIEW | CREATE MATERIALIZED VIEW ... TO target AS SELECT is DDL on the common catalog path; ENGINE, a missing TO, OR REPLACE and source=target are `48` by name, and REFRESH EVERY is the refreshable form \| test: ch_surface_mv_trigger::insert_triggers_the_shared_planner_and_writes_the_target; unsupported_materialized_view_forms_are_refused_by_name; ch_surface_mv_refresh::refresh_replaces_the_target_and_records_durable_status |
| CH-SQL-030 | SQL | W5 | CREATE DICTIONARY | CREATE DICTIONARY validates source/layout/key/attributes/lifetime against the live catalog, refuses an unsupported source, layout or key type by name, and a duplicate CREATE is `57` (IF NOT EXISTS is idempotent) \| test: ch_surface_dictionary_ddl::dictionary_ddl_stores_the_definition_and_loads_the_source; unsupported_sources_and_layouts_are_refused_by_name; key_and_attributes_are_validated_against_the_source; duplicate_create_is_57_and_if_not_exists_is_idempotent |
| CH-SQL-031 | SQL | W5 | CREATE INDEX (data skipping) | `CREATE INDEX` stores a per-part skip sidecar for the five consulted types and refuses an unconsulted type by name \| test: ch_surface_skipping::an_unconsulted_type_is_refused_by_name_and_nothing_is_declared; a_duplicate_index_name_is_refused_and_if_not_exists_is_idempotent |
| CH-SQL-033 | SQL | W2 | ALTER TABLE columns | ALTER ... MODIFY [COLUMN] rewrites non-empty data durably (orphan parts, AlterSchema WAL record, atomic manifest swap); an out-of-range value is 69, an unconvertible pair 53 at bind; DEFAULT/AFTER/FIRST and multi-command ALTER stay 48 \| test: ch_types_alter (8/8 under ch-types,ch-failpoints) |
| CH-SQL-035 | SQL | W2 | ALTER partition operations | DETACH/ATTACH/DROP/MOVE/REPLACE/FETCH partition over real manifests \| test: ch_analytics_partitions::detach_then_attach_round_trips_a_partition_across_a_restart; drop_partition_removes_only_the_named_partition; drop_partition_survives_restart; drop_partition_under_a_live_reader_is_consistent; drop_partition_of_a_missing_partition_refuses_36; move_partition_between_tables_survives_restart; replace_partition_copies_source_and_keeps_the_source; fetch_partition_copies_into_an_empty_destination |
| CH-SQL-037 | SQL | W2 | RENAME / EXCHANGE TABLES | RENAME/EXCHANGE are one catalog swap and survive restart \| test: ch_analytics_ddl_atomic::rename_table_is_one_catalog_swap_and_survives_restart; exchange_tables_swaps_names_and_survives_restart |
| CH-SQL-038 | SQL | W2 | DESCRIBE / SHOW / EXISTS | DESCRIBE/SHOW/EXISTS over live catalog state, exact column shapes \| test: ch_analytics_describe::describe_and_show_columns_return_the_clickhouse_shape |
| CH-SQL-039 | SQL | W2 | EXPLAIN AST/SYNTAX/PLAN/PIPELINE/ESTIMATE | EXPLAIN renders the executed physical plan and its real profile \| test: ch_analytics_explain::explain_plan_describes_the_executed_plan |
| CH-SQL-040 | SQL | W2 | SET / SETTINGS | Session/statement SETTINGS precedence; unknown key 36; refused value not clamped \| test: ch_analytics_settings::session_set_applies_and_statement_settings_win; unknown_set_key_is_36_and_sets_nothing; refused_values_are_36_and_never_clamped |
| CH-SQL-041 | SQL | W4 | ON CLUSTER DDL | ON CLUSTER is lowered once to DdlNode::on_cluster; the coordinator sends one MSG_DISTRIBUTED_DDL=45 frame per target and records the per-shard outcome \| test: ch_cluster_on_cluster (9/9) |
| CH-SQL-042 | SQL | W2 | Parameterized queries {name:Type} | `{name:Type}` binding through parse/bind/plan with type validation \| test: ch_analytics_params::typed_parameters_resolve_to_the_supplied_values |
| CH-SQL-044 | SQL | W2 | Multi-statement requests | Multi-statement batches execute in order and stop on error \| test: ch_analytics_batch::batch_executes_in_order_with_one_reply_per_statement; failure_stops_the_batch_and_skips_later_statements |
| CH-SQL-046 | SQL | W2 | TRUNCATE TABLE | Split from CH-SQL-036 (plan Risk #5); DROP TABLE stays W1 \| test: ch_analytics_ddl_atomic::truncate_table_empties_rows_parts_and_survives_restart; truncate_if_exists_missing_is_a_noop_and_plain_missing_refuses; truncate_under_concurrent_merge_is_empty_and_durable; truncate_under_concurrent_mutation_is_empty_and_durable |
| CH-STORAGE-001 | STORAGE | W1 | Immutable parts | No in-place edit \| test: ch_core_insert |
| CH-STORAGE-002 | STORAGE | W1 | Granules and marks | Per-granule offset/sizes \| test: ch_core_insert |
| CH-STORAGE-003 | STORAGE | W1 | One block per column chunk per granule | Not the 4-column SSB1 payload \| test: ch_core_insert |
| CH-STORAGE-004 | STORAGE | W1 | Sparse primary index | Arbitrary PK tuple \| test: ch_core_insert |
| CH-STORAGE-005 | STORAGE | W1 | Per-column min/max for pruning | Nullable/NaN handling \| test: ch_core_insert |
| CH-STORAGE-006 | STORAGE | W1 | Manifest and atomic publication | Reuse write-then-swap pattern \| test: ch_core_insert |
| CH-STORAGE-007 | STORAGE | W1 | WAL-backed insert | Ack only after durable \| test: ch_core_insert |
| CH-STORAGE-008 | STORAGE | W1 | Bounded write buffer / memtable | Backpressure on full \| test: ch_core_insert |
| CH-STORAGE-010 | STORAGE | W1 | Merge policy (levels/part count) | Documented policy runs in the shipped node: lifecycle::open_columnar starts the T082 scheduler and drains it with the node; five product-path INSERTs produce a level-1 part plus MergeParts rows and every row survives \| test: ch_storage_merge_policy |
| CH-STORAGE-011 | STORAGE | W1 | Merge scheduling and restart safety | Cancellable, durable \| test: ch_core_insert |
| CH-STORAGE-012 | STORAGE | W1 | Merge crash safety (no duplicate/torn) | Orphans GC'd on boot \| test: ch_core_insert |
| CH-STORAGE-013 | STORAGE | W1 | Plain MergeTree merge (no dedup) | Must not reuse ts (series,ts) dedup \| test: ch_core_insert |
| CH-STORAGE-014 | STORAGE | W1 | Partition key metadata and pruning | Arbitrary expression/tuple \| test: ch_core_insert |
| CH-STORAGE-015 | STORAGE | W5 | Data skipping: minmax | `minmax` granules prune an absent equality and never a present one \| test: ch_surface_skipping::every_consulted_type_prunes_an_absent_equality_and_never_a_present_one |
| CH-STORAGE-016 | STORAGE | W5 | Data skipping: set | `set` granules prune an absent equality and never a present one \| test: ch_surface_skipping::every_consulted_type_prunes_an_absent_equality_and_never_a_present_one |
| CH-STORAGE-017 | STORAGE | W5 | Data skipping: bloom_filter | `bloom_filter(fp)` granules prune an absent equality and never a present one \| test: ch_surface_skipping::every_consulted_type_prunes_an_absent_equality_and_never_a_present_one |
| CH-STORAGE-018 | STORAGE | W5 | Data skipping: tokenbf_v1 | `tokenbf_v1` granules prune an absent equality and never a present one; non-string columns refused `48` \| test: ch_surface_skipping::every_consulted_type_prunes_an_absent_equality_and_never_a_present_one; a_text_index_on_a_non_string_column_is_refused |
| CH-STORAGE-019 | STORAGE | W5 | Data skipping: ngrambf_v1 | `ngrambf_v1` granules prune an absent equality and never a present one; the encoded key terminator is decoded before tokenizing \| test: ch_surface_skipping::every_consulted_type_prunes_an_absent_equality_and_never_a_present_one; ch_surface_skipping::an_index_survives_a_restart_and_a_later_insert |
| CH-STORAGE-021 | STORAGE | W2 | TTL delete | TTL delete against the declared time column/timezone; input unlink deferred \| test: ch_analytics_ttl::ttl_delete_removes_expired_rows_and_defers_input_unlink |
| CH-STORAGE-022 | STORAGE | W2 | TTL recompress | TTL recompress rewrites once with the declared codec \| test: ch_analytics_ttl::ttl_recompress_rewrites_once_with_the_declared_codec |
| CH-STORAGE-023 | STORAGE | W2 | TTL move to volume/disk | TTL move-to-volume relocates without losing rows \| test: ch_analytics_ttl::ttl_move_to_volume_relocates_without_losing_rows |
| CH-STORAGE-024 | STORAGE | W2 | Mutations | Durable, resumable UPDATE/DELETE with real part-level progress \| test: ch_analytics_mutations::update_and_delete_are_durable_and_never_double_applied |
| CH-STORAGE-025 | STORAGE | W2 | Mutation idempotency | Command identity prevents double apply across restart \| test: ch_analytics_mutations::update_and_delete_are_durable_and_never_double_applied |
| CH-STORAGE-026 | STORAGE | W1 | Part checksums and quarantine | Bad part never served \| test: ch_core_insert |
| CH-STORAGE-027 | STORAGE | W3 | Per-column compression codecs | One normalized chain (NONE/LZ4/ZSTD 1..=11/Snappy plus Delta/DoubleDelta/Gorilla/T64 in declaration order) recorded per block and honoured after MODIFY COLUMN; LZ4HC and unknown names are 48. Transforms are length-preserving byte wrappers, not ClickHouse's bitstream codecs, and T64 needs a 2–8-byte column \| test: ch_types_codecs (6/6) |
| CH-STORAGE-028 | STORAGE | W7 | Encryption at rest | AES-256-GCM is real per-part encryption: every SSB1 block payload is sealed with AAD table_id+len(part_name)+part_name+granule+column, the part header sets flags.encrypted, and a sealed .sidx sidecar never rests in cleartext. A node without a cipher refuses the definition as `48 part_encryption` and a keyless read as `1000 decryption_unavailable`, a wrong key fails closed (`decryption_failed`) and the correct key still reads (no silent rotation). Boundary: the part's navigation metadata (per-granule min/max summaries and the sorting-key index) stays cleartext because `contracts/part-format.md` §11 seals blocks only and W7 takes no format bump; `ch_complete_backup::an_encrypted_part_seals_the_block_payload_and_the_sidecar` pins that boundary \| test: ch_complete_operability::health_counts_encrypted_tables_and_a_no_cipher_node_refuses_the_definition; ch_complete_backup::an_encrypted_backup_restores_with_its_key_and_the_wrong_key_fails_closed |
| CH-STORAGE-029 | STORAGE | W1 | Orphan part GC / cleanup | Never delete live/pinned part \| test: ch_core_insert |
| CH-STORAGE-030 | STORAGE | W2 | DETACH / ATTACH partition | DETACH/ATTACH round-trips a partition across restart \| test: ch_analytics_partitions::detach_then_attach_round_trips_a_partition_across_a_restart |
| CH-STORAGE-031 | STORAGE | W2 | MOVE / REPLACE partition | MOVE/REPLACE partition has real manifest and durability semantics \| test: ch_analytics_partitions::move_partition_between_tables_survives_restart; replace_partition_copies_source_and_keeps_the_source |
| CH-STORAGE-033 | STORAGE | W4 | Part transfer integrity | MSG_PART_TRANSFER=43/ACK=44 with footer CRC, per-block CRC, whole-part digest and table_id/schema_version/partition/seq/level binding; corruption or identity mismatch publishes nothing \| test: ch_cluster_part_transfer (6/6) |
| CH-STORAGE-034 | STORAGE | W1 | Free-space and write admission | Disk-full named error \| test: ch_core_wire |
| CH-SYSTEM-001 | SYSTEM | W2 | system.databases | Live per-tenant `system.databases` row from the catalog; a dropped table leaves no row \| test: ch_surface_system::databases_and_parts_columns_describe_live_state; ch_surface_refusals::a_table_with_no_backing_state_has_no_row |
| CH-SYSTEM-002 | SYSTEM | W1 | system.tables | test: ch_core_system |
| CH-SYSTEM-003 | SYSTEM | W1 | system.columns | test: ch_core_system |
| CH-SYSTEM-004 | SYSTEM | W1 | system.parts | test: ch_core_system |
| CH-SYSTEM-005 | SYSTEM | W2 | system.parts_columns | One `system.parts_columns` row per stored column per part with real bytes; a table with no part contributes none \| test: ch_surface_system::databases_and_parts_columns_describe_live_state |
| CH-SYSTEM-006 | SYSTEM | W1 | system.merges | Promoted W2→W1 (plan Risk #5): `system.merges` reports a real row while a merge runs \| test: ch_core_system |
| CH-SYSTEM-007 | SYSTEM | W2 | system.mutations | system.mutations reports real is_done/parts_to_do/command \| test: ch_analytics_mutations::update_and_delete_are_durable_and_never_double_applied |
| CH-SYSTEM-008 | SYSTEM | W4 | system.replicas | system.replicas is built from live control-plane state with exact columns and types, filtered per session namespace \| test: ch_cluster_system::cluster_system_tables_have_exact_columns_and_types; ch_cluster_system::cluster_system_tables_report_live_state; ch_cluster_failover |
| CH-SYSTEM-009 | SYSTEM | W4 | system.replication_queue | system.replication_queue renders real pending rows (source_replica, num_tries, last_exception) and is filtered per namespace \| test: ch_cluster_system::cluster_system_tables_report_live_state; ch_cluster_system::rows_are_filtered_per_session_namespace_for_two_tenants; ch_cluster_queue |
| CH-SYSTEM-010 | SYSTEM | W4 | system.distributed_ddl_queue | system.distributed_ddl_queue reports queued, active, finished or failed per target from the durable task log \| test: ch_cluster_system::cluster_system_tables_have_exact_columns_and_types; ch_cluster_on_cluster (9/9) |
| CH-SYSTEM-011 | SYSTEM | W2 | system.processes | system.processes is the live statement row \| test: ch_analytics_system_logs::successful_statement_lands_once_in_query_log_and_processes_end |
| CH-SYSTEM-012 | SYSTEM | W2 | system.query_log | system.query_log records one finish/exception row per statement; restart loss documented \| test: ch_analytics_system_logs::successful_statement_lands_once_in_query_log_and_processes_end; failed_statement_records_the_real_exception_code |
| CH-SYSTEM-013 | SYSTEM | W2 | system.part_log | system.part_log records new/merge/remove with real metadata \| test: ch_analytics_system_logs::part_log_records_new_merge_and_remove_with_real_metadata |
| CH-SYSTEM-014 | SYSTEM | W2 | system.metrics | Live per-tenant counters (Tables/Parts/Rows) from the engine registry \| test: ch_surface_system::metrics_events_and_asynchronous_metrics_are_live_counters; every_system_row_is_filtered_per_tenant |
| CH-SYSTEM-015 | SYSTEM | W2 | system.events | Live per-tenant counters (InsertedRows/Query), never a fabricated row \| test: ch_surface_system::metrics_events_and_asynchronous_metrics_are_live_counters |
| CH-SYSTEM-016 | SYSTEM | W2 | system.asynchronous_metrics | Live per-tenant async metrics (NumberOfTables/NumberOfParts/TotalBytes/TotalRows) \| test: ch_surface_system::metrics_events_and_asynchronous_metrics_are_live_counters |
| CH-SYSTEM-017 | SYSTEM | W2 | system.settings | system.settings exposes the documented and effective value \| test: ch_analytics_settings::system_settings_show_the_session_value |
| CH-SYSTEM-018 | SYSTEM | W4 | system.clusters | system.clusters is live cluster-scoped metadata (hosts/shards), identical for two tenants and naming no tenant object \| test: ch_cluster_system::cluster_system_tables_report_live_state; ch_cluster_system::rows_are_filtered_per_session_namespace_for_two_tenants |
| CH-SYSTEM-019 | SYSTEM | W5 | system.dictionaries | system.dictionaries reports one live row per dictionary in the tenant with name/status/key_names/attribute_names/source/layout/lifetime_min/lifetime_max/element_count; last_success_time, last_attempt_time and last_exception follow a reload or a failure \| test: ch_surface_dictionary_ddl::dictionary_ddl_stores_the_definition_and_loads_the_source; ch_surface_dict_refresh::system_reload_refreshes_data_and_status; failed_refresh_keeps_last_success_and_never_reports_fresh |
| CH-SYSTEM-020 | SYSTEM | W3 | system.functions | system.functions is rendered from the one registry: one row per function/alias with alias_to, so an absent function cannot appear \| test: ch_types_functions::system_functions_lists_exactly_the_registry |
| CH-SYSTEM-021 | SYSTEM | W5 | system.data_skipping_indices | Only a declared index has a row, with real part/byte metadata \| test: ch_surface_system::data_skipping_indices_lists_only_declared_indexes; ch_surface_skipping::a_declared_index_is_listed_with_real_part_metadata |
| CH-SYSTEM-024 | SYSTEM | W0 | Unbacked table omission | A dropped table omits its `system.tables`/`system.parts_columns`/`system.databases` rows \| test: ch_surface_refusals::a_table_with_no_backing_state_has_no_row |
| CH-TYPES-001 | TYPES | W3 | Int8/Int16/Int32/Int64 | Signed 8/16/32/64-bit integers round-trip through parts, compare/sort by value and survive every implemented format \| test: ch_core_insert; ch_core_formats |
| CH-TYPES-002 | TYPES | W3 | Int128/Int256 | Int128/Int256 store their full two's-complement range with canonical text, Native and RowBinary wire forms \| test: ch_types_scalar::every_w3_scalar_round_trips_with_the_exact_type |
| CH-TYPES-003 | TYPES | W3 | UInt8/16/32/64 | Unsigned 8/16/32/64-bit integers round-trip through parts and formats; the W3 sweep re-reads UInt64 beside the wide domains \| test: ch_core_insert; ch_core_formats |
| CH-TYPES-004 | TYPES | W3 | UInt128/UInt256 | UInt128/UInt256 store their full range with canonical text, Native and RowBinary forms \| test: ch_types_scalar::every_w3_scalar_round_trips_with_the_exact_type |
| CH-TYPES-005 | TYPES | W3 | Float32/Float64 | Float32 keeps its 32-bit domain and value; Float64 keeps the existing kernel. NaN/Inf handling is not separately gated (no differential run) \| test: ch_types_scalar::every_w3_scalar_round_trips_with_the_exact_type |
| CH-TYPES-006 | TYPES | W3 | Decimal(P,S) | Decimal32/64/128/256 enforce precision/scale on write and arithmetic; overflow is a named 36, never truncation \| test: ch_types_decimal (4/4) |
| CH-TYPES-007 | TYPES | W1 | String | test: ch_core_formats |
| CH-TYPES-008 | TYPES | W3 | FixedString(N) | FixedString(N) validates 1..=65535, pads with zero bytes and round-trips through parts and formats \| test: ch_core_insert; ch_core_formats; ch_types_parser::invalid_type_arguments_are_named_errors |
| CH-TYPES-009 | TYPES | W3 | Bool | Bool stores a real boolean domain and round-trips as true/false text \| test: ch_types_scalar::every_w3_scalar_round_trips_with_the_exact_type |
| CH-TYPES-010 | TYPES | W3 | UUID | UUID stores the 128-bit value and round-trips in canonical 8-4-4-4-12 text \| test: ch_types_scalar::every_w3_scalar_round_trips_with_the_exact_type |
| CH-TYPES-011 | TYPES | W3 | Date | Date stores a day count and round-trips through parts/formats; toDate returns Date \| test: ch_core_formats; ch_types_functions::scalar_families_return_their_declared_type |
| CH-TYPES-012 | TYPES | W3 | Date32 | Date32 stores a signed day count (1969-12-31 included) \| test: ch_types_datetime::date32_round_trips_signed_days |
| CH-TYPES-013 | TYPES | W3 | DateTime | DateTime stores a UTC instant; timezone metadata affects text output only. Named IANA zones are refused 36; UTC/Etc/UTC and fixed ±HH:MM are accepted \| test: ch_core_insert; ch_types_datetime::unknown_timezone_is_refused_and_fixed_offsets_accepted |
| CH-TYPES-014 | TYPES | W3 | DateTime64(p) | DateTime64(p) scales the fraction by p (0..=9), keeps the declared fixed offset and refuses excess digits instead of rounding \| test: ch_types_datetime::every_datetime64_precision_round_trips; excess_fraction_digits_are_refused_not_rounded |
| CH-TYPES-015 | TYPES | W3 | Enum8/Enum16 | Enum8/Enum16 preserve name/value pairs through write/read/ALTER and render the canonical name in text/JSON; an unknown name or value is refused \| test: ch_types_enum (4/4) |
| CH-TYPES-016 | TYPES | W3 | Nullable(T) | Nullable(T) carries a real per-column null bitmap through parts, merge, mutation, join, aggregate and every format; NULL is unknown in WHERE and never joins; nullable ORDER BY/PRIMARY KEY are refused by name \| test: ch_types_nullable (11/11) |
| CH-TYPES-017 | TYPES | W3 | LowCardinality(T) | LowCardinality(T) stores LCD1 dictionary+indexes with the 65 536 bound; an over-bound dictionary is refused 36 before publish; a block without LCD1 reads as the plain stream. Native degrades to the plain wire type \| test: ch_types_lowcardinality (7/7) |
| CH-TYPES-018 | TYPES | W3 | Array(T) | Array is a declared ValueDomain tree (depth 16) stored as count+values; parts, merge, reopen and Native/RowBinary/JSON/CSV/TSV round-trip \| test: ch_types_composite::composite_values_round_trip_through_parts; native_and_rowbinary_round_trip_composites |
| CH-TYPES-019 | TYPES | W3 | Tuple(T...) | Tuple stores positional fields with optional element names and spells exactly in DESCRIBE/system.columns \| test: ch_types_composite::describe_and_system_columns_spell_composites_exactly |
| CH-TYPES-020 | TYPES | W3 | Map(K,V) | Map stores key-sorted pairs and equality uses the key-sorted pair list \| test: ch_types_composite::map_equality_uses_key_sorted_pairs |
| CH-TYPES-021 | TYPES | W3 | Nested(...) | Nested is the named Array(Tuple) and ARRAY JOIN matches that representation \| test: ch_types_composite::array_join_matches_the_nested_representation |
| CH-TYPES-022 | TYPES | W3 | JSON (bounded) | JSON(max_dynamic_paths/max_dynamic_types/max_dynamic_depth) carries documents and typed paths through parts, merge, reopen and JSONEachRow; an over-bound path/type/depth is refused 36 naming the budget \| test: ch_types_json (5/5) |
| CH-TYPES-023 | TYPES | W3 | Variant (bounded) | Variant(T1, …) tags values against the declared type count and refuses an unlisted type \| test: ch_types_json::variant_and_dynamic_bounds_refuse_unlisted_values |
| CH-TYPES-024 | TYPES | W3 | Dynamic (bounded) | Dynamic(max_types) refuses a write exceeding its declared type count \| test: ch_types_json::variant_and_dynamic_bounds_refuse_unlisted_values |
| CH-TYPES-025 | TYPES | W3 | IPv4 / IPv6 | IPv4/IPv6 store their packed numeric value and round-trip canonical text \| test: ch_types_scalar::every_w3_scalar_round_trips_with_the_exact_type |
| CH-TYPES-026 | TYPES | W3 | AggregateFunction state | AggregateFunction states store the versioned AGGREGATE_STATE_CODEC_VERSION literal, merge through AggregatingMergeTree and survive reopen; -Merge/finalizeAggregation read them and a wrong-function state is refused 48 by name \| test: ch_types_aggstate (4/4) |
| CH-TYPES-027 | TYPES | W3 | SimpleAggregateFunction state | SimpleAggregateFunction spells exactly in DESCRIBE and merges as the plain result of its function \| test: ch_types_aggstate::state_types_spell_exactly; states_store_merge_and_finalize |
| CH-TYPES-028 | TYPES | W3 | Geo types (Point/Ring/Polygon/MultiPolygon) | Point/Ring/Polygon/MultiPolygon have real plain codecs, canonical text/JSON and independent Native/RowBinary readers \| test: ch_types_scalar::geo_types_round_trip_plain_text_native_rowbinary_and_json |
| CH-TYPES-029 | TYPES | W3 | Type conversion / CAST rules | One coerce rule table for comparison/IN/UNION/join/ALTER; CAST/::/toTypeName/accurateCast(+OrNull) keep the wire codes 69/36/53 \| test: ch_types_cast (3/3) |
| CH-TYPES-030 | TYPES | W3 | Type parsing and metadata spelling | One shared parser produces the exact ClickHouse spelling in DDL, CAST, DESCRIBE/system.columns and format selection \| test: ch_types_parser (9/9); ch_types_composite::describe_and_system_columns_spell_composites_exactly |
| CH-TYPES-032 | TYPES | W3 | Binary type layouts (Native/RowBinary) | Every W3 type has a real binary layout: independent Native/RowBinary readers decode scalars, composites, null maps, geo and the low-cardinality plain form \| test: ch_types_scalar; ch_types_composite::native_and_rowbinary_round_trip_composites; ch_types_nullable::formats_carry_null |
| CH-UI-001 | UI | W6 | Database inspection | gate ch_ui_catalog.rs: real system.databases, tenant scoped |
| CH-UI-002 | UI | W6 | Table inspection | gate ch_ui_catalog.rs: real system.tables, tenant scoped |
| CH-UI-003 | UI | W6 | Schema/column inspection | gate ch_ui_catalog.rs: real system.columns with declared type details |
| CH-UI-004 | UI | W6 | SQL editor with highlighting | gate ch_ui_editor.rs: real query text editor over the console shell |
| CH-UI-005 | UI | W6 | Schema-aware completion | gate ch_ui_catalog.rs + ch_ui_editor.rs: completion reads real system.* objects, bound 200 |
| CH-UI-006 | UI | W6 | Query execution | gate ch_ui_editor.rs: execution through execute_sql_async, same authz/admission as SQL |
| CH-UI-007 | UI | W6 | Query history | gate ch_ui_history.rs: system.query_log filtered to caller login and tenant |
| CH-UI-008 | UI | W6 | Plan/profile view | gate ch_ui_history.rs: EXPLAIN runs through the handler, entry carries recorded counters |
| CH-UI-009 | UI | W6 | Data browser paging | gate ch_ui_browse.rs: bounded real SELECT page |
| CH-UI-010 | UI | W6 | Data browser filter/sort | gate ch_ui_browse.rs: filter/sort/column selection compose one real SELECT |
| CH-UI-011 | UI | W6 | Insert/export | gate ch_ui_browse.rs: insert and export through the same gate, engine FormatKind only |
| CH-UI-012 | UI | W6 | Parts/partitions view | gate ch_ui_parts.rs: real system.parts and authorized DETACH/ATTACH/DROP PARTITION ID |
| CH-UI-013 | UI | W6 | Indexes/projections view | gate ch_ui_parts.rs: real system.data_skipping_indices, inspect only (no index DDL) |
| CH-UI-014 | UI | W6 | Views management | gate ch_ui_views_dicts.rs: real views list and DROP VIEW through SQL |
| CH-UI-015 | UI | W6 | Dictionaries view | gate ch_ui_views_dicts.rs: real system.dictionaries and SYSTEM RELOAD DICTIONARY through SQL |
| CH-UI-016 | UI | W6 | Cluster/shard/replica topology | gate ch_ui_operations.rs: real system.clusters on a two-node lab |
| CH-UI-017 | UI | W6 | Replication health/status | gate ch_ui_operations.rs: real system.replicas/replication_queue health and lag |
| CH-UI-018 | UI | W6 | Merges/mutations/resources | gate ch_ui_operations.rs: real merges/mutations/processes/metrics, authorized cancel |
| CH-UI-019 | UI | W6 | Settings/permissions | gate ch_ui_operations.rs + ch_ui_authz.rs: real system.settings and caller 014/tenancy rights |
| CH-UI-020 | UI | W6 | No placeholder panels | gate ch_ui_authz.rs: probe table equals CH_UI_PATHS, every route reaches the SQL gate, absent backend has no route |
| CH-VIEWS-001 | VIEWS | W5 | Normal VIEW | CREATE VIEW stores the query; every read re-parses and re-binds it against live descriptors through the one planner, and a view over a view nests \| test: ch_surface_view::view_expands_through_the_planner_and_nests |
| CH-VIEWS-002 | VIEWS | W5 | Materialized view insert trigger | INSERT into the single source executes the stored trigger over the source block and writes only the projected/filtered rows to the TO target, through the shared planner rather than a second engine \| test: ch_surface_mv_trigger::insert_triggers_the_shared_planner_and_writes_the_target |
| CH-VIEWS-003 | VIEWS | W5 | Refreshable materialized view | REFRESH EVERY n SECOND is durable on the descriptor and driven by the one bounded scheduler; a refresh replaces the whole target, publishes durable status, and two concurrent refreshes never overlap (the loser is `48 refresh_in_flight`) \| test: ch_surface_mv_refresh::refresh_replaces_the_target_and_records_durable_status; bounded_scheduler_refreshes_a_due_view; concurrent_refresh_is_refused_by_name |
| CH-VIEWS-004 | VIEWS | W5 | MV refresh idempotency | A second and third refresh replace the target set instead of appending, and a concurrent attempt is refused by name rather than duplicating rows \| test: ch_surface_mv_refresh::refresh_replaces_the_target_and_records_durable_status; concurrent_refresh_is_refused_by_name |
| CH-VIEWS-005 | VIEWS | W5 | MV target write path | The derived block is written on the same insert transaction as the source block: a failed trigger leaves the source insert with nothing durable, and replaying the same block_seq after restarts never duplicates the target \| test: ch_surface_mv_trigger::insert_triggers_the_shared_planner_and_writes_the_target; a_failed_trigger_leaves_the_source_insert_undurable; replaying_the_same_source_block_does_not_duplicate_target_rows |
| CH-VIEWS-006 | VIEWS | W5 | View dependency handling | A live MV/dictionary source refuses DROP/RENAME by name; a normal view re-resolves at read time and reports `60` \| test: ch_surface_lifecycle::a_dependent_object_refuses_drop_and_rename_of_its_source; a_view_over_a_dropped_table_is_refused_at_read_time |
| CH-VIEWS-007 | VIEWS | W5 | View security context | An invoker view reads under the caller's grants (no grant on the base table is `497` naming it); a definer view reads under the definer's grants, and an absent or revoked definer is `497`, never trusted \| test: ch_surface_view::invoker_view_uses_the_callers_grants; definer_view_uses_the_definer_grants_and_refuses_a_revoked_definer |
| CH-VIEWS-008 | VIEWS | W5 | View DDL lifecycle | CREATE/ALTER MODIFY QUERY/DROP/RENAME on the common catalog+durability path, security preserved, wrong kind refused `48`, every step survives restart \| test: ch_surface_lifecycle::a_view_drops_and_renames_durably; alter_view_modify_query_replaces_and_keeps_security; wrong_kind_statements_are_refused_by_name |
| CH-VIEWS-009 | VIEWS | W5 | View status/introspection | DESCRIBE, SHOW CREATE and system.tables report the view's real columns, engine `View` and the canonical `AS SELECT` text \| test: ch_surface_view::describe_show_create_and_system_tables_report_the_view |

## 4. Partial with deviation (70)

| ID | Family | Wave | Status | Surface | Named deviation |
| --- | --- | --- | --- | --- | --- |
| CH-DICTS-003 | DICTS | W5 | INVESTIGATED | Dictionary external source refusal | Implemented as a named refusal, not a reader: every non-product source (MYSQL(...), CLICKHOUSE(HOST ...)) is `48` naming the source before any connection, and `015` lists this surface under MUST NOT \| test: ch_surface_dictionary_ddl::unsupported_sources_and_layouts_are_refused_by_name |
| CH-DICTS-005 | DICTS | W5 | INVESTIGATED | hashed layout | HASHED() is not implemented: the binder refuses it `48` naming HASHED and never substitutes FLAT, so only the refusal is proven \| test: ch_surface_dictionary_ddl::unsupported_sources_and_layouts_are_refused_by_name |
| CH-DICTS-006 | DICTS | W5 | INVESTIGATED | cache layout | LAYOUT(CACHE()) is not implemented and no gate names it: DictionaryLayout::parse admits only `flat`, so CACHE takes the non-FLAT `48` refusal path proven for HASHED, but no test asserts CACHE or a bounded cache |
| CH-DICTS-007 | DICTS | W5 | INVESTIGATED | direct layout | LAYOUT(DIRECT()) is not implemented and no gate names it: it takes the same non-FLAT `48` refusal path proven for HASHED, with no dedicated test |
| CH-DIST-007 | DIST | W4 | INVESTIGATED | GLOBAL JOIN across shards | No distributed JOIN shape: Join is outside the union/aggregate split and refuses 48 distributed_merge, so there is no right-side broadcast; held at INVESTIGATED |
| CH-DIST-017 | DIST | W4 | INVESTIGATED | Distributed query cancellation cleanup | Cancel reaches and stops each shard, but no gate asserts remote resource release; kept INVESTIGATED |
| CH-ENGINES-027 | ENGINES | W2 | INVESTIGATED | Engine settings validation | Unknown setting refused by name |
| CH-ENGINES-028 | ENGINES | W0 | INVESTIGATED | Unsupported engine refusal | No silent fallback |
| CH-EXEC-011 | EXEC | W2 | INVESTIGATED | Primary-key/granule pruning | the row names no remaining gap beyond its status rung |
| CH-EXEC-024 | EXEC | W2 | INVESTIGATED | Cancellation propagation | Release slots/memory |
| CH-EXEC-025 | EXEC | W2 | INVESTIGATED | Admission estimate from plan | Memory/concurrency/scan bytes |
| CH-FORMATS-003 | FORMATS | W3 | INVESTIGATED | RowBinaryWithNames | RowBinaryWithNames is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-004 | FORMATS | W3 | INVESTIGATED | RowBinaryWithNamesAndTypes | RowBinaryWithNamesAndTypes is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-006 | FORMATS | W3 | INVESTIGATED | CSVWithNames | CSVWithNames is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-007 | FORMATS | W3 | INVESTIGATED | CSVWithNamesAndTypes | CSVWithNamesAndTypes is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-009 | FORMATS | W3 | INVESTIGATED | TSVWithNames | TSVWithNames is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-010 | FORMATS | W3 | INVESTIGATED | TSVWithNamesAndTypes | TSVWithNamesAndTypes is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-011 | FORMATS | W3 | INVESTIGATED | JSON | JSON (block) is not recognised by the format table, so it is refused before a row rather than emitted; JSONEachRow is the shipped JSON path |
| CH-FORMATS-012 | FORMATS | W3 | INVESTIGATED | JSONCompact | JSONCompact is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-014 | FORMATS | W3 | INVESTIGATED | JSONCompactEachRow | JSONCompactEachRow is not recognised by the format table, so it is refused before a row rather than emitted |
| CH-FORMATS-018 | FORMATS | W3 | INVESTIGATED | Streaming backpressure and cancellation | Per-block incremental INSERT FORMAT is durable (T173), but an explicit backpressure/cancel test does not exist, so the row stays at INVESTIGATED |
| CH-FUNCS-016 | FUNCS | W3 | INVESTIGATED | Array search functions | has/hasAll/hasAny/indexOf/countEqual are registry rows; the gate exercises only the bind/type refusal, not a positive value |
| CH-FUNCS-017 | FUNCS | W3 | INVESTIGATED | Array transform functions | arrayMap/arrayFilter (lambdas) are absent from the registry and therefore 46; no lambda evaluation model ships |
| CH-FUNCS-018 | FUNCS | W3 | INVESTIGATED | Array sort/group functions | arraySort/arrayReverseSort/arrayDistinct/arrayEnumerate are registry rows; no wave gate executes them |
| CH-FUNCS-022 | FUNCS | W3 | INVESTIGATED | String regex functions | match/extract are registry rows; no wave gate executes them and no regex-complexity bound is proven |
| CH-FUNCS-024 | FUNCS | W3 | INVESTIGATED | Date/time truncation | toStartOfYear/Quarter/Month/Week/Day/Hour/Minute/toMonday are registry rows; no wave gate executes them |
| CH-FUNCS-025 | FUNCS | W3 | INVESTIGATED | Interval arithmetic | dateAdd/dateSub/add*/subtract* are registry rows; the Interval type itself is refused 48 |
| CH-FUNCS-026 | FUNCS | W3 | INVESTIGATED | Date format/parse | formatDateTime/parseDateTimeBestEffort are registry rows; no wave gate executes them |
| CH-FUNCS-039 | FUNCS | W5 | INVESTIGATED | Dictionary functions | the row names no remaining gap beyond its status rung |
| CH-OPS-004 | OPS | W2 | INVESTIGATED | Metrics/logs/traces | Bounded cardinality |
| CH-OPS-012 | OPS | W0 | INVESTIGATED | No mocks/stubs in shipped path | the row names no remaining gap beyond its status rung |
| CH-OPS-013 | OPS | W0 | INVESTIGATED | Wave gate independence | No compile-only completion |
| CH-OPS-014 | OPS | W0 | INVESTIGATED | Status matrix machine-checkable | MD/JSON consistent |
| CH-OPS-020 | OPS | W0 | INVESTIGATED | Known limitations per wave | Maintained continuously |
| CH-OPS-021 | OPS | W7 | INVESTIGATED | 015 amendment follow-up | The `015` amendment follow-up remains an explicit follow-up task; W7 records it as a tracked residual instead of claiming the amendment closed |
| CH-PROTO-004 | PROTO | W2 | INVESTIGATED | Native progress packets | Real counters |
| CH-PROTO-006 | PROTO | W0 | INVESTIGATED | Native exception packet | Code/name/message |
| CH-PROTO-007 | PROTO | W7 | INVESTIGATED | Native LZ4 compression | Re-waved W1→W7 (plan Risk #5). T216 decision: not implemented; a non-zero `Query.compression` (LZ4) is refused `48` by name and a full stock-client Query frame is refused `62` at `client_info` with the byte offset — gate `ch_complete_native.rs`, `contracts/wire-refusals.md` §1.1 |
| CH-PROTO-008 | PROTO | W7 | INVESTIGATED | Native ZSTD compression | Re-waved W1→W7 (plan Risk #5). T216 decision: not implemented; a non-zero `Query.compression` (ZSTD) is refused `48` by name and a full stock-client Query frame is refused `62` at `client_info` with the byte offset — gate `ch_complete_native.rs`, `contracts/wire-refusals.md` §1.1 |
| CH-PROTO-011 | PROTO | W3 | INVESTIGATED | HTTP compression | HTTP LZ4/ZSTD compression is not implemented; identity is the only encoded body |
| CH-PROTO-012 | PROTO | W2 | INVESTIGATED | HTTP sessions/settings | the row names no remaining gap beyond its status rung |
| CH-PROTO-015 | PROTO | W0 | INVESTIGATED | Protocol conformance harness | Hand-encoded; live client gap stated |
| CH-REPL-007 | REPL | W4 | INVESTIGATED | Insert deduplication identity | No insert deduplication identity exists: queue/transfer idempotency is by part identity, not insert identity, and no retention window is implemented; held at INVESTIGATED |
| CH-REPL-014 | REPL | W4 | INVESTIGATED | Replication metrics/accounting | Queue depth/retries/failures are exposed in system.replication_queue; no metrics surface is exported, so the row stays INVESTIGATED |
| CH-REPL-017 | REPL | W0 | INVESTIGATED | system.zookeeper refusal | No empty table |
| CH-SEC-005 | SEC | W5 | INVESTIGATED | dictGet authorization | dictGet authorization stays at the tenancy boundary: a cross-tenant dictionary read is `497`, but no per-dictionary grant table exists, so the row stays INVESTIGATED rather than claiming per-object grants \| test: ch_surface_dictget |
| CH-SEC-006 | SEC | W2 | INVESTIGATED | system.* authorization | Tenant/user filtered |
| CH-SEC-007 | SEC | W4 | INVESTIGATED | ON CLUSTER privilege check | No statement-wide privilege check for ON CLUSTER is gated; only per-shard grant propagation (CH-SEC-008) is proven; held at INVESTIGATED |
| CH-SEC-009 | SEC | W2 | INVESTIGATED | Foreground admission | the row names no remaining gap beyond its status rung |
| CH-SEC-010 | SEC | W2 | INVESTIGATED | Background admission | No starvation |
| CH-SEC-011 | SEC | W2 | INVESTIGATED | Tenant quotas | Memory/concurrency/scan/spill/network |
| CH-SEC-012 | SEC | W2 | INVESTIGATED | Billing/usage accounting | Includes cancelled work |
| CH-SEC-013 | SEC | W2 | INVESTIGATED | Memory limit enforcement | Spill or 241 |
| CH-SEC-014 | SEC | W2 | INVESTIGATED | Concurrency limit enforcement | 202, release on panic |
| CH-SEC-015 | SEC | W0 | INVESTIGATED | Escape-hatch refusal | File/URL/S3/JDBC/remote/INTO OUTFILE |
| CH-SQL-016 | SQL | W4 | INVESTIGATED | GLOBAL JOIN | GLOBAL parses, binds and lowers to JoinNode{global} and a single-node GLOBAL join matches the plain join (ch_analytics_join::global_join_matches_the_local_join), but no shard-aware right-side broadcast exists; held at INVESTIGATED |
| CH-SQL-024 | SQL | W2 | INVESTIGATED | INSERT ... SELECT | Snapshot/cancel semantics |
| CH-SQL-026 | SQL | W2 | INVESTIGATED | CREATE DATABASE | Re-waved W1→W2 (plan Risk #5): `CREATE DATABASE` is the controlplane catalog, not the W1 columnar path |
| CH-SQL-032 | SQL | W5 | INVESTIGATED | CREATE PROJECTION | Creation refused `48 PROJECTION` by name and nothing is declared; no projection part format or optimizer selection yet (T200 remainder) \| test: ch_surface_projection::an_inline_projection_is_refused_and_creates_nothing |
| CH-SQL-034 | SQL | W5 | INVESTIGATED | ALTER INDEX/PROJECTION | ADD/DROP/MATERIALIZE/CLEAR PROJECTION refused `48` by name before any catalog write \| test: ch_surface_projection::every_alter_projection_command_is_refused_by_name |
| CH-SQL-036 | SQL | W2 | INVESTIGATED | DROP / TRUNCATE | Re-waved W1→W2 (plan Risk #5): `DROP TABLE` stays W1; `TRUNCATE` is split out as CH-SQL-046 |
| CH-SQL-043 | SQL | W2 | INVESTIGATED | Literals, CAST, ::, intervals | the row names no remaining gap beyond its status rung |
| CH-SQL-045 | SQL | W0 | INVESTIGATED | Unsupported statement refusal | Code 48 by name |
| CH-STORAGE-009 | STORAGE | W2 | INVESTIGATED | Flush by size and age | Re-waved W1→W2 (plan Risk #5): W1 keeps the bounded size/age triggers; the full policy surface is W2 |
| CH-STORAGE-020 | STORAGE | W5 | INVESTIGATED | Projections | No projection storage/read path; `system.projections` refuses `48` and every ALTER PROJECTION command is refused by name \| test: ch_surface_projection::every_alter_projection_command_is_refused_by_name; system_projections_refuses_instead_of_an_empty_success |
| CH-STORAGE-032 | STORAGE | W4 | INVESTIGATED | FETCH partition | Parser and sema accept ALTER ... FETCH PARTITION and the columnar path executes it same-store only; no cross-node fetch/attach was built in W4; held at INVESTIGATED |
| CH-SYSTEM-022 | SYSTEM | W0 | INVESTIGATED | system.zookeeper refusal | `system.zookeeper` has no backing state and refuses `48` by name, never an empty success \| test: ch_surface_refusals::every_table_with_no_backing_state_refuses_by_name; a_refused_system_table_fails_the_real_statement_path |
| CH-SYSTEM-023 | SYSTEM | W0 | INVESTIGATED | Live truth rule | Fabricated row is a defect |
| CH-TYPES-031 | TYPES | W3 | INVESTIGATED | Default values per type | Nullable columns default to NULL and an omitted value stays NULL; per-type defaults are not separately gated |
| CH-VIEWS-010 | VIEWS | W5 | INVESTIGATED | No second engine for views | Design constraint, not a surface: the trigger runs through the shared planner (ch_surface_mv_trigger::insert_triggers_the_shared_planner_and_writes_the_target) and the two virtual engines stay distinct (ch_surface_view::view_and_materialized_view_engines_are_distinct); no gate asserts a separate `no second engine` surface |

## 5. Unsupported (12)

| ID | Family | Wave | Surface | Reason |
| --- | --- | --- | --- | --- |
| CH-DICTS-008 | DICTS | W5 | range_hashed layout | RANGE_HASHED() is absent (DictionaryLayout::parse admits only `flat`) and no gate exercises it; range key semantics are not delivered |
| CH-DICTS-009 | DICTS | W5 | complex_key_* layouts | Complex key layouts are absent (one declared PRIMARY KEY only) and no gate exercises them |
| CH-FUNCS-013 | FUNCS | W3 | topK / topKWeighted | topK/topKWeighted are absent from the registry and therefore 46; no bounded-heap state ships |
| CH-FUNCS-014 | FUNCS | W3 | sumMap / minMap / maxMap | sumMap/minMap/maxMap are absent from the registry and therefore 46 |
| CH-FUNCS-036 | FUNCS | W3 | Geo functions | pointInPolygon/pointInEllipses/greatCircleDistance are registry rows; no wave gate executes them |
| CH-FUNCS-042 | FUNCS | W3 | UUID functions | UUID functions are absent from the registry and therefore 46 |
| CH-FUNCS-043 | FUNCS | W3 | URL functions | URL functions are absent from the registry and therefore 46 |
| CH-FUNCS-044 | FUNCS | W3 | Higher-order functions | Higher-order functions are absent from the registry and therefore 46 (arrayMap/arrayFilter named in the refusal) |
| CH-OPS-018 | OPS | W7 | Differential testing (optional) | Differential testing against a real ClickHouse server is optional and not run: no ClickHouse binary exists in CI, so no parity number is claimed (docs/clickhouse-performance.md §5) |
| CH-PROTO-005 | PROTO | W2 | Native profile events | Event set pending |
| CH-SEC-003 | SEC | W2 | Column-level grants | Exact model pending |
| CH-SEC-004 | SEC | W2 | Row policies | Only if exposed |

## 6. Not applicable (7)

| ID | Family | Wave | Surface | Exclusion |
| --- | --- | --- | --- | --- |
| CH-ENGINES-020 | ENGINES | W0 | File engine | Security escape |
| CH-ENGINES-021 | ENGINES | W0 | URL engine | Security escape |
| CH-ENGINES-022 | ENGINES | W0 | S3 engine | Use product S3 protocol instead |
| CH-ENGINES-023 | ENGINES | W0 | HDFS engine | Security escape |
| CH-ENGINES-024 | ENGINES | W0 | JDBC/MySQL/PostgreSQL engines | No external connectors |
| CH-ENGINES-026 | ENGINES | W2 | Database engines (Atomic/Ordinary/Replicated) | Product catalog replaces database engines |
| CH-REPL-018 | REPL | W0 | No Keeper/ZK client dependency | Enforced in review |

## 7. Differential testing statement

No differential run against a ClickHouse server exists in CI: this gate starts no ClickHouse binary and compares no result against it (`FR-CH-276`). The gap is recorded, not hidden — `CH-OPS-018` stays `NOT INVESTIGATED`. Every `implemented` claim therefore rests on the wave gate named in its evidence, not on a differential result.

## 8. `015` ceiling consistency

### 8.1 MUST areas

| `015` MUST statement | Rows | implemented | partial-with-deviation | unsupported | not-applicable | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
| Full documented ClickHouse SQL surface (DDL, INSERT, SELECT with WHERE/GROUP BY/HAVING/ORDER BY/LIMIT/DISTINCT, joins, windows) | 46 | 38 | 8 | 0 | 0 | covered with named deviations |
| The documented type/function/format set | 97 | 72 | 19 | 6 | 0 | covered with named deviations |
| Product-native dictionaries | 12 | 6 | 4 | 2 | 0 | covered with named deviations |
| Product-native materialized views | 10 | 9 | 1 | 0 | 0 | covered with named deviations |
| ClickHouse native Hello/query/data and the HTTP interface | 15 | 7 | 7 | 1 | 0 | covered with named deviations |
| One execution IR behind every ClickHouse surface | 25 | 22 | 3 | 0 | 0 | covered with named deviations |

No `015` MUST area is debt.

### 8.2 MUST NOT areas

| `015` MUST NOT statement | Rows | Classified | Not implemented |
| --- | --- | --- | --- |
| ClickHouse-native replication/Keeper/ZooKeeper | 2 | CH-REPL-017 partial-with-deviation, CH-REPL-018 not-applicable | yes |
| A second storage-engine product | 1 | CH-ENGINES-026 not-applicable | yes |
| File/URL/HDFS/S3/external-connector escape hatches | 7 | CH-DICTS-003 partial-with-deviation, CH-ENGINES-020 not-applicable, CH-ENGINES-021 not-applicable, CH-ENGINES-022 not-applicable, CH-ENGINES-023 not-applicable, CH-ENGINES-024 not-applicable, CH-SEC-015 partial-with-deviation | yes |

No MUST NOT area is classified implemented: each excluded surface is either absent (`not-applicable`) or refused by a named error (`partial-with-deviation`).
