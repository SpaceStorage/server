# Contract — Persistence v1

**Feature**: `specs/023-opensearch` | **Consumers**: `crates/search/src/store/*`, `crates/storage/src/wal`, `crates/backup`, conformance `opensearch_durability`, `os_crash` | **Decision**: R15, R20, AD-15

The search layer persists **through** the existing durability subsystem. It adds a document envelope, a manifest and a delete delta; it does not add a log format, an fsync path or a second storage engine.

---

## 1. On-disk layout

```text
<storage.data_dir>/ns/<namespace>/<container-id>/
├── search/
│   └── <index-uuid>/
│       ├── meta.json                       # index metadata mirror (recovery aid; catalog is truth)
│       ├── <shard:05>/
│       │   ├── manifest.json               # §2, the shard's authoritative state
│       │   ├── manifest.json.tmp           # never read
│       │   ├── seg/<segment-uuid>.seg      # SGF1 over SSB1 (contracts/segment-format-v1.md)
│       │   ├── seg/<segment-uuid>.seg.tmp  # uncommitted output; reaped
│       │   ├── deletes/<segment-uuid>.del  # roaring delete delta (§4)
│       │   └── wal/<lsn:020>.wal           # storage::wal segment
│       └── ...
└── wal/                                    # container-level WAL, if the storage layer places it here
```

- `index-uuid` is used in the path, never the index name, so a rename never moves data.
- File names are fixed-width where they sort (`<shard:05>`, `<lsn:020>`), so a directory listing is already ordered.
- `meta.json` is a recovery aid only; the catalog row + control plane is the source of truth (data-model G-5). A mismatch between `meta.json` and the catalog is resolved in favour of the catalog, and the shard is marked `needs_reindex` if the mapping generation disagrees.

### 1.1 Index metadata durability

Index metadata (`settings`, `mappings`, `aliases`) is **catalog state, never a search index** (FR-OS-004), and it is durable through the existing hooks:

- create, mapping/settings update and alias mutation call `ContainerCatalog::put` with the serialized metadata body; the catalog's durable hooks (`ContainerCatalog::set_durable_hooks`, `crates/types/src/catalog.rs:220`) persist the row on `Persistent`/`Hybrid` containers exactly as for any other container row — no search-specific fsync path and no second metadata store.
- delete removes the row through `ContainerCatalog::delete_row` (and `drop_container` for the index container itself); an index deleted without its row is a recovery error, not a silent recreate.
- startup reads the rows back **before** any shard is opened, so `GET /{index}` after a restart returns the same `settings`/`mappings`/`aliases`; `meta.json` (§1) is never used to overwrite a row, only to detect a generation mismatch.
- A `Memory` container reports metadata as `volatile` (§9) rather than durable.
- The durable write runs inside the blocking seam (§5), so a catalog fsync never lands on a Tokio worker.

---

## 2. Shard manifest

`manifest.json`, UTF-8, one object, replaced atomically (tmp → fsync → rename → fsync dir):

```json
{
  "format": 1,
  "index_uuid": "…",
  "shard_id": 0,
  "generation": 42,
  "local_checkpoint": 1048576,
  "global_checkpoint": 1048570,
  "primary_term": 3,
  "translog_generation": 7,
  "segments": [
    {"uuid":"…","doc_count":120000,"max_doc":120000,"bytes":91234567,
     "level":2,"created_lsn":1048000,"deletes":"deletes/….del"}
  ],
  "state": "active"
}
```

Rules:

- `generation` is monotone; a manifest whose `generation` is lower than the one in memory is ignored.
- A segment listed but missing on disk → `SegmentError::MissingSegment`, the shard is `red`, and the failure is reported; the manifest is **not** silently rewritten.
- A segment on disk but not listed → orphan, reaped after the manifest has been durable for one full refresh cycle.
- `local_checkpoint` only advances after the WAL record is durable; `global_checkpoint` only after apply.
- `primary_term` changes on primary promotion and is recorded with the transition in the WAL as a `TxnMarker`.
- The manifest never contains a mapping or settings body; those are catalog state.

---

## 3. Translog (`storage::wal`)

### 3.1 Record mapping

| Search operation | `WalRecordType` | Payload |
|---|---|---|
| index / create / update | `Put = 1` | `SearchTxn` (§3.2), source present for index/create/update-with-doc |
| delete | `Delete = 2` | `SearchTxn`, no source |
| refresh / flush / merge / rollover checkpoint | `TxnMarker = 3` | `SearchMarker` (§3.3) |

The `container` field of the WAL record is the **index UUID**; the `payload_len`/`payload` framing, `crc32`, `lsn`, `stamp`, group commit (default 2 ms / 1 MiB) and fsync-on-blocking-pool are inherited unchanged from `crates/storage/src/wal/record.rs`. No new record type is introduced.

