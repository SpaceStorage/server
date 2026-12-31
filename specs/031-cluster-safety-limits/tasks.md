---
description: "Task list for cluster safety, credentials, and resource limits (031)"
---

# Tasks: Cluster Safety, Credentials, and Resource Limits

**Input**: Design documents from `specs/031-cluster-safety-limits/`

**Prerequisites**: `plan.md`, `spec.md`, `research.md`, `data-model.md`, `contracts/`, `quickstart.md`

**Tests**: Every user-story phase lists failing or `#[ignore]` process tests **before** the implementation tasks they guard. Process acceptance uses independent `spacestoraged` children via `crates/spacestoraged/tests/support/cluster.rs` (`NodePlan`, `Cluster::spawn_all`, `sigkill`, `restart`, `wait_ready`). Unit tests are necessary and are **not** substitutes for INV/SC process regressions. A case created `#[ignore]` in Setup/Foundational is un-ignored in the owning story phase; that un-ignore is an explicit task with the reason string updated to name the phase.

**Organization**: Phases are **strictly sequential** (Setup → Foundational → US1 → … → US8 → Polish). Do **not** treat user stories as a parallel implementation backlog. `[P]` marks independent **files** within one phase only — never two tasks that edit the same integration test file in parallel.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Different files, no dependency on an incomplete task in the same phase
- **[Story]**: `US1`–`US8` on story phases only; Setup, Foundational, and Polish omit story labels
- Every task names at least one concrete file path and states its acceptance check
- Quote `data-model.md` field constraints and contract numeric defaults **verbatim** where the task implements them
- Name which harness flag each process test arms: **`production_profile`** vs **`commit_path_production`** (orthogonal seams per spec Scope Note)

## Path Conventions

- Workspace root: `server/` (this repo)
- Crates touched: `crates/replication/`, `crates/node/`, `crates/controlplane/`, `crates/authz/`, `crates/config/`, `crates/internode/`, `crates/handler-{redis,postgresql,cassandra,s3,webdav,mongodb,prometheus,clickhouse,elasticsearch}/`, `crates/spacestoraged/`, `crates/conformance/`
- Process test binaries (new): `crates/spacestoraged/tests/operational_cluster_safety.rs`, `operational_cluster_credentials.rs`, `operational_cluster_transport.rs`, `operational_cluster_limits.rs`

---

## Phase 1: Setup (shared infrastructure)

**Purpose**: Config and harness seams for `production_profile` vs `commit_path_production`, rename-inventory key, and limit keys — without changing live daemon behaviour yet.

- [X] T001 Verify `.specify/feature.json` pins `"feature_directory": "specs/031-cluster-safety-limits"` and is not overwritten during implement; Check: file content matches pin, no new spec number allocated
- [X] T002 [P] Add `pub fn production_profile(cfg: &NodeConfig) -> bool` stub returning `false` beside existing `commit_path_production` in `crates/node/src/lib.rs`; Check: `cargo build -p spacestorage-node` succeeds and both seams are callable from tests without circular deps
- [X] T003 [P] Parse `cluster { production_profile; allow_plaintext_internode_lab_override false; }` into `NodeConfig` via `crates/config/src/model.rs` / `parser.rs` with serde defaults (`production_profile` false, `allow_plaintext_internode_lab_override` false); Check: unit test round-trips the block and missing keys decode to false
- [X] T004 Extend `crates/spacestoraged/tests/support/cluster.rs` `NodePlan` with explicit `production_profile: bool` and document how `write_config` emits `cluster { production_profile; }` vs lab; keep the `030` `commit_path_production` guard permanently armed (T120) without forcing `production_profile` on parent `028`/`029`/`030` suites; Check: `production_profile_emitted_independently_of_commit_path` shows the emitted config toggles `production_profile` while `commit_path_production` remains armed
- [X] T005 [P] Add `mongodb.rename_inventory` enum (`committed` | `local_catalog`) default **`committed`** per `contracts/resource-limits.md` in `crates/config/src/model.rs`; Check: deserialize test accepts `committed` and `local_catalog`
- [X] T006 [P] Add representative protocol limit fields to `NodeConfig` with contract defaults: `protocols.redis.max_frame_bytes` **512 MiB**, `protocols.redis.idle_timeout` **5m**, `protocols.redis.pubsub_queue_depth` **1024**; `protocols.postgresql.max_message_bytes` **64 MiB**, `protocols.postgresql.idle_timeout` **5m**; `protocols.clickhouse.max_body_bytes` **64 MiB**, `protocols.clickhouse.idle_timeout` **2m**; `protocols.s3.max_request_bytes` **64 MiB**, `protocols.s3.idle_timeout` **2m**; `protocols.webdav.max_request_bytes` **64 MiB**, `protocols.webdav.idle_timeout` **2m** in `crates/config/src/model.rs`; Check: defaults match `contracts/resource-limits.md` table verbatim and deserialize test passes

**Checkpoint**: `cargo test -p spacestorage-config` green; harness can spawn nodes with independent profile flags.

---

## Phase 2: Foundational (contracts and failing process skeletons)

**Purpose**: Land quickstart-named process tests as compiling `#[ignore]` targets plus red unit tests for coordinator/apply fences. No story implementation until this phase completes.

**⚠️ CRITICAL**: User-story phases must not start until every skeleton here compiles and parent conformance remains green.

- [X] T007 Create `crates/spacestoraged/tests/operational_cluster_safety.rs` importing `support/cluster.rs` with five `#[ignore = "un-ignored in US1/US2/US3: <test>"]` cases and empty/stub bodies: `pinned_quorum_all_level_fails_when_one_pin_killed`, `pinned_quorum_two_succeeds_with_denominator_three`, `stale_generation_apply_and_inflight_fence`, `leadership_matches_raft_after_leader_sigkill`, `mongodb_rename_replica_visible_inventory_production`; Check: `cargo test -p spacestoraged --test operational_cluster_safety` compiles and reports five ignored
- [X] T008 Create `crates/spacestoraged/tests/operational_cluster_credentials.rs` with three ignored cases: `production_profile_provisions_redis_survivor_after_leader_kill`, `production_profile_s3_or_webdav_unprovisioned_namespace_refused`, `durable_identity_restart_logout_revocation` (owned by US5 un-ignore); Check: compiles, three ignored
- [X] T009 Create `crates/spacestoraged/tests/operational_cluster_transport.rs` with three ignored cases: `prometheus_remote_write_requires_namespace_credential`, `clickhouse_hello_empty_password_refused`, `three_process_tls_internode_join_plaintext_startup_refused`; Check: compiles, three ignored
- [X] T010 Create `crates/spacestoraged/tests/operational_cluster_limits.rs` with fourteen ignored cases naming quickstart §6 exactly (`clickhouse_oversize_body` is `#[cfg(feature = "clickhouse")]`; default build lists 13 named + shared harness test = 14 output tests): `redis_oversize_frame_native_error`, `postgresql_oversize_message`, `clickhouse_oversize_body`, `s3_oversize_request`, `webdav_oversize_request`, `redis_idle_close_after_handshake`, `s3_idle_close_after_handshake`, `pubsub_slow_subscriber_disconnected`, `mongodb_find_first_page_bounded`, `cassandra_paging_bounded`, `s3_list_first_page_bounded`, `catalog_page_bounded`, `version_log_page_bounded`, `opensearch_search_page_bounded`; Check: compiles, fourteen ignored
- [X] T011 Write failing coordinator unit tests in `crates/replication/src/coordinator.rs` (`#[cfg(test)]`): when `live < pinned_in_domain`, success MUST NOT occur merely because `required_acks(live)` dropped — assert call sites pass explicit `required` from pin time; Check: tests fail on current `required_acks(live)` recomputation at the historical pre-fix `coordinator.rs:297` area (current code uses explicit `pinned_required` in `crates/replication/src/coordinator.rs`; unit tests `pinned_required_all_does_not_use_live_denominator`, `non_admitted_pin_stays_in_denominator_without_pinned_required`)
- [X] T012 Write failing apply-generation unit tests in `crates/node/src/quorum.rs` (`#[cfg(test)]`): `record.placement_generation < applied_generation` → conflict ack `placement_generation_changed`, zero catalog mutation (**INV-001**, `data-model.md` §1 validation); Check: fails before apply fence lands
- [X] T013 [GATE] Run parent regression from `quickstart.md` §1 without weakening assertions: `cargo test -p spacestoraged --test operational_cluster_commit`, `--test operational_cluster_data`, `--test operational_cluster_raft`, and `cargo test -p spacestorage-conformance --test commit_path_guard`; Check: all green with lab `production_profile: false` and existing `commit_path_production` on complete-product profile (SC-016 baseline)

