# Feature Specification: Binary-Safe Key Identity

**Feature Branch**: `036-storage-lifecycle-and-binary-keys`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/25-storage-lifecycle-and-binary-keys.md`. Finding PRA-P1-008, downgraded from a demonstrated Redis collision to a latent catalog defect. Compaction, disk-full, and two-drive work moved to `041`.

## Scope Note

Catalog projection converts keys with a lossy UTF-8 mapping, so distinct binary keys can collide if any writer stores non-UTF-8 keys. Live Redis currently refuses non-UTF-8 keys with an invalid-UTF-8 error. That named refusal is acceptable. Silent collision is not. A change that accepts binary keys MUST keep distinct keys distinct through commit, catalog projection, restart, and restore.

This feature is the key-identity slice of the original `036` draft. Compaction, disk-full, and two-drive honesty are `041`.

**Builds on**

- Type system and key identity — `003`
- Durability and restore — `013`
- Redis dialect — `017`
- Unified commit path — `030`
- Durable snapshot restore — `032` for restore of accepted binary keys

**Delivers**

- Named refusal or distinct storage of non-UTF-8 keys
- Collision regression
- Restart and restore preserve distinct accepted keys

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Distinct binary keys stay distinct (Priority: P1)

Every protocol that accepts a key MUST either refuse non-UTF-8 keys by name or preserve distinct binary keys through catalog projection, restart, and restore.

**Why this priority**: Silent key collision is a data-integrity failure.

**Independent Test**: Write keys `b"\xffa"` and `b"\xfea"` on every protocol that can carry them. Each write is refused by name, or two distinct values are stored and remain distinct after restart.

**Acceptance Scenarios**:

1. **Given** keys `b"\xffa"` and `b"\xfea"`, **When** a client writes both, **Then** the server either refuses each write by name or stores two distinct values.
2. **Given** two accepted distinct binary keys, **When** the node restarts, **Then** both values remain distinct.
3. **Given** the current Redis path, **When** a non-UTF-8 key is sent, **Then** the observed refusal or store result is recorded; a silent collision is a failure.
4. **Given** two accepted distinct binary keys and a completed durable restore, **When** a client reads both keys, **Then** both values remain distinct.

### Edge Cases

- UTF-8-only fixtures cannot close this feature.
- A protocol MAY refuse non-UTF-8 keys; it MUST NOT accept two distinct keys and later return one value.
- Restore of accepted binary keys waits on `032` durable restore if restore is part of the fixture.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Catalog, commit, restart, and restore paths MUST preserve distinct keys. A protocol MAY refuse non-UTF-8 keys by name; it MUST NOT accept two distinct keys and later return one value.
- **FR-002**: The live Redis non-UTF-8 result MUST be recorded as a named refusal or as distinct storage; silent collision fails.
- **FR-003**: Accepted distinct binary keys MUST remain distinct after restart.
- **FR-004**: Accepted distinct binary keys MUST remain distinct after durable restore once `032` lands.

### Key Entities

- **Key identity**: Exact client key bytes, not a lossy text projection.
- **Named refusal**: Protocol-native error that rejects a key the server will not store.

## Success Criteria *(mandatory)*

- **SC-001**: A non-UTF-8 key fixture is either refused by name or stored distinctly; a silent collision fails the suite.
- **SC-002**: Accepted distinct binary keys remain distinct after restart.
- **SC-003**: The live Redis non-UTF-8 probe is recorded; collision is not claimed unless a writer actually stores those keys.
- **SC-004**: Accepted distinct binary keys remain distinct after durable restore once `032` lands.

## Assumptions

- Live Redis currently refuses non-UTF-8 keys; that refusal can satisfy FR-001 if it remains named and no other writer stores colliding keys.
- Compaction, disk-full, and two-drive honesty are `041`.
- Encryption is `033`. Snapshot restore format is `032`.

## Out of Scope

- Compaction, disk-full, two-drive layout (`041`)
- Encryption (`033`)
- Snapshot restore format (`032`)
- Hybrid hot-set policy
- Declaring PRODUCTION READY
