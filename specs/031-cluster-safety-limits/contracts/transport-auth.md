# Contract: Prometheus, ClickHouse, internode TLS

**Feature**: `031-cluster-safety-limits` | **Satisfies**: FR-016–FR-020, SC-008–SC-010

## Prometheus tenant paths

When `protocols.prometheus` listens (auth is armed on every node listener, not only under `production_profile`):

- Remote write, remote read, and query endpoints require a **secret-bearing** credential in `Authorization: Bearer <access_key_id>:<secret>` **or** `X-SpaceStorage-Access-Key: <access_key_id>:<secret>`. A bare access-key id or session token without the verified secret never authenticates.
- The presented secret is compared against the projected access-key record in constant time.
- Unauthenticated or unknown/revoked credential or wrong/empty secret → HTTP 401 with body naming `authentication_required`.
- Credential must be bound to the namespace selected by routing; cross-namespace key → 403 `namespace_mismatch`.
- The Prometheus namespace is credential-bound (`002` FR-009): any client-supplied namespace in the path, query string (`?namespace=...`), or `X-SpaceStorage-Namespace` header is refused with HTTP 400 bad-data before routing, even when the key is otherwise valid.
- `/api/v1/admin/tsdb/{delete_series,clean_tombstones,snapshot}` require a valid secret-bearing credential carrying `Verb::CLUSTER_ADMIN`. Unauthenticated/wrong secret → 401 `authentication_required`; authenticated credential without the cluster-admin grant → 403 naming `admin_right_missing` / `container_admin`. A namespaced admin credential must match the handler namespace. Embedded in-process handlers that do not arm tenant auth keep the `021` `with_admin_grants` gate.

`/metrics` scrape remains unauthenticated (CC-006 deferred).

## ClickHouse HTTP

When Hello is processed:

- Empty password → refuse before query execution (`authentication_required`).
- Valid password verifies against projected principal / dedicated ClickHouse verifier.

Skip tests when ClickHouse port not compiled/enabled (spec assumption).

## Internode and replication transport

Every entrypoint: `tls { ca, cert, key }` **or** `plaintext;` (CC-003).

When `tls` declared:

- Listener negotiates TLS (`fabric` accept).
- Dialer uses TLS (`dial_replica`, join client).

When `production_profile` and `plaintext;` on `internode` or `replication`:

- Startup error `plaintext_internode_refused` unless `allow_plaintext_internode_lab_override true`.

Plaintext client to TLS port → handshake failure / refused cluster auth (FR-020).

## Process tests

| SC | Test name (planned) |
| --- | --- |
| SC-008 | `prometheus_remote_write_requires_namespace_credential` |
| SC-009 | `clickhouse_hello_empty_password_refused` |
| SC-010 | `three_process_tls_internode_join_plaintext_startup_refused` |