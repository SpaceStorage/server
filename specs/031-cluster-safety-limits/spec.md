# Feature Specification: Cluster Safety, Credentials, and Resource Limits

**Feature Branch**: `031-cluster-safety-limits`

**Created**: 2026-12-21

**Status**: Converged (2026-12-31)

**Input**: Production-readiness batch after `specs/030-unified-commit-path`: consensus and durability safety invariants, fail-closed operator credentials and internode TLS, and explicit protocol and coordinator resource limits. Recreates and expands the first `031` draft (credentials/TLS only). See `.specify/intent/20-cluster-safety-limits.md` (supersedes intent 19 for this spec).

## Scope Note

This feature closes the **controlled-cluster** gaps called out in the 2026-12-21 production-readiness review: placement generation and pinned-quorum honesty, MongoDB rename inventory on the commit path, provisioned credentials and durable identity, Prometheus and ClickHouse authentication when exposed, internode/replication TLS end to end, and resource limits that prevent unbounded frames, idle pinning, Pub/Sub fan-out, full-set scans, and full-dataset RAM loads on ordinary request paths.

Acceptance runs **independent** `spacestoraged` processes — same spawn pattern as `028` / `029` / `030` (`CARGO_BIN_EXE_spacestoraged`, distinct data directories and ports). In-process labs, fixed triple harnesses, and unit tests of isolated components are necessary and are **not** substitutes for cluster safety, credential, TLS, generation-fence, pinned-quorum, MongoDB rename, or resource-limit process tests.

**Production profile** is the operator and harness configuration for fail-closed cluster operation: provisioned tenant principals (no `demo`/`demo`, `cassandra`/`cassandra`, or other silent bootstrap tenant logins); tenant listeners refuse sessions when no principal exists for the namespace; Prometheus and ClickHouse tenant paths refuse unauthenticated access when those ports are exposed; internode and replication refuse plaintext startup unless an explicit documented lab-override flag is set (default off in production packaging). Production-profile process tests MUST create or inject every credential they rely on — they MUST NOT assume lab default logins.

**`commit_path_production`** (from `030`) is the separate boolean seam that arms the unified async commit path and production catalog shape. It governs persistent-write and rename honesty (`INV-004`, `030` guards) and is orthogonal to credential/TLS policy: a harness may arm the commit path under a lab profile for `030`-style tests, while **production profile** acceptance still requires explicit credential provisioning and fail-closed listeners. MongoDB rename and other production-commit-path invariants require **`commit_path_production` armed** in addition to production profile where this spec names production acceptance.

**Fail closed** means refuse the request or refuse startup; never fall back to lab defaults, unauthenticated Prometheus/ClickHouse tenant paths, or plaintext internode/replication when production profile rules apply.

## Clarifications

### Session 2026-12-22

- Q: How must **INV-003** process tests prove silent quorum shrink when write `TWO` on three pinned replicas can still succeed honestly after one member is killed? → A: Acceptance MUST include a pinned-quorum case where the required durable ack count is derived from the **full** pinned cardinality (for example write level requiring all pinned members, or an equivalent level whose threshold would drop if the denominator silently shrank). Killing one pinned member MUST make success impossible under honest arithmetic; a build that shrinks the denominator MUST allow success in that scenario and MUST fail the regression.
- Q: Do **SC-011**–**SC-015** measurably cover **FR-021**–**FR-025**? → A: Strengthen those success criteria so each FR has explicit, testable outcomes (all frame-limit families in **FR-021**, idle timeout in **FR-022**, Pub/Sub bound in **FR-023**, MongoDB find plus Cassandra paging plus S3 LIST in **FR-024**, catalog/version-log plus OpenSearch page paths in **FR-025**).
- Q: Must production-profile harnesses provision credentials? → A: Yes — explicitly; no silent lab default tenant logins (**FR-011**, reinforced in **SC-005** / **SC-006**).
- Q: How do **production profile** and **`commit_path_production`** relate? → A: Related but not the same: production profile is fail-closed credentials, listeners, and TLS policy; `commit_path_production` arms the unified commit path from `030`. `030` T120 permanently armed `commit_path_production` to `true`, so `031` matrices toggle `production_profile` (false = lab creds, true = fail-closed) while the commit path stays armed; this spec names which profile each milestone and SC requires.

**Required invariants (suspected defects).** The review suspected gaps in consensus behavior, MongoDB rename, leadership reporting, and coordinator memory use. This spec treats the following as **obligations** whether or not the current code already satisfies them. Implement MUST trace the live daemon path for each invariant, MUST keep a process-level regression that reproduces the original failure when the defect is real, and MUST NOT mark an invariant done from a source comment or unit test alone.

| Id | Invariant |
|----|-----------|
| **INV-001** | Replica apply MUST NOT apply a client write for a placement generation older than the generation pinned for that operation. A generation change MUST fail the in-flight request with a named error (`placement_generation_changed` or equivalent). |
| **INV-002** | Leadership or `is_leader` answers used for admin or metadata writes MUST reflect the process's **current** Raft role after election, leader loss, or step-down — not a stale locally cached role. |
| **INV-003** | Write and read quorum for a pinned replica set MUST be computed against the **full** pinned member list. A missing or unavailable pin member counts as unavailable; the system MUST NOT shrink the effective quorum denominator by silently removing that member from the set used for quorum arithmetic. |
| **INV-004** | On a production commit path, MongoDB rename MUST inventory acknowledged documents and index sidecar rows from **replica-visible** state before dropping the source. Local-catalog-only fallback MUST NOT succeed as production acceptance. |
| **INV-005** | Ordinary catalog, version-log, and OpenSearch request paths that serve a page or point read MUST NOT require loading the entire dataset into process RAM. |
| **INV-006** | MongoDB find, Cassandra paging, and S3 LIST MUST return a page without first materializing the entire matching set in coordinator RAM. |
| **INV-007** | Redis Pub/Sub MUST use a bounded per-subscriber queue and MUST apply backpressure or disconnect a slow subscriber rather than grow memory without limit. |
| **INV-008** | Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV listeners MUST reject oversized frames with each protocol's native error; after handshake, idle connections MUST be closed after a documented timeout so slow clients cannot pin unbounded buffers. |

