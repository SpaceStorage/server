# Feature Specification: Operator Recovery Runbooks and Product Inventory

**Feature Branch**: `040-operator-recovery-runbooks`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/29-operator-recovery-runbooks.md`. Finding PRA-P1-007 runbook and inventory slice. Split from original `035`.

## Scope Note

Operators have no written bootstrap, join, failover, restore, upgrade, drain, or node-replace procedure. README omits MongoDB and Prometheus from the protocol table and names an older Rust toolchain than the repository toolchain.

Restore runbook text waits until `032` lands. Replace runbook text waits until `038` lands. This feature documents verified behavior; it does not implement restore durability or membership replace.

**Builds on**

- Production clients and packaging — `035`
- Durable snapshot restore — `032` before the restore runbook is accepted
- Cluster membership lifecycle — `038` before the replace runbook is accepted

**Delivers**

- Operator runbooks with verification commands
- README protocol inventory matching the shipped daemon
- Toolchain docs matching `rust-toolchain.toml`

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Operator can recover a cluster from written procedures (Priority: P1)

Written runbooks cover bootstrap, join, failover, snapshot restore, upgrade, drain, and node replace. Each runbook names the commands and the success check.

**Why this priority**: Operators cannot recover a cluster from tribal knowledge.

**Independent Test**: Each required runbook exists and names a verification command. Restore and replace runbooks match `032` and `038` verified behavior.

**Acceptance Scenarios**:

1. **Given** the operator docs, **When** an operator looks for bootstrap, join, failover, restore, upgrade, drain, and replace, **Then** each procedure exists and names a verification command.
2. **Given** `032` has landed, **When** the restore runbook is accepted, **Then** it requires a client read of the snapshot value before and after restart.
3. **Given** `038` has landed, **When** the replace runbook is accepted, **Then** it requires the retired identity to be refused.

---

### User Story 2 - Product inventory matches the shipped daemon (Priority: P1)

README lists every shipped tenant handler, including MongoDB and Prometheus if those handlers ship. Documented Rust toolchain matches `rust-toolchain.toml`.

**Acceptance Scenarios**:

1. **Given** MongoDB and Prometheus handlers ship, **When** an operator reads README, **Then** both appear in the protocol inventory.
2. **Given** `rust-toolchain.toml`, **When** an operator reads the documented toolchain, **Then** the versions match.

### Edge Cases

- Restore and replace runbooks MUST NOT describe the pre-fix defects as the recovery procedure.
- Lab Docker restart MUST remain labeled lab-only, matching `035`.
- Default `cargo build` without ClickHouse MUST be documented if packaging enables ClickHouse.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Operator runbooks MUST cover bootstrap, join, failover, restore, upgrade, drain, and replace.
- **FR-002**: Each required runbook MUST name a verification command.
- **FR-003**: The restore runbook MUST NOT be accepted until `032` durable restore is verified.
- **FR-004**: The replace runbook MUST NOT be accepted until `038` replace is verified.
- **FR-005**: README protocol inventory MUST include every shipped tenant handler, including MongoDB and Prometheus.
- **FR-006**: Documented Rust toolchain MUST match `rust-toolchain.toml`.
- **FR-007**: Default build versus packaged ClickHouse feature difference MUST be documented if it remains.

### Key Entities

- **Runbook**: Written operator procedure with commands and a success check.
- **Protocol inventory**: README list of shipped tenant handlers.

## Success Criteria *(mandatory)*

- **SC-001**: Each required runbook exists and names a verification command.
- **SC-002**: README lists MongoDB and Prometheus if those handlers ship.
- **SC-003**: Documented toolchain matches `rust-toolchain.toml`.
- **SC-004**: Restore and replace runbooks, once accepted, match the verified `032` and `038` client-visible outcomes.

## Assumptions

- Stock `psql`, TLS PostgreSQL, CLI validate, and packaging are `035`.
- This feature does not declare PRODUCTION READY.
- Runbooks describe verified product behavior; they do not substitute for process tests.

## Out of Scope

- One-command multi-daemon orchestration
- Declaring PRODUCTION READY
- Implementing restore durability (`032`)
- Implementing replace/decommission (`038`)
- Stock-client and packaging fixes (`035`)
