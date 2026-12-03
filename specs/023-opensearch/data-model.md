# Phase 1 Data Model — OpenSearch-Compatible Search Subsystem

**Feature**: `specs/023-opensearch` | **Date**: 2026-11-30 | **Plan**: [plan.md](plan.md) | **Research**: [research.md](research.md)

This document fixes the entities, invariants, state machines and persistence ownership the implementation must honour. Byte layouts live in `contracts/`; this file is the conceptual model that the contracts encode.

---

## 1. Entity map

The spec's Key Entities (`spec.md` §"Key Entities") map onto concrete Rust types and storage owners as follows. "Owner" means the component whose invariants the entity must satisfy; it does **not** mean a new store.

| Entity | Rust type (crate) | Owner of truth | Persisted in |
|---|---|---|---|
| Index | `IndexHandle` / `IndexMetadata` (`search`) | `ContainerCatalog` row + control plane | catalog row + shard manifest |
| Index metadata record | `IndexMetadata` | `ContainerCatalog` + control plane | catalog row (`durable_put`/`durable_create` hooks) |
| Mapping | `Mapping` (`mapping`) | index metadata | catalog row; effective tree cached |
| Field type | `FieldMapper` + `FieldTypeId` | `FieldTypeRegistry` | index metadata (mapping JSON) |
| Document | `Document { id, source, version, seq_no, primary_term, routing }` | shard | WAL → segment |
| Segment | `SegmentMeta` + `SGF1` | shard manifest | `seg/<uuid>.seg` |
| Segment set / searcher generation | `SegmentSet` behind `ArcSwap` | shard | manifest (list) + memory (generation) |
| Shard | `ShardHandle` / `ShardManifest` | `placement` assignment + shard manifest | `search/<idx>/<shard>/manifest.json` |
| Replica / placement assignment | `placement::Assignment` | `004` | control-plane routing table |
| Translog record | `SearchTxn` in `storage::wal` | shard | `wal/<lsn>.wal` |
| Analyzer / analysis chain | `AnalysisChain` | `AnalyzerRegistry` + index metadata | index metadata (`settings.analysis`) |
| Query AST | `QueryAst` (`query::ast`) | request-scoped | not persisted |
| Scorer / collector | `Scorer`, `Collector` | request-scoped | not persisted |
| Aggregation | `Aggregation` (`aggs`) | request-scoped | not persisted |
| Alias | `AliasDefinition` | index metadata | catalog row |
| Index / component template | `Template` | control plane | catalog row |
| Data stream | `DataStream` | control plane | catalog row |
| Lifecycle policy (ISM/ILM) | `LifecyclePolicy` + `LifecycleState` | control plane (single owner) | catalog row + `_ism` state |
| Ingest pipeline | `IngestPipeline` | control plane | catalog row |
| Search pipeline | `SearchPipeline` | control plane | catalog row |
| Stored script | `StoredScript` | control plane | catalog row |
| Snapshot / repository | `Repository`, `SnapshotManifest` | control plane + `backup` | catalog row + artifact |
| Task | `TaskRecord` | coordinator + control plane | in-memory + `_tasks` projection |
| Capability row | `CapabilityRow` (`capability`) | this feature | `artifacts/capability-matrix.json` (generated) |
| UI view model | `ViewModel` (`admin-ui`) | derived per request | not persisted |
| Saved search / visualization / dashboard | `SavedObject` | control plane | catalog row |

**Non-negotiable**: `ContainerCatalog`'s row store is metadata, **never** the search index (FR-OS-004). A document is only in a WAL/segment; a `rows` entry is only settings/mappings/aliases/lifecycle/pipeline/script metadata.

---

## 2. Core aggregates

### 2.1 Index