### 3.2 `SearchTxn` payload

```text
magic          [4]  "OSX1"
version        u16  = 1
op             u8   1=Index 2=Create 3=Update 4=Delete
flags          u16  bit0 HAS_SOURCE, bit1 HAS_ROUTING, bit2 HAS_IF_SEQ, bit3 HAS_PIPELINE
seq_no         u64
primary_term   u64
version_field  u64
mapping_gen    u64
doc_id_len     u16
doc_id         [doc_id_len] UTF-8
routing_len    u16
routing        [routing_len] UTF-8        (absent when !HAS_ROUTING)
if_seq_no      u64                         (absent when !HAS_IF_SEQ)
if_primary_term u64                        (absent when !HAS_IF_SEQ)
source_len     u32
source         [source_len] bytes          (absent when op = Delete)
```

- The source is stored **verbatim** as the client sent it (after ingest transforms, if any), so `_source` round-trips byte-for-byte.
- `mapping_gen` is the index mapping generation at write time; replay against a newer generation re-validates the document and, on failure, records a `mapper_parsing_exception` in the recovery report rather than dropping the document silently.
- A truncated or CRC-invalid record stops replay at the previous record; the tail is reported as `recovered_truncated_tail` with the last good `lsn`. No panic, no partial apply.

### 3.3 `SearchMarker` payload

```text
magic          [4]  "OSM1"
version        u16  = 1
marker         u8   1=Refresh 2=Flush 3=Merge 4=Rollover 5=PrimaryPromotion
generation     u64
seq_no_high    u64
segment_count  u32
segment_uuids  [ [16] ; segment_count ]
```

A `Flush` marker is the durable translog checkpoint: replay starts **after** the marker's `seq_no_high`. A `Merge` marker records the input segment UUIDs so a crash mid-merge can be resolved by keeping the pre-merge generation and reaping the partial output.

### 3.4 Durability

- `append_durable` / `append_durable_blocking` from `crates/storage` is the only ack path.
- `SyncMode` comes from the container/storage config (`Fdatasync` default, `Fsync` optional, `None` only for an explicitly volatile container, reported as weaker).
- AEAD: `MaybeEncrypt` uses the per-container key with AAD `drive_id ‖ lsn ‖ container_id`; the search layer never sees the key or the nonce.
- A write ack that counts toward quorum waits for the `013` durable contract; an in-memory-only ack is reported as weaker (FR-OS-317).

---

## 4. Delete delta

`deletes/<segment-uuid>.del` is a serialized `roaring` bitmap written tmp→fsync→rename. It is created on first delete against a segment and replaced on each subsequent delete batch.

- Effective liveness = `LIVE` (base) `AND NOT` delta.
- A delta with no matching segment is an orphan and is reaped.
- A delta whose serialized bytes fail to parse is `SegmentError::DeleteDeltaCorrupt`; the shard is red rather than serving deleted docs.
- `_forcemerge` and tiered merge bake the delta into a new segment and drop the `.del`.
- The delta file is **not** a second log: it carries no document data and is reconstructible from the WAL by replaying deletes.

---

## 5. Write, refresh, flush, merge

```text
write:
  authz → mapping validate → route → seq_no allocate
  → WAL append (durable) → ack (quorum)
  → in-memory buffer insert
  → refresh (async or on ?refresh) → SegmentWriter → publish ArcSwap

flush:
  fsync every segment referenced by the current generation
  → write Flush TxnMarker with seq_no_high
  → replace manifest with new local_checkpoint
  → drop WAL segments older than the checkpoint

merge:
  select inputs by policy (R6)
  → merge to seg/<new>.seg.tmp → fsync → rename
  → write Merge marker
  → publish new generation → replace manifest → drop inputs + deltas
```

- `refresh` never invalidates a live searcher; the old `Arc<SegmentSet>` stays alive until the last request holding it finishes (FR-OS-1709).
- **Every fsync, mmap open, large block IO, flush, merge, snapshot and catalog durable write goes through `crates/search/src/store/blocking.rs`** — one `run_blocking`/`ExecContext`/`SeamLog` seam matching `crates/storage`'s `run_blocking` and `crates/timeseries`'s `offload`. No module calls `std::fs` directly. A test (`crates/search/tests/off_worker.rs`, T030a/T030b) asserts that no such call runs on a Tokio worker: every observation is `ExecContext::OffWorker`, and an inline `std::fs` call on the request path fails by name. Phase 5 (T117) hardens this seam; it never introduces it.
- No blocking call may be acquired inside a `parking_lot` guard held across `.await`; the seam returns owned data, never a guard.
- `index.refresh_interval` (default `1s`, `-1` disables) schedules a refresh; `?refresh=true|wait_for` forces visibility before the response returns.

