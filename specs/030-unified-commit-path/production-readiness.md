# Phase 9 production readiness checklist

Authoritative gate for `specs/030-unified-commit-path` Phase 9 (T091–T106). Statuses: NOT STARTED | IN PROGRESS | IMPLEMENTED | VERIFIED | BLOCKED.

| ID | Requirement | Implementation | Test / command | Status | Limitations |
| --- | --- | --- | --- | --- | --- |
| P9-01 | Same-token same-bytes replay (no append) | `NodeCommit::commit` + quorum `stored_for_idempotent_replay` | `idempotency_retry_and_conflict_on_redis_s3_and_postgresql` | VERIFIED | `cargo test -p spacestoraged --test operational_cluster_commit idempotency_retry` |
| P9-02 | Same-token different-bytes `idempotency_conflict` | `idempotent_replay` / apply | same test | VERIFIED | |
| P9-03 | Superseded token is new op | Pre-check token vs stored | `idempotency_superseded_token_is_a_new_operation` | VERIFIED | |
| P9-04 | Cross-coordinator idempotent retry | Quorum read carries `winner_token` in `ReplicaAck` | `coordinator_sigkill_after_ack_idempotent_retry_redis_and_s3` | VERIFIED | Requires token on version log at quorum |
| P9-05 | `NX`/`XX` no append on mismatch | `ExpectedVersion` pre-append | `fr009_redis_set_nx_*` / `fr009_redis_set_xx_*` | VERIFIED | |
| P9-06 | Cassandra LWT two-coordinator race | `NodeCommit` compare | `cassandra_two_coordinator_lwt_race` | VERIFIED | |
| P9-07 | `interim` + `crash_durable` reporting | Handlers + `format_surface_report` | `interim_and_crash_durable_rendering_on_reporting_surfaces` | VERIFIED | Mongo update/delete: effective `w` only |
| P9-08 | LWW interim on concurrent mutable writes | Key lease + `LwwInterim` | `concurrent_mutable_list_append_reports_lww_interim` | VERIFIED | Whole-key LWW, not per-element |
| P9-09 | Six-surface SIGKILL durability (SC-001) | `NodeCommit` | `three_process_*` matrix | VERIFIED | Kill after client saw ack |
| P9-10 | Lost second ack no rollback | Quorum durability | `lost_second_ack` | VERIFIED | |
| P9-11 | Cassandra idempotency carrier | `custom_payload` | `handler-cassandra` idempotency tests | VERIFIED | LWT + token refused |
| P9-12 | Key lease bounds (non-leader forward) | `ensure_key_lease_inner` | `commit::tests` lease unit tests + research Decision 12 | IMPLEMENTED | Operational proof on all coordinators not exhaustive |
| P9-13 | Phase 9 exit: conformance green | All handlers | `cargo test -p spacestorage-conformance --features complete-product` | IN PROGRESS | `document_store`, `quickstart`, `wal_kill_reboot*` Redis/Mongo fixed; full suite still has unrelated reds (OpenSearch UI, crash matrix, regression fence) |
| P9-14 | Coordinator dies before client response | `commit` failpoints + `CommitFailpointGate` | `coordinator_sigkill_after_durable_commit_before_client_reply_idempotent_retry`, `coordinator_sigkill_before_durable_commit_retry_is_not_false_success` | VERIFIED | FIFO gate + `SPACESTORAGE_COMMIT_FAILPOINT`; debug_assertions only |
| P9-15 | Mongo `crashDurable` on update/delete | `finish_write_reply(..., None)` | `mongodb_update_acks_effective_w_without_crash_durable_metadata` | VERIFIED | Documented scope in `contracts/protocol-mapping.md` |

## Phase 10 production readiness (T107–T119)

| Task | Status | Evidence / note |
| --- | --- | --- |
| T107–T108 | VERIFIED | `cargo test -p spacestorage-observability --lib`; `cargo test -p spacestorage-node --lib a_successful_commit_observes_its_duration_once` |
| T109, T114 (fsync) | VERIFIED | `the_fsync_timing_still_moves`, quorum-failure counters on `operational_cluster_commit` |
| T110 | VERIFIED | `operational_cluster_restore` green with **T117** restore hydration |
| T111 | VERIFIED | `commit_path_guard` 4/4 |
| T112–T114 | VERIFIED | `COMMIT_FAMILIES`, scrape hooks, `NodeCommit` metrics (subagent + re-run) |
| T115–T118 | VERIFIED | Replication lag gauge + restore single writer + FR-014 product docs |
| T119 | IN PROGRESS | Gate run (conformance complete-product, binaries); **FR-020/FR-025**: ClickHouse, OpenSearch, vector, and timeseries keep dedicated engines, report no applied quorum level, and stay outside the `commit_path_guard` converted handler set; milestone `007`/`009` deferred rows untouched |