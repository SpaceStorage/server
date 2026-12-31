# Implementation Plan: Cluster Safety, Credentials, and Resource Limits

**Branch**: `031-cluster-safety-limits` | **Date**: 2026-12-22 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/031-cluster-safety-limits/spec.md` (FR-001–FR-031, INV-001–INV-008, SC-001–SC-018, CC-001–CC-007) and intent [`.specify/intent/20-cluster-safety-limits.md`](../../.specify/intent/20-cluster-safety-limits.md). Builds on `014`, `007`, `011`, `012`, `015`, `027`, `028`, `029`, `030` without reopening their closed ledgers or weakening guards.

## Summary

The 2026-12-21 production-readiness review left controlled-cluster gaps: quorum arithmetic may shrink when a pin is down, replication apply may not fence placement generation, leadership answers may lag Raft, MongoDB rename must inventory replica-visible rows, credentials and internode TLS are not fail-closed, and several listeners allow unbounded frames, idle pinning, Pub/Sub growth, and full-set scans.

This feature hardens the **live `spacestoraged` path** with process-level regressions on independent daemons (`028`/`029`/`030` harness). Delivery follows **seven spec milestones**: (1) placement/quorum/leadership fences, (2) MongoDB rename inventory, (3) provisioned credentials, (4) durable identity, (5) Prometheus/ClickHouse/TLS, (6) resource limits, (7) protocol-path acceptance without new refusals. Tests land before code in each milestone.

**`production_profile`** (fail-closed credentials, listeners, TLS startup) is orthogonal to **`commit_path_production`** (`030` unified commit). The plan names which combination each milestone requires (see [Profile matrix](#profile-matrix)).

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version = 1.88` (workspace `Cargo.toml`). Tokio async/await throughout. **No new crates** unless implement discovers an unavoidable split; default is extend `node`, `replication`, `controlplane`, `authz`, `config`, `handler-*`, `spacestoraged/tests`.

**Primary Dependencies**: `spacestorage-commit` / `NodeCommit` (`030`), `spacestorage-replication` (`coordinate_write_pinned`, `apply_record`), `spacestorage-controlplane` (`ClusterState`, `ClusterOp`, Raft leadership), `spacestorage-authz` (`PrincipalStore`, sessions), `spacestorage-config`, `spacestorage-internode`, existing protocol handlers, `crates/spacestoraged/tests/support/cluster.rs`.

**Storage**: Principals and session revocations replicate via `GroupId::Cluster` metadata (milestone 4). Placement/generation/rename inventory use existing committed placement and version log (`030`). No second identity store.

**Testing**: New integration files `operational_cluster_safety.rs`, `operational_cluster_credentials.rs`, `operational_cluster_transport.rs`, `operational_cluster_limits.rs` (names fixed in quickstart). Extend `support/cluster.rs` with `production_profile`, TLS material helpers, and explicit principal provisioning. Merge gate: `cargo test -p spacestorage-conformance` plus parent `028`/`029`/`030` suites (SC-016).

**Target Platform**: Same `spacestoraged` monolith (Linux primary, macOS dev). Three-process acceptance; five-process deferred.

**Project Type**: Single-process multithreaded monolith (constitution III). No new services.

**Performance Goals**: Limits add O(1) counter checks per read chunk; pagination uses iterators already on disk paths. No new fsync on auth hot path.

**Constraints**:

- No bypass of `CommitService` for persistent tenant writes (CC-001).
- Auth, TLS accept, frame parse, pagination iterators MUST NOT block worker threads on fsync (CC-002).
- Every entrypoint keeps explicit `tls` or `plaintext;` (CC-003).
- Do not weaken `operational_cluster_commit`, `commit_path_guard`, or `commit_path_production` (CC-007).

**Scale/Scope**: RF 3, odd voters, `028` harness; documented defaults for limits in [research.md](research.md).

## Constitution Check

*GATE: evaluated before design against `.specify/memory/constitution.md` (1.3.0) and spec CC-001–CC-007. Re-checked after Phase 1 artifacts.*

### Pre-design

| Constraint | Principle | Design element | Verdict |
| --- | --- | --- | --- |
| **CC-001** — no second acknowledgement path | Architectural + `030` | Fences and rename inventory wrap existing `NodeCommit` / `inventory_committed_rows`; no catalog `put` fsync for client bytes | **PASS** |
| **CC-002** — async request path | II | Generation/quorum checks are snapshot reads; fsync stays in `commit_version` blocking pool; idle timeouts use `tokio::select!` | **PASS** |
| **CC-003** — explicit transport | `014`, XII | TLS listener+dialer; production refuses plaintext internode without lab override | **PASS** |
| **CC-004** — one-namespace binding | IX, `007` | Tenant principals keep single `namespace_binding`; Prometheus key scoped | **PASS** |
| **CC-005** — join secret | `011` | No change to join auth (FR-031) | **PASS** |
| **CC-006** — `/metrics` scrape | X | Unauthenticated scrape unchanged; tenant Prometheus paths authenticated | **PASS** |
| **CC-007** — parent suites | — | Additive tests only; SC-016 gate | **PASS** |
| I — Rust-only | I | Rust changes only | **PASS** |
| III — monolith | III | One process per node | **PASS** |
| VIII — quorum model | VIII | Pinned denominator fix aligns with Cassandra-style levels over container pin | **PASS** |