**Exit criteria**: four new operational_cluster_* binaries compile with all cases ignored; T011–T012 red; T013 green; no edits to `028`/`029`/`030` test assertions.

---

## Phase 3: User Story 1 — Pinned quorum and generation fence (Priority: P1) 🎯 MVP

**Goal**: **INV-001**, **INV-003**; **SC-001**, **SC-002**; FR-001–FR-003, FR-005.

**Independent Test**: `cargo test -p spacestoraged --test operational_cluster_safety` green for the three US1 cases; leadership and rename cases stay ignored.

### Tests first

- [X] T014 [US1] Un-ignore and implement `pinned_quorum_all_level_fails_when_one_pin_killed` in `crates/spacestoraged/tests/operational_cluster_safety.rs`: three processes, RF 3, **`commit_path_production` true**, **`production_profile` false** (lab creds); write level **`ALL`** (full pinned cardinality); `SIGKILL` one pinned member → named full-cardinality refusal per `contracts/safety-fences.md` (`quorum_unsatisfiable` when `required > eligible_durable` before dial, or `quorum_miss` after attempts; both carry full `required:3`); Check: fails before T018–T023, green after coordinator fix (**SC-001** sole **INV-003** proof)
- [X] T015 [US1] Un-ignore and implement `pinned_quorum_two_succeeds_with_denominator_three` in the same file: same profile flags; write **`TWO`** with two distinct pinned durable acks succeeds; documents denominator three (**INV-003** supplement only, not sole proof); Check: green after coordinator fix
- [X] T016 [US1] Un-ignore and implement `stale_generation_apply_and_inflight_fence` in the same file: **`commit_path_production` true**; in-flight client write fails `placement_generation_changed` when generation advances; stale replication apply does not mutate catalog (**INV-001**); Check: fails before T020–T022, green after

### Implementation

- [X] T017 [US1] Change `coordinate_write_pinned` and `coordinate_read_pinned` in `crates/replication/src/coordinator.rs` to take explicit `required: u32` from `ReplicaView::level_*` over **`pinned_in_domain`** (`data-model.md` §1: `required_acks` from full pin count, not live count); remove denominator shrink via `level.required_acks(live)` when `live < pinned_in_domain` (**INV-003**); Check: T011 green
- [X] T018 [US1] Pass `level_outcome.required` from `crates/node/src/commit.rs` into coordinator dial paths (`PinnedOperationContext` fields `pinned_in_domain`, `generation`, `required_acks` per `data-model.md` §1); Check: `cargo test -p spacestorage-node commit` green and US1 quorum tests observe full-cardinality `required`
- [X] T019 [US1] Re-read applied `placement_generation` before replica dial and before returning success in `crates/replication/src/coordinator.rs` per `contracts/safety-fences.md` §Coordinator contract step 4; map mismatch to `placement_generation_changed` on client path; Check: generation unit coverage in `crates/node/src/commit.rs` if present stays green
- [X] T020 [US1] Enforce apply fence in `apply_on_node` in `crates/node/src/quorum.rs`: if `record.placement_generation < applied_generation(container)` return `ReplicaAck::conflict("placement_generation_changed")` without catalog mutation before `apply_record`; Check: T012 green
- [X] T021 [US1] Ensure client-originated replication frames carry current `placement_generation` on the apply path through `crates/replication/src/lib.rs` / coordinator frame build (field already on `ReplicationRecord` per research decision 3); Check: stale-generation process case asserts no survivor catalog change
- [X] T022 [US1] Stabilize error mapping for `placement_generation_changed`, `quorum_miss`, `quorum_unsatisfiable` per `contracts/safety-fences.md` on commit and replication ack surfaces touched by US1; Check: unit test or commit error Display test names match contract table

**Checkpoint**: US1 three safety tests green; `leadership_matches_raft_after_leader_sigkill` and `mongodb_rename_replica_visible_inventory_production` still ignored.

---

## Phase 4: User Story 2 — Leadership follows current Raft role (Priority: P1)

**Goal**: **INV-002**; **SC-003**; FR-004.

**Independent Test**: `leadership_matches_raft_after_leader_sigkill` green; US1 cases remain green.

### Tests first

- [X] T023 [US2] Un-ignore and implement `leadership_matches_raft_after_leader_sigkill` in `crates/spacestoraged/tests/operational_cluster_safety.rs`: **`production_profile` false** (lab per quickstart §2); three voters; `GET /v1/cluster/leadership` on new leader and restarted ex-leader after `SIGKILL`; metadata write on non-leader refused `not_leader`; Check: fails before T025–T028

### Implementation

- [X] T024 [US2] Add failing admin HTTP tests in `crates/node/src/handler/admin_http.rs` (`#[cfg(test)]` or integration) expecting `GET /v1/cluster/leadership` JSON `{ "leader": bool, "holder": "<node_id>", "term": u64 }` from openraft **at request time** (`LeadershipView` in `data-model.md` §2); Check: fails before route exists — **evidence 2026-12-25**: route-level behavior (live leader flag after SIGKILL/SIGSTOP and refusal on ex-leader) is proven by process tests `leadership_matches_raft_after_leader_sigkill` and `leadership_matches_raft_after_leader_sigstop_resume`; the unit test in `admin_http.rs` only asserts the JSON field names (`leadership_json_field_names`).
- [X] T025 [US2] Implement `GET /v1/cluster/leadership` in `crates/node/src/handler/admin_http.rs` delegating to `ControlPlane` / `RaftGroup::is_leader()` without a stale process-local cache (**INV-002**); Check: T024 green
- [X] T026 [US2] Return HTTP **409** JSON `{ "code": "not_leader" }` on leadership-gated cluster metadata mutations when `!is_leader()` in `crates/node/src/handler/admin_http.rs` and existing control-plane forward append entrypoints per `contracts/safety-fences.md`; Check: process test metadata write refusal green
- [X] T027 [US2] Replace stale `raft = "leader"` display in `crates/node/src/handler/ui_reads.rs` with live openraft leadership for operator-visible UI fields cited in `research.md` decision 4; Check: UI test or manual snapshot test if present compiles; no false leader after step-down in harness poll

**Checkpoint**: US1 + US2 safety tests green; rename case still ignored.

---

## Phase 5: User Story 3 — MongoDB rename replica-visible inventory (Priority: P1)

**Goal**: **INV-004**; **SC-004**; FR-006–FR-007.

**Independent Test**: T029–T031 inventory implementation complete; `mongodb_rename_replica_visible_inventory_production` remains `#[ignore]` until US5 provisioning (T091) — not a Phase 5 green gate.

### Tests first

- [X] T028 [US3] Write full `mongodb_rename_replica_visible_inventory_production` test body in `crates/spacestoraged/tests/operational_cluster_safety.rs`: **`production_profile` true AND `commit_path_production` true**; three-process rename after docs at write `TWO`; survivor `QUORUM` read under new name (will call `provision_tenant_principal_via_admin` in T091); keep case `#[ignore = "un-ignore after US5 provisioning (T091)"]` — must compile, not a Phase 5 exit gate; Check: `cargo test -p spacestoraged --test operational_cluster_safety` compiles and reports the rename case ignored

### Implementation

- [X] T029 [US3] Wire `mongodb.rename_inventory` default **`committed`** into rename path selection in `crates/handler-mongodb/src/command.rs` reading config from node; allow **`local_catalog`** only when `!production_profile()` (**FR-007**); Check: unit test refuses `local_catalog` when `production_profile` true
- [X] T030 [US3] Strengthen production rename to inventory via `commit_path::inventory_committed_rows` / replica-visible read only — populate `RenameInventory` shape (`document_rows`, `index_sidecar_rows`, `inventory_generation` per `data-model.md` §3) before source drop; Check: no production success path uses unstitched local catalog only
- [X] T031 [US3] Add explicit lab-only test config assertion (ignored in production suite) that `local_catalog` mode is reachable only with `production_profile: false` in `crates/handler-mongodb/src/command.rs` or harness doc test; Check: production-profile CI does not count lab fallback toward SC-004

**Checkpoint**: US3 inventory implementation landed (T029–T031); `mongodb_rename_replica_visible_inventory_production` still ignored; the four US1/US2 safety tests in `operational_cluster_safety` remain green.

---

## Phase 6: User Story 4 — Provisioned credentials; fail-closed listeners (Priority: P1)

**Goal**: FR-008–FR-011; **SC-005**, **SC-006**.

**Independent Test**: US4 implementation (T034–T039) landed; Redis/S3/WebDAV process cases may stay ignored or failing until US5 (T092) — not a Phase 6 exit gate.

### Tests first

