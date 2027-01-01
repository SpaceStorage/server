# Feature Specification: Multi-Process Engine and Time-Series Durability

**Feature Branch**: `037-multiprocess-engine-durability`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/26-multiprocess-engine-durability.md`. Findings PRA-P1-009, PRA-P2-005, PRA-P2-006; amended 2027-01-01 from the 2027-01-01 review.

## Scope Note

ClickHouse, OpenSearch, vector, and time-series engines have substantial in-process implementations. Production cluster claims require independent `spacestoraged` process evidence. Live ClickHouse SQL still refuses `ReplicatedMergeTree`. Node lifecycle does not start ClickHouse replication. Vector segment checks use a non-stable hasher.

This feature either proves each advertised engine on independent processes or withdraws the cluster claim. In-process `ClusterLab` tests and in-process distribution tests are not acceptance.

**Builds on**

- Vector engine — `020`
- Time-series engine — `021`
- OpenSearch — `023`
- ClickHouse analytics — `025`
- Operational cluster process spawn — `028`

**Delivers**

- Honest ClickHouse cluster claim: process-proven replication or named refusal with matching docs
- OpenSearch acknowledged documents survive `spacestoraged` SIGKILL/restart
- Vector stable checksum, restart durability, and three-process survivor read if advertised as a cluster datatype
- Time-series/Prometheus remote-write samples survive `spacestoraged` SIGKILL/restart, and three-process survivor read if advertised as a cluster datatype

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Honest ClickHouse cluster claim (Priority: P1)

Either three `spacestoraged` processes replicate a ClickHouse table and survive one process kill, or the product refuses replicated engines and documentation stops claiming multi-process ClickHouse replication.

**Why this priority**: A cluster claim without process evidence is an availability lie.

**Independent Test**: Complete-product daemon: create `ReplicatedMergeTree` and read from a survivor, or observe the named refusal and matching docs.

**Acceptance Scenarios**:

1. **Given** the complete-product daemon, **When** a client creates `ReplicatedMergeTree`, **Then** the table replicates across processes or the refusal remains named and docs match that refusal.
2. **Given** in-process `ClusterLab` tests, **When** this feature is assessed, **Then** those tests are not accepted as multi-process proof.

---

### User Story 2 - OpenSearch survives daemon SIGKILL (Priority: P1)

Acknowledged OpenSearch documents return after `spacestoraged` SIGKILL and restart.

**Acceptance Scenarios**:

1. **Given** acknowledged OpenSearch documents, **When** `spacestoraged` is SIGKILLed and restarted, **Then** those documents are readable.

---

### User Story 3 - Vector durability and integrity (Priority: P1)

Vector upserts survive restart. Segment checksum is stable across processes and toolchains. A three-process acknowledged write is readable from a survivor if vector is advertised as a cluster datatype.

**Acceptance Scenarios**:

1. **Given** an acknowledged vector upsert, **When** the node restarts, **Then** the point is readable.
2. **Given** a corrupted vector segment, **When** the node opens it, **Then** the checksum mismatch is refused.
3. **Given** a three-process acknowledged vector write, **When** the accepting process is killed, **Then** a survivor returns the point, or docs stop advertising vector as a cluster datatype.

---

### User Story 4 - Time-series survives daemon SIGKILL and cluster kill (Priority: P1)

Acknowledged samples ingested via Prometheus remote write return after `spacestoraged` SIGKILL and restart. If time-series is advertised as a cluster datatype, a three-process acknowledged write is readable from a survivor after one process is killed; otherwise README and product docs stop advertising time-series as a cluster datatype.

**Why this priority**: Remote-write acknowledgement without daemon-crash survival is a durability lie.

**Independent Test**: Complete-product daemon: remote-write unique samples; SIGKILL `spacestoraged`; restart; query returns samples. Three-process kill test returns samples from a survivor, or docs match withdrawal.

**Acceptance Scenarios**:

1. **Given** samples acknowledged over Prometheus remote write, **When** `spacestoraged` is SIGKILLed and restarted, **Then** those samples are readable.
2. **Given** a three-process acknowledged remote-write sample and time-series advertised as a cluster datatype, **When** the accepting process is killed, **Then** a survivor returns the sample, or docs stop advertising time-series as a cluster datatype.
3. **Given** in-process distribution or conformance-process crash tests for time-series, **When** this feature is assessed, **Then** those tests are not accepted as multi-process proof.

### Edge Cases

- Named OpenSearch refusals (multi-shard create, SLM, scripts) stay refused.
- Vector writes remain durable even if they stay off the unified commit path, but that split MUST be documented.
- `031` listener limits MUST NOT be raised to make these tests pass.
- Time-series cluster advertising MUST match verified three-process behavior or be withdrawn in README and docs.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: ClickHouse multi-process replication MUST be implemented on `spacestoraged` or remain a named refusal with matching docs.
- **FR-002**: OpenSearch acknowledged documents MUST survive `spacestoraged` SIGKILL/restart.
- **FR-003**: Vector segment integrity MUST use a stable checksum.
- **FR-004**: Vector acknowledged upserts MUST survive restart.
- **FR-005**: A three-process vector durability test MUST exist if vector is advertised as a cluster datatype.
- **FR-006**: Capability matrices and README MUST match the verified process-level behavior.
- **FR-007**: Acknowledged time-series samples ingested via Prometheus remote write MUST survive `spacestoraged` SIGKILL and restart.
- **FR-008**: A three-process time-series durability test MUST exist if time-series is advertised as a cluster datatype; otherwise README and docs MUST stop advertising it as one.

### Key Entities

- **Engine cluster claim**: Documented statement that an engine replicates or survives process loss across independent daemons.
- **Named refusal**: Explicit protocol error that an unimplemented cluster engine returns.

## Success Criteria *(mandatory)*

- **SC-001**: ClickHouse cluster claim is either process-proven or explicitly withdrawn.
- **SC-002**: OpenSearch SIGKILL fixture returns pre-kill documents.
- **SC-003**: Vector checksum mismatch refuses a corrupted segment.
- **SC-004**: Vector restart and, if advertised as clustered, three-process fixtures return acknowledged points.
- **SC-005**: Time-series SIGKILL fixture returns pre-kill samples after daemon restart.
- **SC-006**: Time-series three-process fixture returns acknowledged samples from a survivor, or docs stop advertising time-series as a cluster datatype.

## Assumptions

- Implement-or-withdraw is acceptable; silent cluster advertising is not.
- OpenSearch features already refused by name stay refused.
- Encryption is `033`. `031` listener limits stay unchanged.

## Out of Scope

- OpenSearch features already refused by name
- Encryption (`033`)
- Changing `031` listener limits
- Declaring PRODUCTION READY
