# Intent 20 — Cluster safety, credentials, and resource limits

Feature directory: `specs/031-cluster-safety-limits`. The first 031 draft was named `cluster-credentials-tls` and covered only credentials and internode TLS. This intent replaces that scope with one implementable production-readiness batch: safety and durability invariants, fail-closed credentials and TLS, and explicit resource limits.

This feature does **not** reopen closed ledgers `007` / `009`, invent unpaid slice DoD, or check off 009 Deferred rows. It does **not** reopen `specs/030` task ledgers. It cites `030` and keeps its commit-path invariants.

Audit reports, rewriting `docs/production-readiness.md`, and a production-ready verdict are **not** this spec. Those stay a separate review after implement.

## Problem

The 2026-12-21 production-readiness review left the product **NOT PRODUCTION READY**. The first 031 spec addressed only hardcoded credentials, Prometheus/ClickHouse auth, durable principals, and internode TLS. Omitted consensus and performance findings, plus protocol-path gaps, still block a controlled cluster:

**Safety / durability (must hold even if a later audit finds the current code already does):**
- Replica apply must fence placement generation. A replica must not apply a write for a stale generation.
- Leadership answers (`is_leader` or equivalent) must follow current Raft role, not a stale local role.
- A missing pin member must not shrink the effective write or read quorum.
- MongoDB rename on the production commit path must inventory replica-visible rows. It must not fall back to the local catalog.

**Security (from intent 19):**
- Hardcoded `demo`/`demo` and `cassandra`/`cassandra` on a production daemon.
- Prometheus remote write/read/query with no credential.
- ClickHouse Hello with no password when the port is exposed.
- Internode/replication dialers that stay plaintext when `tls` is declared.
- Process-local principals, access keys, and logout revocation.

**Resource exhaustion:**
- Unbounded Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV frames.
- No idle timeout after handshake.
- Catalog, version log, and OpenSearch ordinary request paths that load the full dataset into RAM.
- MongoDB, Cassandra, and S3 LIST that scan the whole set then page in memory.
- Unbounded Redis Pub/Sub queues.

## In scope (this feature only)

1. **Placement and quorum fences.** Apply, commit, and quorum reads use the pinned replica list and placement generation. A generation change fails the in-flight request with a named error. A missing pin member counts as unavailable; quorum is computed against the pinned set, not a silently smaller set. Leadership used for admin or metadata writes follows current Raft state after election or leader loss.

2. **MongoDB rename inventory.** On a daemon with the commit path armed, rename inventories acknowledged documents and index sidecar rows from replica-visible state before dropping the source. Local-catalog fallback is lab-only and must not succeed as production acceptance.

3. **Provisioned credentials and fail-closed listeners.** Operators create, rotate, and disable principals and access keys. Every shipped tenant listener authenticates against the cluster store. Production daemons refuse lab defaults and refuse tenant traffic when no principal is provisioned. Harnesses provision identities explicitly.

4. **Durable cluster identity.** Principals, keys, bindings, and logout revocation survive restart and are visible on every living node. A missing principal on a survivor is disabled. Logout on one node revokes the session on the others.

5. **Prometheus and ClickHouse authentication** when those ports are exposed. Unauthenticated requests are refused.

6. **Internode and replication TLS** on both listener and dialer when `tls` is declared. Production configuration refuses plaintext on those ports. Loopback lab configs may keep explicit `plaintext;`.

7. **Protocol frame and idle limits.** Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV reject oversized frames with the protocol's native error. After handshake, an idle connection is closed after a documented timeout. Limits must still allow legitimate large values already documented by `015` (key, value, query, result). Slow clients must not pin unbounded buffers.

8. **Bounded fan-out and pagination.** Redis Pub/Sub uses a bounded subscriber queue and applies backpressure or disconnects a slow subscriber. MongoDB find, Cassandra paging, and S3 LIST return a page without first materializing the entire matching set in coordinator RAM. Catalog, version-log, and OpenSearch request paths that serve a page or point read must not require loading the full dataset into process RAM.

9. **Protocol-path acceptance for shipped listeners.** Redis, PostgreSQL, Cassandra, MongoDB, S3, WebDAV, ClickHouse, OpenSearch, vector, and timeseries keep their documented refusals. This feature adds auth, durability/ack honesty, limits, timeouts, and pagination on the live daemon path. It does not add previously refused operations.

Acceptance MUST use independent `spacestoraged` processes for cluster safety, credentials, TLS, and at least one multi-node failure case for generation fence, quorum pin, and MongoDB rename. Resource-limit tests MUST cover oversized requests, idle connections, slow clients, queue saturation, pagination correctness, and recovery after overload. Unit tests are necessary and are not substitutes for those process tests.

Each suspected consensus or performance defect MUST be specified as a required invariant. Implement MUST trace the live path, keep a regression that reproduces the original failure when the defect is real, and must not mark the invariant done from a source comment alone.

## Out of scope (stay deferred or parent-owned)

Do **not** specify or implement these here:

- Encryption at rest for WAL, version log, ClickHouse, timeseries, search, or vector.
- Restore writing through `commit_version` / version log; stopping the source cluster in `operational_cluster_restore`; snapshot fsync.
- ClickHouse multi-process replication; OpenSearch crash/restore on `spacestoraged`.
- Vector segment CRC32 and three-process vector durability.
- Durable admin audit, Kafka/syslog, OTLP collector proof, `/metrics` scrape authentication.
- LDAP/SSO, tenant mTLS, billing, UI polish, one-command multi-daemon orchestration, ControlPlane auto-bootstrap.
- Protocol refusals already named (SERIALIZABLE, MongoDB transactions/change streams, S3 lifecycle/versioning, and the rest).
- Tombstone compaction, two-drive layout, hybrid hot-set policy.
- Writing the seven-workstream production-readiness report or declaring PRODUCTION READY.
- Checking off `docs/milestones/009-full-product.md` Deferred rows.
- Weakening `028`/`029`/`030` tests, `commit_path_guard`, or `commit_path_production`.

## Parents

- `specs/014-authz-keys`, `specs/007` / intent 07, `specs/011`, `specs/012`, `specs/015`, `specs/027`, `specs/028`, `specs/029`, `specs/030`.
- Constitution II: request work must not block worker threads; fsync stays on the blocking pool.
- Intent 19 remains the credential/TLS subset; this intent supersedes it for the 031 recreate.

## Acceptance

A milestone is done only when its process tests pass. Do not silently drop: fail closed with no principal; one-namespace binding; join secret before cluster protocol; durable write quorum against the pinned replica set; `QUORUM` read of the latest acknowledged version; generation fence on apply.

## Product language

- Operators provision identities and set documented limits. Tenant clients see native protocol errors for auth failure, oversized frames, idle close, and refused unauthenticated Prometheus/ClickHouse.
- "Fail closed" means refuse the request or refuse to start.
- "Pinned quorum" means the replica set and generation captured for that request; a missing member is unavailable, not removed from the denominator.
