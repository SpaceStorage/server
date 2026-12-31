# Feature Specification: Durable Snapshot Restore

**Feature Branch**: `032-durable-snapshot-restore`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/21-durable-snapshot-restore.md`. Findings PRA-P0-001, PRA-P1-006, PRA-P1-014, ADV-P1-001, ADV-P1-002, ADV-P2-003.

## Scope Note

`013` requires snapshot restore to fill names so acknowledged durable content is readable. The live restore path updates in-memory content only. Client reads observe the catalog projection. Boot hydrates commit-path rows from the durable version log. A completed restore job therefore leaves clients on the overwritten value and loses any in-memory fill on restart. Snapshot capture exports the content store, which can diverge from the catalog clients read. PITR resolves WAL positions and discards them. Restore is node-local.

This feature makes snapshot capture and restore use the same durable authority that client reads and boot recovery use. It does not reopen `031` credential work or declare production readiness.

Acceptance runs independent `spacestoraged` processes. In-memory fill, content-store asserts, and `operational_cluster_restore` directory-copy tests are not snapshot-restore proof.

**Builds on**

- Snapshot, PITR, confirm-drop, memory-mode omission — `013`
- Backup and restore jobs — `010`
- Unified commit path and version log — `030`
- Directory-copy restore tests — `031` `operational_cluster_restore` (must stay green; not this feature's proof)

**Delivers**

- Snapshot capture from the durable authority clients read after an acknowledged write
- Restore that publishes into that authority, catalog projection, and boot hydration together
- Immediate client-visible restore, restart survival, PITR apply, crash atomicity, and cluster restore or replica rebuild before completion

## Clarifications

### Session 2026-12-31

- Q: Which store is snapshot and restore authority? → A: The same durable authority client reads observe after an acknowledged write. Capture MUST NOT export a content store that can diverge from that authority. Restore MUST publish into that authority, the catalog projection, and boot hydration together. Content-store-only fill is not restore.
- Q: When may a multi-node restore report completed? → A: Only after every live replica can serve the restored value, or after the documented replica-rebuild procedure has finished. A node-local fill that leaves survivors on the pre-restore value MUST NOT report completed.
- Q: What happens to concurrent writes during restore? → A: Restore MUST fence or serialize writes to the restored names, or refuse restore while writers are active. Mixed pre-restore and restored keys without a named refusal fail acceptance.

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Restore is immediately visible and survives restart (Priority: P1)

An operator snapshots a container, overwrites a key, restores the snapshot with confirm-drop, and reads the key through a client protocol. The snapshot value is returned immediately. After restart, and after a second restart, the same value is returned. Copying the restored data directory to a fresh path and booting a new process still returns the snapshot value.

**Why this priority**: Silent restore loss is unrecoverable operator error. Client-visible failure before restart is the same defect as restart loss.

**Independent Test**: Process test: commit `orig`, snapshot, commit `changed`, restore, client read `orig` before restart, restart twice, read `orig`. Fresh-directory boot of the restored media also returns `orig`.

**Acceptance Scenarios**:

1. **Given** an acknowledged persistent value `orig` and a completed snapshot, **When** the value is overwritten to `changed` and restore runs with confirm-drop, **Then** a live client read returns `orig` before any restart.
2. **Given** that restore completed, **When** the process restarts, **Then** the client read still returns `orig`, not `changed`.
3. **Given** that restore completed, **When** the process restarts a second time, **Then** the client read still returns `orig`.
4. **Given** that restore completed, **When** the data directory is copied to a fresh path and a new process boots, **Then** the client read returns `orig`.

---

### User Story 2 - Snapshot media is durable and inventory is honest (Priority: P1)

A completed snapshot remains loadable after process crash. Snapshot files and their directory entries are durable before the job reports completed. Snapshot listing either names completed snapshots or refuses by name.

**Independent Test**: Create snapshot; kill process; reload manifest and container rows. List snapshots after a completed backup.

**Acceptance Scenarios**:

1. **Given** a completed backup job, **When** the process is killed and restarted, **Then** the snapshot manifest and container rows load without error.
2. **Given** restore without confirm-drop onto a destination that still has content, **When** the job runs, **Then** it is refused and destination content is unchanged.
3. **Given** a completed snapshot, **When** an operator lists snapshots, **Then** the snapshot id is present or the API refuses with a named `not_supported` that operators cannot miss as an empty success list.

---

### User Story 3 - PITR applies post-snapshot WAL (Priority: P1)

An operator restores a snapshot and asks to apply WAL through a later acknowledged write. The restored read returns that later write, not only the snapshot cut. PITR MUST NOT pass the last durable ack.

**Independent Test**: Snapshot `orig`; write `later`; PITR to the later position; client read returns `later`.

**Acceptance Scenarios**:

1. **Given** a snapshot of `orig` and a later acknowledged write `later`, **When** PITR is requested through that later position, **Then** a client read returns `later`.
2. **Given** a PITR request past the last durable ack, **When** the job runs, **Then** it is refused and no drive is applied past that ack.

---

### User Story 4 - Cluster restore does not leave replica divergence (Priority: P1)

On a three-process cluster, a completed restore makes the restored value readable from a survivor. If replica rebuild is required, the job does not report completed until that rebuild finishes.

**Independent Test**: Three-process snapshot, overwrite, restore; survivor client read returns the snapshot value.

**Acceptance Scenarios**:

1. **Given** a three-process cluster and a completed restore, **When** a client reads the restored key from a survivor, **Then** the snapshot value is returned.
2. **Given** restore still in progress on one node, **When** a client writes a restored name, **Then** the write is fenced, serialized, or refused by name; mixed keys without refusal fail.

### Edge Cases

- Memory-mode container content stays omitted from snapshots and restores empty unless replication re-populates it.
- Missing key ref refuses restore by name.
- PITR MUST NOT apply past the last durable ack.
- A crash during restore MUST leave either the pre-restore durable state or the restored durable state.
- Directory-copy restore remains a separate media-copy procedure.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Snapshot capture MUST export the same durable authority that client reads observe after an acknowledged write.
- **FR-002**: Restore MUST write restored persistent/hybrid rows through the same durable commit format boot hydrates.
- **FR-003**: After restore, catalog projection, client reads, and boot hydration MUST match restored durable content.
- **FR-004**: Restore MUST make the restored value visible to client reads immediately, not only in an internal memory store.
- **FR-005**: Restore MUST survive process restart, a second restart, and a fresh-directory boot of the restored media.
- **FR-006**: Snapshot manifest, container files, and their directory entries MUST be durable before the backup job reports completed.
- **FR-007**: Restore MUST refuse a destination that still has content unless confirm-drop is set.
- **FR-008**: Snapshot listing MUST list completed snapshots or refuse by name; it MUST NOT report an empty inventory while snapshots exist.
- **FR-009**: PITR MUST apply WAL through the mapped position and MUST NOT ignore resolved positions or pass the last durable ack.
- **FR-010**: Restore MUST fence or serialize concurrent writes to the restored names, or refuse restore while writers are active.
- **FR-011**: A multi-node restore MUST NOT report completed until every live replica can serve the restored value, or until the documented replica-rebuild procedure has finished.
- **FR-012**: A crash during restore MUST leave either the pre-restore durable state or the restored durable state, never a catalog/content/commit-log split.
- **FR-013**: Existing `operational_cluster_restore` directory-copy tests MUST remain green and MUST NOT be treated as snapshot-restore proof.

### Non-Functional Requirements

- **NFR-001**: Restore of N rows MUST be atomic from the client’s point of view: either the restored snapshot is durable or the previous durable state remains.
- **NFR-002**: A crash during restore MUST NOT leave boot unable to start; recovery MUST complete or refuse with a named error.

### Key Entities

- **Snapshot**: Durable capture of persistent/hybrid content plus container definitions and options; memory-mode content omitted.
- **Restore job**: Operator-confirmed fill of destination names from a snapshot, optionally followed by PITR.
- **Durable restore authority**: The commit-path state that client reads and boot hydration both observe.

## Success Criteria *(mandatory)*

- **SC-001**: After restore completes, a client read MUST return the snapshot value before restart.
- **SC-002**: 100% of restore-restart fixtures return the snapshot value after two restarts.
- **SC-003**: 100% of restore jobs that report completed survive a fresh data-directory boot of that media.
- **SC-004**: 100% of crash-after-snapshot fixtures reload the snapshot.
- **SC-005**: A regression that restores memory only and skips the durable commit log MUST fail the new process test.
- **SC-006**: A PITR fixture MUST apply post-snapshot WAL through the requested position and return the later write.
- **SC-007**: A concurrent-write fixture during restore MUST NOT leave mixed pre-restore and restored keys without a named refusal.
- **SC-008**: A three-process restore fixture MUST make the restored value readable from a survivor before the job is treated as complete.
- **SC-009**: A crash-during-restore fixture MUST boot to either the pre-restore value or the restored value, never a split.
- **SC-010**: After a completed snapshot, listing MUST include that snapshot id or refuse by name; an empty success list fails.

## Assumptions

- Directory-copy restore tested by `operational_cluster_restore` remains a separate media-copy procedure.
- Encryption of restored payloads is owned by `033` when containers declare encryption.
- Operator restore runbook text is owned by `040` and waits until this feature lands.
- `013` per-drive snapshot crash-consistency remains in force; this feature does not invent a cluster-wide single instant.

## Out of Scope

- Continuous WAL shipping
- Cluster-wide single-instant multi-drive snapshots
- Compaction, encryption, stock-client work
- Declaring PRODUCTION READY