- [X] T032 [US4] Write full `production_profile_provisions_redis_survivor_after_leader_kill` test body in `crates/spacestoraged/tests/operational_cluster_credentials.rs`: **`production_profile` true**; explicit admin provision before Redis AUTH (via T034 helper when run); `demo`/`demo` and `cassandra`/`cassandra` fail on all three processes; survivor AUTH after leader `SIGKILL`; keep `#[ignore = "un-ignore in Phase 7 (T092) after cluster principal projection (T044)"]` — must compile, not a Phase 6 exit gate; Check: compiles with case ignored
- [X] T033 [US4] Write full `production_profile_s3_or_webdav_unprovisioned_namespace_refused` test body in the same file: **`production_profile` true**; provisioned namespace succeeds on survivor; unprovisioned namespace refused before data path; keep `#[ignore = "un-ignore in Phase 7 (T092) after cluster principal projection (T044)"]` — must compile, not a Phase 6 exit gate; Check: compiles with case ignored

### Implementation

- [X] T034 [US4] Implement `provision_tenant_principal_via_admin` (and admin login helpers as needed) in `crates/spacestoraged/tests/support/cluster.rs` using `027` admin HTTP surfaces — harnesses MUST NOT rely on silent lab tenant logins (**FR-011**); Check: helper compiles and is invoked from ignored T032/T033 bodies; required green path is T092/T091
- [X] T035 [US4] Gate installation of bootstrap tenant principals (`demo`/`demo`, `cassandra`/`cassandra`) on `!production_profile(&cfg)` in `crates/node/src/lifecycle.rs` and seed path in `crates/node/src/lib.rs`; with **`production_profile` true** only `CLUSTER_ADMIN` bootstrap from config remains per `contracts/production-profile.md`; Check: unit test shows lab logins absent when profile true — **evidence 2026-12-25**: production-branch refusal is proven by production-profile process tests (`production_profile_provisions_redis_survivor_after_leader_kill`, `production_profile_postgresql_provisioned_scram_and_refusals`, `production_profile_cassandra_provisioned_and_lab_refused`, `production_profile_clickhouse_provisioned_native_http_and_refusals`, `production_profile_opensearch_basic_bearer_and_refusals`, `production_profile_mongodb_provisioned_and_lab_refused`) which launch daemons with `production_profile: true` and assert lab defaults fail; there is no separate unit test for the `seed_lab_tenant_principals` early-return branch.
- [X] T036 [US4] When `production_profile` and namespace has no projected tenant principal, refuse Redis session before data commands in `crates/handler-redis/src/handler.rs` (**FR-010**); lab logins MUST NOT authenticate (**FR-009**); Check: T032 green after T092
- [X] T037 [P] [US4] Same fail-closed namespace principal check for S3 in `crates/handler-s3/src/dispatch.rs`; Check: T033 green on S3 branch after T092
- [X] T038 [P] [US4] Same fail-closed namespace principal check for WebDAV in `crates/handler-webdav/src/handler.rs`; Check: T033 green on WebDAV branch after T092
- [X] T039 [US4] Document in-process positive control that `production_profile` false still allows lab harness defaults for parent suites — no change to `operational_cluster_commit` lab matrix (**CC-007**); Check: T013 parent gate re-run still green

**Checkpoint**: US4 fail-closed implementation landed (T034–T039); T032/T033 and `durable_identity_restart_logout_revocation` may remain ignored until Phase 7 — do not claim **SC-005**/**SC-006** or credentials process suites green here.

---

## Phase 7: User Story 5 — Durable cluster identity and revocation (Priority: P1)

**Goal**: FR-012–FR-015; **SC-004** (rename process proof, T091), **SC-005**, **SC-006**, **SC-007**.

**Independent Test**: T040, T091, and T092 green — full `operational_cluster_credentials` plus rename production case in `operational_cluster_safety`.

### Tests first

- [X] T040 [US5] Un-ignore and implement `durable_identity_restart_logout_revocation` in `crates/spacestoraged/tests/operational_cluster_credentials.rs`: **`production_profile` true**; provision principal; auth after one process restart; disabled principal refused; admin logout on node A → node B refuses token on next admin request; Check: fails before T042–T049

### Implementation

- [X] T041 [US5] Extend `ClusterState` in `crates/controlplane/src/cluster.rs` with `principals: BTreeMap<Uuid, PrincipalRecord>` and `session_revocations: BTreeMap<[u8; 32], u64>` per `data-model.md` §5–§7 (`namespace_binding: Option<Uuid>` exactly one namespace for tenants — **CC-004**); Check: old snapshot without maps decodes empty
- [X] T042 [US5] Add `ClusterOp::{UpsertPrincipal, DisablePrincipal, RevokeSession}` apply semantics in `crates/controlplane/src/cluster.rs` per `contracts/production-profile.md` table; Check: unit tests for upsert, disable, revoke ordering
- [X] T043 [US5] Fold principals and revocations through openraft apply in `crates/controlplane/src/openraft_store.rs` so `cluster_snapshot()` exposes maps on every node after reload; Check: reload test with principal + revocation rows
- [X] T044 [US5] Extend `sync_from_cluster` in `crates/node/src/lifecycle.rs` to project `ClusterState.principals` into each node's `PrincipalStore`; principal missing on survivor projection → treat as disabled (**FR-013**); Check: unit/integration projection test
- [X] T045 [US5] Wire admin principal create/rotate/disable paths in `crates/node/src/handler/admin_http.rs` to leader-only `UpsertPrincipal` / `DisablePrincipal` (**FR-008**); Check: cluster op appended on leader only, followers return 409 `not_leader` (US2; no silent forwarding) — **evidence 2026-12-25**: `principal_upsert` requires resolved `CLUSTER_ADMIN`; follower identity/key mutation returns 409 `not_leader`; transient openraft `ForwardToLeader` maps to `ControlPlaneError::NotLeader` (`map_client_write_error`).
- [X] T046 [US5] Change `POST /v1/auth/logout` in `crates/node/src/handler/admin_http.rs` to append `RevokeSession { token_hash, revoked_at_micros }` to cluster log (**FR-014**); Check: logout integration test records op
- [X] T047 [US5] Validate HMAC admin sessions against projected `session_revocations` in `crates/authz/src/session.rs`, not only issuing-process `SessionTokenStore::revoked` (**FR-015**); Check: T040 logout cross-node case green — **evidence 2026-12-25**: `session_auth::{auth_read,auth_mutate}` call `refresh_session_revocations(node)` to project committed `ClusterState.session_revocations` into the local `SessionTokenStore` before resolving any session; `durable_identity_restart_logout_revocation` green and the credentials suite passed 5 consecutive full runs.
- [X] T048 [US5] Pre-append validation for principal cluster ops in `crates/controlplane/src/lib.rs` (leader checks, `namespace_binding` uniqueness, disabled refusal); Check: `cargo test -p spacestorage-controlplane` green without weakening `028`/`029` predicate tests
- [X] T091 [US5] Un-ignore and run `mongodb_rename_replica_visible_inventory_production` in `crates/spacestoraged/tests/operational_cluster_safety.rs` with **`production_profile` true AND `commit_path_production` true**, calling `provision_tenant_principal_via_admin` (T034) after cluster principal projection (T044) exists; Check: green (**SC-004**); survivor `QUORUM` read under the new name; lab `local_catalog` not counted toward acceptance
- [X] T092 [US5] Un-ignore and run `production_profile_provisions_redis_survivor_after_leader_kill` and `production_profile_s3_or_webdav_unprovisioned_namespace_refused` in `crates/spacestoraged/tests/operational_cluster_credentials.rs` after T044 projection; Check: both green (**SC-005**, **SC-006**)

**Checkpoint**: T040 `durable_identity_restart_logout_revocation`, T091, and T092 green; full `operational_cluster_credentials` binary green; **SC-004**/**SC-005**/**SC-006**/**SC-007** satisfied; milestones 3 and 4 claimed only at this exit — not in Phase 5 or Phase 6.

---

## Phase 8: User Story 6 — Prometheus, ClickHouse, internode TLS (Priority: P1)

**Goal**: FR-016–FR-020; **SC-008**–**SC-010**.

**Independent Test**: `cargo test -p spacestoraged --test operational_cluster_transport` green.

### Tests first

- [X] T049 [US6] Un-ignore and implement `prometheus_remote_write_requires_namespace_credential` in `crates/spacestoraged/tests/operational_cluster_transport.rs`: **`production_profile` true** when prometheus port enabled; unauthenticated → HTTP 401 `authentication_required`; namespace-bound credential accepted only for bound namespace (**CC-006**: `/metrics` scrape stays unauthenticated); Check: fails before T053
- [X] T050 [US6] Un-ignore and implement `clickhouse_hello_empty_password_refused` in the same file when ClickHouse listener compiled/enabled; Check: fails before ClickHouse gate
- [X] T051 [US6] Un-ignore and implement `three_process_tls_internode_join_plaintext_startup_refused` in the same file: **`production_profile` true** + TLS on internode; join succeeds over TLS; startup with `plaintext;` on internode/replication fails `plaintext_internode_refused` unless `allow_plaintext_internode_lab_override true`; Check: fails before T056–T058