```rust
struct IndexMetadata {
    uuid: Uuid,                    // stable across rename
    name: String,                  // namespace-unique, validated
    namespace: String,             // tenancy-bound
    number_of_shards: u32,         // 1..=cluster max
    number_of_replicas: u32,
    settings: IndexSettings,       // static + dynamic, defaults resolved
    mapping: Mapping,
    aliases: BTreeMap<String, AliasDefinition>,
    templates: TemplateProvenance, // component + index template ids applied
    lifecycle: Option<LifecycleRef>,
    data_stream: Option<DataStreamRef>,
    blocks: IndexBlocks,           // read_only, read, write, metadata, read_only_allow_delete
    created_version: String,       // band version at creation
    state: IndexState,             // Open | Closed
    generation: u64,               // bumps on mapping/settings change
}
```

Invariants:

- **IDX-1** `uuid` is immutable; `name` may change only through an alias/reindex path, never in place.
- **IDX-2** `name` is unique within a namespace across indices, aliases and data streams; a collision is refused naming both objects (FR-OS-1011).
- **IDX-3** `number_of_shards` and the analyzer of an existing field are **static**: changing either on an open index is refused naming the setting and requiring close + `010` transform (FR-OS-204/411).
- **IDX-4** `mapping` updates are additive only: new fields, new multi-fields, new dynamic templates. A type change, analyzer change or `doc_values`/`index` toggle that requires reindex is refused naming the field (FR-OS-411).
- **IDX-5** `aliases` and `data_stream` are mutually exclusive for a write target; a write alias to a backing index is refused (FR-OS-1011).
- **IDX-6** `blocks` are enforced on every read/write path and reported by `_settings` (FR-OS-216).
- **IDX-7** A closed index keeps metadata readable, blocks reads/writes, and is restart-durable (FR-OS-212).

### 2.2 Mapping and field

```rust
struct Mapping { root: ObjectFields, dynamic: DynamicMode, dynamic_templates: Vec<DynamicTemplate>,
                 runtime: BTreeMap<String, RuntimeField>, date_detection: bool, numeric_detection: bool,
                 total_fields: u32, depth: u16, nested_fields: u16 }

struct FieldMapper {
    name: String,
    field_id: u16,                 // dense within the segment's field table
    ty: FieldTypeId,               // 33 datatypes (contracts/segment-format-v1.md §6)
    params: FieldParams,           // index, doc_values, store, norms, ignore_above, null_value,
                                   // format, similarity, index_options, term_vector, coerce, copy_to, …
    multi_fields: BTreeMap<String, FieldMapper>,
    capabilities: FieldCapabilities, // searchable | aggregatable | sortable
}
```

Invariants:

- **MAP-1** Every field's `capabilities` is derived from its `ty` + params by one function, and `_field_caps`, `_mapping` and the query/aggregation validator read that same function; advertising a capability the engine lacks is a conformance failure (FR-OS-415).
- **MAP-2** `field_id` is stable within an index generation; a removed field is never reused.
- **MAP-3** Unknown field type or unknown parameter → `mapper_parsing_exception` naming the element; the index is not created and no mapping is partially applied (FR-OS-414).
- **MAP-4** `copy_to` affects indexing and query only; the copied value never appears in `_source` (FR-OS-406).
- **MAP-5** `dynamic: strict` + an unknown field → refusal naming the field; `dynamic: runtime` creates a runtime field, not an indexed one (FR-OS-403).
- **MAP-6** Limits (`total_fields`, depth, nested fields, nested objects) are enforced with the documented exception and reported in `_cluster/stats`/`_nodes/stats` (FR-OS-413/1720).
- **MAP-7** `date` truncates to milliseconds; `date_nanos` preserves nanoseconds; mixed comparison promotes to nanos without migrating existing millisecond data (FR-OS-903/912).

### 2.3 Document

```rust
struct Document {
    id: String,                    // client-supplied or generated (unique per shard, routing-consistent)
    routing: Option<String>,
    source: Option<Bytes>,         // stored verbatim (compressed in STORED), or None if _source disabled
    version: u64,
    version_type: VersionType,     // Internal | External | ExternalGte
    seq_no: u64,                   // per shard, monotone, durable
    primary_term: u64,             // control-plane term at allocation
    op: DocOp,                     // Index | Create | Update | Delete
}
```

