# Feature Specification: Commit-Path Encryption at Rest

**Feature Branch**: `033-commit-path-encryption-at-rest`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/22-commit-path-encryption-at-rest.md`. Finding PRA-P1-003.

## Scope Note

`013`/`014` require per-record encryption with the container data key when a container declares encryption. WAL helpers already accept a data key. The live commit path writes durable records with no data key. Version-log lines store plaintext values. Stolen media of a container that declared encryption is therefore plaintext.

Unencrypted containers remain an operator-chosen leak, as `014` already states. Encryption is opt-in and MUST NOT weaken durable-ack semantics.

Encrypted restore depends on `032`. This feature MAY land commit-path encryption before `032`, but encrypted snapshot restore acceptance waits until restore publishes through the durable path.

**Builds on**

- Per-record encryption and stolen-media ciphertext — `013`, `014`
- Unified commit path — `030`
- Durable snapshot restore — `032` for encrypted restore

**Delivers**

- Live commit-path encryption for containers that declare it
- Version-log payload protection consistent with WAL
- Restart with key, fail-closed missing key, and media inspection
- Encrypted backup/restore with specified key refs

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Encrypted container writes ciphertext (Priority: P1)

An operator creates a persistent container with encryption. A client write is acknowledged. The WAL and version-log payloads on disk are not the plaintext value. Restart with the key returns the original value. Restart or read without the key fails closed and names the key reference.

**Why this priority**: A declared encryption feature that stores plaintext is a confidentiality failure.

**Independent Test**: Write a unique marker; inspect WAL and version-log bytes; marker absent. Restart with key; client reads the marker. Start without key; container unavailable or startup refuses.

**Acceptance Scenarios**:

1. **Given** an encrypted persistent container, **When** a write is acknowledged, **Then** durable media do not contain the plaintext value.
2. **Given** that write, **When** the node restarts with the key available, **Then** the client reads the original value.
3. **Given** that write, **When** the node starts without the key, **Then** the container is unavailable or startup refuses, naming the key reference; ciphertext is not returned as the value.

---

### User Story 2 - Unencrypted containers stay explicit (Priority: P2)

A container without an encryption declaration continues to store plaintext. Documentation states this is an operator-chosen leak.

**Acceptance Scenarios**:

1. **Given** an unencrypted persistent container, **When** a write is acknowledged, **Then** plaintext storage remains allowed and documented as an operator-chosen leak.

---

### User Story 3 - Encrypted backup and restore require keys (Priority: P1)

Backup of an encrypted container without the key ref fails named. Restore with the specified key returns plaintext after `032` durable restore is in place.

**Acceptance Scenarios**:

1. **Given** an encrypted container, **When** backup runs without the specified key ref, **Then** the job fails naming that ref.
2. **Given** an encrypted snapshot and the specified key, **When** restore runs after `032`, **Then** a client read returns the original plaintext and durable media remain ciphertext.

### Edge Cases

- Key rotation rewraps KEKs; old data keys remain readable until a transform.
- Memory-mode containers still refuse encryption scope.
- Encryption MUST NOT acknowledge a write before the durable record is fsynced.
- Key bytes MUST NOT appear in logs, metrics, or admin describe output.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Live commit-path puts and deletes for encrypted containers MUST use the container data key when writing durable records.
- **FR-002**: Version-log payloads for encrypted containers MUST NOT store plaintext values.
- **FR-003**: Restart with the key MUST return acknowledged plaintext.
- **FR-004**: Restart or read without the key MUST fail closed and name the key reference.
- **FR-005**: Unencrypted containers MAY remain plaintext and MUST stay documented as such.
- **FR-006**: Backup/restore of encrypted containers MUST require the specified key refs.
- **FR-007**: Encrypted restore MUST use the durable restore path from `032` once that feature lands; content-store-only fill is not encrypted-restore proof.

### Non-Functional Requirements

- **NFR-001**: Encryption MUST NOT weaken durable-ack semantics: success still requires fsync of the durable record.
- **NFR-002**: Key bytes MUST NOT appear in logs, metrics, or admin describe output.

### Key Entities

- **Container data key**: Per-container key used to encrypt durable payloads when the container declares encryption.
- **Key reference**: Named identifier operators supply for backup and restore of encrypted containers.

## Success Criteria *(mandatory)*

- **SC-001**: 100% of encrypted-container fixtures show no plaintext marker on disk after ack.
- **SC-002**: 100% of keyed restart fixtures return the acknowledged value.
- **SC-003**: 100% of missing-key fixtures fail closed.
- **SC-004**: A build that still writes encrypted-container durable records with no data key MUST fail the new test.
- **SC-005**: Encrypted backup without the key ref fails named; restore with the key returns plaintext after durable restore exists.

## Assumptions

- Encryption remains opt-in per container.
- Historical plaintext rewrite under a new data key stays with transforms (`010`).
- `032` owns restore durability; this feature owns ciphertext on the commit and restore paths.

## Out of Scope

- Enclaves, client-side encryption, transform re-encrypt (`010`)
- Changing the opt-in nature of encryption
- Declaring PRODUCTION READY