### Post-design

| Constraint | Phase 1 artifact | Verdict |
| --- | --- | --- |
| **CC-001** | Rename uses `commit_path::inventory_committed_rows` only when commit armed; milestones 1–2 do not add sync catalog writes | **PASS** |
| **CC-002** | Resource limits contracts stream or bound buffers; Pub/Sub bounded channel | **PASS** |
| **CC-003** | [`contracts/transport-auth.md`](contracts/transport-auth.md) | **PASS** |
| **CC-004** | [`contracts/production-profile.md`](contracts/production-profile.md) | **PASS** |
| **CC-007** | Quickstart §1 parent regression unchanged | **PASS** |

Post-design gate **PASS**. No Complexity Tracking entries required.

## Profile matrix

| Milestone | `production_profile` | `commit_path_production` |
| --- | --- | --- |
| 1 Safety fences | optional (lab creds OK) | **required** for quorum/generation tests |
| 2 Mongo rename | code may enable; **SC-004 process acceptance at M4** | **required** for rename inventory paths |
| 3 Credentials | **required** for fail-closed listener code | armed (`030` T120) |
| 4 Durable identity | **required** (SC-004–SC-007 process tests) | armed (`030` T120); required for SC-004 |
| 5 Transport auth/TLS | **required** for plaintext refusal; TLS join | armed (`030` T120) |
| 6 Resource limits | **required** for tenant auth on limit tests | armed (`030` T120) |
| 7 Acceptance | rerun parents | as today on complete-product |

## Design

### Live path map (invariants)

| INV | Live path (current tree) | Planned enforcement |
| --- | --- | --- |
| **INV-001** | `apply_on_node` → `apply_record` (`quorum.rs:219`) without generation check | Fence on `record.placement_generation` vs applied placement |
| **INV-002** | `RaftGroup::is_leader` (`controlplane/lib.rs:119`); UI may show stale label | `GET /v1/cluster/leadership`; gate cluster-appends with `not_leader` |
| **INV-003** | `ReplicaView` uses `pinned_in_domain`; coordinator recomputes `required_acks(live)` (historical pre-fix `coordinator.rs:297`; post-fix `coordinate_write` / `coordinate_read` require explicit `required` in `crates/replication/src/coordinator.rs`) | Pass explicit `required` from view; SC-001 uses `ALL` on RF3 |
| **INV-004** | `rename_collection` + `inventory_committed_rows` when `commit` Some (`command.rs:2875`) | Production profile + rename mode `committed`; process test with survivor QUORUM read |
| **INV-005** | Admin/catalog/version-log/OpenSearch paths may load full key sets | Page cursors + streaming scans ([research decision 11](research.md)) |
| **INV-006** | Mongo `cat.keys`, LIST/find full collect patterns | Iterator-backed first page + continuation |
| **INV-007** | `PubSubBus` uses `UnboundedSender` (`pubsub.rs:35`) | Bounded `mpsc` + slow disconnect |
| **INV-008** | FR-021/FR-022 oversize and idle-close coverage on Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV; FR-027 extends configurable idle close, dribble/stall close, and protocol caps to Cassandra, MongoDB, OpenSearch, ClickHouse native, and Prometheus in `operational_cluster_limits` (for example `cassandra_idle_close_after_handshake`, `mongodb_handshake_dribble_closes_on_idle`, `prometheus_configured_request_cap_returns_413`, `webdav_put_stalled_body_closes_on_idle`). This is **not** production readiness: resident catalog/search indexes, OpenSearch aggregation/scroll retention, and S3 `exec_opts` principal projection remain documented honest limits per spec verification. | Unified config + listener caps ([research decision 8–9](research.md)); S3 `max_request_bytes` independent of `max_value`; Prometheus `parse_limited` honors configured `max_request_bytes`; MongoDB refuses non-pageable `find` with `find_page_shape` |

### Credentials and production profile