Invariants:

- **DOC-1** `(index, id)` uniqueness holds; a duplicate `id` with `op_type: create` → `409`, with `index` → update (FR-OS-316).
- **DOC-2** `_seq_no` is allocated per shard from a durable counter, never reused, and returned on every write/read; it survives restart (FR-OS-312).
- **DOC-3** A write is acknowledged only after the `013` durable contract; a weaker acknowledgement is reported as weaker (FR-OS-317).
- **DOC-4** Version conflict → `409 version_conflict_engine_exception`, no mutation; `if_seq_no`/`if_primary_term` mismatch is a conflict (FR-OS-311/312).
- **DOC-5** Malformed value with `ignore_malformed: false` or `dynamic: strict` → refusal naming the field; nothing is partially indexed (FR-OS-318).
- **DOC-6** `_source` filtering is applied on read; a document indexed with `_source: false` returns no `_source`, never a reconstruction (FR-OS-313).
- **DOC-7** A `knn_vector` field is an attachment on the same `id`; there is no shadow vector collection (Architecture table, FR-OS-801).

### 2.4 Segment and segment set

```rust
struct SegmentMeta {
    uuid: Uuid,
    doc_count: u32,            // live
    max_doc: u32,              // doc id space
    bytes: u64,
    level: u8,                 // merge tier index
    created_lsn: u64,
    deletes: DeleteDelta,      // .del file handle, None when clean
}
struct SegmentSet { generation: u64, segments: Vec<Arc<SegmentReader>> }
```

Invariants:

- **SEG-1** A segment is immutable once published; deletion flips bits in a separate `.del`, never in the segment (R5).
- **SEG-2** A publish swaps `ArcSwap<SegmentSet>`; a live search keeps its generation and is never invalidated mid-request (FR-OS-1709).
- **SEG-3** A segment whose `SGF1` version ≠ 1 is refused with a named error and a documented recovery path; no silent reinterpretation (spec Assumption).
- **SEG-4** A request never decodes a whole segment or materializes a whole field (FR-OS-1707).
- **SEG-5** A merged segment's inputs are removed from the manifest atomically; a crash leaves either the pre-merge or post-merge generation, never a half-merged one (FR-OS-1711).

### 2.5 Shard

```rust
struct ShardManifest {
    index_uuid: Uuid, shard_id: u32,
    generation: u64,             // segment-set generation
    local_checkpoint: u64,       // highest durable seq_no
    global_checkpoint: u64,      // highest applied seq_no
    primary_term: u64,
    segments: Vec<SegmentMeta>,
    translog_generation: u64,
    state: ShardState,           // Initializing | Active | Relocating | Closed | Failed
}
```

Invariants:

- **SHD-1** One engine instance per shard copy; shard vocabulary maps onto `placement` (Architecture table).
- **SHD-2** `local_checkpoint` advances only after the WAL record is durable; `global_checkpoint` only after apply.
- **SHD-3** A shard-open is concurrent across shards at boot (FR-OS-1717); opening does not fsync the whole data dir on a worker thread.
- **SHD-4** A replica serves reads without a primary round-trip; write acknowledgement follows quorum (FR-OS-317, constitution VIII).

---

## 3. Invariants that span entities

| # | Invariant | Enforced by |
|---|---|---|
| G-1 | One executor: DSL, SQL, PPL and search templates all produce `QueryAst` and run through `query::exec` | AD-7; `_explain`/`_translate` render the AST |
| G-2 | One block format and one log format | `codec::block` + `storage::wal` only |
| G-3 | No capability without evidence | matrix generator + `--check` (FR-OS-1810) |
| G-4 | A route is not evidence; only a named passing test or refusal probe is | FR-OS-011 |
| G-5 | Metadata is control-plane state; a node-local cache is never the source of truth | FR-OS-004, constitution XII |
| G-6 | Authorization is enforced identically on DSL, SQL/PPL, bulk, snapshot, UI, `_cat` and `_cluster` | FR-OS-1409 |
| G-7 | A boundary refusal names the capability and the missing dependency; no fabricated success | FR-OS-1911 |
| G-8 | Existing series, labels, tests and profiles are never renamed, dropped or weakened | FR-OS-014/1808/1815 |

