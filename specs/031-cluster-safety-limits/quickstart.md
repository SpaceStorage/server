# Quickstart: verifying cluster safety, credentials, and resource limits

**Feature**: `specs/031-cluster-safety-limits` | **Working directory**: `server/` (Cargo workspace root)

Process tests use independent `spacestoraged` children via `CARGO_BIN_EXE_spacestoraged`, distinct data dirs and ports — same pattern as `028` / `029` / `030` (`crates/spacestoraged/tests/support/cluster.rs`). In-process and unit tests are necessary but **not** acceptance substitutes.

Distinguish **`production_profile`** (credentials, listeners, TLS fail-closed) from **`commit_path_production`** (`030` async commit). The table below names which each command needs.

---

## 0. Build once

```bash
cargo build -p spacestoraged -p spacestorage-conformance
```

---

## 1. Parent regression gate (must stay green)

```bash
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture
cargo test -p spacestoraged --test operational_cluster_data
cargo test -p spacestoraged --test operational_cluster_raft
cargo test -p spacestoraged --test operational_cluster_cli
cargo test -p spacestoraged --test operational_cluster_drain
cargo test -p spacestoraged --test operational_cluster_definitions
cargo test -p spacestoraged --test operational_cluster_restore
cargo test -p spacestoraged --test operational_cluster_five
cargo test -p spacestorage-conformance --test commit_path_guard
```

**Profile:** lab harness (`production_profile: false`); `commit_path_production` true on complete-product profile. SC-016.

**Drain/bootstrap-member fix (INV-003, 029 SC-001):** `crates/node/src/lifecycle.rs` now commits the bootstrap member record (`ClusterOp::AdmitMember` with stamped `internodes_address` / `replication_address` / `quorum_domain` labels) to the cluster Raft log on fresh bootstrap. Previously the record existed only in the bootstrap node's local `ClusterState` snapshot, so followers replaying the log had no member record for the bootstrap pin; after the pinned-denominator change the missing member stayed in the denominator as not admitted, making a post-drop follower read unsatisfiable. Process proof: `operational_cluster_drain::three_process_replica_drain_drop_and_quorum_read`.

**Black-box failure signatures:** stale/naive quorum arithmetic lives in `crates/replication/src/coordinator.rs` (`coordinate_write` explicit required check around line 340, `coordinate_read` around line 669).

---

## 2. Milestone 1 — Safety fences (INV-001–INV-003)

**File:** `crates/spacestoraged/tests/operational_cluster_safety.rs` (8 named tests + shared harness test = 9 output tests)

```bash
cargo test -p spacestoraged --test operational_cluster_safety -- --nocapture
```

| INV / SC | Test name | Profiles | What it proves |
| --- | --- | --- | --- |
| **INV-003** / SC-001 | `pinned_quorum_all_level_fails_when_one_pin_killed` | `commit_path_production`; lab creds | Write `ALL` on RF3; SIGKILL one pin; named full-cardinality refusal (`quorum_unsatisfiable` before dial or `quorum_miss` after attempts, full `required:3`); violating build that shrinks denominator → test fails |
| **INV-003** (supplement) | `pinned_quorum_two_succeeds_with_denominator_three` | same | SIGKILL pin 1 before writing `TWO`; `set_with_commit_report` asserts `durable_acks=2` and `required=2` (denominator stays three); `QUORUM` reads on both surviving nodes see the value; not sole INV-003 proof |
| **INV-001** / SC-002 | `stale_generation_apply_and_inflight_fence` | `commit_path_production` | In-flight write fails `placement_generation_changed`; stale apply does not mutate catalog on any node |
| **INV-001** / SC-002 | `stale_generation_replication_apply_refuses_without_catalog_mutation` | `commit_path_production` | Raw framed auth + `ReplicationFrame::Put` carrying `generation-1` to the live replication listener: ACK `ok:false` / `error:"placement_generation_changed"`, no catalog mutation on any node |
| **INV-001** / SC-002 | `delayed_apply_after_drop_refuses_without_catalog_mutation` | `commit_path_production` | After container drop, delayed Put/inventory/read frames at the pre-drop generation refuse `placement_generation_changed` and do not recreate catalog rows |
| **INV-002** / SC-003 | `leadership_matches_raft_after_leader_sigkill` | lab | `GET /v1/cluster/leadership` + metadata write refusal on ex-leader |
| **INV-002** / SC-003 | `leadership_matches_raft_after_leader_sigstop_resume` | lab | `SIGSTOP` leader → survivor elected; `SIGCONT` resumes old leader and live leadership views must not report it leader |

