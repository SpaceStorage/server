# Feature Specification: Data-Path Correctness

**Feature Branch**: `042-data-path-correctness`

**Created**: 2027-01-01

**Status**: Draft

**Input**: Live production-readiness probes 2027-01-01 against unmodified `spacestoraged` processes. Intent `.specify/intent/31-data-path-correctness.md`. Defects not owned by `032`–`041`.

## Scope Note

On 2027-01-01, five `spacestoraged` processes at replication factor 3 and default read level `ONE` returned wrong answers and lost acknowledged updates. A member outside the replica list answered from an empty local copy. Concurrent `INCR` lost counts. A failed PostgreSQL `COMMIT` left part of a transaction visible. A returned replica never caught up except when a client forced `QUORUM` on each key.

Only Redis and PostgreSQL were probed live on that date. Cassandra, S3, WebDAV, and MongoDB share the same local-read default and MUST be probed by this feature; they MUST NOT be assumed broken without test. Redis `EXEC` behavior was inferred from source, not probed live.

Acceptance uses independent `spacestoraged` processes with more members than the replication factor: five processes, RF 3. In-process or single-process labs are not proof.

The four user stories are separate milestones and MAY land independently in order: User Story 1, then 2, then 3, then 4. Later milestones MUST NOT weaken tests introduced by earlier ones.

**Builds on**

- Member coordination and replica repair — `004` (FR-045–FR-049, FR-057–FR-063)
- SQL transaction semantics — `005` (FR-018, FR-020)
- Internode repair streams — `012` (FR-017)
- Redis transactions — `017`
- Unified commit path, read levels, and deferred repair list — `030` (FR-009, FR-013, FR-014, FR-026)
- Consensus and operational-cluster baselines — `028`, `029`, `031`

**Delivers**

- Replica-equivalent reads and updates from any member when replicas are reachable, including non-replica holders, on all six catalog-backed protocol surfaces
- No silent loss of acknowledged single-key updates, including read-modify-write, mutable collections (closing `030` FR-026 lossy interim), and Redis `MULTI`/`EXEC`/`WATCH`
- All-or-nothing PostgreSQL transactions and single-statement multi-row DML, including crash and quorum failure with plan-documented bounded resolution
- Replica catch-up and throttled background repair with visible progress and plan-documented completion bound, exposing in-sync status for `041` tombstone policy (dropping tombstones remains `041`)

## User Scenarios & Testing *(mandatory)*

### User Story 1 — Any member returns replica-equivalent reads and updates (Priority: P1)

A client issues point reads, existence checks, scans, listings, counts, and updates against a container on a member that holds no replica. When the container’s replicas needed for the requested read or write level are reachable, the result MUST match what a replica holder returns for the same request at the same level. Refusal by name is allowed only when those replicas are unreachable, or when replica holders would refuse the same operation by name. A nil, zero count, empty listing, or wrong mutation outcome from a non-replica while replicas are healthy MUST NOT occur.

**Why this priority**: Constitution VI and `004` FR-045–FR-046 require every member to coordinate with the same outcome; always refusing would violate FR-046.

**Independent Test**: Five-process cluster, RF 3; seed keys on replicas; repeat each operation class on a non-replica member for Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB.

**Acceptance Scenarios**:

1. **Given** reachable replicas and a key readable on them, **When** `GET` runs on a non-replica at default `ONE`, **Then** the value matches the replica holder.
2. **Given** reachable replicas and ten keys on them, **When** `SCAN` or an equivalent listing runs on a non-replica, **Then** the listing or count matches the replica holder.
3. **Given** reachable replicas and a key holding integer `100`, **When** `INCR` is sent to a non-replica and acknowledged, **Then** every member returns `101` and never `1`.
4. **Given** replicas unreachable for the requested level, **When** a read or update runs on a non-replica, **Then** the server refuses by name per `004` FR-034/FR-063.

---

### User Story 2 — Acknowledged updates are never silently lost (Priority: P1)