Closed ledgers `007` and `009` stay closed. Deferred rows in `docs/milestones/009-full-product.md` are not checked off by this feature. This feature does **not** reopen `030` task ledgers, weaken `028` / `029` / `030` process tests, `commit_path_guard`, or `commit_path_production`, or add previously refused protocol operations.

**Builds on**

- Principals, SCRAM, permission vocabulary, explicit `tls` or `plaintext;` on every entrypoint — `014`
- Namespaces, roles, one-namespace binding — `007`
- Join secret, internode/replication entrypoints, replication role — `011`, `012`
- Documented protocol size limits and refusals — `015`, `016`
- Admin HTTP for namespaces and principals — `027`
- Three-process (and five-process) cluster proof, HMAC admin sessions on survivors — `028`
- Replica drain, rebalance, pinned replica semantics — `029`
- Unified commit path; no bypass of async commit — `030`

**Delivers**

- **Milestone 1 — Placement, quorum, and leadership fences.** Apply, commit, and quorum reads honor pinned replica list and placement generation (**INV-001**, **INV-003**). Leadership used for control-plane or metadata writes follows current Raft state (**INV-002**). Process tests include generation fence coverage and a pinned-quorum case where killing one pinned member makes success impossible under full-cardinality arithmetic but would still succeed if the denominator silently shrank (not merely write `TWO` on three nodes with two survivors).
- **Milestone 2 — MongoDB rename inventory.** Rename on the armed production commit path inventories replica-visible rows before source drop (**INV-004**). Lab-only local-catalog fallback remains explicit and is excluded from production acceptance.
- **Milestone 3 — Provisioned credentials and fail-closed listeners.** Operators create, rotate, and disable principals and access keys. Every shipped tenant listener authenticates against cluster identity store. Production daemons refuse lab defaults and refuse tenant traffic when no principal is provisioned for the target namespace. Harnesses provision identities explicitly.
- **Milestone 4 — Durable cluster identity.** Principals, keys, bindings, and logout revocation survive restart and are visible on every living node. Missing principal on a survivor is disabled. Logout on one node revokes the session on others.
- **Milestone 5 — Prometheus, ClickHouse, and internode TLS.** Tenant Prometheus remote write/read/query and ClickHouse Hello require credentials when those ports are exposed. When `internode` or `replication` declares `tls`, listener and dialer use TLS; production profile refuses plaintext on those entrypoints.
- **Milestone 6 — Frames, idle timeout, fan-out, and pagination.** Protocol frame and idle limits (**INV-008**), bounded Pub/Sub (**INV-007**), paginated MongoDB/Cassandra/S3 LIST without full-set coordinator materialization (**INV-006**), and catalog/version-log/OpenSearch paths without full-dataset RAM loads (**INV-005**). Limits still allow legitimate large requests bounded below by documented `015` size limits for keys, values, queries, and results.
- **Milestone 7 — Protocol-path acceptance without new refusals.** Shipped listeners (Redis, PostgreSQL, Cassandra, MongoDB, S3, WebDAV, ClickHouse, OpenSearch, vector, timeseries) keep documented refusals from parent specs. This feature adds auth, durability honesty, limits, timeouts, and pagination on the live daemon path only.

A milestone is done only when its **process** tests pass.