**Live paths:** `NodeCommit::commit` → `coordinate_write_pinned` (`crates/node/src/commit.rs`); `apply_on_node` generation fence (`crates/node/src/quorum.rs`); `ReplicaView::level_*` + coordinator `required` (`crates/commit/src/view.rs`, `crates/replication/src/coordinator.rs`).

---

## 3. Milestone 2 — MongoDB rename (INV-004)

```bash
cargo test -p spacestoraged --test operational_cluster_safety -- --nocapture mongodb_rename_replica_visible_inventory_production
```

| INV / SC | Test name | Profiles |
| --- | --- | --- |
| **INV-004** / SC-004 | `mongodb_rename_replica_visible_inventory_production` | **`production_profile` + `commit_path_production`** |

The production rename case lives in `operational_cluster_safety.rs` (`mongodb_rename_replica_visible_inventory_production`), separate from the parent commit-suite cases such as `mongodb_rename_collection_on_peer_after_w_two_insert`. It arms `CommitFailpointGate::before_durable_commit()` on the renamer, pauses the rename, `SIGKILL`s the writer, waits for a new Raft leader, releases the seam, asserts rename `ok:1`, then proves survivor `QUORUM` read under the new name. Live path: `handler-mongodb::rename_collection` → `commit_path::inventory_committed_rows`; production maps inventory commit failure code 26 while lab `local_catalog` fallback is gated by `!production_profile`.

---

## 4. Milestones 3–4 — Credentials and durable identity

```bash
cargo test -p spacestoraged --test operational_cluster_credentials -- --nocapture
```

| INV / SC | Test name | Profiles |
| --- | --- | --- |
| — / SC-005 | `production_profile_provisions_redis_survivor_after_leader_kill` | **`production_profile`**; explicit admin provision |
| — / SC-006 | `production_profile_s3_or_webdav_unprovisioned_namespace_refused` | **`production_profile`** |
| — / SC-007 | `durable_identity_restart_logout_revocation` | **`production_profile`** |
| — / FR-008 | `admin_identity_and_access_key_routes_crud_authz_and_follower_not_leader` | **`production_profile`**; cluster-admin + tenant session authz, follower 409 `not_leader`. This case does not prove FR-013 for a principal absent on a survivor |
| — / FR-008, FR-012 | `principal_and_access_key_lifecycle_replicates_survivor_and_survives_restart` | **`production_profile`**; restart, survivor projection, cascade delete |
| — / FR-009, FR-028 | `production_profile_postgresql_provisioned_scram_and_refusals` | **`production_profile`** |
| — / FR-009, FR-028 | `production_profile_cassandra_provisioned_and_lab_refused` | **`production_profile`** |
| — / FR-009, FR-017, FR-028 | `production_profile_clickhouse_provisioned_native_http_and_refusals` | **`production_profile`** |
| — / FR-008, FR-012, FR-028 | `production_profile_s3_sigv4_projected_keys_rotation_revocation_and_unbound_refusal` | **`production_profile`** |
| — / FR-009, FR-010, FR-028 | `production_profile_opensearch_basic_bearer_and_refusals` | **`production_profile`** |
| — / FR-009, FR-010, FR-028 | `production_profile_mongodb_provisioned_and_lab_refused` | **`production_profile`** |
| — / FR-009 | `production_demo_header_refused_even_when_credential_exists` | **`production_profile`**; provisioned S3 key and WebDAV login; demo header refused; SigV4 and Basic still succeed |
| — / FR-009 | `lab_demo_header_refused_on_shipped_daemon` | lab profile; shipped daemon refuses `x-spacestorage-demo-auth`; SigV4 and Basic still succeed |
| — / FR-008, FR-009 | `disable_principal_refuses_next_request_on_shipped_listeners` | **`production_profile`**; S3, Redis, PostgreSQL, Cassandra, MongoDB, WebDAV, OpenSearch; next request refused without restart; unrelated principal remains usable |
| — / FR-008, FR-009 | `disable_principal_refuses_next_redis_blocking_command` | **`production_profile`**; already-open Redis session |
| — / FR-008, FR-009, FR-017 | `disable_principal_refuses_next_clickhouse_request` | **`production_profile`**; `--features clickhouse` |
| — / FR-008 | `password_rotation_refuses_next_session_request` | **`production_profile`**; next request after rotation |
| — / FR-008, FR-016 | `presigned_s3_refused_after_disable` | **`production_profile`**; presigned S3 URL refused after principal disable |
| — / FR-008, FR-009 | `webdav_digest_refused_after_disable` | **`production_profile`**; Digest credential refused after disable |
| — / FR-008, FR-015 | `admin_session_refused_after_principal_disable` | **`production_profile`**; admin session refused after principal disable |
| — / FR-013 | `absent_principal_refused_on_survivor` | **`production_profile`**; missing principal on a survivor is treated as disabled |

