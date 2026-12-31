# Feature Specification: Cluster Membership Lifecycle

**Feature Branch**: `038-cluster-membership-lifecycle`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/27-cluster-membership-lifecycle.md`. Findings PRA-P1-013, PRA-P2-018.

## Scope Note

`011` requires join, leave, drain, decommission, and replace. The live admin surface implements join/admit/voters and member drain. Decommission and replace are library helpers only. Failure detection is not on the live path. Deleting the Raft directory on a single bootstrap node re-bootstraps a singleton leader. That single-node result is not multi-node acceptance.

Replace MUST NOT silently drop write quorum. A still-heartbeating member MUST refuse replace, matching `011`.

**Builds on**

- Control plane and Raft — `006`
- Join, drain, decommission, replace, last-member refuse — `011`
- Failure-detector timeout — `012`
- Operational cluster — `028`
- Replica drain and rebalance — `029`

**Delivers**

- Admin decommission and replace
- Live heartbeats and replace eligibility
- Retired identity refused
- Multi-node Raft-directory loss does not form a second cluster
- Cluster-visible member drain

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Replace a failed node (Priority: P1)

An operator waits for failure-detector timeout and admits a replacement that presents the failed member's identity. The previous incarnation cannot rejoin. Data placement moves through the existing drain/rebalance path. Write quorum arithmetic stays honest.

**Why this priority**: Node replacement is a required `011` operation and is not operable today.

**Independent Test**: Three-process cluster; kill one member; after timeout, replace; retired identity refused; survivor reads still succeed under honest quorum.

**Acceptance Scenarios**:

1. **Given** a three-voter cluster, **When** an operator replaces a timed-out member, **Then** the replacement is admitted and the retired incarnation is refused.
2. **Given** a member that is still heartbeating, **When** replace is requested, **Then** it is refused.
3. **Given** the last remaining member, **When** decommission is requested, **Then** it is refused by name.
4. **Given** a completed replace, **When** a client writes at the documented quorum, **Then** success still requires the full pinned durable ack count.

---

### User Story 2 - Failure detection is live (Priority: P1)

Nodes send heartbeats. A peer that stops heartbeating becomes unavailable for replace eligibility after the documented timeout.

**Acceptance Scenarios**:

1. **Given** a three-process cluster, **When** one process stops, **Then** peers mark it unavailable after the documented timeout.
2. **Given** a still-heartbeating peer, **When** replace eligibility is queried, **Then** the peer is not replace-eligible.

---

### User Story 3 - Missing Raft directory does not split the cluster (Priority: P1)

A member whose Raft directory is deleted MUST NOT become a new leader while peers still hold the previous cluster log. A single-node restart after Raft-directory deletion MUST refuse or rejoin safely; silent re-bootstrap is not acceptance for a multi-node cluster.

**Acceptance Scenarios**:

1. **Given** a three-process cluster, **When** one member's Raft directory is deleted and that process restarts, **Then** it does not become a second leader beside live peers.
2. **Given** a single-node cluster whose Raft directory is deleted, **When** the process restarts with bootstrap still declared, **Then** it refuses or rejoins safely; silent singleton re-bootstrap is recorded and is not multi-node acceptance.
3. **Given** Raft state present, **When** the process restarts, **Then** it reopens and does not bootstrap.

### Edge Cases

- Member drain MUST be visible on every process, or the admin API MUST refuse local-only drain.
- Decommission of a still-running member uses the existing drain/rebalance path.
- After decommission, the retired identity MUST NOT rejoin; the name MAY be reused with a new identity, matching `011`.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Admin MUST expose decommission and replace operations.
- **FR-002**: Retired identities MUST NOT rejoin.
- **FR-003**: Last-member decommission MUST be refused.
- **FR-004**: Nodes MUST send heartbeats; replace eligibility MUST use the failure detector or an explicit operator force flag.
- **FR-005**: Restart MUST NOT bootstrap a new cluster when prior Raft state or live peers exist.
- **FR-006**: Member drain state MUST be cluster-visible.
- **FR-007**: Replace MUST NOT shrink write-quorum arithmetic below the pinned replica set.
- **FR-008**: A still-heartbeating member MUST refuse replace.

### Key Entities

- **Member identity**: Stable node identity used for join, replace, and fencing.
- **Failure detector**: Cluster view of peer liveness used for replace eligibility.
- **Retired identity**: Identity that MUST NOT rejoin after replace or decommission.

## Success Criteria *(mandatory)*

- **SC-001**: Three-process replace fixture admits the replacement and refuses the retired identity.
- **SC-002**: Heartbeat timeout marks the peer unavailable.
- **SC-003**: Raft-directory deletion on one member of a three-process cluster does not create a second leader beside live peers.
- **SC-004**: A single-node restart after Raft-directory deletion is recorded; silent re-bootstrap is not multi-node acceptance.
- **SC-005**: Last-member decommission is refused.
- **SC-006**: After replace, write quorum still requires the full pinned durable ack count.

## Assumptions

- `011` replace reuses identity after failure-detector timeout; decommission plus join uses a new identity.
- Join/admit process tests are not replace/decommission proof.
- Replace runbook text is `040` and waits until this feature lands.
- Catalog snapshot restore is `032`. Engine-specific replication is `037`.

## Out of Scope

- Catalog snapshot restore
- Engine-specific replication
- One-command multi-daemon orchestration
- Declaring PRODUCTION READY