### Implementation

- [X] T052 [US6] Require `Authorization: Bearer <access_key>` or `X-SpaceStorage-Access-Key: <key>` on Prometheus remote write/read/query in `crates/handler-prometheus/` and `crates/node/src/handler/prometheus.rs` per `contracts/transport-auth.md`; cross-namespace → 403 `namespace_mismatch`; Check: T049 green
- [X] T053 [P] [US6] Refuse ClickHouse HTTP Hello with empty password before query execution in `crates/handler-clickhouse/src/auth.rs` / `http.rs`; Check: T050 green
- [X] T054 [US6] When entrypoint declares `tls { ... }`, negotiate TLS on fabric listener in `crates/node/src/handler/fabric.rs` (**FR-018**, **CC-003**); Check: TLS material from config loads
- [X] T055 [US6] Use TLS on internode/replication dialer in `crates/internode/` (and `dial_replica` call sites) when peer config declares tls; plaintext client to TLS port fails handshake (**FR-020**); Check: three-process TLS join leg compiles
- [X] T056 [US6] Add `validate_transport_security` during daemon startup in `crates/node/src/lifecycle.rs`: if `production_profile(&cfg)` and `internode` or `replication` is `plaintext;` → startup error `plaintext_internode_refused` unless `allow_plaintext_internode_lab_override` is **true** (default **false**); Check: T051 plaintext startup case green
- [X] T057 [US6] Extend `crates/spacestoraged/tests/support/cluster.rs` with TLS cert/ca fixtures for three-process internode tests (**SC-010**); Check: transport test spawns without manual cert paste

**Checkpoint**: `operational_cluster_transport` binary green.

---

## Phase 9: User Story 7 — Frame caps and idle timeouts (Priority: P1)

**Goal**: **INV-008**; **SC-011**, **SC-012**; FR-021–FR-022.

**Independent Test**: oversize + idle cases in `operational_cluster_limits.rs` green for US7; pagination and pubsub cases stay ignored until US8.

### Tests first

- [X] T058 [US7] Un-ignore and implement `redis_oversize_frame_native_error` in `crates/spacestoraged/tests/operational_cluster_limits.rs`: exceed `protocols.redis.max_frame_bytes` default **512 MiB**; expect `-ERR protocol limit exceeded`; harness asserts no RSS growth proportional to oversized payload; Check: fails before Redis parser cap
- [X] T059 [US7] Un-ignore and implement `postgresql_oversize_message` exceeding `protocols.postgresql.max_message_bytes` default **64 MiB** with PostgreSQL-native error in the same file; Check: fails before postgresql cap
- [X] T060 [US7] Un-ignore and implement `clickhouse_oversize_body` exceeding `protocols.clickhouse.max_body_bytes` default **64 MiB**; Check: fails before CH cap
- [X] T061 [US7] Un-ignore and implement `s3_oversize_request` exceeding `protocols.s3.max_request_bytes` default **64 MiB**; Check: fails before S3 cap
- [X] T062 [US7] Un-ignore and implement `webdav_oversize_request` exceeding `protocols.webdav.max_request_bytes` default **64 MiB**; Check: fails before WebDAV cap
- [X] T063 [US7] Un-ignore and implement `redis_idle_close_after_handshake` using `protocols.redis.idle_timeout` default **5m** (stream-oriented **SC-012** sample); Check: fails before idle wiring
- [X] T064 [US7] Un-ignore and implement `s3_idle_close_after_handshake` using `protocols.s3.idle_timeout` default **2m** (HTTP-oriented **SC-012** sample); Check: fails before idle wiring

### Implementation

- [X] T065 [P] [US7] Enforce incremental read cap and native Redis error in `crates/handler-redis/` listener/parser — abort before retaining full oversize payload in coordinator RAM; Check: T058 green, at-limit payload per `015` still succeeds in unit test
- [X] T066 [P] [US7] Enforce `protocols.postgresql.max_message_bytes` incremental cap in `crates/handler-postgresql/`; Check: T059 green
- [X] T067 [P] [US7] Enforce `protocols.clickhouse.max_body_bytes` on HTTP body read in `crates/handler-clickhouse/src/http.rs`; Check: T060 green
- [X] T068 [P] [US7] Enforce `protocols.s3.max_request_bytes` on S3 HTTP request read in `crates/handler-s3/`; Check: T061 green
- [X] T069 [P] [US7] Enforce `protocols.webdav.max_request_bytes` in `crates/handler-webdav/`; Check: T062 green
- [X] T070 [US7] Implement post-handshake idle close with `tokio::select!` and `protocols.redis.idle_timeout` **5m** on Redis accept loop; Check: T063 green
- [X] T071 [US7] Implement post-handshake idle close with `protocols.postgresql.idle_timeout` **5m** on PostgreSQL connection serve path; Check: optional companion to T063 if test uses PostgreSQL instead
- [X] T072 [US7] Implement post-handshake idle close with `protocols.s3.idle_timeout` **2m** on S3 HTTP serve loop; Check: T064 green
- [X] T093 [US7] Implement post-handshake idle close with `tokio::select!` and `protocols.clickhouse.idle_timeout` **2m** in `crates/handler-clickhouse/src/http.rs` (**FR-022** / **INV-008**); Check: unit or handler test — connection closes after idle; no worker-thread block on close path. Process proof added later: `clickhouse_http_idle_close_after_handshake` (`--features clickhouse`, 2026-12-28 limits suite).
- [X] T094 [US7] Implement post-handshake idle close with `tokio::select!` and `protocols.webdav.idle_timeout` **2m** in `crates/handler-webdav/` (**FR-022** / **INV-008**); Check: unit or handler test — same as T093. Process proof added later: `webdav_idle_close_after_handshake` (2026-12-28 limits suite).
- [X] T073 [US7] Plumb `ProtocolLimitSettings` from `crates/config/` into each handler at listener install in `crates/node/src/lib.rs` or handler factories; defaults MUST be ≥ `015` documented maxima (**FR-021**); Check: `cargo test -p spacestorage-config` + handler smoke tests green

**Checkpoint**: seven US7 process limit tests green (oversize + Redis/S3 idle per **SC-012**); T093 and T094 idle wiring verified by unit/handler tests; pubsub/pagination cases still ignored.

---

## Phase 10: User Story 8 — Pub/Sub, pagination, coordinator page paths (Priority: P1)

**Goal**: **INV-005**–**INV-007**; **SC-013**–**SC-015**; FR-023–FR-025.

**Independent Test**: remaining seven `operational_cluster_limits` cases green.

### Tests first

- [X] T074 [US8] Un-ignore and implement `pubsub_slow_subscriber_disconnected` in `crates/spacestoraged/tests/operational_cluster_limits.rs`: `protocols.redis.pubsub_queue_depth` default **1024**; slow consumer disconnected; metric `spacestorage_redis_pubsub_slow_disconnect_total` increments; other subscriber continues (**INV-007**); Check: fails before T076
- [X] T075 [US8] Un-ignore and implement `mongodb_find_first_page_bounded`, `cassandra_paging_bounded`, and `s3_list_first_page_bounded` in the same file on fixtures larger than one page with harness bounded-memory contract (**INV-006**, **SC-014**); Check: fail before iterator pagination lands
- [X] T076 [US8] Un-ignore and implement `catalog_page_bounded`, `version_log_page_bounded`, and `opensearch_search_page_bounded` in the same file (**INV-005**, **SC-015**); Check: fail before page APIs land

### Implementation

