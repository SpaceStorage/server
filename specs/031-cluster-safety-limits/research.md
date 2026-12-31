# Phase 0 Research: Cluster Safety, Credentials, and Resource Limits

**Feature**: `specs/031-cluster-safety-limits` | **Date**: 2026-12-22

Twelve decisions had to be settled before design. Each states what was chosen, why, what was rejected, and which requirements it satisfies. Line references were verified against the working tree at planning time.

---

## Decision 1 — `production_profile` seam vs `commit_path_production`

**Decision.** Add `spacestorage_node::production_profile(cfg: &NodeConfig) -> bool` beside the existing `commit_path_production` (`crates/node/src/lib.rs:152`). It returns `true` when the daemon config enables **fail-closed cluster operation**: no bootstrap tenant logins (`demo`/`demo`, `cassandra`/`cassandra`), tenant listeners refuse when the namespace has no provisioned principal, Prometheus tenant remote paths and ClickHouse Hello require credentials when those ports listen, and plaintext `internode` / `replication` entrypoints refuse startup unless `cluster.allow_plaintext_internode_lab_override` is explicitly `true` (default `false` in production packaging).

The harness gains `NodePlan::production_profile: bool` and `Cluster::write_config` emits the corresponding `cluster { production_profile; }` (or negation for lab matrices). **`commit_path_production` is unchanged**: it still arms the `030` catalog refusal and async commit path only.

**Rationale.** The spec clarification (2026-12-22) requires independent test matrices. Milestone 2 rename and SC-004 need **both** flags; milestone 3–5 need production profile only; SC-016 must keep `030` guards green under lab profile with `commit_path_production` true.

**Alternatives considered.**

- One flag for “everything production” — rejected: would force credentials onto every `operational_cluster_commit` row and break the `030` anti-regression suite’s lab harness.
- Build features `production-profile` — rejected: same two-binary hazard as `030` decision 3; process tests must exercise both shapes on one binary.
- Infer production profile from absence of `starter_namespace demo` — rejected: implicit, not fail-closed, and conflicts with explicit operator documentation (FR-011).

**Satisfies.** Spec Scope Note, FR-009–FR-011, FR-019, SC-005–SC-006, SC-010.

---

## Decision 2 — Pinned-quorum denominator (`INV-003`)

**Decision.** `coordinate_write` and `coordinate_read` in `crates/replication/src/coordinator.rs` take an explicit `required: u32` computed once by `ReplicaView::level_write` / `level_read` over **`pinned_in_domain`** (full pinned cardinality, `crates/commit/src/view.rs:125`), not `level.required_acks(live)` where `live = eligible.len()` (historical pre-fix `coordinator.rs:288–298`). The coordinator still counts acknowledgements only from **live** eligible replicas, but **miss** when `durable_acks < required` even if `live < pinned_in_domain`.

For regression **SC-001**, the harness uses write level **`ALL`** (or `ACKS(3)` on RF 3 all-durable pins): with one pinned member `SIGKILL`ed, `required == 3` and at most two durable acks → named `quorum_miss`. A separate case keeps write `TWO` with denominator three (two acks succeed) per spec user story 1 scenario 2 — supplementary only.

**Rationale.** `ReplicaView` already documents rule 4 (“`TWO` stays 2 even when a pinned replica is down”) against `pinned_in_domain`, but the coordinator recomputes against `live`, which silently shrinks the denominator when a pin is unavailable — the suspected **INV-003** defect.

**Alternatives considered.**

- Fix only `NodeCommit` reporting — rejected: client-visible `required` would disagree with coordinator early success.
- Treat unavailable pins as “failed acks” but lower `required` — rejected: that is the bug under test.
- Use voter count as denominator — rejected: violates `030` CC-004 and constitution VIII.

**Satisfies.** FR-002, FR-005, INV-003, SC-001.

---

## Decision 3 — Generation fence on replica apply (`INV-001`)