**Out of scope** (recorded under [What stays deferred](#what-stays-deferred); do not move these to implemented when `031` goes green)

- Encryption at rest for WAL, version log, ClickHouse, timeseries, search, or vector.
- Restore writing through `commit_version` / version log; stopping the source cluster in operational cluster restore; snapshot fsync hardening beyond parent specs.
- ClickHouse multi-process replication; OpenSearch crash/restore on `spacestoraged`.
- Vector segment CRC32 and three-process vector durability proofs.
- Durable admin audit export, Kafka/syslog sinks, OTLP collector proof, `/metrics` scrape authentication.
- Writing `docs/production-readiness.md` or declaring **PRODUCTION READY**.
- LDAP/SSO, tenant mTLS, billing, UI polish, one-command multi-daemon orchestration, ControlPlane auto-bootstrap on every start.
- Protocol refusals already named in parent specs (SERIALIZABLE, MongoDB transactions/change streams, S3 lifecycle/versioning, Cassandra LWT beyond current scope, Redis RESP3, ClickHouse `system.grants` / `KILL QUERY`, OpenSearch scripts, multi-shard create, and the rest).
- Tombstone compaction, two-drive layout, hybrid hot-set policy.
- Checking off `docs/milestones/009-full-product.md` Deferred rows.
- Weakening `028` / `029` / `030` tests, `commit_path_guard`, or `commit_path_production`.

## User Scenarios & Testing *(mandatory)*

### User Story 1 — Pinned quorum and generation fence survive a missing replica (Priority: P1)

An operator runs a three-process cluster with replication factor 3 and write quorum `TWO`. A client commits a write that pins replica set `{A,B,C}` and placement generation G. While a follow-up operation is in flight, one pinned member becomes unavailable (for example `SIGKILL`) or placement generation advances. The coordinator MUST NOT treat the missing member as removed from the quorum denominator: a write that needs two durable acks still needs two acks from the pinned set, not one. Replica apply on survivors MUST NOT apply replication payloads stamped with a generation older than the generation pinned for that client operation. In-flight ops that pinned generation G MUST fail with a named generation error when generation changes mid-flight.

**Why this priority**: Silent quorum shrink or stale-generation apply can acknowledge writes that are not safe under the placement contract from `028` / `029` / `030`.

**Independent Test**: Three-process integration: (a) a pinned-quorum case per **SC-001** where required ack count comes from full pinned cardinality; (b) successful write `TWO` when two pinned members remain available; (c) separate stale-generation apply case. Regression MUST fail on a build that violates **INV-001** or **INV-003** if the defect exists in tree.

**Acceptance Scenarios**:

1. **Given** three processes and a pinned replica list of three members, **When** one pinned member is unavailable and a write is attempted at a level that requires all three pinned durable acks (or equivalent full-cardinality threshold), **Then** the client receives a named quorum failure because only two pinned members can respond, proving the denominator was not silently reduced to two.
2. **Given** three processes and a pinned replica list of three members, **When** one pinned member is unavailable and a write at `TWO` is attempted, **Then** the client receives success only if two distinct pinned members durable-ack, and quorum arithmetic still used denominator three (this case alone does not prove **INV-003**; **SC-001** requires scenario 1 as well).
3. **Given** a committed placement generation G, **When** generation advances to G+1 before an in-flight write that pinned G completes, **Then** that write fails with a named generation error and does not mix acks across generations.
4. **Given** a replication apply queued with generation G-1, **When** the container's current generation is G, **Then** the apply does not mutate catalog state for that write (**INV-001**).
5. **Given** `028` three-process Redis quorum tests, **When** this feature is complete, **Then** those tests remain green without relaxing quorum assertions.

---

### User Story 2 — Leadership answers follow current Raft role (Priority: P1)

An operator or automation checks whether a node is the metadata leader before submitting a namespace or identity write. After leader `SIGKILL` and election of a new leader, the surviving former leader reports non-leader and the new leader reports leader. Admin or metadata writes that require leadership refuse on non-leaders with a named error rather than proceeding with a stale local leadership flag.

**Why this priority**: Stale `is_leader` causes split-brain metadata writes and breaks operational cluster assumptions from `028`.

**Independent Test**: Three-process test: create resource on known leader; kill leader; on restarted old leader and new leader, query leadership indicator and attempt metadata write; assert matches Raft role after election settles.

**Acceptance Scenarios**:

1. **Given** a stable three-voter cluster with a known leader L, **When** L is `SIGKILL`ed and a new leader is elected, **Then** within election bounds the new leader answers leader=true and the restarted ex-leader answers leader=false until it rejoins as follower (**INV-002**).
2. **Given** a process that is not the current Raft leader, **When** an operator attempts a leadership-required metadata mutation through that node's admin surface, **Then** the request is refused by name; it is not silently forwarded unless parent specs already define forwarding for that API.

---

### User Story 3 — MongoDB rename inventories replica-visible rows on the commit path (Priority: P1)

A tenant renames a MongoDB collection on a production-profile cluster with the commit path armed. The server inventories acknowledged documents and index sidecar metadata visible through the same replica-visible read path used for quorum reads, then drops the source only after that inventory is committed or applied per the rename contract. A rename MUST NOT succeed in production acceptance by reading only an unstitched local catalog on one process.

**Why this priority**: Rename that drops source without cross-replica inventory risks data loss visible only under survivor reads.

**Independent Test**: Three-process MongoDB rename after documents written at write `TWO`; kill one replica during rename; assert survivors retain expected documents under new name and source removal respects inventory; lab profile may exercise local fallback only when explicitly configured and MUST be excluded from production-profile suite.

**Acceptance Scenarios**:

1. **Given** acknowledged documents in collection `src` at write quorum on three processes, **When** rename `src` → `dst` runs on production profile, **Then** `dst` contains those documents on a survivor `QUORUM` read and **INV-004** inventory ran against replica-visible state.
2. **Given** production profile, **When** rename is attempted with only local catalog visibile on the coordinator (simulated split or test fixture), **Then** rename does not complete as success in the production acceptance suite.
3. **Given** lab profile with documented local-catalog fallback flag, **When** rename runs in lab only, **Then** behavior is explicit in test config and is not counted toward production SC.

---

### User Story 4 — Operator provisions principals; production listeners refuse lab defaults (Priority: P1)

A cluster administrator provisions a namespace-bound principal through admin HTTP. Stock clients authenticate with provisioned material and reach only the bound namespace. Legacy `demo`/`demo` and `cassandra`/`cassandra` fail on production daemons. A listener with no provisioned tenant principal for a namespace refuses tenant traffic before data access.

**Why this priority**: Hardcoded credentials block a controlled cluster.

**Independent Test**: Three-process production profile: provision principal; Redis AUTH and S3 or WebDAV on survivor after leader kill; refuse lab logins; refuse tenant listener when principal set empty for namespace.

**Acceptance Scenarios**:

1. **Given** production profile and namespace `acme` with a bound principal, **When** Redis AUTH uses the provisioned password, **Then** `SET`/`GET` succeed only within `acme`.
2. **Given** the same cluster, **When** a client presents `demo`/`demo` or `cassandra`/`cassandra`, **Then** authentication fails on all three processes.
3. **Given** production profile with no tenant principal for `acme`, **When** a tenant client targets `acme`, **Then** the listener refuses the session before data access.
4. **Given** CI harnesses, **When** tests run in production profile, **Then** they provision required identities explicitly.

---

### User Story 5 — Identity and revocation survive restart and follow the cluster (Priority: P1)

Principals written on the leader survive restart and leader kill on survivors. Disabled or deleted principals are refused on survivors. Admin logout on one node revokes the session token on another living node.

**Why this priority**: Process-local identity defeats `028` operational cluster and revocation.

**Independent Test**: Three-process: provision principal; auth after leader `SIGKILL`; restart node; logout on A and refuse token on B.

**Acceptance Scenarios**:

1. **Given** principals committed on the leader, **When** any one process restarts, **Then** provisioned admin and tenant auth still succeed; disabled principals remain refused.
2. **Given** leader `SIGKILL`, **When** a survivor serves tenant auth, **Then** the same provisioned credential still succeeds.
3. **Given** admin session on node A, **When** logout on A, **Then** node B refuses that token on the next admin request.

---

### User Story 6 — Prometheus, ClickHouse, and internode TLS (Priority: P1)

Prometheus remote write/read/query require a namespace-bound credential; unauthenticated requests are refused. ClickHouse Hello with empty password is refused when the port listens. Internode and replication with declared `tls` negotiate TLS on listener and dialer; production profile refuses plaintext internode/replication startup.

**Why this priority**: Open observability ports and cleartext internode expose tenant and cluster control traffic.

**Independent Test**: Process tests on live listeners; three-process TLS internode join; production profile plaintext internode startup fails.

**Acceptance Scenarios**:

1. **Given** Prometheus credential bound to `acme`, **When** remote write targets `acme` without auth, **Then** refused; with credential, accepted per `014` grants only for `acme`.
2. **Given** ClickHouse port enabled in test build, **When** Hello has no password, **Then** refused before query execution.
3. **Given** `tls` on internode for all members, **When** peers join per `028`, **Then** join secret and replication frames are not cleartext on that connection.
4. **Given** production profile with `plaintext;` on internode, **When** startup runs, **Then** fail closed with named error unless explicit documented lab-override flag is set (off in production packaging).

---

### User Story 7 — Frames, idle timeout, and slow clients (Priority: P1)

A client sends an oversized Redis command, PostgreSQL message, ClickHouse HTTP body, S3 request, or WebDAV request; the server responds with that protocol's native oversize error without unbounded buffering. After a successful handshake, a connection that sends no further data is closed after the documented idle timeout. A legitimately large request within documented `015` limits still succeeds.

**Why this priority**: Unbounded frames and idle connections are trivial DoS vectors on shared daemons.

**Independent Test**: Process tests per protocol family: exceed configured frame cap → native error; idle past timeout → connection closed; at-limit payload per `015` floor → success.

**Acceptance Scenarios**:

1. **Given** a frame larger than the configured maximum for Redis, **When** the client sends it, **Then** the server returns a Redis-native error and does not retain the full payload in coordinator RAM (**INV-008**).
2. **Given** analogous oversize cases for PostgreSQL, ClickHouse HTTP, S3, and WebDAV, **When** tested in process harness, **Then** each returns that protocol's native oversize or rejection response.
3. **Given** idle timeout T documented in operator configuration, **When** a client completes handshake and sends nothing for T, **Then** the server closes the connection.
4. **Given** a request size at the documented `015` limit for that datatype, **When** submitted with provisioned auth, **Then** the operation succeeds subject to existing refusals.

---

### User Story 8 — Bounded Pub/Sub, pagination, and coordinator memory on ordinary paths (Priority: P1)

A slow Redis Pub/Sub subscriber stops reading; the server disconnects that subscriber or applies backpressure once its queue reaches the configured bound rather than buffering unbounded messages. MongoDB find, Cassandra paging, and S3 LIST return the first page without building the full matching set in coordinator memory. Catalog listing, version-log queries, and OpenSearch searches that support paging return one page without loading the entire backing dataset into RAM for that request.

**Why this priority**: Full-set scans and unbounded Pub/Sub queues exhaust memory on modest hardware.

**Independent Test**: Process tests: saturate Pub/Sub queue and assert disconnect or backpressure; LIST/find with many keys returns correct first page without OOM on coordinator; catalog/version-log/OpenSearch page request with large logical dataset completes with bounded RSS or streaming contract per test harness metrics.

**Acceptance Scenarios**:

1. **Given** a Pub/Sub subscriber that stops consuming, **When** published messages exceed the configured queue bound, **Then** that subscriber is disconnected or publishing stalls per policy (**INV-007**) while other subscribers may continue.
2. **Given** a large collection or key prefix, **When** MongoDB find with limit, Cassandra paging, and S3 LIST each run in process tests, **Then** each response contains only the requested page and the coordinator does not materialize the full matching set (**INV-006**, **SC-014**).
3. **Given** a catalog or version-log view larger than memory test fixtures, **When** an operator requests a single page through the supported admin or protocol surface, **Then** the request completes without requiring full-dataset load (**INV-005**).
4. **Given** recovery after overload (disconnect or 503-style refusal), **When** a new client connects within limits, **Then** normal operations succeed.

---

### Edge Cases

- **Generation fence vs idempotent retry**: Retries with the same `op_id` after a generation error may succeed only after re-pinning current generation; duplicate apply at stale generation still must not mutate state.
- **Missing pin member during read `QUORUM`**: Reads fail with named quorum error rather than silently reading from a reduced set unless the client requested a lower level that parent specs define honestly.
- **INV-003 acceptance vs write `TWO`**: A three-pin write at `TWO` with one member killed may succeed honestly with two acks; regressions MUST also use a full-cardinality or all-pinned ack threshold so silent denominator shrink is detectable (**SC-001**).
- **MongoDB rename partial failure**: If inventory commits but drop fails, subsequent operator action must not leave ambiguous double visibility; exact recovery UX is plan-owned; production tests assert no silent loss of acknowledged docs.
- **Bootstrap admin vs tenant principals**: First `CLUSTER_ADMIN` per `014` **FR-015** until cluster identity is durable; afterward all principals live in cluster state.
- **Password rotation and disabled mid-session**: Next request refused; sessions follow `014` **FR-016** re-check rules.
- **Prometheus namespace scope**: Credential for A must not read/write B.
- **ClickHouse port absent**: When not listening, ClickHouse-specific tests skip; when listening, auth mandatory.
- **TLS trust**: Operator-supplied per `014` `tls` blocks; tenant mTLS deferred.
- **Limit configuration**: Frame caps and idle timeout are operator settings with safe defaults chosen at plan time; defaults must not be below `015` documented maxima for legitimate workloads.
- **Vector and timeseries listeners**: Frame and idle limits apply where those ports ship; durability proofs for vector remain deferred.
- **Commit path**: Persistent tenant writes after auth still use `030` async commit; identity and metadata mutations must not bypass durable quorum or block worker threads (Constitution II).
- **Harness credentials**: Test-only injection allowed only under non-production profile.

## Constitution-Informed Constraints *(mandatory for planning)*

Planning MUST verify these; violations need Complexity Tracking or the change does not proceed.

- **CC-001 — No bypass of unified commit (`030`).** Safety fences and rename inventory do not create a second acknowledgement path. Every persistent tenant write still uses the async commit primitive.
- **CC-002 — Non-blocking request path (Principle II).** Principal load, session validation, TLS accept, pagination, and frame parsing MUST NOT block the worker thread pool on fsync; durable writes use the blocking pool and Raft rules as in `013` / `028`.
- **CC-003 — Explicit transport (`014`, `012`).** Every entrypoint keeps `tls` or `plaintext;`. Production internode/replication MUST NOT default to plaintext.
- **CC-004 — One-namespace binding (`007`, `014`).** Tenant principals remain bound to exactly one namespace.
- **CC-005 — Join secret is not admin (`011`, `014`).** Join secret authenticates membership only.
- **CC-006 — Observability contract (`028`).** `/metrics` scrape authentication stays deferred; Prometheus **tenant** remote paths are in scope.
- **CC-007 — Operational cluster invariants (`028`, `029`, `030`).** Existing suites remain green without weakening quorum, drain, rebalance, commit guard, or production commit path tests.

## Requirements *(mandatory)*

### Functional Requirements

**Safety and quorum**

- **FR-001**: Replica apply MUST enforce **INV-001** on the live replication path for all datatypes that use placement generation.
- **FR-002**: Commit and quorum read coordinators MUST enforce **INV-003** when pinning replica sets for client operations.
- **FR-003**: In-flight client operations MUST fail with a named generation error when placement generation changes before completion; they MUST NOT mix durable acknowledgements across generations on one operation.
- **FR-004**: Leadership or `is_leader` surfaces MUST enforce **INV-002** for admin and metadata writes that require a leader.
- **FR-005**: Process acceptance MUST include multi-node failure cases covering **INV-001** and **INV-003**. **INV-003** MUST include the full-cardinality pinned-quorum scenario from **SC-001** (member missing but still counted in the denominator such that honest arithmetic forbids success); write `TWO` with two surviving pins MAY supplement but MUST NOT be the sole **INV-003** proof.

**MongoDB rename**

- **FR-006**: MongoDB rename on production commit path MUST enforce **INV-004** before source collection drop.
- **FR-007**: Local-catalog-only rename fallback MUST be lab-only, explicit in configuration, and excluded from production-profile acceptance.

**Credentials and listeners**

- **FR-008**: Operators MUST create, rotate, disable, and delete principals and protocol access keys through admin surfaces in `027` authorized by `014` / `007`.
- **FR-009**: Every tenant protocol listener in the production binary MUST authenticate against cluster principal store using each protocol's native mechanism. Lab identities `demo`/`demo` and `cassandra`/`cassandra` MUST NOT succeed on production daemons.
- **FR-010**: Production daemons MUST refuse tenant sessions when no principal is provisioned for the targeted namespace (fail closed).
- **FR-011**: Conformance and CI harnesses MUST provision credentials explicitly in production profile; they MUST NOT rely on silent default tenant logins.

**Durable identity**

- **FR-012**: Principals, access keys, bindings, and logout revocation MUST survive process restart and replicate to living nodes per cluster metadata rules (`028`).
- **FR-013**: A principal absent on a survivor MUST be treated as disabled for authentication.
- **FR-014**: Admin logout MUST record cluster-visible revocation so any node serving admin HTTP refuses the logged-out token on the next request.
- **FR-015**: HMAC admin sessions from `028` MUST validate using cluster-durable revocation data, not only issuing-process memory.

**Prometheus, ClickHouse, TLS**

- **FR-016**: Prometheus remote write, remote read, and query MUST require a provisioned credential bound to the target namespace; unauthenticated requests MUST be refused.
- **FR-017**: When ClickHouse port listens, Hello without password MUST be refused. Default Docker lab MUST NOT publish unauthenticated ClickHouse.
- **FR-018**: When `internode` or `replication` declares `tls`, listener and dialer MUST use TLS; join and replication frames MUST NOT be cleartext on that connection.
- **FR-019**: Production profile MUST refuse startup if `internode` or `replication` is `plaintext;` unless explicit documented lab-override flag is set (default off in production packaging).
- **FR-020**: Plaintext clients MUST NOT complete cluster authentication against TLS-declared internode or replication ports.

**Resource limits**

- **FR-021**: Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV MUST enforce configurable maximum frame or request sizes with native protocol errors; limits MUST be at least as large as legitimate maxima documented in `015` for keys, values, queries, and results.
- **FR-022**: Those listeners MUST close idle connections after a documented configurable idle timeout following handshake.
- **FR-023**: Redis Pub/Sub MUST enforce **INV-007** with configurable queue bounds.
- **FR-024**: MongoDB find, Cassandra paging, and S3 LIST MUST enforce **INV-006**.
- **FR-025**: Catalog, version-log, and OpenSearch ordinary page and point read paths MUST enforce **INV-005**.

**Protocol-path acceptance**

- **FR-026**: Shipped listeners MUST retain parent-documented protocol refusals; this feature MUST NOT add operations previously refused by name.
- **FR-027**: Auth, limits, timeouts, pagination, and durability honesty MUST apply on the live `spacestoraged` listener path for Redis, PostgreSQL, Cassandra, MongoDB, S3, WebDAV, ClickHouse, OpenSearch, vector, and timeseries as those ports ship.
- **FR-028**: PostgreSQL SCRAM, Redis AUTH, MongoDB, Cassandra, Elasticsearch/OpenSearch, S3, and WebDAV MUST honor the same provisioned principal store and one-namespace rules; process acceptance covers at minimum Redis plus one HTTP protocol (S3 or WebDAV) plus one additional protocol surface for limits or pagination (MongoDB, Cassandra, or S3 LIST) as named in SC.

**Regression and parents**

- **FR-029**: For each **INV-00N**, implement MUST add or extend a process regression that fails when the suspected defect is present; closing the invariant requires that regression green on the live path.
- **FR-030**: This feature MUST NOT modify success criteria or weaken tests for `028`, `029`, or `030`.
- **FR-031**: `011` join secret handling MUST remain unchanged.

### Key Entities

- **Pinned replica set**: The container replica list and placement generation captured for one client operation.
- **Placement generation**: Monotonic generation per container; changes invalidate in-flight ops pinned to an older generation.
- **Leadership view**: Current Raft role used for operator-visible leader checks and leadership-gated writes.
- **Rename inventory**: Replica-visible document and index sidecar set recorded before MongoDB source drop.
- **Provisioned principal**, **cluster identity state**, **session revocation record**: As in `014` / `028`.
- **Prometheus namespace credential**: Access material bound to one namespace for remote write, read, and query.
- **Frame and idle limit settings**: Operator-configured caps documented with safe defaults at plan time.
- **Pub/Sub queue bound**: Per-subscriber maximum buffered messages before disconnect or backpressure.
- **Page cursor**: Opaque continuation token for MongoDB, Cassandra, S3 LIST, catalog, version-log, and OpenSearch page APIs.
- **Production profile**: Fail-closed credential, listener, and TLS policy (provisioned principals, no lab default logins, authenticated Prometheus/ClickHouse tenant paths when exposed, plaintext internode/replication refused at startup unless lab-override). Distinct from **`commit_path_production`**, which arms the `030` unified commit path.
- **`commit_path_production` flag**: Daemon configuration from `030` that selects production catalog shape and async commit refusal semantics; required for production-commit-path tests such as MongoDB rename (**INV-004**) alongside production profile where SC names both.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001** (**FR-002**, **INV-003**): A three-process test proves pinned quorum uses the full member list: with one pinned member `SIGKILL`ed, a write at a level requiring all three pinned durable acks (or equivalent full-cardinality threshold) fails with a named quorum error; a violating build that silently shrinks the denominator to two MUST allow that write to succeed and MUST fail this SC. A separate case MAY assert write `TWO` with denominator three when two pinned members durable-ack.
- **SC-002**: A three-process test proves **INV-001**: stale-generation apply does not mutate catalog; in-flight write fails with named generation error when generation advances.
- **SC-003**: A three-process test proves **INV-002**: after leader failover, leadership indicators match elected leader within bounded election time.
- **SC-004**: A three-process MongoDB rename test with **`commit_path_production` armed** and **production profile** proves **INV-004**: documents remain visible on survivor `QUORUM` read under the new name.
- **SC-005** (**FR-009**, **FR-011**): Three-process **production profile** harness creates tenant and admin credentials via admin HTTP (or documented test fixture) before any tenant auth assertion — no silent lab logins; authenticates Redis on a survivor after leader `SIGKILL`; refuses `demo`/`demo` on all processes.
- **SC-006** (**FR-010**, **FR-011**): Same explicitly provisioned harness authenticates S3 or WebDAV on a survivor; refuses unprovisioned namespace.
- **SC-007**: Restart any one process: provisioned auth still works; disabled principal still refused; logout on A refuses token on B.
- **SC-008**: Prometheus without credential → refused; with namespace-bound credential → accepted for that namespace only.
- **SC-009**: ClickHouse Hello without password → refused when port listens in test build.
- **SC-010**: Three-process TLS internode completes join/replication; plaintext dialer to TLS internode port fails; production profile plaintext internode startup fails with named error.
- **SC-011** (**FR-021**, **INV-008**): Process tests exceed configured max frame/request size for **Redis**, **PostgreSQL**, **ClickHouse HTTP**, **S3**, and **WebDAV** (at least one oversize case per family in the shipped binary); each returns that protocol's native error and the harness observes no coordinator OOM from buffering the full payload.
- **SC-012** (**FR-022**, **INV-008**): After handshake, idle past the configured timeout closes the connection in process tests for at least one stream-oriented listener (Redis or PostgreSQL) and one HTTP-oriented listener (S3, WebDAV, or ClickHouse HTTP).
- **SC-013** (**FR-023**, **INV-007**): Pub/Sub slow subscriber disconnected or backpressured when the configured per-subscriber queue bound is exceeded; a normal subscriber on the same channel continues to receive.
- **SC-014** (**FR-024**, **INV-006**): On a dataset larger than one page, process tests prove **MongoDB find with limit**, **Cassandra paging**, and **S3 LIST** each return a correct first page (and continuation where the protocol defines it) without coordinator full-set materialization per harness bounded-memory contract.
- **SC-015** (**FR-025**, **INV-005**): Catalog listing page, version-log page query, and **OpenSearch** search/page request each complete on a fixture larger than one page without loading the entire backing dataset into process RAM for that request (harness asserts page correctness and bounded memory or streaming contract).
- **SC-016**: `cargo test -p spacestoraged` suites for `028`, `029`, and `030` commit-path and operational cluster guards remain green without weakened assertions.
- **SC-017**: Items in [What stays deferred](#what-stays-deferred) remain deferred when SC-001–SC-016 are green.
- **SC-018**: Each **INV-001** through **INV-008** has a named process regression test listed in plan/quickstart mapping; suspected defects cannot be closed without that test green on the live path.

## Assumptions

- **Production profile** for `031` acceptance is defined in [Scope Note](#scope-note) (credentials, listeners, TLS); it is **not** synonymous with **`commit_path_production`**, which remains the `030` commit-path guard seam. `030` T120 permanently armed `commit_path_production` to `true`; `031` harness matrices toggle `production_profile` while that guard stays armed, and SC and milestones name which profile each test requires.
- **Identity durability** uses cluster Raft metadata replication (`028`) rather than ad hoc gossip.
- **Frame size defaults** are chosen at plan time; they will not be set below documented `015` maxima for legitimate large keys, values, queries, and results.
- **Idle timeout default** is chosen at plan time (order of minutes for interactive clients, shorter for load-balancer health patterns); operator documentation lists the default and configuration key.
- **Pub/Sub queue bound default** is chosen at plan time to allow burst traffic without unbounded RAM; slow-consumer policy (disconnect vs stall publisher) is fixed in plan/contracts.
- **Pagination page size** defaults follow each protocol's wire norms where defined in `015`; coordinator internals stream or index without full materialization.
- **Prometheus credential wire format** follows provisioned access key or bearer token consistent with `014`; exact headers deferred to plan/contracts.
- **ClickHouse** auth tests apply only when the listener is compiled and enabled.
- **Lab override** for plaintext internode is a single explicit flag, default off in production packaging.
- **Certificate material** for TLS is operator-provided via existing `tls { ... }` blocks.
- **OpenSearch and vector ports** follow the same limit and auth rules as other listeners when enabled; multi-process OpenSearch durability stays deferred.

## What this delivery ships

- Pinned quorum and generation fences plus current leadership reporting on live cluster paths.
- MongoDB rename inventory from replica-visible state on production commit path.
- Operator-provisioned credentials; production daemons refuse lab defaults and empty principal sets.
- Cluster-durable identity and logout revocation across restart and leader failure.
- Authenticated Prometheus tenant paths and ClickHouse when exposed; TLS internode/replication end to end in production.
- Protocol frame caps, idle timeouts, bounded Pub/Sub, paginated LIST/find/paging, and page-oriented catalog/version-log/OpenSearch paths without full-dataset RAM loads.
- Process regressions for **INV-001**–**INV-008** on independent `spacestoraged` processes.

## What stays deferred

Record these as still deferred. Do not move them to implemented when `031` goes green.

- Encryption at rest; operational restore via version log; ClickHouse multi-process replication; OpenSearch crash/restore on daemon; vector CRC and three-process vector durability.
- Durable admin audit export, Kafka/syslog, OTLP proof, `/metrics` authentication.
- Writing `docs/production-readiness.md` or declaring **PRODUCTION READY**.
- LDAP/SSO, tenant mTLS, billing, UI polish, multi-daemon orchestration, ControlPlane auto-bootstrap.
- Protocol refusals already named in parent specs; adding those operations in this feature.
- Tombstone compaction, two-drive layout, hybrid hot-set policy.
- Checking off `009` Deferred rows; weakening `028` / `029` / `030` guards or tests.

## Verification status (2026-12-31)

**Spec 031 is converged (2026-12-31).** Formal decision: CONVERGED (`specs/031-cluster-safety-limits/execution-log.md`). Production readiness is a separate repository decision; this spec does not edit or supersede `docs/production-readiness.md`, which remains **NOT PRODUCTION READY**. After listener-limit fixes, the live tree refuses MongoDB `find` shapes that cannot page with `not_supported:find_page_shape` (`crates/handler-mongodb/src/command.rs`), and the Prometheus tenant handler parses requests with `HttpRequest::parse_limited(&buffer, self.max_request_bytes)` (`crates/handler-prometheus/src/handler.rs`). Fresh independent Grok 4.7 high security, coverage, and operations reviews of frozen daemon builds `7c1676bc…` and `f826f7b4…` found **no new mandatory live-path gap** relative to this spec. Task **T133** is checked; close-out evidence is full regression `/tmp/ss-031/verify-final.log` (`FINAL_DONE`) plus those reviews.

**Prior passes (2026-12-28 through 2026-12-29)** process-tested TLS tenant authentication for PostgreSQL SCRAM, Cassandra SASL, MongoDB SCRAM, ClickHouse native, and ClickHouse HTTP; rotated OpenSearch Bearer `session_token` with access-key secret rotation; refused replica apply, read, and inventory when placement is missing; and recorded the restore `placement_generation_changed` race.

Working-tree verification (uncommitted), logs `/tmp/ss-phase14/verify-f.log`, `/tmp/ss-phase14/verify-g.log`, and the Phase 14 rerun `/tmp/ss-phase14/rerun-phase14.log` (2026-12-28 10:22–10:33):

- Default 031: `operational_cluster_credentials` 16, `operational_cluster_limits` 20, `operational_cluster_transport` 4; all 0 failed. The same counts passed again in the 10:22 rerun.
- `--features clickhouse` 031: credentials 18, limits 22, transport 5; all 0 failed. The same counts passed again in the 10:22 rerun.
- Parent suites: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 8; all 0 failed. `operational_cluster_five` first run failed `five_process_rebalance_swap_interleaved_quorum` (`ERR placement_generation_changed` on an interleaved SET). Immediate full-suite rerun: 8 passed / 0 failed.
- `commit_path_guard` 4 passed. Default conformance 566 passed / 0 failed / 0 ignored (256 binaries).
- `--features complete-product` first attempt failed while the disk was full (`No space left on device`). After deleting regenerable `/tmp` cargo target dirs, rerun: 1966 passed / 0 failed / 0 ignored (256 binaries), including `os_regression_fence` 3.
- Joint `spacestoraged` + conformance test build: `lab_demo_header_refused_on_shipped_daemon` passed, including the 10:22 rerun. Release `spacestoraged` build succeeded; rustc feature cfgs did not enable `suite-a-demo-auth`. `cargo tree -p spacestoraged -e features -f '{p} [{f}]'` for default, `clickhouse`, `clickhouse,ch-ui`, `--all-features`, and the Docker joint build `-p spacestoraged -p spacestorage` shows zero `suite-a-demo-auth` lines.
- `docs/production-readiness.md` remains **NOT PRODUCTION READY**; deferred items above remain deferred.

Working-tree verification after the review fixes (`/tmp/ss-031/verify-rerun.log`, 2026-12-29):

- Default 031: credentials 20, limits 26, transport 5; all 0 failed.
- `--features clickhouse` 031: credentials 22, limits 29, transport 6; all 0 failed.
- Safety 8, restore 2, five 8, `commit_path_guard` 4; all 0 failed.
- Parent suites after the review fixes: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4; all 0 failed.
- Default conformance 566 passed / 0 failed. Complete-product 1966 passed / 0 failed.
- First restore attempt in `/tmp/ss-031/verify-phase15.log` failed `restore_acknowledged_values_onto_fresh_data_directory` (`postgres INSERT must ack`, empty tag). Immediate rerun passed.

Gap-close verification (`/tmp/ss-031/verify-gapclose.log`, 2026-12-29):

- Default 031: credentials 20, limits 26, transport 6; all 0 failed.
- `--features clickhouse` 031: credentials 22, limits 29, transport 8; all 0 failed.
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 8, five 8; `commit_path_guard` 4; all 0 failed.
- Default conformance 566 passed / 0 failed. Complete-product 1966 passed / 0 failed.
- First restore failure in `/tmp/ss-031/verify-phase15.log` was an empty PostgreSQL tag. After the client surfaced backend errors, a later restore run failed `INSERT` with `XX000 placement_generation_changed`. Replica apply now waits briefly for follower placement; ten restore reruns passed. The original empty-tag failure and the later generation-changed failure are both retained.

Latest full-matrix verification (`/tmp/ss-031/verify-final.log`, per-suite `/tmp/ss-031/final-*.log`, 2026-12-31) — **convergence close-out evidence**:

- Default 031: `operational_cluster_credentials` 20, `operational_cluster_limits` 65, `operational_cluster_transport` 6; all 0 failed.
- `--features clickhouse` 031: credentials 23, limits 75, transport 8; all 0 failed.
- Parent suites: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8; `commit_path_guard` 4; all 0 failed.
- Default conformance 566 passed / 0 failed. Complete-product 1966 passed / 0 failed.

Listener-limit narrative reconciled (2026-12-31) — **closed stale doc claims** (retained at convergence):

- MongoDB **no longer** materializes the full matching set when the bounded page path declines; it returns `not_supported:find_page_shape` instead.
- Prometheus **`max_request_bytes`** from configuration is honored on the live parse path via `parse_limited`.
- Fresh Grok 4.7 high security, coverage, and operations reviews after the latest listener-limit fixes **have run** on frozen builds `7c1676bc…` / `f826f7b4…` with no new mandatory live-path finding.

After convergence (production readiness and documented limits unchanged):

- **`docs/production-readiness.md` remains NOT PRODUCTION READY**; writing or flipping that document is out of scope for this spec.
- Cassandra `LIMIT` RSS: convergence close-out is supported by **repeated** first-`LIMIT`-after-restart evidence in process-test history, not a single green pass alone; the historical intermittent reopen window remains documented; the **4736 KiB** RSS ceiling is unchanged and must not be raised.
- Documented limitations, not silent scope: S3 `exec_opts` sets `principal` to the access-key id, so role lookup by login misses and `cluster_admin` is not propagated into query options; catalog and search indexes stay resident; namespace `container_count_complete` remains false while the detail page itself is sliced; OpenSearch aggregations still retain every match and scroll keeps the ordered result; MongoDB 1 MiB document and message caps remain the closed `026` wire contract; Docker three-node configs remain lab smoke without `production_profile` (`docker/README.md` states that separation).
- Joint `cargo test` with conformance can unify `suite-a-demo-auth` into handler crates; the shipped runtime flag still refuses the demo header.