- New `production_profile(cfg)` beside `commit_path_production` (`node/lib.rs`).
- `ClusterState` principals (`PrincipalRecord`), durable access keys (`AccessKeyRecord`), and session revocations; `ClusterOp::{UpsertPrincipal, DisablePrincipal, DeletePrincipal, RevokeSession, UpsertAccessKey, RevokeAccessKey, DeleteAccessKey}` append on the leader only and `sync_from_cluster` projects into handlers' `PrincipalStore` / `AccessKeyStore` and `SessionTokenStore` revocation set.
- Admin HTTP identity routes cover principal delete and access-key create/rotate/revoke/delete; principal mutations require `CLUSTER_ADMIN`, and followers return 409 `not_leader`.
- Bootstrap tenant logins disabled when `production_profile`; harness provisions via admin HTTP ([`contracts/production-profile.md`](contracts/production-profile.md)).

### Transport

- Prometheus/ClickHouse contracts in [`contracts/transport-auth.md`](contracts/transport-auth.md).
- TLS symmetric on fabric; startup validation for plaintext refusal.

### Resource limits

- Config keys and defaults in [`contracts/resource-limits.md`](contracts/resource-limits.md).
- Observability: additive counters for pubsub disconnects, limit refusals (names fixed at implement; no renames of `028` series).

## Implementation phases

Tests before code in each phase. A phase completes only when listed process tests pass and SC-016 parent suites remain green.

### Phase 0 — Contracts and failing process tests (~2 days)

**Goal.** Land quickstart test **skeletons** (`#[ignore]` with milestone reason) and config seams (`production_profile` false default).

**Files.**

- `crates/spacestoraged/tests/operational_cluster_{safety,credentials,transport,limits}.rs` — ignored tests named in [quickstart.md](quickstart.md).
- `crates/spacestoraged/tests/support/cluster.rs` — `NodePlan.production_profile`, principal provision helpers.
- `crates/node/src/lib.rs` — `production_profile()` stub returning `false`.
- Spec contracts already in `specs/031-cluster-safety-limits/contracts/`.

**Tests first.** All INV/SC-named `#[ignore]` tests.

---

### Milestone 1 — Placement, quorum, leadership (Phase 1)

**Goal.** INV-001–INV-003, INV-002; SC-001–SC-003.

**Files.**

- `crates/replication/src/coordinator.rs` — explicit `required` parameter; remove `required_acks(live)` denominator shrink.
- `crates/node/src/commit.rs` — pass `level_outcome.required` into coordinator.
- `crates/node/src/quorum.rs` — generation fence in `apply_on_node`.
- `crates/node/src/handler/admin_http.rs` — `GET /v1/cluster/leadership`; `not_leader` on gated writes.
- `crates/replication/src/lib.rs` — ensure frames carry `placement_generation` on apply path.

**Tests first.** Un-ignore `operational_cluster_safety` tests for INV-001–003 and leadership.

**Profiles.** `commit_path_production` true; lab credentials.

---

### Milestone 2 — MongoDB rename inventory (Phase 2)

**Goal.** INV-004 — land `mongodb.rename_inventory`, refuse `local_catalog` when `production_profile`, and strengthen inventory error surfaces. Phase completes without `mongodb_rename_replica_visible_inventory_production` (SC-004); that process test gates at Milestone 4 (needs `production_profile`, `commit_path_production`, admin-HTTP principal provisioning per FR-011, and cluster projection).

**Files.**

- `crates/config` — `mongodb.rename_inventory`.
- `crates/handler-mongodb/src/command.rs` — refuse `local_catalog` when `production_profile`; strengthen inventory error surfaces.
- Extend safety or commit test file with production rename case.

**Tests first.** Lab-credential coverage for rename inventory and `local_catalog` refusal; keep SC-004 `mongodb_rename_replica_visible_inventory_production` `#[ignore]` until Milestone 4.

---

### Milestone 3 — Provisioned credentials (Phase 3)

**Goal.** FR-008–FR-011 — fail-closed listeners (no bootstrap tenant logins when `production_profile`; refuse connections for namespaces with no provisioned principal). Phase completes on that implementation; SC-005 and SC-006 process tests (survivor auth after leader kill, unprovisioned namespace refusal) gate at Milestone 4 with SC-007 (survivor auth needs cluster principal projection).

**Files.**

- `crates/controlplane/src/cluster.rs` — principal cluster ops (if not landed in M4 first, stub read path).
- `crates/node/src/lifecycle.rs` — gate bootstrap tenant principals on `production_profile`.
- Protocol handlers — consult projected store; refuse when namespace has no principal.

**Tests first.** Handler or integration tests for fail-closed refuse paths with lab credentials and explicit provision helpers; do not un-ignore SC-005/SC-006 process tests until Milestone 4.

**Profiles.** **`production_profile` required** for listener gating code; production process acceptance for SC-005/SC-006 waits until M4.

---

### Milestone 4 — Durable cluster identity (Phase 4)

