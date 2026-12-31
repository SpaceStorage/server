# Feature Specification: Compaction, Disk-Full, and Two-Drive Honesty

**Feature Branch**: `041-storage-compaction-disk-full`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/30-storage-compaction-disk-full.md`. Findings PRA-P2-002, PRA-P2-003, PRA-P2-019. Split from original `036`.

## Scope Note

`013` requires compaction after `gc_grace` and disk-full refusal without dropping acks. Compaction is a stub. There is no disk-full process test. Two-drive layout exists as an example and is not an operational durability path.

This feature is independent of binary-key policy (`036`). Compaction MUST NOT resurrect deleted keys or drop tombstones still required by lagging replicas.

**Builds on**

- Per-drive WAL, `gc_grace`, disk-full degraded state — `013`
- Unified commit path — `030`
- Binary-safe keys — `036` (independent)

**Delivers**

- Compaction that bounds durable growth under overwrite/delete load
- Disk-full process proof
- Honest two-drive documentation or implementation

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Compaction bounds durable growth (Priority: P1)

Repeated overwrite and delete of the same keys does not grow WAL, version-log, and tombstone media without bound. Tombstones required by lagging replicas are retained until grace rules allow drop. Deleted keys stay deleted.

**Why this priority**: Unbounded durable growth makes a long-running node fail.

**Independent Test**: Overwrite and delete a fixed key set; run compaction; live keys remain; obsolete durable bytes decrease; a deleted key stays deleted.

**Acceptance Scenarios**:

1. **Given** repeated overwrite and delete of the same keys, **When** compaction runs after grace rules allow, **Then** obsolete durable bytes decrease and live keys remain readable.
2. **Given** a tombstone still required by a lagging replica, **When** compaction runs, **Then** the tombstone is retained.
3. **Given** a deleted key, **When** compaction completes, **Then** the key stays deleted.

---

### User Story 2 - Disk full fails closed (Priority: P1)

When a drive is full, new durable writes to containers on that drive are refused. Previously acknowledged values remain readable. The node reports degraded rather than crash-looping. Other drives continue to take durable writes, matching `013`.

**Independent Test**: Fill a drive or inject disk-full; observe refusal, surviving acks, degraded state, and successful read after restart.

**Acceptance Scenarios**:

1. **Given** disk-full on one drive, **When** a new durable write targets a container on that drive, **Then** the write is refused and previously counted acks remain readable.
2. **Given** that refusal, **When** the node restarts, **Then** the prior ack is still readable.
3. **Given** disk-full on one drive, **When** a durable write targets a container on another drive, **Then** that write MAY succeed.

---

### User Story 3 - Two-drive behavior is honest (Priority: P2)

Two-drive configuration either implements the `013` per-drive WAL model or is documented as unused.

**Acceptance Scenarios**:

1. **Given** a two-drive example config, **When** an operator starts a node with it, **Then** observed WAL and durability behavior matches the documentation.

### Edge Cases

- Compaction MUST NOT resurrect deleted keys.
- Disk-full MUST NOT crash-loop the node.
- Hybrid hot-set policy beyond compaction needs stays out of scope.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Compaction MUST reclaim obsolete WAL/version-log/tombstone data only after `013` grace and replica-catch-up rules.
- **FR-002**: Compaction MUST NOT resurrect deleted keys.
- **FR-003**: Disk-full MUST refuse new durable writes on the affected drive and MUST NOT drop previously counted acks.
- **FR-004**: A process test MUST fill a drive or inject disk-full and observe refusal plus surviving acks.
- **FR-005**: Disk-full MUST set degraded state and MUST NOT crash-loop.
- **FR-006**: Two-drive configuration MUST match documented behavior.

### Key Entities

- **Compaction job**: Reclaim of obsolete durable records after grace and catch-up.
- **Disk-full state**: Drive condition that refuses new durable writes on that drive.

## Success Criteria *(mandatory)*

- **SC-001**: Compaction fixture reduces obsolete durable bytes while preserving live keys.
- **SC-002**: Disk-full fixture refuses the new write and still reads the prior ack after restart.
- **SC-003**: Two-drive fixture matches documented WAL and durability behavior, or the example is documented as unused.
- **SC-004**: After compaction, a deleted key stays deleted.
- **SC-005**: Disk-full fixture sets degraded state and does not crash-loop.

## Assumptions

- Binary-safe key identity is `036`.
- Encryption is `033`. Snapshot restore format is `032`.
- `013` disk-full and `gc_grace` rules remain the parent contract.

## Out of Scope

- Binary-safe key identity (`036`)
- Encryption (`033`)
- Snapshot restore format (`032`)
- Hybrid hot-set policy beyond compaction needs
- Declaring PRODUCTION READY