- [X] T077 [US8] Replace `UnboundedSender<PushFrame>` with `tokio::sync::mpsc::channel(cap)` where `cap = protocols.redis.pubsub_queue_depth` default **1024** in `crates/handler-redis/src/pubsub.rs`; on saturation **disconnect slow subscriber** per research decision 10; increment `spacestorage_redis_pubsub_slow_disconnect_total`; Check: T074 green and `cargo test -p spacestorage-handler-redis pubsub` green
- [X] T078 [US8] MongoDB `find` first page via streaming cursor / committed read iterator with `limit` — no production `cat.keys()` full collect when commit path armed — in `crates/handler-mongodb/src/command.rs`; Check: T075 Mongo case green
- [X] T079 [P] [US8] Cassandra paging state backed by store iterator without full primary-key `Vec` in `crates/handler-cassandra/`; Check: T075 Cassandra case green
- [X] T080 [P] [US8] S3 `ListObjectsV2` walks object index page-at-a-time with opaque continuation token in `crates/handler-s3/`; Check: T075 S3 case green
- [X] T081 [P] [US8] Catalog admin list endpoints accept `limit` + `PageCursor` and read one page without loading entire namespace into RAM (admin HTTP / catalog exec path); Check: T076 catalog case green
- [X] T082 [P] [US8] Version-log query page path streams one page from segment scan in `crates/storage/src/version_log.rs` or admin query handler without full log `Vec`; Check: T076 version-log case green
- [X] T083 [P] [US8] OpenSearch search/page path uses store-backed iterator with page size bound — no full-index RAM load for ordinary search in `crates/handler-elasticsearch/src/routes/search.rs`; Check: T076 OpenSearch case green — **evidence 2026-12-25**: bounded `STORED` blocks (256 docs / 64 KiB) + `CHUNK_INDEX` lookup with legacy fallback and owned `SearchResponse::into_json` avoid whole-column inflation and page `_source` clones; `opensearch_search_page_bounded` green.
- [X] T084 [US8] Add harness bounded RSS or byte-read ceiling assertions shared by T075–T076 in `crates/spacestoraged/tests/operational_cluster_limits.rs` per `quickstart.md` §6; Check: failures print diagnostic when coordinator materializes full set

**Checkpoint**: all fourteen `operational_cluster_limits` cases green.

---

## Phase 11: Polish and cross-cutting concerns

**Purpose**: **SC-016**–**SC-018**; FR-026–FR-028; parent suite gate; deferred scope unchanged.

- [X] T085 [GATE] Re-run `quickstart.md` §1 parent regression unchanged: `cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture`, `cargo test -p spacestoraged --test operational_cluster_data`, `cargo test -p spacestoraged --test operational_cluster_raft`, `cargo test -p spacestorage-conformance --test commit_path_guard`; Check: green, no relaxed assertions (**SC-016**, **CC-007**) — **evidence 2026-12-25 (final code)**: `operational_cluster_commit` 45 passed, `operational_cluster_data` 3, `operational_cluster_raft` 2, `operational_cluster_cli` 3, `operational_cluster_drain` 5, `operational_cluster_definitions` 4, `operational_cluster_restore` 2, `operational_cluster_five` 8, `commit_path_guard` 4 passed; all 0 failed / 0 ignored.
- [X] T086 [GATE] Run full 031 operational suites: `cargo test -p spacestoraged --test operational_cluster_safety`, `--test operational_cluster_credentials`, `--test operational_cluster_transport`, `--test operational_cluster_limits` `-- --nocapture`; Check: all green (**SC-018** INV map satisfied via quickstart names) — **evidence 2026-12-25 (final code)**: `operational_cluster_safety` 8 passed (7 named + shared harness test); `operational_cluster_credentials` 12 passed (11 named + shared); `operational_cluster_transport -- --test-threads=1` 3 passed (2 named + shared) and with `--features clickhouse` 4 passed (3 named + shared); `operational_cluster_limits` default 15 passed (14 named + shared) and `--features clickhouse` 16 passed (15 named + shared); `operational_cluster_commit` 45, `operational_cluster_data` 3, `operational_cluster_raft` 2, `operational_cluster_cli` 3, `operational_cluster_drain` 5, `operational_cluster_definitions` 4, `operational_cluster_restore` 2, `operational_cluster_five` 8 passed; `spacestorage-handler-redis` 69 passed (including pubsub lib + integration); `spacestorage-conformance --features redis-dialect --test redis_limits` 15 passed; `opensearch_search_page_bounded` previously repeated 5× at 384 KiB RSS delta vs 4736 KiB ceiling (pre-fix failure 4752 KiB). Regressions fixed during convergence: Cassandra schema persistence race (`schema_persist_lock` + unique temp paths, unit regression `concurrent_atomic_writes_do_not_race_the_temp_path`); drain/quorum bootstrap member record now committed to the cluster log (`ClusterOp::AdmitMember` in `lifecycle.rs`) so followers retain the bootstrap pin as admitted after replay (INV-003 / 029 SC-001, `operational_cluster_drain` 5/5); catalog console query options propagate explicit granted `cluster_admin` (`console_backend.rs`) instead of deriving admin from a login string.
- [X] T087 [GATE] Merge gate: `cargo test -p spacestorage-conformance` and `cargo test -p spacestorage-conformance --features complete-product`; Check: green (**SC-017** deferred rows still deferred; no `009` ledger edits) — **evidence 2026-12-25 (final code)**: default conformance 566 passed / 0 failed / 0 ignored across 256 binaries; complete-product conformance 1966 passed / 0 failed / 0 ignored across 256 binaries (includes `os_regression_fence` 3 and `os_concurrency` 12); ClickHouse `ch-complete` targeted 9 binaries (including `ch_default_auth_gate`, `ch_ui_authz`, `ch_complete_native`, `ch_complete_faults`, `ch_core_durability`, `ch_core_gate`, `ch_core_wire`, `ch_storage_merge_policy`, `ch_types_formats`) 71 passed / 0 failed; `commit_path_guard` 4 passed; `redis_limits` 15 passed; `operational_cluster_commit` 45, `data` 3, `raft` 2, `cli` 3, `drain` 5, `definitions` 4, `restore` 2, `five` 8 passed. Fixed concurrent index-creation race (`create_index_inner` per-engine `create_lock`) and Cassandra schema persistence temp-file race (`schema_persist_lock` + unique temp path). `docs/production-readiness.md` remains NOT PRODUCTION READY and `009` Deferred rows are untouched.
- [X] T088 Audit `crates/handler-{redis,postgresql,cassandra,mongodb,s3,webdav,clickhouse,prometheus,elasticsearch}/` and `crates/node/src/handler/` listeners for **FR-026** (no new protocol operations previously refused by name in parent specs) and **FR-027** — auth and limits are enforced on the live daemon path for every shipped listener (Redis, PostgreSQL, Cassandra, MongoDB, S3, WebDAV, ClickHouse, OpenSearch, vector, timeseries); Check: written pass/fail note in implement report only (no new spec files) — **evidence 2026-12-25**: FR-026 holds (no new parent-refused protocol operations were added; full default and complete-product conformance green, including `commit_path_guard`). FR-027: auth, limits, timeouts, pagination, and durability honesty are wired on live `spacestoraged` listeners for Redis, PostgreSQL, Cassandra, MongoDB, S3, WebDAV, ClickHouse, and OpenSearch (process suites `operational_cluster_credentials`, `operational_cluster_transport`, `operational_cluster_limits`, plus conformance). Vector and timeseries have no standalone listener/entrypoint in `spacestoraged`; they are embedded engines reached through the shipping protocol dialects (query/HTTP/Redis/S3/WebDAV/Cassandra/ClickHouse) and therefore inherit those listeners' auth and limits. No standalone vector/timeseries process entrypoint exists to test. **Correction 2026-12-28:** the timeout claim above was broader than the implementation. Idle close is process-tested for Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV. Cassandra, MongoDB, OpenSearch, and ClickHouse native do not close idle connections. FR-027 remains open for that timeout gap and for WebDAV `PROPFIND` full-key materialization.
- [X] T089 Confirm out-of-scope items from `spec.md` [What stays deferred] were not implemented (encryption at rest, restore version-log write path, CH/OS multi-process proofs, vector CRC, audit sinks, `/metrics` scrape auth, `docs/production-readiness.md`, `009` Deferred rows, new protocol verbs); Check: `git diff` shows no ledger or deferred-doc false completions
- [X] T090 [P] Run focused unit loops from `quickstart.md` §6 during polish regression: `cargo test -p spacestorage-handler-redis pubsub` and any existing `crates/spacestoraged/tests/redis_limits` if present; Check: green alongside process suites — **evidence 2026-12-25**: `spacestorage-handler-redis pubsub` 3 lib + 5 integration passed; the Redis limits test is `crates/conformance/tests/redis_limits.rs` and passed 15 with `-p spacestorage-conformance --features redis-dialect --test redis_limits`.
- [X] T095 One representative at-limit success check per frame family (Redis, PostgreSQL, ClickHouse HTTP, S3, WebDAV): payload at the documented `015` maximum succeeds while one byte over fails with the native error — extend `crates/spacestoraged/tests/operational_cluster_limits.rs` or existing handler unit tests if a process test would be huge; Check: five at-limit successes and five oversize refusals
- [X] T096 Verify join-secret authentication from `011` is unchanged (no new join bypass, no plaintext join in production profile): review internode join auth in `crates/internode/` and membership paths touched by US6 TLS only; Check: `git diff` on join auth shows no behavior change beyond TLS listener/dialer from T054–T056; parent membership tests named in `quickstart.md` stay green (**FR-031**)

---

## Dependencies and execution order

### Phase dependencies (strictly sequential)

