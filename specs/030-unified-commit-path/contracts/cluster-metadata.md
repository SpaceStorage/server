# Contract: cluster metadata operations

**Feature**: `specs/030-unified-commit-path` | **Group**: `GroupId::Cluster` | **File**: `crates/controlplane/src/cluster.rs`

Container definitions, per-container replica lists, placement generations, and key-level leadership are committed cluster metadata. Client bytes are never a Raft payload: no variant below has a field capable of carrying a value, and none may gain one.

All ops go through the existing `append_cluster_forward` (`crates/controlplane/src/lib.rs`), which is `client_write` on the peer network. Any node may submit; the apply is deterministic and idempotent on every replica.

---

## 1. New and changed variants

```rust
pub enum ClusterOp {
    // ... existing variants unchanged ...

    /// Create or replace one container definition and, on create, its
    /// generation-1 replica list in the same fold.
    UpsertContainer {
        definition: ContainerDefinitionRecord,
        initial_replicas: BTreeSet<Uuid>,
        replication_factor: u32,
        quorum_domain: String,
    },

    /// Remove one container definition and its placement row.
    DropContainer {
        container_id: Uuid,
    },

    /// Commit a replica-list change for an existing container. The `029`
    /// `CommitReplicaList` body under a name that says what it does. Keeps the
    /// same generation rules.
    SetReplicaList {
        container_id: Uuid,
        namespace: String,
        container: String,
        quorum_domain: String,
        replication_factor: u32,
        generation: u64,
        replicas: BTreeSet<Uuid>,
    },

    /// Take key-level leadership for a mutable collection key.
    AcquireKeyLease {
        container_id: Uuid,
        key: Vec<u8>,
        holder: Uuid,
        term: u64,
        expires_at_micros: u64,
    },

    /// Give up key-level leadership.
    ReleaseKeyLease {
        container_id: Uuid,
        key: Vec<u8>,
        holder: Uuid,
    },
}
```

`ContainerDefinitionRecord` is specified in [`../data-model.md`](../data-model.md) §5. `SetReplicaList` is the `029` `CommitReplicaList` (`crates/controlplane/src/cluster.rs:544`) under a new name: the fields, the generation rules, and `apply_replica_commit` routing are identical. `CommitReplicaList` may remain as a serde alias for one release so an existing log decodes.

---

## 2. Applied state

```rust
pub struct ClusterState {
    // ... existing maps unchanged ...

    /// Committed container definitions, keyed by container id.
    #[serde(default)]
    pub containers: BTreeMap<Uuid, ContainerDefinitionRecord>,

    /// Per-container committed replica lists. Existing (`029`).
    #[serde(default)]
    pub placements: BTreeMap<Uuid, ContainerPlacement>,

    /// Key-level leadership for mutable collection keys.
    #[serde(default)]
    pub key_leases: BTreeMap<(Uuid, Vec<u8>), KeyLease>,
}
```

Every new map is `#[serde(default)]`, so a log written before this feature folds into an empty map and nothing has to be migrated.

---

## 3. Apply semantics

### `UpsertContainer`

One fold writes both records:

1. Validate `definition.container_id == container_id_for(namespace, name)`. A mismatch is refused before the append, not in the apply.
2. Insert the definition into `containers`.
3. If `placements` has no row for this id, insert `ContainerPlacement { generation: 1, replicas: initial_replicas, replication_factor, quorum_domain, .. }`.
4. If a row exists with generation 1 and an identical replica set, no-op. If a row exists and the replica set differs, the op does **not** change it — a replica-list change is `SetReplicaList`, so the generation arithmetic stays in one place.

Property this buys: there is no observable state in which a container exists without a committed placement. That is FR-011's requirement, and it is why creation and placement are one op rather than two.

### `DropContainer`

Removes the definition and the placement row, and every `key_leases` entry for that container. Row data removal is the retiring path's job (`029` retired-copy scrub); this op does not delete client bytes.

### `SetReplicaList`

Unchanged `029` behaviour: first commit must be generation 1; a change must be `generation == existing.generation + 1`; same set and same generation is a no-op; anything else is `ReplicaCommitError::PlacementGenerationChanged`. `is_replica_commit_op` keeps routing it through `apply_replica_commit`.

### `AcquireKeyLease`