---

## 4. State machines

### 4.1 Index open/close

```text
create ──▶ Open ──close──▶ Closed ──open──▶ Open
              │                              │
              └────delete (any state)───────▶ Deleted
```

- `Closed` keeps metadata readable, blocks `_doc`/`_search`/`_bulk`, and is durable across restart (FR-OS-212).
- A static setting or analyzer change is allowed only in `Closed` and only when the change needs no data rewrite; otherwise `010` transform is required (IDX-3).

### 4.2 Refresh / flush / merge

```text
write ──▶ WAL(durable) ──▶ in-memory buffer ──refresh──▶ new segment ──ArcSwap──▶ searchable
                                                  │
                                                  └──flush──▶ fsync segment + translog checkpoint
segment set ──merge policy──▶ merge ──▶ new segment ──ArcSwap──▶ delete inputs
```

- **Refresh** never blocks in-flight searches and never invalidates a generation (FR-OS-1709).
- **Flush** fsyncs segment files and advances the translog checkpoint on the blocking pool; the checkpoint is durable before the flush returns (FR-OS-1716).
- **Merge** runs on a bounded pool; a live searcher keeps the pre-merge view; input segments are unreferenced only after the new generation is published and the old one is dropped (SEG-5).
- `refresh=true|false|wait_for` and `index.refresh_interval` select when a write becomes visible (FR-OS-310).

### 4.3 Data stream generation and rollover

```text
create data stream ──▶ backing .ds-<name>-000001 (write index)
        │                        │
        │                        ├─ rollover (manual | lifecycle) ──▶ -000002 (write index)
        │                        └─ old generation becomes read-only
        └─ delete ──▶ all backing indices deleted, stream gone
```

- A rollover condition (`max_docs`, `max_age`, `max_primary_shard_size`, `max_size`, `min_*`) is evaluated against real counters; `dry_run` reports each condition's current value without acting (FR-OS-213/1004).
- A backing index is never a legal write target; a direct write is refused naming the data stream (FR-OS-911).
- Template changes apply to future backing indices only (FR-OS-1003).

### 4.4 Lifecycle policy execution

```text
hot ──min_age──▶ warm ──min_age──▶ cold ──min_age──▶ delete
 │                 │                 │
 └── rollover ─────┴── force_merge ──┴── snapshot ──▶ (recorded in state)
```

- One executor per policy, elected through `006`; every action is idempotent and checkpointed before the next (FR-OS-1009).
- `_ilm/explain`/`_ism/_explain` report the real state, step, `step_time` and last error (FR-OS-1007).
- A delete phase removes whole backing indices/partitions; a pure time-based delete never rewrites surviving data (FR-OS-1008).

### 4.5 Snapshot / restore

```text
register repository ──▶ verify ──▶ snapshot create ──▶ SUCCESS | PARTIAL | FAILED
                                        │
                                        └── restore (indices, rename, include_global_state, partial)
```

- The snapshot artifact is a consistent capture of segments + metadata, not a byte copy of a foreign format (`spec` Out of Scope; FR-OS-1311).
- `_recovery` reports real stages and byte/file progress during and after restore (FR-OS-1312).

### 4.6 Transform checkpoint

```text
STARTED ──batch──▶ checkpoint(durable) ──▶ IDLE ──continuous──▶ checkpoint ──▶ …
   │                                                              │
   └── stop/fail ──▶ STOPPED/FAILED (resume from last checkpoint) ─┘
```

- A continuous transform checkpoints durably and resumes without duplicating or losing destination documents (FR-OS-1504).
- `_plugins/_transform/{id}/_stats` reports real docs processed, checkpoint and failures (FR-OS-1503).

### 4.7 Task

```text
queued ──▶ running ──▶ completed
   │           │
   └───────────┴──▶ cancelled (cooperative cancel token)
```