Default `operational_cluster_credentials` reports 20 output tests (19 named + shared harness). `--features clickhouse` reports 23.

**Live paths:** `ClusterState.principals` / `access_keys` / `session_revocations` projection → protocol auth (`handler-redis`, `handler-s3`, PostgreSQL, Cassandra, ClickHouse, OpenSearch, MongoDB, Prometheus); `auth_logout` → `RevokeSession` cluster op; request-time revocation projection into `SessionTokenStore`. Production listeners call `refresh_projected_identity` before the next request. A generation fence drops identity snapshots older than the installed projection.

---

## 5. Milestone 5 — Prometheus, ClickHouse, TLS

```bash
cargo test -p spacestoraged --test operational_cluster_transport -- --test-threads=1
```

| SC | Test name | Profiles |
| --- | --- | --- |
| SC-008 | `prometheus_remote_write_requires_namespace_credential` | **`production_profile`** when prometheus port enabled; 401 unauthenticated/unknown, 403 `namespace_mismatch` for cross-namespace key, 400 for explicit namespace query/header |
| FR-009, FR-016 | `disable_principal_refuses_next_prometheus_request` | **`production_profile`** with TLS internode; disable refuses the next remote-write and metadata read. The unrelated-principal check uses that principal's WebDAV login, not a second Prometheus write |
| SC-009 | `clickhouse_hello_empty_password_refused` | `--features clickhouse` build with ClickHouse listener |
| SC-010 | `three_process_tls_internode_join_plaintext_startup_refused` | **`production_profile`** + TLS internode/replication; TLS join/replication and replicated data across three processes; plaintext dial to both TLS `internode` and `replication` ports gets no auth ACK and logs `tls handshake failed` for that `entrypoint=<name>`; production startup refuses plaintext `internode`/`replication` (both plaintext, and internode TLS + replication plaintext) with `plaintext_internode_refused` |
| FR-009, FR-027 | `production_profile_tls_tenant_listeners_provisioned_credentials` | **`production_profile`** + TLS internode and TLS tenant listeners; provisioned Redis/S3/WebDAV/OpenSearch/Prometheus succeed; lab defaults and plaintext clients refused; disable refuses the next TLS request |
| FR-009, FR-027 | `production_profile_tls_tenant_auth_pg_cassandra_mongodb` | **`production_profile`** + client-to-tenant-listener TLS; PostgreSQL SCRAM, Cassandra SASL, and MongoDB SCRAM; trusted handshake, untrusted cert refusal, provisioned/invalid/absent/disabled principal, disable on next command, auth after follower restart |
| FR-009, FR-017, FR-027 | `production_profile_tls_tenant_auth_clickhouse` | `--features clickhouse`; separate native and HTTP TLS tenant listeners; same credential matrix as the PG/CQL/Mongo TLS case |

**Prometheus auth evidence (FR-016 / SC-008):** credentials are provisioned access keys presented as `Authorization: Bearer <access_key_id>:<secret>` or `X-SpaceStorage-Access-Key: <access_key_id>:<secret>` and verified in constant time; admin TSDB paths require a valid credential with `Verb::CLUSTER_ADMIN`/namespace match; tenant auth is armed unconditionally; a positive remote-write with a metadata-only snappy body (`[0u8]`, no samples) returns `204`; read/query anonymous returns `401`, cross-namespace key `403` `namespace_mismatch`, explicitly presented namespace query/header `400`; `/metrics` scrape stays unauthenticated.

**TLS evidence (FR-018–FR-020 / SC-010):** TLS dialer derives SNI from the target; trust anchors from all configured TLS blocks are installed via `install_tls_trust_pems`; startup validation rejects any non-TLS `internode` or `replication` entrypoint with `plaintext_internode_refused:<handler>:<entrypoint>`.

---

## 6. Milestone 6 — Resource limits (INV-005–INV-008)

