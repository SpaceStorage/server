# Feature Specification: Operator Security Hardening

**Feature Branch**: `039-operator-security-hardening`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/28-operator-security-hardening.md`. Findings PRA-P1-002, PRA-P1-011, PRA-P1-012, PRA-P2-004, PRA-P2-011, ADV-P2-002. Split from original `034`.

## Scope Note

Production-profile `/metrics` is unauthenticated. Admin token and join secret files start the daemon at mode `0644`. The static admin file token remains valid after tenant principal disable. Syslog ingest has no credential check and discards append errors. Admin audit is not durably written by the daemon.

This feature is independent of ClickHouse role grant (`034`). Scrapers and ingest clients need a documented credential. Static admin retirement MUST leave a recovery path so operators are not locked out.

**Builds on**

- Permission vocabulary including `METRICS_READ` and `AUDIT_READ` — `014`
- Master-key file mode `0600` as the existing secret-file precedent — `014`, `031`
- Production profile — `031`
- Syslog ingest — `009`

**Delivers**

- Authenticated production metrics scrape
- `0600` enforcement for admin token and join secret files
- Static admin rotation and retirement with recovery
- Syslog ingest authentication and honest append failure
- Durable audit of principal, key, and role changes

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Production metrics scrape requires a credential (Priority: P1)

An unauthenticated `GET /metrics` is refused in production profile. A documented scrape credential succeeds.

**Why this priority**: An exposed admin port leaks process and tenant metrics.

**Independent Test**: Production-profile process: unauthenticated scrape refused; documented credential succeeds.

**Acceptance Scenarios**:

1. **Given** production profile, **When** an unauthenticated client requests `/metrics`, **Then** the request is refused.
2. **Given** the documented scrape credential, **When** the same request is made, **Then** metrics are returned.

---

### User Story 2 - Secret files fail closed on mode (Priority: P1)

Admin token and join secret files with mode `0644` fail start or validate. Correctly permissioned `0600` files still start.

**Acceptance Scenarios**:

1. **Given** an admin token or join secret file with mode `0644`, **When** validate or start runs, **Then** it is refused.
2. **Given** the same file with mode `0600`, **When** validate or start runs, **Then** it succeeds.

---

### User Story 3 - Static admin authority can be retired (Priority: P1)

An operator can rotate or retire the static admin file token. After retirement, the old token is refused. A documented recovery path remains so operators are not locked out.

**Acceptance Scenarios**:

1. **Given** a live static admin token, **When** the operator follows the retirement procedure, **Then** the old token is refused.
2. **Given** retirement, **When** the operator follows the recovery procedure, **Then** cluster-admin access is restored.
3. **Given** tenant principal disable, **When** the static admin token is still the documented operator credential, **Then** docs do not claim that disable retires the file token.

---

### User Story 4 - Syslog ingest and audit are honest (Priority: P2)

Unauthenticated syslog ingest is refused unless an explicit documented ingest credential is configured. Append failures are not silently dropped. Principal, key, and role changes append a durable audit record readable after restart.

**Acceptance Scenarios**:

1. **Given** production profile and no ingest credential, **When** a syslog client sends a record, **Then** ingest is refused.
2. **Given** an ingest append failure, **When** the record cannot be stored, **Then** the failure is reported or counted; it is not silently discarded.
3. **Given** a principal, access-key, or role mutation, **When** the node restarts, **Then** the audit record is still readable by cluster-admin.

### Edge Cases

- Lab profile MAY keep unauthenticated metrics only if docs label that lab-only; production profile MUST refuse.
- Correctly permissioned secret files MUST NOT be refused.
- Token retirement MUST NOT lock operators out without a recovery path.
- Tenant principals without `AUDIT_READ` MUST NOT read cluster audit.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: `/metrics` MUST require authentication in production profile, or an equivalently documented scrape credential that process tests enforce.
- **FR-002**: Admin token and join secret files MUST be refused unless mode is `0600`.
- **FR-003**: Correctly permissioned `0600` secret files MUST still start.
- **FR-004**: Static admin authority MUST be rotatable and retirable; the operator procedure and enforcement MUST be explicit and tested.
- **FR-005**: Static admin retirement MUST leave a documented recovery path.
- **FR-006**: Syslog ingest MUST authenticate or be refused unless an explicit documented ingest credential is configured.
- **FR-007**: Syslog append failures MUST NOT be silently discarded.
- **FR-008**: Production profile MUST durably record principal, access-key, and role mutations.
- **FR-009**: Existing `031` credential tests MUST remain green and MUST NOT be weakened.

### Key Entities

- **Scrape credential**: Documented secret or principal used to read `/metrics`.
- **Static admin token**: File-backed operator credential distinct from tenant principals.
- **Audit record**: Durable mutation record readable after restart.

## Success Criteria *(mandatory)*

- **SC-001**: Unauthenticated production `/metrics` scrape is refused.
- **SC-002**: A group-readable admin token or join secret file fails validation.
- **SC-003**: A `0600` secret file still starts.
- **SC-004**: Retired static admin token is refused, and the recovery procedure restores cluster-admin access.
- **SC-005**: Unauthenticated syslog ingest is refused.
- **SC-006**: A principal, key, or role mutation is readable from the audit log after restart.
- **SC-007**: A syslog append-failure fixture reports or counts the failure; silent drop fails.

## Assumptions

- ClickHouse role grant and custom-role administration are `034`.
- `014` already requires master-key mode `0600`; this feature extends that rule to admin token and join secret files.
- PRA-P1-011 and PRA-P1-012 are treated as production hardening even where the adversarial review noted P2 severity on single-user hosts.

## Out of Scope

- LDAP/SSO, tenant mTLS, UI polish
- ClickHouse role grant (`034`)
- Changing `031` lab credential refusals
- Declaring PRODUCTION READY