- `_tasks/{id}/_cancel` cancels cooperatively; a cancelled task reports `cancelled`, not success (FR-OS-1307).
- A client disconnect cancels the in-flight task (FR-OS-113).

---

## 5. Persistence ownership

| Data | Owner | Durability mechanism | Recovery |
|---|---|---|---|
| Index/settings/mapping/aliases | `ContainerCatalog` row + control plane | `durable_put`/`durable_create` hooks → Raft | catalog load; mapping re-validated |
| Templates, data streams, ISM policies, pipelines, scripts, repositories | control plane | Raft metadata | catalog load; single-owner resume for lifecycle |
| Document mutations | shard WAL (`storage::wal`) | `append_durable` + group commit; `SyncMode` | replay from `local_checkpoint` |
| Refresh checkpoint | shard manifest + `TxnMarker` | manifest write via tmp→fsync→rename | replay stops at last complete marker |
| Segment bytes | `seg/<uuid>.seg` | write tmp→fsync→rename→fsync dir (the `PFT1` pattern) | orphan `.tmp` reaped; footer CRC verified |
| Delete delta | `deletes/<uuid>.del` | tmp→fsync→rename | missing delta means "no deletes"; a stale delta is bounded by `created_lsn` |
| Segment set / generation | shard manifest | atomic manifest replace | highest valid generation wins; a newer generation whose segments are missing is refused, not guessed |
| `_seq_no` / `_primary_term` | manifest + WAL | durable counter | recomputed from manifest, never from memory |
| Snapshot artifact | `backup` repository | consistent capture + checksum | restore validates checksum and version |
| Capability matrix | `artifacts/` | generated, byte-checked in CI | regenerate; hand edit is a defect |
| Metrics | `observability` registry | in-process, scraped | counters reset on restart by design (documented) |

**Write path (single document)**:

```text
HTTP → authz → mapping validate → shard route (placement) → seq_no allocate
     → WAL append (durable, group commit) → ack to quorum
     → in-memory buffer → refresh (async) → segment → ArcSwap publish
```

**Recovery path**:

```text
open shard → read manifest → verify segment footers (CRC, version)
           → replay WAL from local_checkpoint (stop at truncated tail, warn)
           → rebuild in-memory buffer → publish generation → searchable
```

**Crash points asserted** (FR-OS-1711, R20): after WAL append before ack, after ack before refresh, during refresh, during flush, during merge, during snapshot, during transform checkpoint, during lifecycle step. Inc-1 covers the first four; Inc-5 covers the rest.

---

## 6. Identifier and naming rules

- **`_id`**: client-supplied (1–512 bytes, no control chars) or generated from a shard-local monotone counter + random suffix; uniqueness is per index, routing-consistent (FR-OS-316).
- **`_seq_no`**: `u64`, per shard, monotone, durable, never reused (DOC-2).
- **`_primary_term`**: `u64`, from the control-plane term at allocation; bumps on primary change.
- **Index UUID**: v4, immutable, used in the on-disk path so a rename never moves data.
- **Segment UUID**: v4, unique per segment file and its `.del`.
- **`feature_id`**: `OS-<domain>-<n>`, domain `D1`–`D14` from `discovery/audit.md` §1, unique across the matrix (FR-OS-010).
- **Test name**: `os_<domain>_<capability>_<case>`, stable, cited verbatim by a matrix row (FR-OS-1801).
- **Data stream backing index**: `.ds-<stream>-<generation:06>`; hidden, only expanded when `expand_wildcards` includes hidden (FR-OS-1012).

---

## 7. What this model forbids

1. A document stored only in `ContainerCatalog.rows`.
2. A second segment/log/metadata format.
3. A shard registry outside `placement`.
4. A second user/role store, or a second tenant object store.
5. A capability row without a resolving test/probe.
6. A `_source` reconstructed from indexed fields after `_source: false`.
7. A `doc_count` derived from one field when the aggregation scope is wider.
8. A score, metric or status that is constant or fabricated.