```bash
# Default build reports 65 output tests (64 named + shared harness).
# --features clickhouse adds ClickHouse-native/HTTP-only cases (75 total).
cargo test -p spacestoraged --test operational_cluster_limits -- --nocapture
cargo test -p spacestoraged --test operational_cluster_limits --features clickhouse -- --nocapture
```

| INV / SC | Test name | Coverage |
| --- | --- | --- |
| **INV-008** / SC-011 | `redis_oversize_frame_native_error`, `postgresql_oversize_message`, `clickhouse_oversize_body`, `s3_oversize_request`, `webdav_oversize_request` | FR-021 all five families. Each oversize case samples process RSS and asserts growth stays well below the declared payload |
| **US7** / FR-021 | `production_profile_payloads_at_015_maxima` | **`production_profile`**; 1 KiB Redis key, 16 MiB Redis value, 16 MiB S3 PUT, and 16 MiB WebDAV PUT succeed under default caps |
| **FR-021** | `s3_request_limit_matrix_independent_of_max_value`, `s3_large_content_length_respects_max_request_bytes` | Lab profile (`production_profile: false`). `max_request_bytes` below `max_value`. Buffered, chunked, AWS streaming, multipart part, at-limit, and 64 KiB header bound |
| **INV-008** / SC-012 | `redis_idle_close_after_handshake`, `postgresql_idle_close_after_handshake`, `s3_idle_close_after_handshake`, `webdav_idle_close_after_handshake`, `clickhouse_http_idle_close_after_handshake` | FR-022 listener set. ClickHouse HTTP idle requires `--features clickhouse` |
| **FR-027** | `cassandra_idle_close_after_handshake`, `mongodb_idle_close_after_handshake`, `opensearch_idle_close_after_handshake`, `clickhouse_native_idle_close_after_handshake`, `prometheus_idle_close_after_handshake` | Idle close after handshake on remaining shipped listeners (ClickHouse native and extra cases require `--features clickhouse`) |
| **FR-027** | `redis_idle_dribble_closes_on_idle`, `postgresql_idle_dribble_closes_on_idle`, `postgresql_startup_dribble_closes_on_idle`, `s3_idle_dribble_closes_on_idle`, `webdav_idle_dribble_closes_on_idle`, `cassandra_idle_dribble_closes_on_idle`, `mongodb_idle_dribble_closes_on_idle`, `opensearch_idle_dribble_closes_on_idle`, `clickhouse_http_idle_dribble_closes_on_idle`, `clickhouse_native_idle_dribble_closes_on_idle`, `prometheus_idle_dribble_closes_on_idle` | Slow dribble after handshake still closes once idle timeout elapses |
| **FR-027** | `webdav_idle_timeout_minute_units_close_before_two_minute_default`, `webdav_idle_timeout_3m_stays_open_within_three_seconds`, `webdav_idle_timeout_seconds_still_close_on_time`, `webdav_put_stalled_body_closes_on_idle`, `webdav_collection_move_survives_idle_timeout_while_in_progress` | WebDAV idle unit parsing, stalled PUT body, and long in-progress `MOVE` |
| **FR-027** | `webdav_propfind_listing_is_bounded` | Over-cap `PROPFIND` returns 403 `propfind-finite-depth` without a partial tree |
| **FR-027** | `prometheus_configured_request_cap_returns_413`, `opensearch_configured_body_cap_returns_413`, `cassandra_configured_frame_cap_returns_protocol_error`, `clickhouse_native_oversize_returns_exception` | Configured caps on listeners outside the original FR-021 five-family matrix |
| **INV-007** / SC-013 | `pubsub_slow_subscriber_disconnected` | FR-023 |
| **INV-006** / SC-014 | `mongodb_find_first_page_bounded`, `mongodb_find_unbounded_sorted_cold_first_page_bounded`, `mongodb_unbounded_find_first_page_respects_max_result`, `mongodb_getmore_respects_max_result`, `mongodb_sorted_skip_find_without_limit_pages`, `mongodb_sorted_skip_find_without_limit_bounded_rss`, `mongodb_fallback_find_first_page_bounded`, `cassandra_paging_bounded`, `cassandra_select_limit_does_not_materialize_table`, `cassandra_select_limit_bounded_after_restart`, `s3_list_first_page_bounded`, `s3_list_multipart_uploads_honors_max_uploads`, `s3_list_multipart_uploads_first_page_bounded_memory` | FR-024 pagination and bounded-memory cases; non-pageable MongoDB `find` shapes fail with `not_supported:find_page_shape` on the live path; S3 hidden control-key skipping also has handler unit test `list_objects_v2_pages_without_gaps_and_skips_hidden_control_rows`; Cassandra byte-budgeted paging additionally has v5 integration test `engine_crud::byte_budgeted_select_pages_in_order_without_gaps` (process harness speaks CQL v4) |
| **FR-027** | `s3_delete_bucket_nonempty_check_is_pagination_honest`, `s3_delete_bucket_multipart_upload_check_is_pagination_honest`, `s3_list_delimiter_continuation_does_not_repeat_prefix`, `webdav_copy_collection_own_members_are_pagination_honest`, `webdav_copy_collection_walk_is_pagination_honest`, `webdav_lock_listing_is_pagination_honest`, `hidden_webdav_locks_container_not_client_visible` | Pagination-honest admin/container walks without full-set materialization |
| **INV-005** / SC-015 | `catalog_page_bounded`, `version_log_page_bounded`, `opensearch_search_page_bounded` | FR-025 |
| **FR-009/010/021/022/027** | `production_profile_auth_and_limits_apply_on_live_listeners` | **`production_profile`** single node with explicit provisioned principal + S3 access key: Redis/S3/WebDAV lab `demo`/`demo` refused, provisioned auth succeeds, Redis/S3/WebDAV oversize gets native protocol limit refusal, Redis idle closes |