**Decision.** Every `ReplicationRecord` carries `placement_generation: u64` (field exists in `crates/replication/src/apply.rs:21`; not always enforced on apply). `apply_on_node` (`crates/node/src/quorum.rs:219`) MUST read the container’s **applied** generation from `cluster_snapshot()` / placement row **before** `apply_record` mutates storage or catalog when `update_catalog` is true. If `record.placement_generation < applied`, return `ReplicaAck::conflict("placement_generation_changed")` without catalog mutation. Client commits already fail via `coordinate_write_pinned` (`coordinator.rs:254–268`); this closes the **replication-only** stale apply path.

In-flight client operations already pin generation in `NodeCommit::commit` (`crates/node/src/commit.rs:283–290`); mid-flight generation bump continues to map to `CommitError::PlacementGenerationChanged` / `placement_generation_changed`.

**Rationale.** A survivor must not apply a frame stamped for an old placement generation after rebalance or `SetReplicaList` (`029`), even if the frame arrives late on the replication port.

**Alternatives considered.**

- Fence only on client coordinator — rejected: does not stop stale replication apply (INV-001 scenario 4).
- Drop frames silently — rejected: hides operator-visible errors; named error is required.

**Satisfies.** FR-001, FR-003, INV-001, SC-002.

---

## Decision 4 — Leadership surface for metadata writes (`INV-002`)

**Decision.** **Source of truth** for “is this process the Raft leader?” remains `ControlPlane::cluster_group` → `RaftGroup::is_leader()` (`crates/controlplane/src/lib.rs:119`). Expose it on admin HTTP as `GET /v1/cluster/leadership` returning `{ "leader": bool, "holder": "<node_id>", "term": <u64> }` (holder/term from openraft when available). Leadership-gated mutations (`ClusterOp` append via admin replica ops, tenancy writes that already check leader in `controlplane`) return **`not_leader`** when `!is_leader()` — no stale cached flag on `Node`.

The existing `replica_plan::leader_watch_loop` (`crates/node/src/replica_plan.rs:58`) is for job wake only, not for answering operators. Any UI field that hard-codes `raft = "leader"` (`crates/node/src/handler/ui_reads.rs:120`) must read the live openraft view for production acceptance tests.

**Rationale.** Stale leadership caused split-brain metadata assumptions in operational cluster reviews; admin/automation must see Raft role after election.

**Alternatives considered.**

- Process-local `was_leader` cache for API — rejected: exactly **INV-002**.
- Forward metadata writes from followers — rejected: parent `028` defines refusal unless already specified.

**Satisfies.** FR-004, INV-002, SC-003.

---

## Decision 5 — Durable cluster identity (principals and revocation)

**Decision.** Extend `ClusterState` with `principals: BTreeMap<PrincipalId, PrincipalRecord>` and `session_revocations: BTreeMap<[u8; 32], u64>` (token hash → expiry micros), applied through new `ClusterOp::UpsertPrincipal`, `DisablePrincipal`, `RevokeSession` variants (names in [`contracts/production-profile.md`](contracts/production-profile.md)). On each node, `PrincipalStore` becomes a **projection** synced from `sync_from_cluster` (`crates/node/src/lifecycle.rs`), same pattern as container definitions in `030`. Authentication consults the projection; mutating principals and durable access keys are leader-only cluster ops appended through admin HTTP (`027`), with followers returning 409 `not_leader`.

Bootstrap: with `production_profile` off, existing bootstrap principals may still seed the store for lab. With `production_profile` on, only `CLUSTER_ADMIN` from bootstrap config is auto-created; **tenant** principals must be created via admin API before tenant listeners accept sessions (FR-010).

Logout (`POST /v1/auth/logout`, `admin_http.rs:105`) appends `RevokeSession` to the cluster log so survivors honour revocation via projection, not only `SessionTokenStore::revoked` (`crates/authz/src/session.rs:64`).

**Rationale.** Process-local `PrincipalStore::new()` on every node (`crates/node/src/lib.rs:332`) cannot satisfy FR-012–FR-015 or `028` survivor auth after leader kill.

