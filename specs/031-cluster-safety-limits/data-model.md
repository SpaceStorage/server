# Phase 1 Data Model: Cluster Safety, Credentials, and Resource Limits

**Feature**: `specs/031-cluster-safety-limits` | **Date**: 2026-12-22 | **Plan**: [`plan.md`](plan.md)

Entities introduced or tightened by this feature. Validation rules trace to FR/INV/SC in [`spec.md`](spec.md). Existing types from `014`, `028`, `029`, `030` are referenced, not redefined.

---

## 1. `PinnedOperationContext`

Captured at the start of a client write or quorum read and held for the operation lifetime.

| Field | Type | Meaning |
| --- | --- | --- |
| `container_id` | `ContainerId` | Resolved from committed metadata (`030`). |
| `pinned_replicas` | `Arc<[PinnedReplica]>` | Full pinned set in source `quorum_domain` at pin time. |
| `pinned_in_domain` | `u32` | `pinned_replicas.len()` — **quorum denominator** (INV-003). |
| `generation` | `u64` | Applied `ContainerPlacement.generation` at pin time. |
| `level` | `QuorumLevel` | Client-requested or product default. |
| `required_acks` | `u32` | From `ReplicaView::level_*` over `pinned_in_domain`, not live count. |

**Validation:** If applied generation changes before completion → `placement_generation_changed` (FR-003). Replication apply with `record.placement_generation < applied` → conflict ack, no catalog mutation (INV-001).

---

## 2. `LeadershipView`

Operator-visible Raft role for control-plane and metadata paths.

| Field | Type | Meaning |
| --- | --- | --- |
| `is_leader` | `bool` | Current openraft leader role on this process. |
| `holder_node_id` | `Option<Uuid>` | Leader member id when known. |
| `term` | `Option<u64>` | Raft term when known. |

**Validation:** Metadata mutations that require leadership MUST refuse with `not_leader` when `!is_leader` (INV-002).

---

## 3. `RenameInventory`

Replica-visible inventory before MongoDB source drop on production commit path.

| Field | Type | Meaning |
| --- | --- | --- |
| `source_ns` | `String` | Database namespace. |
| `source_collection` | `String` | Source collection name. |
| `document_rows` | `Vec<(Vec<u8>, Vec<u8>)>` | Key/value pairs from `inventory_committed_rows` / quorum-visible read. |
| `index_sidecar_rows` | `Option<Vec<(Vec<u8>, Vec<u8>)>>` | Index metadata sidecar if present. |
| `inventory_generation` | `u64` | Placement generation at inventory time. |

**Validation:** Production path MUST NOT drop source until inventory is committed/applied per rename contract (INV-004). `local_catalog` inventory mode excluded when `production_profile` (FR-007).

---

## 4. `ProductionProfileFlag`

Daemon/runtime policy distinct from `commit_path_production`.

| Field | Type | Meaning |
| --- | --- | --- |
| `production_profile` | `bool` | Fail-closed credentials, listeners, TLS startup rules. |
| `commit_path_production` | `bool` | `030` unified async commit + catalog refusal (existing seam). |
| `allow_plaintext_internode_lab_override` | `bool` | Permits `plaintext;` on internode/replication when `production_profile` (default false). |

**Validation:** `030` T120 permanently armed `commit_path_production` to `true` in `crates/node/src/lib.rs`; `031` harness matrices toggle `production_profile` while the commit path stays armed. `production_profile` and the `030` commit-path guard remain distinct seams (spec Scope Note).

---

## 5. `PrincipalRecord` (cluster metadata)

Durable principal projection stored in `ClusterState.principals` (the concrete shared type is `spacestorage_authz::PrincipalRecord`).

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | `PrincipalId` | Immutable (`014`). |
| `login` | `LoginName` | Unique renameable label. |
| `scram` | `ScramVerifier` | Password verifier material. |
| `basic` | `Option<BasicVerifier>` | Optional Basic password verifier shared with `014`. |
| `digest_ha1` | `DigestHa1ByRealm` | Optional per-realm Digest HA1 material. |
| `credential_generation` | `u64` | Credential generation for session recheck (`014` FR-016). |
| `enabled` | `bool` | Disabled principals refuse auth (FR-013). |
| `bootstrap` | `bool` | Bootstrap-created principal marker. |
| `namespace_binding` | `Option<Uuid>` | Exactly one namespace for tenant principals (CC-004). |
| `cluster_admin` | `bool` | `CLUSTER_ADMIN` bootstrap / admin. |

