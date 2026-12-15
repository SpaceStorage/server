# Phase 1 Data Model: Unified Durable Commit Path

**Feature**: `specs/030-unified-commit-path` | **Date**: 2026-12-14 | **Plan**: [`plan.md`](plan.md)

This document defines the entities the feature introduces, the two existing records it extends, the on-disk delta they cause, and the state transitions each entity has. Validation rules are traced to the requirement that demands them.

Two conventions apply throughout:

- **Byte keys.** A commit key is `Vec<u8>`, matching `StorageEngine` and the version log. The catalog's `HashMap<ContainerId, HashMap<String, Vec<u8>>>` projection keeps `String` keys; the conversion happens once at the projection boundary (`put_committed`) and is lossy exactly where it already is today.
- **Additive serialization.** Every new field on an existing record is `#[serde(default)]` or `Option` with a default, so an older line decodes on newer code and a newer line decodes on older code with the field dropped. No binary layout changes.

---

## 1. `CommitRequest`

Produced by a protocol adapter, consumed by `CommitService::commit`.

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `namespace` | `String` | yes | Tenant. The commit is namespace-scoped (FR-001, CC-006). |
| `container` | `String` | yes | Container name inside the namespace. The service resolves the `ContainerId` from committed metadata; the client never supplies an id. |
| `key` | `Vec<u8>` | yes | Byte key, the same key the version log indexes by. |
| `mutation` | `Mutation` | yes | `Put(Vec<u8>)` carrying the datatype's canonical encoded value, or `Delete`. |
| `level` | `Option<QuorumLevel>` | no | Requested write level. `None` means `product_defaults(pinned_in_domain).0`, resolved per [Replica view](#3-replica-view). |
| `idempotency` | `Option<IdempotencyToken>` | no | Client token, `[u8; 16]`. Recognized only while the acknowledged version remains the key's current version (FR-007). |
| `expected` | `Option<ExpectedVersion>` | no | Applies only when the key's current committed version equals this value (FR-009). |
| `leadership` | `Option<KeyLeaseTerm>` | no | Key-level leadership term for a mutable-type container (FR-026). |

**Deliberately absent:** `op_id`, HLC, tombstone bit, storage mode, `quorum_domain`, placement generation. The service mints all of them from committed metadata, because a request that could choose them could claim a durability property it did not obtain (FR-004).

`Mutation::Put` carries **the datatype's canonical encoded value**, not a wire value. For Redis that is `lower::encode_entry`'s blob; for a PostgreSQL document row it is the stored row bytes; for Cassandra it is the encoded row keyed by the serialized primary key. This is the field that makes FR-004 checkable: if a handler replicated a different byte string than it stored, it would be visible here.

`IdempotencyToken` is a newtype over `[u8; 16]` so it cannot be confused with a `Uuid` `op_id` in a signature.

`ExpectedVersion { op_id: Uuid, hlc: HlcStamp }` names the exact committed version the client believes is current. `ExpectedVersion::Absent` is the `NX` variant: "the key has no committed version". `XX` is expressed as "must be present", which is `ExpectedVersion::AnyPresent`.

**Validation at the service boundary**, before any HLC tick or dial:

- an unknown namespace or container name → `ContainerNotFound`;
- the container has no committed definition on this node → `ContainerNotCommitted` (FR-012: a cache-only definition is not created);
- the container has no committed placement row → `PlacementUnsatisfiable`, and no row is fabricated (FR-011);
- a mutable-type container whose `leadership` does not match the applied lease → `NotLeader` (FR-026);
- a requested level that the replica view cannot satisfy → `QuorumUnsatisfiable`, before any dial (FR-013, FR-016, FR-017).

---

## 2. `Committed` (the commit result)

Returned by `CommitService::commit`. Every field a handler reports to a client comes from here, never from the handler's own count (FR-005, FR-015).

| Field | Type | Meaning |
| --- | --- | --- |
| `container_id` | `ContainerId` | The resolved id. |
| `key` | `Vec<u8>` | Echo of the request key. |
| `version` | `CommittedVersion` | The committed version as `crates/commit` sees it: `op_id`, `hlc: HlcStamp`, `tombstone: bool`, `token: Option<IdempotencyToken>`. Converted by `NodeCommit` from the replication `VersionedValue` at the boundary; the commit crate names no replication type. |
| `durable_acks` | `u32` | Counted acknowledgements whose durability contract was met (CC-003). |
| `required` | `u32` | The count the applied level demanded. |
| `non_durable_acks` | `u32` | Counted acknowledgements that did not meet a durability contract (memory replicas in a mixed set). Reported separately, never summed into `durable_acks` (FR-017). |
| `applied_level` | `QuorumLevel` | The level actually applied. Equals the requested level when the commit succeeded, because there is no downgrade. |
| `crash_durable` | `bool` | `false` for a memory-mode container. Every reporting surface renders this (FR-017). |
| `interim` | `Interim` | `None`, or `LwwInterim` when the commit proceeded under whole-key last-writer-wins without a matching key lease (FR-026). |
| `idempotent_replay` | `bool` | `true` when this acknowledges an earlier commit rather than appending (FR-007). When true, `version` is the **original** version, so `version.op_id` is the original `op_id`. |
| `attempts` | `u32` | 1 or 2. Diagnostics only. |

Invariant, asserted in a unit test: on every `Ok`, `durable_acks >= required` for a persistent or hybrid container, and `non_durable_acks >= required` with `crash_durable = false` for a memory container; and `durable_acks + non_durable_acks <= pinned_in_domain`.

`ReadResult` is the read sibling: `value`, `tombstone`, `durable_acks`, `required`, `non_durable_acks`, `applied_level`, `version`, and the same invariants.

---

## 3. Replica view

Built per commit from committed metadata. It is the single source of truth for level arithmetic and for what a response may report (FR-013, FR-015).

| Field | Type | Source |
| --- | --- | --- |
| `container_id` | `ContainerId` | Resolved identity. |
| `pinned` | `Arc<[PinnedReplica]>` | `ContainerPlacement.replicas` from the applied `ClusterState`, expanded by `replica_targets_for_placement` and narrowed by `NodeCommit` to `PinnedReplica { node_id: Uuid, durable_eligible: bool }`. The admission, domain and pin filters are applied during the narrowing, so the commit crate never sees a `ReplicaTarget`. |
| `generation` | `u64` | `ContainerPlacement.generation`. Re-checked before dialing and before returning success; a change is `PlacementGenerationChanged` (FR-011, `029`). |
| `domain` | `String` | `ContainerPlacement.quorum_domain`. `planet` is never a domain (CC-004). |
| `eligible_durable` | `u32` | `pinned` members with `durable_eligible`. |
| `eligible_memory` | `u32` | `pinned` members without `durable_eligible`. Together with `eligible_durable` these are `pinned_in_domain`, the only set any level counts over. |
| `storage_mode` | `StorageModeChoice` | From the container definition. |

`LevelOutcome { required, applied, crash_durable }` is computed from this view by `ReplicaView::level_write` or `ReplicaView::level_read`, which share one private rule. Both defaults come from `product_defaults(pinned_in_domain)` — `.0` for a write, `.1` for a read — so a default point read is `ONE` and never `TWO`. `ALL` is `required_acks(pinned_in_domain)`, the whole pin, so a mixed set with one memory replica refuses `ALL` even though it satisfies `TWO` and `QUORUM`. The arithmetic — defaults, the durable/memory split, the single-replica `QUORUM`, the no-dial rule, the `ONE` early stop — is specified in [`contracts/commit.md`](contracts/commit.md) and decided in `research.md` decision 7.

The view is derived, never stored. It is rebuilt from the applied placement on every commit, so a committed generation change is visible to the next commit without a cache invalidation.

---

## 4. Committed version record (extended)

Extends `StoredVersion` (`crates/storage/src/version_log.rs:13`), the existing per-key LWW authority.

| Field | Type | Change |
| --- | --- | --- |
| `op_id` | `Uuid` | unchanged |
| `container_id` | `Uuid` | unchanged |
| `key` | `Vec<u8>` | unchanged |
| `value` | `Vec<u8>` | unchanged |
| `tombstone` | `bool` | unchanged |
| `domain_id` | `String` | unchanged |
| `physical_micros` | `u64` | unchanged |
| `logical` | `u32` | unchanged |
| `node_id` | `Uuid` | unchanged |
| `storage_mode` | `StorageModeChoice` | unchanged |
| `placement_generation` | `u64` | unchanged |
| **`token`** | `Option<[u8; 16]>` | **new**, `#[serde(default, skip_serializing_if = "Option::is_none")]` |

`token` is the client idempotency token that acknowledged this version, or `None`. It is the idempotency record: there is no separate store and no history (FR-007). Because it is a field of the current version, it is superseded exactly when the version is superseded, which is the documented loss window.

**State transitions of one key** (all driven by `apply_record`, unchanged from `028`):

| Incoming vs stored | Outcome | Append |
| --- | --- | --- |
| token == stored token ∧ same bytes ∧ same tombstone | `duplicate` — replay the stored `op_id`/HLC | no |
| token == stored token ∧ different bytes | `idempotency_conflict` | no |
| same `op_id` ∧ same body | `duplicate` | no |
| same `op_id` ∧ different body | `op_id_conflict` | no |
| `expected` present ∧ ≠ stored `(op_id, hlc)` | `expected_version_mismatch` | no |
| different `op_id` ∧ incoming HLC ≤ stored HLC | `stale` | no |
| different `op_id` ∧ incoming HLC > stored HLC | `applied` — the stored version is replaced, `token` included | yes, fsync |

The last row is the only append. Every other row leaves the version log byte-identical, which is what makes FR-007's "no second version is appended" and FR-006's "no append" checkable by counting lines.

---

## 5. Container definition record

New committed cluster metadata in `ClusterState.containers: BTreeMap<Uuid, ContainerDefinitionRecord>` (FR-010). The record is declared in `crates/types/src/definition.rs` in **phase 0** and embeds `ContainerDefinition` (`:39`) instead of restating its fields; the table below is that flattening plus the identity and domain the cluster needs.

| Field | Type | Notes |
| --- | --- | --- |
| `container_id` | `Uuid` | From `container_id_for(namespace, name)` so every node derives the same id. |
| `namespace` | `String` | Tenant. |
| `name` | `String` | Container name. |
| `type_name` | `String` | Model machine name (`kv_store`, `document_store`, `object_collection`, `relational_table`, …). |
| `mode` | `StorageModeChoice` | `Memory`, `Persistent`, or `Hybrid`. Decides `crash_durable`. |
| `schema` | `Option<ContainerSchema>` | Verbatim from the definition. |
| `multi_active` | `bool` | Verbatim. |
| `encryption` | `Option<EncryptionDeclaration>` | Verbatim from the embedded `ContainerDefinition`; `Drives` + `Memory` is refused at the request, as today. |
| `quorum_domain` | `String` | Captured at creation so the placement and the definition cannot disagree. |

**Validation, checked before the append, not in the apply:** the namespace exists; the name is a legal container name; the type is registered for this product version (`refuse_type_too_new` keeps its `015` gate); a `Drives`-scoped declaration with `Memory` mode is refused with the existing `EncryptionScopeInvalid` message. The apply is deterministic and re-validates nothing, so every replica folds the same state (`028`/`029` precedent).

**Authority rule (FR-012).** `definitions.jsonl` is a cache. A container is created if and only if `ClusterState.containers` holds its record. A container present only in the local cache is not created and a write to it is `ContainerNotCommitted`.

---

## 6. Placement record

Reuses `ContainerPlacement` (`crates/controlplane/src/cluster.rs:66`) unchanged in shape, committed at creation instead of at first write (FR-011).

| Field | Type | Notes |
| --- | --- | --- |
| `container_id` | `Uuid` | Key of `ClusterState.placements`. |
| `namespace`, `container` | `String` | Denormalized for admin reporting. |
| `quorum_domain` | `String` | The HLC and write domain. `planet` is never one. |
| `replication_factor` | `u32` | Length of `replicas` on creation. |
| `generation` | `u64` | 1 on creation; `+1` per committed change; anything else is `PlacementGenerationChanged`. |
| `replicas` | `BTreeSet<Uuid>` | Sorted for determinism, so two coordinators that compute the initial list propose the same set. |

**Transitions.** `absent → generation 1` on `UpsertContainer` (or on the `029` `SetReplicaList` path for a container created before this feature). `generation n → n+1` on a committed replica-list change, a superset, or a drop-after-drain. Same set, same generation → no-op. Any commit in flight across a generation change fails `PlacementGenerationChanged` and does not mix acknowledgements from two generations (FR-011, `029`).

`DropContainer` removes the row. A commit or point read against a container with no row is `PlacementUnsatisfiable` and writes nothing.

---

## 7. Key-leadership record

New committed cluster metadata in `ClusterState.key_leases: BTreeMap<(Uuid, Vec<u8>), KeyLease>` (FR-026).

| Field | Type | Notes |
| --- | --- | --- |
| `container_id` | `Uuid` | Part of the map key. |
| `key` | `Vec<u8>` | Part of the map key. A whole-key lease in this delivery; element granularity is deferred. |
| `holder` | `Uuid` | The member that owns mutation. |
| `term` | `u64` | Monotonic per (container, key). A commit carries the term it believes; a mismatch is `NotLeader`. |
| `expires_at_micros` | `u64` | Domain micros. An expired lease is treated as absent by `NodeCommit`, which then commits under LWW and reports `LwwInterim`. |

**Transitions.** `absent → term 1` on the first mutation of a mutable key. `term n → n+1` on renewal or on holder change. Expiry does not write anything: it is evaluated against the reader's clock, so a dead holder cannot block a key by simply stopping. `ReleaseKeyLease` removes the row.

**Why it is committed rather than per-replica.** A per-replica opinion would let two nodes both believe they lead, which is the collision the record exists to prevent. Because it is in `ClusterState`, a non-leader can *know* it is a non-leader from the applied snapshot without asking anyone.

---

## 8. On-disk and WAL delta

**No new file, no new format version, no rewrite.**

| Store | Path | Change | Compatibility |
| --- | --- | --- | --- |
| Version log | `{data_dir}/replication/versions.jsonl` | Two optional JSON fields on a line: `token`, and `format_major` (`#[serde(default = "one")]`). | Read by interpretation. An old line decodes with `token: None` and `format_major: 1`; a new line decodes on older code with the unknown fields dropped. `VersionLog::load` (`version_log.rs:42`) keeps its torn-tail skip and its "file order must not resurrect an older HLC" rule, and now refuses a line whose `format_major` exceeds `1` with `FormatTooNew`. |
| Drive WAL | per-drive WAL files | Unchanged record types (`Put`/`Delete`). | `commit_version` already writes them; nothing new is written. |
| Container definitions | `definitions.jsonl` | Still written, now from the committed record. Loses authority. | A cache miss is harmless: the committed record restores it. |
| Raft log | `{data_dir}/raft/openraft_log.json` | New `ClusterOp` variants and new `ClusterState` maps. | Additive `#[serde(default)]` maps and tagged enum variants, same mechanism `029` used for `placements`/`plans`. An older node refuses to join a newer log by the existing product-version gate, not by a format break. |

**Format-version story (FR-021).** The migration is a read-time interpretation, never an in-place rewrite:

- A Redis value written by the old local-only path is a raw blob. `SessionState::load_entry` (`crates/handler-redis/src/commands/mod.rs:313`) already falls back to `RedisEntry::new(key, EntryPayload::Bytes(blob))` when `lower::decode_entry` returns `None`. That fallback *is* the migration: the old value decodes as the canonical `Bytes` entry, and a subsequent `GET` returns it unchanged. No rewrite, no silent drop.
- A catalog row written by the old path has no version-log entry. It stays readable through the projection and through `object_get`; a point read at a level above `ONE` reports it absent on replicas that never received it, which is the truthful answer for a row that was never quorum-committed. It is not claimed as acknowledged durable data by the restore proof (FR-022, SC-006: "no unacknowledged value is claimed").
- A durable file whose major version the node does not know is refused by the named check this feature adds: `VersionLog::load` compares each line's `format_major` against `FORMAT_MAJOR = 1` and returns `FormatTooNew` rather than reinterpreting the line. An absent field is major 1, so no existing file needs a rewrite. Test: `a_version_log_line_from_a_future_major_is_refused` in `crates/storage`, plus a restore case asserting the node fails before `Ready` rather than serving a partially understood log.

---

## 9. Entity relationships

```text
Namespace (existing)
└── ContainerId (derived from namespace + name)
    ├── ContainerDefinitionRecord      (committed; 1 per id)
    ├── ContainerPlacement             (committed; 1 per id, generation n)
    │   └── ReplicaView (derived per commit)
    ├── KeyLease                       (committed; 0..n per id, keyed by byte key)
    └── Committed version per byte key (version log; 1 current per key)
        ├── op_id, HLC, tombstone, value, storage_mode, domain, generation
        └── token                      (the idempotency record; no history)
```

`ReplicaView` and `LevelOutcome` are derived and never persisted. `Committed` and `ReadResult` are transient results, never persisted. Every persisted entity above is either committed cluster metadata (Raft) or a version-log line (data) — there is no third place.

---

## 10. Requirement → validation summary

| Rule | Requirement | Enforced at |
| --- | --- | --- |
| No request-supplied `op_id`, HLC, tombstone, mode, domain, generation | FR-004 | The request type has no such fields |
| Commit before projection; ack after commit | FR-002 | `put_committed` is only reachable from `NodeCommit` after a successful commit |
| No persistent write from a synchronous entry point | FR-003 | `production` flag; `TypeError::CommitRequiresAsync` |
| One `op_id` per client operation, reused across retries | FR-006 | `NodeCommit::commit` allocates once per call |
| Token replays only while the version is current | FR-007 | `token` on the current version; supersession drops it |
| Compare only where the wire can express it | FR-009 | `ExpectedVersion` accepted on all service calls; wired only for LWT and `NX`/`XX` |
| Definitions and placement are committed before the first write | FR-010, FR-011 | `UpsertContainer` writes both in one fold |
| A cache-only definition is not created | FR-012 | `ContainerNotCommitted` unless `ClusterState.containers` has the record |
| A level is met or refused; never downgraded | FR-013, FR-016 | `ReplicaView::level_write`/`level_read` over `pinned_in_domain`; `QuorumUnsatisfiable` before dialing |
| Scans are local and report no level | FR-014 | Scan entry points take no level |
| Reporting comes from counted acks | FR-015 | `Committed`/`ReadResult` are the only report source |
| Memory never counts toward a persistent quorum | FR-017 | `eligible_durable` excludes memory; `non_durable_acks` separate |
| Old data stays readable by interpretation; a future major is refused | FR-021 | `serde(default)` `token`/`format_major`; `load_entry` raw-blob fallback; `FormatTooNew` in `VersionLog::load` |
| Restore consumes the written format | FR-022 | `restore_engine_before_ready` is the only entry |
| Uncommitted put refuses and counts | FR-023 | `production` flag + counter |
| Mutable keys carry a lease term or are refused | FR-026 | `KeyLease` in `ClusterState`; `NotLeader` / `LwwInterim` |
