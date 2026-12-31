# Feature Specification: Tenant Authorization Completeness

**Feature Branch**: `034-tenant-authorization-completeness`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/23-tenant-authorization-completeness.md`. Finding PRA-P1-001. Metrics, token-mode, static-admin, syslog, and audit work moved to `039`.

## Scope Note

`031` made production listeners refuse lab logins and accept provisioned principals. Live ClickHouse `SELECT 1` succeeds for a provisioned principal, but table statements fail because no tenancy role exists and no operator API creates one. The shared query engine skips role checks when the login has no role. `014` already grants a namespace-bound non-admin principal an implicit `{READ, WRITE, CREATE, DROP, CONFIGURE}` on that namespace; Redis and PostgreSQL currently rely on that grant. A ClickHouse role fix MUST NOT break those implicit grants.

This feature is the tenant-role slice of the original `034` draft. Operator metrics, token-mode, static-admin, syslog, and audit work is `039`.

**Builds on**

- Namespaces, roles, one-namespace binding — `007`
- Implicit bound-tenant grant, custom roles as later slice, permission vocabulary — `014`
- Admin HTTP for namespaces and principals — `027`
- Production-profile provisioned principals — `031`

**Delivers**

- Provisioned tenant usable on ClickHouse tables without a hidden extra grant
- Fail-closed missing-role behavior where roles apply
- Operator create, bind, list, and revoke of custom roles
- READ-only role cannot write

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Provisioned ClickHouse tenant can use tables (Priority: P1)

An operator provisions `tenantch` bound to `demo`. The tenant authenticates and can `CREATE TABLE`, `INSERT`, and `SELECT` in `demo`. The same principal cannot address another namespace. Redis and PostgreSQL data operations for a similarly bound principal continue to succeed under the documented implicit grant.

**Why this priority**: A production ClickHouse tenant that can authenticate and cannot use tables is not a usable tenant.

**Independent Test**: Production-profile process: provision, ClickHouse HTTP table lifecycle, foreign database refused. Redis/PostgreSQL smoke for a bound principal still succeeds.

**Acceptance Scenarios**:

1. **Given** production profile and a newly provisioned principal, **When** the principal runs `CREATE TABLE` / `INSERT` / `SELECT` in the bound database, **Then** those statements succeed.
2. **Given** the same principal, **When** it addresses another database, **Then** the request is refused `ACCESS_DENIED`.
3. **Given** the credentials suite, **When** this feature is complete, **Then** ClickHouse acceptance MUST include a table statement, not only `SELECT 1`.
4. **Given** a provisioned Redis or PostgreSQL tenant, **When** it performs documented data operations on its namespace, **Then** those operations still succeed without a hidden extra grant.

---

### User Story 2 - Missing role fails closed everywhere roles apply (Priority: P1)

If a protocol or the query engine consults roles, a login with no role MUST be refused. It MUST NOT fall through to implicit allow. A READ-only custom role MUST NOT write.

**Acceptance Scenarios**:

1. **Given** a principal with no role on a role-checked path, **When** it issues a role-checked data operation, **Then** the operation is refused by name.
2. **Given** a READ-only custom role, **When** the principal writes, **Then** the write is refused.

---

### User Story 3 - Operators can manage roles (Priority: P1)

An operator can create a custom role, bind it to a principal, list it, and revoke it. Bindings survive restart and are visible on a survivor.

**Acceptance Scenarios**:

1. **Given** cluster-admin credentials, **When** the operator creates, binds, lists, and revokes a custom role, **Then** each operation succeeds and the list reflects the change.
2. **Given** a bound custom role, **When** the leader is killed and a survivor is queried, **Then** the binding is still visible.
3. **Given** a bound custom role, **When** the node restarts, **Then** the binding is still in force.

### Edge Cases

- Disable principal still refuses the next request.
- Cluster-admin retains documented bypass.
- Lab profile MAY keep implicit lab grants; production profile MUST NOT invent extra lab grants.
- Built-in `admin` and `replication` roles remain uneditable.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Provisioning a production tenant principal MUST leave that principal able to perform documented tenant data operations on every exposed protocol, including ClickHouse tables.
- **FR-002**: Operators MUST be able to create, bind, list, and revoke custom roles through the admin surface.
- **FR-003**: Role checks MUST fail closed when the required role is missing.
- **FR-004**: A READ-only role MUST NOT write.
- **FR-005**: Role and binding state MUST survive restart and leader loss.
- **FR-006**: Documented implicit bound-tenant grants on Redis and PostgreSQL MUST remain usable after this feature.
- **FR-007**: Existing `031` credential tests MUST remain green and MUST NOT be weakened.

### Non-Functional Requirements

- **NFR-001**: Authorization MUST be enforced at the data-operation boundary, not only at handshake.

### Key Entities

- **Tenant principal**: Namespace-bound login provisioned by an operator.
- **Custom role**: Named set of permission verbs bound to a principal.
- **Implicit bound-tenant grant**: `014` default verbs for a namespace-bound non-admin principal.

## Success Criteria *(mandatory)*

- **SC-001**: Provisioned ClickHouse table lifecycle succeeds on a survivor after leader kill.
- **SC-002**: Missing-role and READ-only negative tests fail closed.
- **SC-003**: Role list after provision is no longer only `admin` and `replication` unless the provisioned principal received an explicit usable grant.
- **SC-004**: Redis and PostgreSQL bound-tenant smoke remains successful after the role fix.
- **SC-005**: Custom role create, bind, list, and revoke survive restart and leader loss.

## Assumptions

- Custom roles use the closed `014` permission vocabulary.
- `/metrics` authentication, secret-file mode, static admin retirement, syslog ingest, and durable audit are `039`.
- Lab credential refusals from `031` stay in force.

## Out of Scope

- LDAP/SSO, tenant mTLS, UI polish
- Changing `031` lab credential refusals
- Operator security hardening (`039`)
- Declaring PRODUCTION READY