**Goal.** FR-012–FR-015; green **SC-004** (`mongodb_rename_replica_visible_inventory_production`), **SC-005**, **SC-006**, and **SC-007** with **`production_profile` and `commit_path_production`**, admin-HTTP principal provisioning (FR-011), and `sync_from_cluster` projection.

**Files.**

- `ClusterState.principals`, `session_revocations`, apply + `sync_from_cluster`.
- `auth_logout` → `RevokeSession` cluster op.
- HMAC session validate checks revocation projection.

**Tests first.** Un-ignore SC-004 production rename inventory, SC-005 survivor auth after leader kill, SC-006 unprovisioned namespace refusal, and SC-007 restart + leader kill + logout cross-node.

**Depends.** Phase 3 partial (cluster ops); may merge 3+4 in implement if tasks prefer single Raft slice.

---

### Milestone 5 — Prometheus, ClickHouse, TLS (Phase 5)

**Goal.** FR-016–FR-020, SC-008–SC-010.

**Files.**

- `spacestorage-handler-prometheus`, `crates/node/src/handler/prometheus.rs`.
- ClickHouse handler auth gate.
- `crates/internode`, `crates/node/src/handler/fabric.rs`, `dial_replica` TLS.
- Startup validator `plaintext_internode_refused`.

**Tests first.** `operational_cluster_transport`.

---

### Milestone 6 — Frames, idle, fan-out, pagination (Phase 6)

**Goal.** INV-005–INV-008, SC-011–SC-015.

**Files.**

- `crates/config` — limit keys per [contracts/resource-limits.md](contracts/resource-limits.md).
- `handler-redis` (frame + pubsub), `handler-postgresql`, `handler-clickhouse`, `handler-s3`, `handler-webdav` — oversize + idle.
- `handler-mongodb`, `handler-cassandra`, `handler-s3` — pagination iterators.
- Admin/version-log/OpenSearch page paths.

**Tests first.** `operational_cluster_limits` full matrix.

---

### Milestone 7 — Protocol-path acceptance (Phase 7)

**Goal.** FR-026–FR-028; SC-016–SC-018. Run full conformance + document INV map in quickstart (done). Verify no new protocol verbs; refusals unchanged.

**Files.** Changelog-only at spec level; code only if gaps found in audit of listeners.

---

## Project Structure

### Documentation (this feature)

```text
specs/031-cluster-safety-limits/
├── plan.md
├── research.md
├── data-model.md
├── quickstart.md
├── contracts/
│   ├── safety-fences.md
│   ├── production-profile.md
│   ├── transport-auth.md
│   └── resource-limits.md
└── tasks.md             # /speckit-tasks — not created by this command
```

### Source Code (repository root)

```text
crates/
├── replication/src/coordinator.rs    # quorum denominator (M1)
├── node/src/
│   ├── lib.rs                          # production_profile seam
│   ├── commit.rs                         # pass required acks (M1)
│   ├── quorum.rs                       # apply generation fence (M1)
│   ├── lifecycle.rs                    # principal projection, TLS validate (M4–M5)
│   └── handler/
│       ├── admin_http.rs               # leadership GET (M1)
│       ├── fabric.rs                     # TLS (M5)
│       ├── prometheus.rs                 # tenant auth (M5)
│       └── ...
├── controlplane/src/cluster.rs         # principals, revocations (M4)
├── authz/src/session.rs                  # revocation projection (M4)
├── config/src/                           # limits + rename_inventory + profile flags
├── handler-redis/src/pubsub.rs           # bounded queue (M6)
├── handler-mongodb/src/command.rs          # rename + find pagination (M2, M6)
├── handler-s3/ …                         # LIST limits (M6)
└── spacestoraged/tests/
    ├── operational_cluster_safety.rs
    ├── operational_cluster_credentials.rs
    ├── operational_cluster_transport.rs
    ├── operational_cluster_limits.rs
    └── support/cluster.rs
```

**Structure Decision**: Extend existing monolith crates and `spacestoraged` integration tests; no new workspace members.

## Complexity Tracking

> No constitution violations requiring justification. Principle II watch: catalog projection remains `std::sync::RwLock` (inherited from `030`); this feature does not hold it across `.await`.

## Deferred (explicit)

Unchanged from spec [What stays deferred](spec.md#what-stays-deferred): encryption at rest, operational restore version-log write path, multi-process ClickHouse/OpenSearch/vector proofs, audit sinks, `/metrics` scrape auth, LDAP/SSO, production-readiness verdict document, `009` Deferred rows.

## Deviation notes

- Intent 19 (`cluster-credentials-tls`) is subset only; full scope is intent 20.
- `docs/production-readiness.md` is not edited by this plan.
- INV-003 proof **must** include full-cardinality case (`ALL` on RF3); write `TWO` with two survivors is supplementary per clarify session 2026-12-22.