**Alternatives considered.**

- Gossip principals — rejected: not cluster metadata; violates constitution XII.
- Re-read principals from leader on each auth — rejected: leaderless front door (principle VI) requires local projection.

**Satisfies.** FR-008, FR-012–FR-015, SC-005–SC-007.

---

## Decision 6 — Prometheus and ClickHouse tenant authentication

**Decision.** Reuse namespace-bound **access key** material from the cluster principal store (`014`). Prometheus remote write/read/query handlers in `spacestorage_handler_prometheus` require `Authorization: Bearer <access_key>` or `X-SpaceStorage-Access-Key` (documented in contract; exact header set fixed at implement). Namespace is taken from routing table (`crates/node/src/handler/prometheus.rs`) and must match the principal’s one-namespace binding.

ClickHouse HTTP uses existing Hello password path: empty password → refuse before query (`handler` + `014` SCRAM/password verify against projected store). No change to `/metrics` scrape auth (CC-006 deferred).

**Rationale.** Unauthenticated tenant observability ports were explicit production-readiness blockers; wire format must match other HTTP protocols for harness simplicity.

**Alternatives considered.**

- mTLS for Prometheus — deferred in spec.
- Shared cluster-wide Prometheus secret — rejected: violates one-namespace binding.

**Satisfies.** FR-016, FR-017, SC-008, SC-009.

---

## Decision 7 — Internode / replication TLS end-to-end

**Decision.** When an entrypoint block declares `tls { ... }`, both **listener** (`crates/node/src/handler/fabric.rs`) and **dialer** (`dial_replica` / internode client in `spacestorage-internode`) use rustls with operator CA/certs from `014` config. Production profile startup runs `validate_transport_security`: if `production_profile && entrypoint.plaintext` for `internode` or `replication` → `startup_error: plaintext_internode_refused` unless `cluster.allow_plaintext_internode_lab_override = true`.

Lab harnesses for `028`/`030` keep `plaintext;` with override or `production_profile: false`.

**Rationale.** Intent 20 and FR-018–FR-020 require symmetric TLS; dialer plaintext against TLS listener was a cited gap.

**Alternatives considered.**

- TLS only on listener — rejected: FR-018.
- Auto-generated dev certs in production — rejected: operator-provided material only.

**Satisfies.** FR-018–FR-020, SC-010.

---

## Decision 8 — Frame size limits and defaults (`INV-008`, FR-021)

**Decision.** Add `protocols.<name>.max_frame_bytes` (and HTTP aggregate `max_request_bytes` where framing is HTTP) to `NodeConfig`, with defaults **at or above** documented `015` maxima for keys, values, queries, and results:

| Listener family | Config key (representative) | Default | Floor (015) |
| --- | --- | --- | --- |
| Redis | `protocols.redis.max_frame_bytes` | 512 MiB | `redis` value limit |
| PostgreSQL | `protocols.postgresql.max_message_bytes` | 64 MiB | documented message cap |
| ClickHouse HTTP | `protocols.clickhouse.max_body_bytes` | 64 MiB | HTTP query body |
| S3 | `protocols.s3.max_request_bytes` | 64 MiB | object PUT ceiling |
| WebDAV | `protocols.webdav.max_request_bytes` | 64 MiB | same object layer |

Parsers incrementally read and **abort** with native errors (`-ERR` Redis, PostgreSQL error field, S3 `MalformedXML` / 400, etc.) once the cap is exceeded — no full-body buffer in coordinator RAM.

**Rationale.** Several handlers already have partial oversize checks (Redis unit tests, Cassandra framing `crates/handler-cassandra/src/framing.rs:220`, Mongo wire); this feature unifies **listener entry** limits per FR-021/SC-011.

**Alternatives considered.**

- Global single limit — rejected: protocols have different wire shapes.
- Unlimited with soft metrics only — rejected: INV-008 requires hard refusal.

**Satisfies.** FR-021, INV-008, SC-011.