| Phase | Depends on | Delivers |
| --- | --- | --- |
| 1 Setup | — | Profile/limit config seams, harness flags |
| 2 Foundational | 1 | Ignored process matrix, red coordinator/apply unit tests, SC-016 baseline |
| 3 US1 | 2 | **MVP**: quorum + generation fences (**INV-001**, **INV-003**) |
| 4 US2 | 3 | Leadership honesty (**INV-002**) |
| 5 US3 | 3 | Rename inventory implementation (**INV-004** code path) — needs commit path from US1; **SC-004** process proof not claimed here |
| 6 US4 | 2 | Credential fail-closed listeners + harness provision helper (**FR-011**); **SC-005**/**SC-006** process proof not claimed here |
| 7 US5 | 6 | Durable principals + revocation; **SC-004** (T091), **SC-005**/**SC-006** (T092), **SC-007** (T040); milestones 3–4 |
| 8 US6 | 6–7 | Prometheus/ClickHouse/TLS (**SC-008**–**SC-010**) |
| 9 US7 | 2 | Frame + idle limits (**INV-008** partial) |
| 10 US8 | 9 | Pub/Sub + pagination + page paths (**INV-005**–**INV-007**) |
| 11 Polish | 3–10 | Parent + conformance gates (**SC-016**–**SC-018**) |

Phase 5 exits with inventory code only — `mongodb_rename_replica_visible_inventory_production` stays ignored until **T091** (admin provision + projection). Phase 6 exits with US4 handler/helper code — T032/T033 stay ignored until **T092**. Phase 7 exit (**T040**, **T091**, **T092** green) is the only checkpoint that claims **SC-004**, **SC-005**, **SC-006**, **SC-007**, and milestones 3–4.

### Profile matrix (harness)

| Story | Typical `production_profile` | Typical `commit_path_production` |
| --- | --- | --- |
| US1 quorum/generation | false (lab creds) | **true** |
| US2 leadership | false | optional |
| US3 rename | **true** | **true** |
| US4–US7 credentials/TLS | **true** | optional (pagination on commit surfaces uses commit when armed) |
| US8 limits | **true** for tenant auth on limit tests | optional |
| Polish §1 parent gate | false | true on complete-product |

### Within each user story

1. Un-ignore / write failing process tests (and any red unit tests listed).
2. Implement production code in dependency order (coordinator before handlers, cluster state before projection).
3. Re-run story checkpoint before the next phase starts.

### Parallel opportunities (within-phase only)

- Phase 1: T003, T005, T006 different files — `[P]`.
- Phase 6: T037, T038 handlers — `[P]` after T036 pattern exists.
- Phase 9: oversize handler tasks T065–T069 — `[P]`; T058–T064 and T075–T076 serialize on `operational_cluster_limits.rs` (no `[P]` on those test tasks); idle T070–T072 and T093–T094 serialize per crate if needed.
- Phase 10: T079–T083 pagination surfaces — `[P]` across handler crates; T074–T076 serialize on the same limits test file.

Do **not** parallelize edits to the same `operational_cluster_*.rs` file.

---

## Implementation strategy

### MVP first (User Story 1 only)

1. Complete Phase 1 Setup and Phase 2 Foundational.
2. Complete Phase 3 US1 (quorum + generation).
3. **Stop and validate**: `cargo test -p spacestoraged --test operational_cluster_safety` for the three US1 tests; T013 parent gate still green.

### Incremental delivery

Proceed phase order US2 → US8 → Polish. Each phase adds process regressions without weakening prior phases or parent `028`/`029`/`030` suites.

### Suggested verify commands (from `quickstart.md`)

```bash
cargo test -p spacestoraged --test operational_cluster_safety -- --nocapture
cargo test -p spacestoraged --test operational_cluster_credentials -- --nocapture
cargo test -p spacestoraged --test operational_cluster_transport -- --nocapture
cargo test -p spacestoraged --test operational_cluster_limits -- --nocapture
cargo test -p spacestorage-conformance --features complete-product
```

---

## Notes

- Task IDs are sequential T001–T121 (T091–T096 added for checkpoint/order fixes; T097–T110 are convergence phases; T111–T121 are Phase 14). Mark `[X]` only when the acceptance check is actually green. A live-listener requirement is not closed by compile or unit success alone. 031 stays Draft.
- `[P]` ≠ cross-phase parallelism; phases still run in order.
- Do not add tasks for deferred scope listed in `spec.md` [What stays deferred].
- Do not weaken or edit parent `028`/`029`/`030` tests as part of `031` tasks.

---

## Phase 12: Convergence

- [X] T097 Restore the parent `old_cluster_state_without_new_maps_decodes_into_empty_maps` assertions in `crates/controlplane/src/cluster.rs` for legacy removal of `containers` and `key_leases`, and add a separate backward-compatibility test removing `principals` and `session_revocations`; Check: parent test again proves legacy snapshot decoding and the new test proves additive maps decode empty per FR-030, SC-016, CC-007 (contradicts)
- [X] T098 Route PostgreSQL production listeners through projected cluster `PrincipalStore` SCRAM verifiers and namespace bindings in `crates/handler-postgresql/src/auth.rs`, `crates/handler-postgresql/src/serve.rs`, and `crates/node/src/handler/postgresql.rs`, removing `UserStore::demo()` from production and refusing unprovisioned namespaces and `demo`/`demo`; Check: production-profile PostgreSQL process test proves provisioned SCRAM login, one-namespace refusal, and lab-login refusal per FR-009, FR-010, FR-028 (partial)
- [X] T099 Authenticate Cassandra production handshakes and the native engine `AuthStore` against projected cluster principals and one-namespace bindings, remove the `demo`/`demo` fallback and the seeded `cassandra`/`cassandra` role in production, and fail closed for unprovisioned namespaces in `crates/handler-cassandra/src/handler.rs`, `crates/handler-cassandra/src/auth.rs`, and `crates/node/src/handler/cassandra.rs`; Check: production-profile Cassandra process test proves provisioned login, namespace refusal, and lab-role refusal per FR-009, FR-010, FR-028 (partial)
- [X] T100 Wire a projected `SecurityModel` into the node OpenSearch/Elasticsearch handler via `ElasticsearchPortHandler::with_security`, backed by cluster principals, namespace bindings, and the durable access-key projection, refusing `demo:demo` and unprovisioned namespaces in production in `crates/node/src/handler/elasticsearch.rs`, `crates/node/src/lib.rs`, and `crates/handler-elasticsearch/src/handler.rs`; Check: production-profile OpenSearch/Elasticsearch process test proves provisioned Basic/Bearer auth, one-namespace refusal, and `demo:demo` refusal per FR-009, FR-010, FR-027, FR-028 (partial)
- [X] T101 Replace the production ClickHouse `bootstrap_clickhouse_auth()` demo/demo path with projected cluster-principal auth and dynamic namespace bindings for both native and HTTP listeners, keep the empty-password refusal, and fail closed when `production_profile` is enabled without auth in `crates/node/src/handler/clickhouse.rs` and `crates/node/src/lib.rs`; Check: production-profile ClickHouse process test proves provisioned login, namespace refusal, `demo`/`demo` refusal, and empty-password refusal per FR-009, FR-010, FR-017, FR-027, FR-028 (partial)
- [X] T102 Add durable `AccessKeyRecord` storage and `DeletePrincipal` / access-key create-rotate-revoke operations to `ClusterState`, `ClusterOp`, pre-append validation, openraft apply, and `sync_from_cluster` projection, with serde-default compatibility for old snapshots, in `crates/controlplane/src/cluster.rs`, `crates/controlplane/src/lib.rs`, `crates/controlplane/src/openraft_store.rs`, `crates/node/src/lifecycle.rs`, and `crates/authz/`; Check: control-plane/cluster test proves principal deletion and access-key lifecycle survive restart, replicate to a survivor, and old snapshots decode per FR-008, FR-012, FR-013 (missing)
- [X] T103 Add admin HTTP routes for principal delete and protocol access-key create/rotate/revoke/delete, authorized by `014`/`007` grants (principal mutations require resolved `CLUSTER_ADMIN`) with leader-only appends and 409 `not_leader` on followers, in `crates/node/src/handler/admin_http.rs` and `crates/admin-proto/src/ops.rs`; Check: admin integration test proves CRUD, rotation, revocation, authz denial, and follower `not_leader` per FR-008 (missing) — **evidence 2026-12-25**: `principal_upsert` now requires a resolved caller grant with `CLUSTER_ADMIN`; `admin_identity_and_access_key_routes_crud_authz_and_follower_not_leader` asserts a provisioned tenant session is denied principal upsert/rotate/disable (403) and delete (403), while cluster admin CRUD succeeds and followers return 409 `not_leader`.
- [X] T104 Wire the projected durable access-key store into `S3Handler::with_production_tenants` so production S3 resolves SigV4 keys, namespace bindings, rotation, and revocation from cluster state instead of the empty `AccessKeyStore`, and share that projection with OpenSearch security in `crates/handler-s3/src/handler.rs`, `crates/handler-s3/src/auth.rs`, and `crates/node/src/handler/s3.rs`; Check: production-profile S3 SigV4 process test proves provisioned key auth, rotation/revocation on a survivor, and unbound-namespace refusal per FR-008, FR-012, FR-028 (partial)
- [X] T105 Implement bounded streaming/page pushdown for MongoDB DocumentStore `find` with `limit`/`skip`/`sort`/`filter` so `crates/handler-mongodb/src/command.rs` and `crates/query/src/document_scan.rs` do not full-collect all matching rows before applying `Limit`, and return a lazy cursor first page; Check: DocumentStore process test proves page correctness/continuation and no full-set materialization per FR-024, INV-006, SC-014 (partial)
- [X] T106 Change `mongodb_find_first_page_bounded` in `crates/spacestoraged/tests/operational_cluster_limits.rs` to use a DocumentStore container (not `object_collection`) and tighten the RSS/byte-read ceiling so full-set materialization fails the test; Check: test fails against the current full-materializing DocumentStore path and passes after T105 per FR-029, SC-014 (partial)
- [X] T107 Extend `prometheus_remote_write_requires_namespace_credential` in `crates/spacestoraged/tests/operational_cluster_transport.rs` to assert a cross-namespace credential returns HTTP 403 `namespace_mismatch`, a bound-namespace credential is accepted only for its namespace, and `/metrics` scrape remains unauthenticated; Check: all three assertions green per FR-016, SC-008 (partial)
- [X] T108 Extend `three_process_tls_internode_join_plaintext_startup_refused` in `crates/spacestoraged/tests/operational_cluster_transport.rs` to attempt a plaintext client dial against the TLS internode port and observe handshake/auth refusal, and to prove replicated state/data across the three TLS processes; Check: TLS join/replication passes and plaintext client fails per FR-020, SC-010 (partial)
- [X] T109 Extend `crates/spacestoraged/tests/operational_cluster_credentials.rs` with production-profile process coverage for PostgreSQL SCRAM, Cassandra, OpenSearch/Elasticsearch, ClickHouse, S3 SigV4, and MongoDB: explicitly provisioned principal auth succeeds on a survivor, lab defaults (`demo`/`demo`, `cassandra`/`cassandra`, `demo:demo`) are refused on every process, and unprovisioned namespaces are refused; Check: matrix green after T098–T104 per FR-009, FR-010, FR-027, FR-028, FR-029, SC-005, SC-006 (partial)
---