Concurrent and coordinated updates that the protocol acknowledges MUST remain visible. Read-modify-write commands, atomic counters, appends, mutable collections, and Redis `MULTI`/`EXEC`/`WATCH` MUST NOT drop a success reply’s effect under concurrent writers on one node or across two coordinators. This milestone closes the lossy whole-key last-writer-wins interim from `030` FR-026: no success reply for a list, hash, set, sorted set, stream, bitmap, or HLL mutation whose effect can be lost to another acknowledged mutation; an interim marker does not excuse loss. In a healthy cluster, such a mutation sent to any member MUST succeed (the `030`-deferred forwarding path or an equivalent outcome is in scope for this feature).

**Why this priority**: Acknowledged loss is data corruption clients cannot detect from the reply alone.

**Independent Test**: Regression fixtures below on five-process RF 3 where placement matters; single-process concurrency where it does not. Existing tests that assert the lossy interim marker for mutable collections MUST be replaced by the stronger fixtures here; no other `030` test MAY be weakened.

**Acceptance Scenarios**:

1. **Given** one `spacestoraged` and eight clients and every request receives an acknowledged success, **When** 400 `INCR` operations complete, **Then** the final counter equals exactly 400.
2. **Given** the same fixture with some clients receiving timeout or unknown outcome instead of ack, **When** the run completes, **Then** the final counter is at least the acknowledged count and at most acknowledged plus unknown-count.
3. **Given** two coordinators and replicas and every request acknowledged, **When** 100 `INCR` operations complete, **Then** the final counter equals exactly 100.
4. **Given** two coordinators concurrently pushing distinct elements to one list key and each push acknowledged, **When** the run quiesces, **Then** every acknowledged element is present in the list.
5. **Given** Redis `MULTI`/`EXEC` with `WATCH` per `017`, **When** a concurrent session modifies a watched key before `EXEC`, **Then** `EXEC` aborts as Redis promises; **When** no conflict occurs, **Then** queued commands apply atomically without interleaving from other sessions.
6. **Given** an update the server acknowledges, **When** a later acknowledged update exists, **Then** the earlier acknowledgement MUST NOT be lost to the later one. A named refusal instead of an update is allowed only under the same rules as User Story 1; a success reply for an update that is later lost MUST fail acceptance.

---

### User Story 3 — PostgreSQL COMMIT and multi-row DML are all-or-nothing (Priority: P1)

`BEGIN`, valid DML, later statement failure, and `COMMIT` MUST yield either full visibility of every statement or no visible effect of any statement in that transaction. A multi-row `INSERT` or `UPDATE` outside `BEGIN` MUST also apply completely or leave no row from that statement visible. This supersedes the `030` edge case that allowed a partial multi-row result.

**Why this priority**: `005` FR-018 and FR-020 forbid partial commit; operators trust errors as rollback.

**Independent Test**: Document-row PostgreSQL on five-process RF 3; include coordinator `SIGKILL` during commit and a multi-row statement that fails partway through.

**Acceptance Scenarios**:

1. **Given** `BEGIN`, insert into a valid table, insert into a missing table, and `COMMIT` error, **Then** the first row is absent from reads.
2. **Given** a multi-row `INSERT` or `UPDATE` where a later row violates a constraint or target rule, **When** the statement completes with error, **Then** no row from that statement is visible.
3. **Given** quorum unavailable for a durable commit, **When** `COMMIT` runs, **Then** no part of the transaction is visible and the client receives a named failure within the plan-documented commit-resolution bound.
4. **Given** coordinator `SIGKILL` during `COMMIT`, **When** the cluster heals, **Then** within the plan-documented commit-resolution bound observers see either the full transaction or none of it.

---

### User Story 4 — Lagging replicas catch up without client-driven repair (Priority: P1)

A replica that missed writes while unavailable MUST converge without requiring clients to read each key at `QUORUM`. Background anti-entropy MUST run at a throttleable rate, MUST report progress and outstanding delta, and MUST NOT mark a replica in sync until caught up within the plan-documented catch-up completion bound.