---

## Decision 9 — Idle connection timeout (`FR-022`)

**Decision.** `protocols.<name>.idle_timeout` default **5 minutes** for stream protocols (Redis, PostgreSQL) and **2 minutes** for HTTP listeners (S3, WebDAV, ClickHouse HTTP). Implemented with `tokio::time::sleep` in the accept/serve loop alongside read futures (`tokio::select!`), closing the connection without buffering further data after handshake.

**Rationale.** Prevents slowloris-style pin of read buffers; spec assumes operator-configurable with documented defaults.

**Alternatives considered.**

- TCP keepalive only — rejected: does not bound application-level idle after auth.
- Zero idle timeout — rejected: breaks long-poll legitimate use; 5m is above typical LB idle defaults but documented.

**Satisfies.** FR-022, INV-008, SC-012.

---

## Decision 10 — Redis Pub/Sub bound (`INV-007`)

**Decision.** Replace `UnboundedSender<PushFrame>` (`crates/handler-redis/src/pubsub.rs:35`) with `tokio::sync::mpsc::channel(cap)` where `cap = protocols.redis.pubsub_queue_depth` default **1024**. On `try_send` failure: **disconnect the slow subscriber** (remove from bus, close push task) and increment `spacestorage_redis_pubsub_slow_disconnect_total`. Publishing to other subscribers on the same channel continues.

**Rationale.** Unbounded queue is the direct **INV-007** violation; disconnect policy matches Redis client expectations for slow consumers better than stalling publishers cluster-wide.

**Alternatives considered.**

- Block publisher — rejected: one slow client would stall publishers (spec allows either; plan fixes disconnect).
- Drop messages silently — rejected: violates obvious delivery semantics without explicit Redis option.

**Satisfies.** FR-023, INV-007, SC-013.

---

## Decision 11 — Pagination without full-set coordinator RAM (`INV-005`, `INV-006`)

**Decision.**

- **MongoDB find**: iterate catalog/version-log keys via **streaming cursor** (`document_scan` / committed read path) stopping at `limit`; no `cat.keys()` full collect on production path when `commit` is wired (`handler-mongodb/src/command.rs:652` is the lab path to fence).
- **Cassandra paging**: use native paging state token backed by store iterator, not `Vec` of all primary keys.
- **S3 LIST**: prefix listing walks object index page-at-a-time (`handler-s3` object layer); continuation token is opaque.
- **Catalog / version-log admin pages**: admin HTTP list endpoints take `limit` + `cursor` and read one page from on-disk index or version-log segment scan without `Vec` of entire namespace.
- **OpenSearch**: search handler uses existing scroll/page size with store-backed iterator (`handler-elasticsearch`); refuse requests that would load entire index into RAM for ordinary search.

Harness asserts **bounded RSS delta** or byte-read counter per test hook (documented in quickstart), not only correct first page.

**Rationale.** Spec SC-014/SC-015 require measurable coordinator memory behaviour, not just correct page content.

**Alternatives considered.**

- Materialize IDs in memory then slice — rejected: INV-006.
- External pagination service — rejected: monolith constraint.

**Satisfies.** FR-024, FR-025, INV-005, INV-006, SC-014, SC-015.

---

## Decision 12 — MongoDB rename lab fallback (`FR-007`)

**Decision.** `mongodb.rename_inventory = committed | local_catalog` config key, default **`committed`**. `local_catalog` allowed only when `!production_profile`. Production acceptance (SC-004) requires `committed` + `commit_path_production` + `production_profile`.

Existing `commit_path::inventory_committed_rows` path (`handler-mongodb/src/command.rs:2875`) is the production implementation; lab fallback is explicit and excluded from production suite.

**Rationale.** FR-007 and user story 3 require visible lab-only path without weakening production rename proof.

**Satisfies.** FR-006, FR-007, INV-004, SC-004.

---

## Open questions resolved

All Technical Context unknowns from planning are closed above. No **NEEDS CLARIFICATION** remains.