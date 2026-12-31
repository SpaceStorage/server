# Feature Specification: Production Clients, Packaging, and Validate Parity

**Feature Branch**: `035-production-clients-and-operations`

**Created**: 2026-12-31

**Status**: Draft

**Input**: Independent production-readiness assessment 2026-12-31 and adversarial review of that assessment. Intent `.specify/intent/24-production-clients-and-operations.md`. Findings PRA-P1-004, PRA-P1-005, PRA-P1-007, PRA-P1-010, ADV-P2-001. Runbooks, README inventory, and toolchain docs moved to `040`.

## Scope Note

The product advertises stock clients, including `psql`. Live production-profile probes show stock `psql` cannot authenticate, TLS PostgreSQL does not speak PostgreSQL SSLRequest, packaged configs remain lab defaults, CLI validate disagrees with the daemon, and Redis session write quorum ignores documented one-node `query_defaults`.

This feature is the stock-client and production-install slice of the original `035` draft. Operator runbooks and product-inventory docs are `040`.

**Builds on**

- Explicit `tls` or `plaintext;` on every entrypoint — `014`
- Protocol compatibility and documented clients — `015`
- Production profile — `031`

**Delivers**

- Stock `psql` login on the documented PostgreSQL listener
- TLS PostgreSQL compatible with stock `sslmode=require`, or an honest withdrawal of that claim
- Production example and packaging that fail closed
- CLI validate parity with the daemon
- Session quorum defaults that match documented `query_defaults`

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Stock psql works on production PostgreSQL (Priority: P1)

An operator provisions a tenant and connects with stock `psql` using sslmode appropriate to the listener. `SELECT 1` and a simple table write succeed. Custom test clients that insert `n=<user>` into SCRAM client-first are not stock-`psql` proof.

**Why this priority**: An advertised stock client that cannot log in is a production blocker.

**Independent Test**: Stock `psql` against a production-profile PostgreSQL listener with a provisioned principal. Captured client-first MAY contain empty `n=`.

**Acceptance Scenarios**:

1. **Given** a plaintext production PostgreSQL listener, **When** stock `psql` connects with the provisioned user and password, **Then** authentication succeeds.
2. **Given** a TLS PostgreSQL listener, **When** stock `psql` connects with `sslmode=require`, **Then** the session authenticates or the product documentation and README stop claiming stock `psql` TLS support.
3. **Given** `sslmode=require` against a plaintext listener, **When** `psql` connects, **Then** the failure is the documented SSL refusal, not a later SCRAM parse error.
4. **Given** a malformed SCRAM client-first, **When** the listener receives it, **Then** the handshake is still refused.

---

### User Story 2 - Production artifacts fail closed (Priority: P1)

Installing the packaged node or following the production example does not leave lab `demo`/`demo` logins or plaintext internode as the silent default.

**Acceptance Scenarios**:

1. **Given** the production example config, **When** the node starts, **Then** `production_profile` is on and internode/replication/tenant listeners declare TLS.
2. **Given** the packaged node config, **When** the node starts, **Then** lab tenant logins are refused.
3. **Given** the lab one-node and Docker three-node configs, **When** an operator reads them, **Then** they remain labeled lab-only.
4. **Given** production profile, **When** a tenant listener is plaintext without the documented lab override, **Then** startup is refused.

---

### User Story 3 - Validate and quorum defaults are honest (Priority: P1)

`spacestorage validate` accepts every shipped handler the daemon accepts and rejects unknown keys, including a mistyped `production_profile`. A one-node example that documents write quorum `ONE` allows a Redis write without a hidden session override.

**Acceptance Scenarios**:

1. **Given** a config that enables shipped handlers such as `s3`, `mongodb`, `prometheus`, or `clickhouse`, **When** CLI validate runs, **Then** those handlers are accepted if the daemon accepts them.
2. **Given** a mistyped `production_profil` key, **When** CLI validate or daemon validate runs, **Then** validation fails.
3. **Given** a one-node config with `query_defaults write_quorum ONE`, **When** a new Redis session writes without `CONFIG SET write_quorum`, **Then** the write succeeds or the documented default is explicitly `TWO` and the one-node example says so.

### Edge Cases

- mongosh without `--apiVersion 1` remains a documented refusal if still true.
- Default `cargo build` without ClickHouse MUST be documented if packaging enables ClickHouse.
- Docker lab joiners MUST NOT be documented as a production restart path; production restart MUST preserve identity and Raft state.
- TLS support MUST NOT be weakened to make a client succeed.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Stock `psql` MUST authenticate a provisioned production principal on the documented PostgreSQL listener, including empty SCRAM client-first username if libpq sends it.
- **FR-002**: TLS PostgreSQL MUST either accept stock `psql sslmode=require` or be documented as unsupported by stock `psql`, and README MUST NOT claim otherwise.
- **FR-003**: A production example config MUST exist with `production_profile on` and TLS on internode, replication, and tenant listeners.
- **FR-004**: Packaged `/etc/spacestorage/node.conf` MUST NOT silently enable lab tenant logins.
- **FR-005**: `spacestorage validate` MUST use the same handler list and secret/transport checks as `spacestoraged`.
- **FR-006**: Unknown keys inside known blocks, including a mistyped `production_profile`, MUST fail validation.
- **FR-007**: Production profile MUST refuse plaintext tenant listeners unless an explicit documented lab override is set.
- **FR-008**: Documented `query_defaults` MUST be the quorum a new session uses unless the client overrides it.
- **FR-009**: Docker lab joiners MUST NOT be documented as a production restart path; production restart MUST preserve identity and Raft state.
- **FR-010**: Malformed SCRAM MUST still be refused after empty client-first username is accepted.

### Key Entities

- **Production example config**: Operator starter config with production profile and TLS.
- **Packaged node config**: Installed default config.
- **Query defaults**: Documented cluster or node quorum defaults applied to new sessions.

## Success Criteria *(mandatory)*

- **SC-001**: Stock `psql` production login succeeds in a process or live-daemon test.
- **SC-002**: Production example starts with lab logins refused.
- **SC-003**: CLI validate accepts shipped handlers the daemon accepts and rejects a mistyped `production_profile` key.
- **SC-004**: TLS `psql sslmode=require` succeeds, or docs and README withdraw the stock-`psql` TLS claim.
- **SC-005**: A one-node documented write-quorum `ONE` fixture allows Redis `SET` without a hidden session override, or the docs state the actual default.
- **SC-006**: A malformed SCRAM client-first fixture is still refused after empty username is accepted.
- **SC-007**: Production restart preserves identity and Raft state; Docker lab wipe-on-restart is not documented as the production path.

## Assumptions

- Lab configs remain available and labeled lab-only.
- Operator runbooks, README protocol inventory, and toolchain docs are `040`.
- Restore durability is `032`; replace/decommission is `038`.
- Parent `031` production-profile credential tests remain green.

## Out of Scope

- One-command multi-daemon orchestration
- Declaring PRODUCTION READY
- Operator runbooks and product inventory (`040`)
- Implementing restore durability (`032`)
- Implementing node replace (`038`)