## Phase 13: Convergence

- [X] T110 Replace Prometheus tenant auth with projected access-key authentication: pass `Arc<AccessKeyStore>` into `PrometheusHandler::with_tenant_auth` from `crates/node/src/lib.rs` / `crates/node/src/handler/prometheus.rs`, resolve `Authorization: Bearer <access_key>` or `X-SpaceStorage-Access-Key: <key>` against the projected durable keys in `crates/handler-prometheus/src/auth.rs` (no non-contract `X-SpaceStorage-Access-Secret` header required), enforce the key's one-namespace binding with 403 `namespace_mismatch` and revoked/unknown keys with 401 `authentication_required`, refuse any explicitly presented `namespace` query/header on the credential-bound surface with 400 bad-data (before routing), and keep `/metrics` unauthenticated; update `prometheus_remote_write_requires_namespace_credential` in `crates/spacestoraged/tests/operational_cluster_transport.rs` to provision access keys through the admin HTTP routes and assert 401 unauthenticated/unknown, own-namespace acceptance, cross-namespace key 403 `namespace_mismatch`, presented-namespace query/header 400, and unauthenticated `/metrics`; Check: `cargo test -p spacestoraged --test operational_cluster_transport -- --test-threads=1` green and credential matches `contracts/transport-auth.md` per FR-016, T052, SC-008 (contradicts) — **evidence 2026-12-25 (final code)**: `cargo test -p spacestoraged --test operational_cluster_transport -- --test-threads=1` 3 passed (default) and `--features clickhouse` 4 passed; all assertions in `prometheus_remote_write_requires_namespace_credential` green.

---

## Phase 14: Production listener security and resource enforcement

**Purpose**: Close live-path FR-009 / FR-021 defects that previous green process results did not prove. `031` stays open; this phase does **not** declare production readiness or converge the feature.

**Independent Test**: Process tests against `CARGO_BIN_EXE_spacestoraged` with `production_profile` true: demo header refused even when the referenced key/login exists; disable-on-next-request for SigV4 and Prometheus; streamed S3 PUT paths refuse `max_request_bytes` independently of `max_value`.

### Tests first

- [X] T111 Add production-profile process tests in `crates/spacestoraged/tests/operational_cluster_credentials.rs`: provision real S3 access key and WebDAV login; send `x-spacestorage-demo-auth` naming that existing key/login; assert refusal; assert legitimate SigV4 and Basic still succeed; Check: fails on a daemon built with `suite-a-demo-auth` (FR-009) — **evidence 2026-12-28**: `production_demo_header_refused_even_when_credential_exists` and `lab_demo_header_refused_on_shipped_daemon` passed on the shipped daemon (credentials 16 default / 18 `--features clickhouse`). Unified debug build with conformance tests still refused the lab demo header (`lab_demo_header_refused_on_shipped_daemon`, 1 passed).
- [X] T112 Add disable-on-next-request process tests covering S3 SigV4 and Prometheus explicitly, then Redis, PostgreSQL, Cassandra, MongoDB, WebDAV, OpenSearch, and ClickHouse when compiled, in `crates/spacestoraged/tests/operational_cluster_credentials.rs` and `operational_cluster_transport.rs`: authenticate; disable principal through admin HTTP; immediately retry the same credentials without daemon restart; assert refusal; assert an unrelated principal still works; Check: fails before T116–T118 (FR-008, FR-009, FR-013, SC-007) — **evidence 2026-12-28**: `disable_principal_refuses_next_request_on_shipped_listeners`, `disable_principal_refuses_next_redis_blocking_command`, `disable_principal_refuses_next_prometheus_request`, and `--features clickhouse` `disable_principal_refuses_next_clickhouse_request` passed without daemon restart. Prometheus unrelated-principal check uses the second principal's WebDAV login, not a second Prometheus write.
- [X] T113 Add S3 request-limit process tests in `crates/spacestoraged/tests/operational_cluster_limits.rs` with `protocols.s3.max_request_bytes` **below** `limits.max_value`: buffered PUT, chunked PUT, AWS streaming PUT, and multipart upload part each exceed the cap and are refused with the S3 native protocol-limit error; a request exactly at the cap is accepted; oversized header section is refused before parse; Check: fails before T119 (FR-021, INV-008) — **evidence 2026-12-28**: `s3_request_limit_matrix_independent_of_max_value` and `s3_large_content_length_respects_max_request_bytes` passed (limits 20 default / 22 clickhouse). The shape matrix boots a lab-profile daemon; `production_profile_auth_and_limits_apply_on_live_listeners` separately proves one provisioned production S3 oversize PUT.
- [X] T114 Switch lab `crates/spacestoraged/tests/support/s3.rs` and `support/webdav.rs` helpers used by parent `028`/`029`/`030` process suites from `x-spacestorage-demo-auth` to legitimate SigV4 `demo`/`demo` and Basic `demo`/`demo` (lab seeding remains; passwordless header does not); Check: parent suites still compile against the shipped daemon without `suite-a-demo-auth` (FR-030, CC-007) — **evidence 2026-12-28**: parent suites commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 8 passed. `operational_cluster_five` first failed `five_process_rebalance_swap_interleaved_quorum` with `placement_generation_changed`; immediate suite rerun passed 8/8.

### Implementation