**Validation:** Missing on survivor projection → treat as disabled. Mutations via `ClusterOp` on leader only; followers return 409 `not_leader`.

---

## 6. `AccessKeyRecord` (cluster metadata)

Durable protocol access-key projection stored in `ClusterState.access_keys` (`spacestorage_authz::AccessKeyRecord`). Used by S3 SigV4, Prometheus tenant auth, and the admin access-key routes.

| Field | Type | Meaning |
| --- | --- | --- |
| `access_key_id` | `String` | Map key / public access-key identifier. |
| `secret` | `String` | Signing secret or bearer material; rotation replaces it. |
| `namespace` | `Option<String>` | One-namespace binding (FR-008, FR-009, FR-028, CC-004); `None` is unbound and refused before data ops. |
| `session_token` | `Option<String>` | Optional session token / bearer lookup key. |
| `grants` | `Verb` | Verb bits for the key (`IMPLICIT_TENANT` etc.). |
| `login` | `String` | Owning principal login. |

**Validation:** `DeletePrincipal` cascades and removes all keys whose `login` matches the deleted principal. `RevokeAccessKey` and `DeleteAccessKey` remove the map entry. Rotate replaces the record via `UpsertAccessKey`; mutations are leader-only.

---

## 7. `SessionRevocationRecord`

| Field | Type | Meaning |
| --- | --- | --- |
| `token_hash` | `[u8; 32]` | SHA-256 of session secret or HMAC payload id. |
| `revoked_at_micros` | `u64` | For ordering and expiry. |

**Validation:** Admin logout appends cluster-visible revocation; all nodes refuse token on next request (FR-014).

---

## 8. `ProtocolLimitSettings`

Per-listener resource limits (subset; see contract for full key list).

| Field | Type | Default (research) |
| --- | --- | --- |
| `max_frame_bytes` / `max_request_bytes` | `u64` | ≥ `015` documented maxima per family |
| `idle_timeout` | `Duration` | 5m stream / 2m HTTP |
| `pubsub_queue_depth` | `usize` | 1024 (Redis only) |

**Validation:** Oversize → native protocol error without retaining full payload in coordinator RAM (INV-008). Idle → connection close after handshake (INV-008).

---

## 9. `PageCursor`

Opaque continuation for paginated paths.

| Field | Type | Used by |
| --- | --- | --- |
| `opaque` | `String` or bytes | MongoDB, Cassandra, S3 LIST, catalog admin, version-log query, OpenSearch |

**Validation:** Request with cursor returns next page without prior full-set materialization (INV-005, INV-006).

---

## State transitions

### Placement generation

`G` → `G+1` on `SetReplicaList` / rebalance (`029`). In-flight ops pinned at `G` → terminal `placement_generation_changed`. Stale replication frames with generation `< G` → apply refused.

### Principal lifecycle

`Created` (cluster op) → `Enabled` → `Disabled` / `Deleted`. Password rotate bumps `credential_generation` → existing sessions fail recheck on next request unless re-authed.

### Pub/Sub subscriber

`Subscribed` → (`Delivering`) → `Disconnected` when queue saturates (slow consumer policy).

---

## Relationships

```text
ClusterState
├── placements (030/029) ──► PinnedOperationContext.generation / pinned_replicas
├── principals (031) ──► PrincipalStore projection on each node
├── session_revocations (031) ──► SessionTokenStore + HMAC validate
└── tenancy_* (007) ──► namespace_binding on principals

CommitService::commit ──► PinnedOperationContext ──► coordinate_*_pinned
ReplicationFrame ──► apply_on_node ──► generation fence
```