---

## 6. Recovery

Order at shard open:

1. Read `manifest.json`; a missing manifest on an existing directory → `ManifestMissing`, shard red, no guessing.
2. Verify every listed segment: `SGF1` magic, version, CRC, section/field consistency, `LIVE` shape.
3. Load delete deltas; a missing delta means "no deletes"; a corrupt delta is a hard failure (§4).
4. Replay WAL from `local_checkpoint + 1`, stopping at the last complete CRC-valid record.
5. Re-validate each replayed document against the current mapping; record failures in the recovery report.
6. Rebuild the in-memory buffer, publish generation, mark `active`.
7. Reap orphan `.tmp`, orphan segments, orphan deltas, and WAL segments older than the checkpoint.

Concurrent shard opening is required (FR-OS-1717); opening does not fsync the whole data dir on a worker.

**Recovery report** (exposed by `_recovery` and logged):

```json
{"shard":0,"state":"active","recovered_records":1234,"truncated_tail":false,
 "mapping_failures":[],"duration_ms":312}
```

---

## 7. Crash points

| Point | What must hold after restart | Covered by |
|---|---|---|
| after WAL append, before ack | record may or may not be visible; if visible, it is complete | Inc-1 unit |
| after ack, before refresh | doc is in WAL and searchable after replay, with the **same** `_seq_no`, `_primary_term` and `_version` (not merely monotone) | Inc-1 unit + `OS_CRASH_E2E` |
| during refresh | either the old generation or the new one; never a half-written segment | Inc-1 unit |
| during flush | checkpoint is before or after the flush, never a skip | Inc-1 unit |
| index metadata (create/update/delete) | the catalog row is present or absent as one unit; `GET /{index}` after restart matches what was acknowledged | Inc-1 unit (`index_metadata_restart`) |
| during merge | pre-merge generation intact; partial output reaped | Inc-5 |
| during snapshot | snapshot is complete or absent; never partial-success | Inc-5 |
| during transform checkpoint | resume from the last durable checkpoint; no duplicate destination doc | Inc-11 |
| during lifecycle step | action applied once; `_explain` shows the real state | Inc-8 |

Inc-1 asserts the first four in `crates/search/tests/wal_replay.rs` and the daemon-level first two through `OS_CRASH_E2E=1`. The remaining rows are matrix `partial` until their increment lands; the limitation is stated in the row's `limitations`, not hidden (R20).

---

## 8. Snapshot and backup

- A snapshot is a **consistent capture** of the segments and metadata in the current generation, plus the manifest and the mapping/settings, written through `crates/backup` into the configured repository.
- Content is checksummed; a restore verifies checksum and `SGF1` version before publishing.
- `indices`, `rename_pattern`/`rename_replacement`, `include_global_state`, `partial`, `wait_for_completion` are honoured; `_recovery` reports real stages and byte/file progress.
- A foreign Lucene/OpenSearch snapshot layout is refused naming it; migration is `_reindex` from a reachable source (FR-OS-1906).
- S3 may be a repository backend through the native backup path; the S3 protocol handler is not modified.

---

## 9. Tenancy, encryption, quotas

- The path includes the namespace; a shard never reads another namespace's directory.
- Segment blocks and stored `_source` pass through the per-container AEAD pipeline; the key resolves through `014` `KeyAuthority` and never appears in a manifest, a log or a response.
- Disk quotas and index/shard ceilings are enforced as named rejections (`007`/`015`/FR-OS-1720), not as a generic `500`.
- A container in memory mode (no durable storage) reports its shard state as `volatile`; an ack that counted toward quorum is not claimed durable.

---

## 10. Refusals

| Condition | Error | Effect |
|---|---|---|
| manifest missing | `manifest_missing` | shard red; `_cluster/health` red |
| segment missing | `segment_missing` | shard red |
| segment version ≠ 1 | `unsupported_segment_version` | shard red; recovery path in `reason` |
| footer/block CRC | `footer_checksum_failed` / `block_checksum_failed` | shard red |
| delete delta corrupt | `delete_delta_corrupt` | shard red |
| WAL record CRC | stop replay, `recovered_truncated_tail` | shard active with a warning |
| mapping mismatch on replay | `mapper_parsing_exception` per doc | doc skipped + reported, shard active |
| `number_of_shards` > 1 (Increment 1) | `illegal_argument_exception` | `400`; index not created, no shard directory written |
| write over disk quota | `cluster_block_exception` | `429` |
| write on read-only block | `cluster_block_exception` | `403` |