**Why this priority**: `004` FR-059–FR-062 and `012` FR-017 require repair beyond read-triggered paths; `041` compaction needs honest in-sync before tombstone drop.

**Independent Test**: Remove or isolate a replica, write through coordinators, return the replica, observe catch-up metrics without client `QUORUM` reads on every key.

**Acceptance Scenarios**:

1. **Given** a replica that missed writes, **When** it returns, **Then** within the plan-documented catch-up bound it reaches the same committed view as healthy replicas without per-key client `QUORUM` reads.
2. **Given** background repair running, **When** an operator lowers the throttle, **Then** repair progress slows and remains visible in reporting.
3. **Given** a replica still lagging, **When** an operator or `041` asks whether catch-up completed, **Then** the cluster exposes not-in-sync until convergence finishes within the bound.

### Edge Cases

- Default read level stays `ONE`; staleness from a real replica remains allowed and documented. Wrong answers from a non-replica holder while replicas are reachable do not.
- Write-quorum arithmetic and guarantees/tests from `028`, `029`, `030`, and `031` MUST NOT be weakened except where this spec explicitly supersedes the `030` partial multi-row edge case and the `030` FR-026 lossy interim for acknowledged mutable-collection mutations.
- Partitioned sides that cannot reach required acknowledgements MUST refuse rather than accept locally (`004` FR-063).

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: When replicas needed for the requested read level are reachable, a member holding no replica MUST return the replica-equivalent result for point reads, existence, scans, listings, and counts per `004` FR-045–FR-046. Refusal by name is allowed only when those replicas are unreachable or replica holders would refuse the same operation.
- **FR-002**: When replicas needed for the requested write level are reachable, a member holding no replica MUST apply updates with the same outcome as a replica holder; the same refusal rules as FR-001 apply.
- **FR-003**: The INCR-at-100-on-non-replica regression MUST end at `101` on every member, never `1`.
- **FR-004**: When every client receives an acknowledged success, eight-client / 400-INCR and two-coordinator / 100-INCR fixtures MUST end at exactly the acknowledged count. When some clients receive timeout or unknown outcome, the final counter MUST be at least the acknowledged count and at most acknowledged plus unknown-count.
- **FR-005**: Acknowledged single-key updates MUST NOT be silently superseded by another acknowledged update; success-then-loss MUST fail acceptance.
- **FR-006**: Redis `MULTI`/`EXEC`/`DISCARD`/`WATCH`/`UNWATCH` MUST match `017` isolation promises, including cross-session abort of `EXEC`.
- **FR-007**: Atomic counters and appends MUST preserve every acknowledged effect on one node and across coordinators. Mutable-collection mutations (list, hash, set, sorted set, stream, bitmap, HLL) MUST close `030` FR-026’s lossy interim: no success reply when another acknowledged mutation can erase the effect; interim markers MUST NOT excuse loss. In a healthy cluster, such mutations accepted on any member MUST complete successfully; key-lease forwarding deferred in `030` or an equivalent coordinating outcome is in scope. Process tests that asserted the prior lossy interim marker MUST be replaced; other `030` tests MUST NOT be weakened.
- **FR-008**: PostgreSQL `COMMIT` MUST apply all buffered statements or leave none visible (`005` FR-018, FR-020).
- **FR-009**: The BEGIN / valid insert / missing-table / COMMIT-error regression MUST leave the first row absent.
- **FR-010**: Commit quorum failure and coordinator crash during `COMMIT` MUST resolve to full commit or full abort. `plan.md` MUST record a single commit-resolution time bound; the process test MUST fail if resolution exceeds that bound.
- **FR-011**: Missed writes on a returned replica MUST be retained and applied per `004` FR-059 without operator action. `plan.md` MUST record a single catch-up completion time bound from replica return; the process test MUST fail if catch-up exceeds that bound.
- **FR-012**: Background consistency repair MUST be throttleable, reported, and MUST NOT displace all client traffic (`004` FR-062).
- **FR-013**: A replica MUST NOT be reported in-sync until catch-up completes (`004` FR-059); this signal MUST be available to `041` without owning tombstone drop.
- **FR-014**: Process acceptance MUST use five `spacestoraged` members at RF 3 for Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB.
- **FR-015**: Requested read levels MUST be satisfied or refused by name per `030` FR-013; downgrading or false level reporting stays out of scope.
- **FR-016**: A multi-row PostgreSQL `INSERT` or `UPDATE` outside an explicit transaction MUST apply all rows or none; partial visibility supersedes the prior `030` partial multi-row allowance.