- [X] T115 Remove `suite-a-demo-auth` from the shipped `spacestoraged` dependency on `spacestorage-node` in `crates/spacestoraged/Cargo.toml`; keep the feature only on test/conformance handler builds; Check: `cargo tree -p spacestoraged -e features` does not enable `suite-a-demo-auth` on `handler-s3` or `handler-webdav` (FR-009) — **evidence 2026-12-28**: `spacestoraged` depends on `spacestorage-node` with `tenancy-quotas` only. `cargo tree -p spacestoraged -e features -f '{p} [{f}]'` for default, `clickhouse`, `clickhouse,ch-ui`, and `--all-features` shows handler-s3 `[default]`, handler-webdav `[]`, and zero `suite-a-demo-auth` lines. Release rustc cfgs: handler-s3 `feature="default"`, handler-webdav no feature cfg, node `tenancy-quotas`, daemon `default`; enabled `suite-a-demo-auth` cfg count 0. Release binary still contains both refusal strings.
- [X] T116 After SigV4/presign/demo lookup, refuse S3 requests whose owning principal is missing or `enabled = false` in `crates/handler-s3/src/handler.rs` `authenticate` / `bind_auth`; refresh projected principals and access keys on each production request; preserve constant-time secret comparison; Check: T111–T112 S3 cases green (FR-009, FR-013) — **evidence 2026-12-28**: `authenticate` calls `refuse_disabled_owner`; production `bind_auth` refuses the demo header before auth; production S3 refreshes identity per request. Process tests named in T111–T112 passed. Presigned disable and a production-profile full S3 shape matrix remain missing acceptance tests, not closed by this task.
- [X] T117 Require the owning principal to be present and enabled on Prometheus access-key authentication in `crates/handler-prometheus/src/auth.rs`; wire `PrincipalStore` and per-connection cluster projection from `crates/node/src/lib.rs` / `crates/node/src/handler/prometheus.rs`; Check: T112 Prometheus case green (FR-009, FR-016) — **evidence 2026-12-28**: Prometheus auth requires the owning principal to be present and `enabled`; the node adapter projects identity before the request even outside `production_profile`. `disable_principal_refuses_next_prometheus_request` passed.
- [X] T118 Audit remaining shipped listeners (Redis, PostgreSQL, Cassandra, MongoDB, WebDAV, OpenSearch, ClickHouse, admin sessions) for equivalent passwordless or disabled-principal bypasses; fix any live-path miss; Check: T112 matrix green (FR-009, FR-027, FR-028) — **evidence 2026-12-28**: production listeners check principal enablement and refresh projected identity. Lab Redis AUTH, Cassandra lab hash compare, and OpenSearch in-process `demo`/`demo` still use ordinary equality when the security model is absent; the shipped production path uses `PrincipalStore::authenticate` / the security model. The static admin token is not a tenant principal and is not invalidated by `DisablePrincipal`. T112 matrix green.
- [X] T119 Enforce `protocols.s3.max_request_bytes` independently of `max_value` on buffered PUT, chunked PUT, AWS streaming PUT, multipart upload, and upload parts in `crates/handler-s3/src/handler.rs`, counting incrementally without buffering the entire body; bound S3 HTTP header size before parse; Check: T113 green; do not raise existing 031 ceilings (FR-021) — **evidence 2026-12-28**: `MAX_S3_HEADER_BYTES` is 64 KiB; streamed PUT uses `BodyPump` and enforces the decoded cap incrementally. T113 process tests passed. Existing 031 ceilings were not raised.
- [X] T120 Classify remaining resource/integration findings (S3 `exec_opts` cluster_admin, Cassandra `partition_keys_in_order`, S3 LIST traversal, catalog/OpenSearch resident memory, production listener config in tests, Docker three-node `production_profile`, credential+TLS combined coverage, idle-close coverage) as confirmed 031 defect, missing acceptance test, documented architectural limitation, or deferred scope; implement only confirmed 031 defects; Check: written classification in implement report; no silent scope expansion — **evidence 2026-12-28**: classification recorded in the Phase 14 report and `spec.md` verification status. No new idle keys or WebDAV listing API were added.
- [X] T121 [GATE] Re-run affected process suites and conformance: `operational_cluster_credentials`, `operational_cluster_transport`, `operational_cluster_limits`, parent `028`/`029`/`030` suites, `cargo test -p spacestorage-conformance` and `--features complete-product`; inspect default and `--features clickhouse` daemon feature graphs; Check: all green; `docs/production-readiness.md` remains NOT PRODUCTION READY; 031 is **not** declared converged if any mandatory FR-009/FR-021 live-path item remains unverified (SC-016, SC-017) — **evidence 2026-12-28**: default and clickhouse 031 suites green in `/tmp/ss-phase14/verify-f.log` and again in `/tmp/ss-phase14/rerun-phase14.log` (credentials 16/18, limits 20/22, transport 4/5); default conformance 566 passed; complete-product rerun 1966 passed including `os_regression_fence` 3. First complete-product attempt failed with `No space left on device` and was rerun after freeing regenerable `/tmp` cargo dirs. Joint conformance rebuild still refused the lab demo header. Daemon feature graphs for default, `clickhouse`, `clickhouse,ch-ui`, `--all-features`, and Docker `-p spacestoraged -p spacestorage` contain zero `suite-a-demo-auth` lines. `docs/production-readiness.md` remains NOT PRODUCTION READY. 031 stays Draft and is **not** converged: FR-027 idle/pagination honesty on listeners outside the FR-022/INV-006 sets, production S3 shape-matrix coverage, and the residuals in the verification status remain open.

---

## Phase 15: Remaining live-listener closure

**Purpose**: Close FR-027 idle/pagination gaps and the missing revocation acceptance tests named after Phase 14. 031 stays open.

- [X] T122 Close idle connections after handshake on Cassandra, MongoDB, OpenSearch, and ClickHouse native, with configurable `protocols.*.idle_timeout`; Check: `cassandra_idle_close_after_handshake`, `mongodb_idle_close_after_handshake`, `opensearch_idle_close_after_handshake`, and `--features clickhouse` `clickhouse_native_idle_close_after_handshake` pass (FR-027)
- [X] T123 Page WebDAV `PROPFIND` and collection listing through `keys_page` and refuse over `propfind_cap` without materializing the full key set; Check: `webdav_propfind_listing_is_bounded` returns 403 `propfind-finite-depth` (FR-027)
- [X] T124 Add production-profile process tests for presigned S3 disable, WebDAV Digest disable, admin-session disable, and absent principal refusal on a survivor; Check: `presigned_s3_refused_after_disable`, `webdav_digest_refused_after_disable`, `admin_session_refused_after_principal_disable`, `absent_principal_refused_on_survivor` pass (FR-008, FR-013, FR-016)
- [X] T125 Prove the S3 PUT shape matrix on a production-profile daemon with provisioned SigV4; Check: `production_profile_s3_request_limit_matrix` passes (FR-021)
- [X] T126 Assert authenticated Prometheus remote-read success for a bound access key; Check: `prometheus_remote_write_requires_namespace_credential` accepts provisioned remote read (FR-016)
- [X] T127 Process-test provisioned tenant credentials on TLS client listeners; Check: `production_profile_tls_tenant_listeners_provisioned_credentials` authenticates Redis, S3, WebDAV, OpenSearch, and Prometheus over TLS with provisioned credentials, refuses lab defaults and plaintext clients, and refuses the next request after disable (FR-009, FR-027)
- [X] T128 Observe SC-011 no-OOM RSS on PostgreSQL, ClickHouse HTTP, S3, and WebDAV oversize refusals; Check: those oversize process tests sample daemon RSS and assert growth stays well below the declared payload (SC-011)
- [X] T129 Process-test payloads at the documented `015` maxima; Check: `production_profile_payloads_at_015_maxima` succeeds for a 1 KiB Redis key, a 16 MiB Redis value, a 16 MiB S3 PUT, and a 16 MiB WebDAV PUT on a production-profile daemon with default caps (US7, FR-021)
- [X] T130 Re-run parent, default conformance, and complete-product suites after Phase 15; Check: `/tmp/ss-031/verify-rerun.log` records D031/C031/SAFETY/RESTORE/FIVE/GUARD/CONF/CONFCP all 0; default conformance 566 passed; complete-product 1966 passed. First restore attempt in `/tmp/ss-031/verify-phase15.log` failed `restore_acknowledged_values_onto_fresh_data_directory` and the immediate rerun passed. Post-review-fix parent rerun: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4; all 0 failed. 031 stays Draft.
- [X] T131 Process-test TLS tenant authentication for PostgreSQL, Cassandra, MongoDB, ClickHouse native, and ClickHouse HTTP; Check: `production_profile_tls_tenant_auth_pg_cassandra_mongodb` and `--features clickhouse` `production_profile_tls_tenant_auth_clickhouse` pass on live daemons
- [X] T132 Investigate restore INSERT failure and refuse delayed apply after drop; Check: restore surfaces `placement_generation_changed`; `delayed_apply_after_drop_refuses_without_catalog_mutation` passes
- [X] T133 Close remaining operations-review listener-limit findings and re-run the full regression plus fresh independent reviews; Check: 031 stays Draft until those mandatory findings are closed. **Close-out (2026-12-31):** full regression `/tmp/ss-031/verify-final.log` `FINAL_DONE`; fresh Grok 4.7 high reviews of frozen daemons `7c1676bc…` / `f826f7b4…` found no new mandatory live-path gap; parent formal decision **CONVERGED**; production readiness remains **NOT PRODUCTION READY**.