ClickHouse-only cases (for example `clickhouse_oversize_body`, `clickhouse_http_idle_close_after_handshake`, `clickhouse_native_idle_close_after_handshake`, `production_profile_clickhouse_http_payload_at_015_max_value`, `production_profile_tls_tenant_auth_clickhouse`, and transport `clickhouse_hello_empty_password_refused`) require `--features clickhouse`. Transport reports 6 output tests by default (5 named + shared) and 8 with the feature. `opensearch_search_page_bounded` runs in the default build. The shared harness test `support::cluster::harness_profile_tests::production_profile_emitted_independently_of_commit_path` is compiled into every suite that includes `support/mod.rs`, so `operational_cluster_limits` reports **65** output tests by default and **75** with `--features clickhouse`. Last green full matrix (supporting evidence only): `/tmp/ss-031/verify-final.log`.

**Limits evidence details:** ClickHouse HTTP oversize returns `413` and drains a bounded number of remaining request bytes via `drain_after_limit_refusal` so the client reliably receives the response; version-log pagination uses `line_no < after_line` in `VersionLog::read_file_page` (`read_file_page_starts_at_line_zero_and_pages_without_gaps`); strict booleans and limit bounds are validated in `crates/config/src/validate.rs` (`parse_bool_literal`, `parse_bool_arg`, `parse_optional_bool_arg`).

Unit loop while developing limits:

```bash
cargo test -p spacestorage-handler-redis pubsub
cargo test -p spacestorage-conformance --features redis-dialect --test redis_limits
```

---

## 7. Milestone 7 — Protocol-path acceptance (FR-026–FR-028)

Re-run §1 parent suites plus spot checks that shipped refusals still hold:

```bash
cargo test -p spacestorage-conformance --features complete-product
```

No new refused operations; auth/limits apply on live listener paths only.

**Known residuals / behavior notes (documented honestly):**
- Production protocol handlers refresh projected identity before each request (`refresh_projected_identity`), and Prometheus always projects the live snapshot. Disable and rotation are therefore visible on the next request, including an already-open connection. Lab profile skips that refresh except on Prometheus. This is a per-request locking/projection cost.
- Redis `write_quorum` now defaults to `"two"` (`crates/handler-redis/src/commands/mod.rs`, `handler.rs`; previously level `None`), a global behavior change surfaced via `CONFIG GET/SET write_quorum`.
- S3 `bind_auth` derives `cluster_admin` from the owning principal login, but `session.principal` is the access-key id and `exec_opts()` does not set `cluster_admin`. Query-option role lookup by login therefore misses. This remains a documented residual, not a new S3 admin API.
- Passwordless `x-spacestorage-demo-auth` is refused by the shipped daemon. Lab seeding of `demo`/`demo` remains; process helpers use SigV4 and Basic.
- Idle close is wired for Redis, PostgreSQL, ClickHouse HTTP, S3, WebDAV, Cassandra, MongoDB, OpenSearch, ClickHouse native, and Prometheus. Process tests include `cassandra_idle_close_after_handshake`, `mongodb_idle_close_after_handshake`, `opensearch_idle_close_after_handshake`, `clickhouse_native_idle_close_after_handshake`, `prometheus_idle_close_after_handshake`, plus dribble/stall cases such as `webdav_put_stalled_body_closes_on_idle` and `webdav_collection_move_survives_idle_timeout_while_in_progress`.
- WebDAV `PROPFIND` pages catalog keys and refuses over `propfind_cap` without a partial tree. Process test: `webdav_propfind_listing_is_bounded`.
- Docker `docker/three-node/a.conf` does not set `production_profile` and uses plaintext. It is a lab smoke config, not production acceptance. `docker/README.md` states that separation.