### Non-Functional Requirements

- **NFR-001**: Repair and catch-up work MUST run without blocking client request worker threads (constitution II).
- **NFR-002**: Catch-up and repair lag MUST be observable while outstanding (`030` milestone 5 intent).

### Key Entities

- **Non-replica coordinator**: Member that accepts a request without holding a replica and must coordinate to replica-equivalent outcomes.
- **Acknowledged update**: A protocol-visible success for a mutation that MUST remain readable.
- **Catch-up state**: Whether a replica has applied all writes retained for it while unavailable, within the plan-documented bound.
- **Plan-documented bound**: Commit-resolution and catch-up completion limits recorded in `plan.md` and enforced by process tests.

## Success Criteria *(mandatory)*

- **SC-001**: When replicas are reachable, 100% of non-replica read, list, count, and update fixtures on all six surfaces match replica-holder outcomes; unreachable-replica refusals match replica-holder refusal behavior.
- **SC-002**: INCR-at-100-on-non-replica fixture reports `101` everywhere.
- **SC-003**: All-ack INCR fixtures match acknowledged counts exactly; mixed-ack/unknown fixtures keep the final counter between acknowledged and acknowledged plus unknown.
- **SC-004**: PostgreSQL partial-commit regression leaves the first insert unreadable.
- **SC-005**: Redis `WATCH`/`EXEC` fixtures match `017` abort and atomic-apply outcomes.
- **SC-006**: Returned-replica fixture converges without per-key client `QUORUM` repair reads within the plan-documented catch-up bound.
- **SC-007**: In-sync reporting stays false until catch-up completes and is consumable for `041` grace decisions.
- **SC-008**: Two-coordinator concurrent list-push fixture: every acknowledged element is present at quiescence.
- **SC-009**: Multi-row PostgreSQL statement failure fixture: zero rows from that statement visible.
- **SC-010**: Quorum-unavailable `COMMIT` fixture: no partial transaction visible and named failure within the plan-documented commit-resolution bound.
- **SC-011**: Coordinator `SIGKILL` during `COMMIT` fixture: full commit or full abort within the plan-documented commit-resolution bound.
- **SC-012**: Repair-throttle fixture: lowering throttle slows repair rate.
- **SC-013**: Repair-progress fixture: outstanding repair delta and progress remain visible in reporting while catch-up runs.

## Assumptions

- Three-process proofs from `030` remain green except tests replaced per FR-007; five-process proof is additive.
- Named refusals for unimplemented isolation (PostgreSQL `SERIALIZABLE`, MongoDB transactions, etc.) remain valid per `030` deferred list.
- `030` FR-026 lossy interim for mutable collections is closed by this feature; forwarding or equivalent coordination ships here without prescribing mechanism.
- Commit-resolution and catch-up bounds are chosen in `plan.md` to be achievable on reference hardware used in CI; values are not fixed in this spec.

## Out of Scope

- PostgreSQL `SERIALIZABLE`, MongoDB transactions, and other named refusals that stay refusals
- Changing default read level from `ONE` or forbidding stale reads from real replicas
- ClickHouse, OpenSearch, vector, and time-series replication (`030` deferred)
- On-disk format redesign and write throughput (intent 32); tombstone removal policy (intent 30 / `041`)
- Cross-domain followers and placement anti-affinity beyond existing `004` rules
- Declaring PRODUCTION READY