- If absent: insert with the proposed `term`.
- If present with the same `holder`: accept when `term >= existing.term` (renewal), rejecting a lower term.
- If present with a different `holder`: accept only when `term == existing.term + 1`. A stale or skipping term is rejected before the append.
- A holder that has stopped renewing does not block the key: expiry is evaluated by the reader against its own clock, not written by a sweeper. An expired lease is treated as absent.

### `ReleaseKeyLease`

Removes the row when `holder` matches. A mismatched holder is a no-op rather than an error, so a decommissioning holder cannot be blocked by a term it no longer has.

---

## 4. Read contract

Three reads, all from the applied snapshot, none of which is a Raft round trip:

| Read | Returns | Used by |
| --- | --- | --- |
| `cluster_snapshot().containers.get(&id)` | `Option<ContainerDefinitionRecord>` | Container resolution, `ContainerNotCommitted` |
| `cluster_snapshot().placements.get(&id)` | `Option<ContainerPlacement>` | `ReplicaView`, generation pin, `PlacementUnsatisfiable` |
| `cluster_snapshot().key_leases.get(&(id, key))` | `Option<KeyLease>` | `NotLeader` vs `LwwInterim` |

The generation re-check before dialing and before success uses the placements read (`crates/node/src/quorum.rs:213` is the existing precedent). A commit whose pinned generation no longer equals the applied generation fails `PlacementGenerationChanged`; acknowledgements from the old pin are never returned as success and are never mixed with a later generation.

---

## 5. Authorization

Container create and drop are cluster-admin operations on the existing admin entry, with the same gate as `SetVoters` and the `029` replica ops. `AcquireKeyLease` and `ReleaseKeyLease` are node-internal: they are submitted by the datatype's own coordinator and are not exposed as a new CLI verb or admin op. No new verb, no new role, no tenancy store is added (CC-006).

---

## 6. Local projection

| Committed record | Local projection | How |
| --- | --- | --- |
| `ContainerDefinitionRecord` | `ContainerCatalog` container | `restore_container` (`crates/types/src/catalog.rs:366`) from `sync_from_cluster`, idempotent on the derived id |
| `ContainerPlacement` | None — read directly | `replica_targets_for_placement` from the snapshot |
| `KeyLease` | None — read directly | Snapshot read on the commit path |

`definitions.jsonl` is written from the committed record and is read only as a fast-start cache. If it disagrees with `ClusterState.containers`, the cluster state wins and the cache is rewritten. A definition present only in the cache is not created (FR-012).

---

## 7. Refusals

| Condition | Named error | Where raised |
| --- | --- | --- |
| Definition id does not match `container_id_for(namespace, name)` | `container_id_mismatch` | Before the append |
| Type not registered for this product version | existing `type_too_new` (`015`) | Before the append |
| A `Drives`-scoped encryption declaration on a `Memory` container | existing `EncryptionScopeInvalid{mode=memory, scope=drives}` | Before the append |
| `SetReplicaList` generation is not `existing + 1` | `placement_generation_changed` | Apply |
| `AcquireKeyLease` term is stale or skips | `key_lease_conflict` | Before the append |
| A commit or read against a container with no placement row | `PlacementUnsatisfiable` | Commit path, never by fabricating a row |
| A commit against a container with no committed definition | `container_not_committed` | Commit path |

The `demo/redis` fabrication branch in `pin_replicas` (`crates/node/src/quorum.rs:261`–`:288`) is deleted in phase 3. There is no fallback row, no starter-namespace default, and no container-name default.

---

## 8. Conformance cases

| Case | Expected |
| --- | --- |
| Create a container on A, wait for B, `SIGKILL` A | B describes the container and reads rows written through it (SC-005) |
| Create a container, then commit a write | The placement generation pinned by the write is the one committed at creation, not a later fabrication |
| Commit against an identity with no placement row | `PlacementUnsatisfiable`; the log contains no `SetReplicaList` for that id |
| Generation change during an in-flight commit | The commit fails `placement_generation_changed`; no acks from the old generation are returned |
| `DropContainer` | Subsequent describe is `container_not_found`; subsequent commit is `container_not_committed` |
| `AcquireKeyLease` by a second holder with the current term | `key_lease_conflict`, nothing appended |
| Voter-set change on a state with a placement | Replica set and generation unchanged (`029` unit test stays green) |
