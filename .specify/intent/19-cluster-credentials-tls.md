# Intent 19 — Provisioned credentials, fail-closed listeners, and internode TLS

First production-readiness workstream after `specs/030-unified-commit-path`.

Source: `docs/production-readiness.md` remaining work items 1–3 (2026-12-21). Verdict of that review: **NOT PRODUCTION READY**. This feature does **not** reopen closed ledgers `007` / `009`, invent unpaid slice DoD, or check off 009 Deferred rows. It does **not** reopen `specs/030` except to keep its commit-path invariants.

## Problem

A shipped `spacestoraged` still authenticates client protocols with hardcoded lab identities (`demo`/`demo`, `cassandra`/`cassandra`). Prometheus remote write, remote read, and query bind a namespace and check no credential. A ClickHouse port in a build that exposes it can complete Hello with no password. Internode and replication clients dial plaintext TCP and send the join secret in cleartext; a `tls` block on those ports does not make the dialer speak TLS. The principal store, access keys, and logout revocation are process-local: `/v1/auth/login` cannot succeed on a fresh daemon, a missing principal is treated as enabled on a survivor, and HMAC logout does not revoke the token on other nodes.

Until an operator can provision principals, fail closed when none exist, and run internode/replication on TLS, the product cannot be advertised as a controlled cluster.

## In scope (this feature only)

1. **Operator-provisioned principals.** An operator creates, rotates, and disables principals and protocol access keys through the existing admin surfaces. Protocol listeners (PostgreSQL, Redis, S3, WebDAV, MongoDB, Cassandra, Elasticsearch/OpenSearch, ClickHouse when that port is exposed, Prometheus) authenticate against that store using each protocol's native mechanism. Hardcoded `demo`/`demo` and `cassandra`/`cassandra` MUST NOT succeed on a production daemon. A listener with no provisioned principal MUST refuse tenant traffic. Lab and conformance harnesses provision the identities they need; they MUST NOT restore a silent default credential.

2. **Durable cluster identity state.** Principals, access keys, namespace bindings, and logout/revocation MUST survive process restart and MUST be visible on every living node after a successful admin write. Login on a fresh daemon succeeds only for a provisioned principal. A missing principal on a survivor is disabled, not treated as enabled. Logout revokes the session on every node that can serve admin HTTP.

3. **Prometheus authentication.** Remote write, remote read, and the Prometheus query API require a provisioned credential bound to the target namespace. An unauthenticated request is refused. The bound namespace is not writable or readable without that credential.

4. **ClickHouse authentication whenever the port is exposed.** Every build that listens on the ClickHouse port requires authentication. Hello with no password is refused. Packaging and the default Docker lab MUST NOT expose an unauthenticated ClickHouse port.

5. **Internode and replication TLS.** When an `internode` or `replication` entrypoint declares `tls`, both the listener and the dialer speak TLS. The join secret and Raft/replication frames MUST NOT travel in cleartext on that port. A production flag (or equivalent operator setting) MUST refuse to start those ports in plaintext. Loopback lab configs MAY keep explicit `plaintext;` as `014` already allows.

Acceptance MUST include independent `spacestoraged` processes: provision a principal, authenticate a stock or harness client on at least Redis and one HTTP protocol, refuse the old hardcoded identity, restart a node and still authenticate, kill a node and still authenticate on a survivor, logout on one node and fail the same session on another, and show that a TLS-declared internode port rejects a plaintext dialer.

## Out of scope (stay deferred or parent-owned)

Do **not** specify or implement these here:

- Encryption at rest for WAL, version log, ClickHouse, timeseries, search, or vector (`014` key hierarchy stays parent-owned; production-readiness item 4).
- Restore writing through `commit_version` / version log; stopping the source cluster in `operational_cluster_restore`; snapshot fsync (item 5).
- ClickHouse multi-process replication; OpenSearch crash/restore on `spacestoraged` (item 6).
- Vector segment CRC32 and three-process vector durability (item 7).
- Operator runbooks beyond the bootstrap/credential/TLS steps this feature adds (item 8 may cite this feature later).
- Durable admin audit, Kafka/syslog sinks, OTLP collector proof, `/metrics` scrape authentication.
- LDAP/SSO, mTLS for tenant protocols (optional later), billing, UI polish, one-command multi-daemon orchestration, ControlPlane auto-bootstrap.
- Protocol refusals already named (SERIALIZABLE, MongoDB transactions/change streams, S3 lifecycle/versioning, and the rest).
- Checking off `docs/milestones/009-full-product.md` Deferred rows.
- Weakening `028`/`029`/`030` tests, `commit_path_guard`, or `commit_path_production`.

## Parents

- `specs/014-authz-keys` — principal store, SCRAM, permission vocabulary, explicit `tls` or `plaintext;`.
- `specs/007-tenancy-security` — namespaces, roles, one-namespace binding.
- `specs/012-internode-and-time` — `internode`/`replication` entrypoints, join secret, replication role.
- `specs/011-identity-membership` — join, admit, membership.
- `specs/027-namespace-tenant-admin` — admin HTTP for namespaces and principals.
- `specs/028-operational-cluster` — three-process proof, HMAC admin sessions.
- `specs/030-unified-commit-path` — durable commit path; this feature must not bypass it.
- Constitution II (no worker-thread blocking) and the `014` rule that omitted transport is a startup error.

## Acceptance

A milestone is done only when its **process** tests pass. Unit tests of the principal store and TLS dialer are necessary and are not substitutes.

Do not silently drop: fail closed with no principal; one-namespace binding; join secret before the cluster protocol; durable write quorum; `QUORUM` read of the latest acknowledged version.

## Product language

- Operators and cluster administrators provision identities. Tenant clients use stock protocol authentication.
- "Production daemon" means `spacestoraged` started with the production commit path armed and without lab default credentials.
- "Fail closed" means refuse the request or refuse to start; never fall back to `demo`/`demo` or unauthenticated Prometheus/ClickHouse.