Phase 14 process tests: `production_demo_header_refused_even_when_credential_exists`, `lab_demo_header_refused_on_shipped_daemon`, `disable_principal_refuses_next_request_on_shipped_listeners`, `disable_principal_refuses_next_redis_blocking_command`, `disable_principal_refuses_next_prometheus_request`, `disable_principal_refuses_next_clickhouse_request`, `password_rotation_refuses_next_session_request`, `s3_request_limit_matrix_independent_of_max_value`, `s3_large_content_length_respects_max_request_bytes`.

## INV → process test index (SC-018)

| Invariant | Process test |
| --- | --- |
| INV-001 | `stale_generation_apply_and_inflight_fence`, `stale_generation_replication_apply_refuses_without_catalog_mutation`, `delayed_apply_after_drop_refuses_without_catalog_mutation` |
| INV-002 | `leadership_matches_raft_after_leader_sigkill`, `leadership_matches_raft_after_leader_sigstop_resume` |
| INV-003 | `pinned_quorum_all_level_fails_when_one_pin_killed` (+ supplement `pinned_quorum_two_succeeds_with_denominator_three`) |
| INV-004 | `mongodb_rename_replica_visible_inventory_production` |
| INV-005 | `catalog_page_bounded`, `version_log_page_bounded`, `opensearch_search_page_bounded` |
| INV-006 | `mongodb_find_first_page_bounded`, `mongodb_find_unbounded_sorted_cold_first_page_bounded`, `mongodb_getmore_respects_max_result`, `cassandra_paging_bounded`, `cassandra_select_limit_bounded_after_restart`, `s3_list_first_page_bounded`, `s3_list_multipart_uploads_honors_max_uploads`, `s3_list_multipart_uploads_first_page_bounded_memory` |
| INV-007 | `pubsub_slow_subscriber_disconnected` |
| INV-008 | `redis_oversize_frame_native_error`, `postgresql_oversize_message`, `clickhouse_oversize_body`, `s3_oversize_request`, `webdav_oversize_request`, `prometheus_configured_request_cap_returns_413`, `s3_request_limit_matrix_independent_of_max_value`, `s3_large_content_length_respects_max_request_bytes`, `production_profile_s3_request_limit_matrix`, `redis_idle_close_after_handshake`, `postgresql_idle_close_after_handshake`, `s3_idle_close_after_handshake`, `webdav_idle_close_after_handshake`, `clickhouse_http_idle_close_after_handshake`, `webdav_put_stalled_body_closes_on_idle`, `webdav_collection_move_survives_idle_timeout_while_in_progress`, `webdav_idle_timeout_minute_units_close_before_two_minute_default` |
| FR-027 (pagination / hidden containers) | `s3_delete_bucket_nonempty_check_is_pagination_honest`, `s3_delete_bucket_multipart_upload_check_is_pagination_honest`, `s3_list_delimiter_continuation_does_not_repeat_prefix`, `webdav_copy_collection_own_members_are_pagination_honest`, `webdav_copy_collection_walk_is_pagination_honest`, `webdav_lock_listing_is_pagination_honest`, `hidden_webdav_locks_container_not_client_visible`, `webdav_propfind_listing_is_bounded` |

---

## Failure signatures

| Symptom | Likely cause |
| --- | --- |
| `ALL` write succeeds with one pin killed | Coordinator still uses `live` denominator (`crates/replication/src/coordinator.rs` around line 340/669; historical pre-fix `coordinator.rs:297`) |
| Survivor applies old generation payload | Missing apply fence in `apply_on_node` |
| `demo`/`demo` works with `production_profile` | Bootstrap not gated; principal projection not enforced |
| Oversize payload OOMs coordinator | Parser buffers full body before check |
| Pub/Sub memory grows without bound | Still using `UnboundedSender` in `pubsub.rs` |