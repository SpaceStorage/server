# Contract: Storage Layout, Merge, Retention, Rollups, and Snapshot

Normative for FR-030–FR-036, FR-050–FR-054, FR-118, FR-121 and R3–R6, R13, R15, R16. Content lives on the shared `003`/`013` storage path; this contract fixes the time-series arrangement inside it.

## 1. On-disk arrangement

```text
<storage.data_dir>/ns/<namespace>/<container-id>/
├── meta.json                       # definition + engine options (redundant, never authoritative)
├── wal/<seq>.wal                    # 013 segmented WAL; engine-tagged Put payloads
├── ts/<partition-id>/<level>-<seq>.part
├── idx/labels.idx                   # merged label-index snapshot
└── snapshots/<snapshot-id>/manifest.json + parts/…
```

Container directories are named by `ContainerId`, so a rename is a catalog-only operation (`003` §5). `meta.json` is forensic only; the controller catalog is authoritative.

## 2. Part format

A part is an immutable `SSB1`-headed block container (header fields exactly per `003` `contracts/storage-layout.md` §2: magic, format version, encoding id, codec id, uncompressed/payload lengths, crc32 over the pre-encryption payload, flags, and — when encrypted — algorithm id, key version, nonce). AEAD associated data is `container_id ‖ file_id ‖ block_index`, so a block cannot be replayed in another container or at another offset.

Part sections, in order:

| Section | Contents |
|---------|----------|
| header | `SSB1` + format/codec/encoding ids + lengths + crc + flags |
| data blocks | one block per series: timestamps column, one column per value field, value-kind side stream |
| label-index section | `(label,value) → roaring series-id bitmap` plus the forward dictionary for this part |
| bloom filter (optional) | series-id membership |
| sparse index | `[(series_id, block_offset)]`, ascending |
| footer | section offsets, counts, `min_ts`/`max_ts`, `series_range`, per-file checksum |

Pipeline order is fixed and not configurable: `encode(per field/data kind) → assemble → compress(per block) → encrypt(per block, AEAD) → store` (FR-035). A block records its encoding and codec, so a container may hold blocks of several codecs after a change (FR-042).

## 3. Encoding selection

| Column | Default | Alternatives |
|--------|---------|--------------|
| timestamps | `delta` (delta-of-delta) | `delta1`, `gorilla`, `plain` |
| f64 values | `gorilla` | `plain` |
| integer/bool values | `delta` / `rle` | `plain` |
| string values | `dictionary` | `plain`, `rle` |
| histogram values | `plain` (structured) | `dictionary` for repeated shapes |

The engine selects per block and records the choice; an encoding that does not cover the data kind is refused as a whole with the applicable list (`EncodingNotApplicable { encoding, data_kind, applicable }`, `003` codecs). `delta` keeps its `003` delta-of-delta meaning and `delta1` is additive. `dictionary` overflow falls back to `plain` for that block with the `dictionary-fallback` flag; writes are never refused for this reason.

## 4. Merge / compaction

- **Within a partition**: size-tiered merge at L0 (≥ N comparable parts) and levelled merge at L1+.
- **Across partitions**: not merged for pure time retention. A partition that is entirely out of retention is dropped (§6), never rewritten.
- **Mechanics**: pin the `arc-swap` manifest, read input parts, write new part(s) at the next level, fsync them, swap the manifest, then delete inputs. A crash before the swap leaves the old manifest authoritative; orphan parts are reaped on boot.
- **Properties**: idempotent and commutative for disjoint inputs (`merge(merge(a,b),c) == merge(a,b,c)`); deterministic under the dedup rule (§5); never resurrects a tombstoned time range.
- **Execution**: the bounded blocking pool. Tokio workers never run a merge (constitution II / FR-034).

## 5. Dedup and out-of-order

Every sample carries the WAL LSN as its **write ordinal**. For an equal `(series, ts)`:

| Rule | Winner |
|------|--------|
| `last_write_wins` (default) | highest ordinal |
| `first_write_wins` | lowest ordinal |
| `reject_newer` | the existing sample wins; the new write is refused `DuplicateSample` |

The same rule is applied at MemTable insert, WAL replay (LSN order) and merge (equal `(series, ts)` only). An out-of-order sample inside the configured window is accepted and later re-sorted by `(series, ts)` at merge; outside the window the configured policy refuses it with a named reason (FR-053). The out-of-order window never extends the retained horizon (FR-120).

## 6. Retention

- `retention_apply` drops **whole partitions** whose `end <= now - retention`; the drop is a WAL `RetentionDrop`, a directory removal, and a manifest swap.
- Surviving partitions are untouched: `rewritten_surviving_bytes == 0` for a pure time drop (FR-031/SC-004).
- Per-series TTL inside surviving partitions is a separate expiry pass that rewrites only the affected series blocks and stops returning expired rows (FR-054).
- The drop is observable: `db_ts_retention_dropped_partitions_total`, `db_ts_retention_dropped_bytes_total`, and the operation result counts.

## 7. Rollups

A declared `RollupRule` materializes ordinary samples in the **same container** with the source labels plus `resolution = <interval>` (default label name `resolution`). Because the label set differs, the series id differs and `(series, ts)` cannot collide with the raw series. The `resolution_label` name is **reserved on the time-series write path for every write surface**: a container whose schema declares it is refused at definition time, and an incoming series that already carries it is refused naming the reserved label with nothing stored (same single write choke point as the FR-120 bounds gate). The scheduled job processes only closed windows up to a per-rule watermark and is idempotent at `(series, ts, resolution)`; `downsample` forces one window on demand through the same path. Rollups are visible identically through every dialect because they are ordinary samples.

## 8. WAL payload and replay

- Records are written with `DriveWal::append_durable(container_id, stamp, WalRecordType::Put, payload, data_key)`. There is **no** `WalRecordType` enum change (precedent: `crates/vector/src/persistence.rs`).
- Payload: `TSW1` magic + `op` (`Append | Rollup | Tombstone | CleanTombstones | RetentionDrop | SnapshotMarker`) + `version` + body. The body is `serde`-encoded canonical args/samples.
- Replay is LSN-ordered, applies to the MemTable, re-applies tombstones/retention/rollups in ordinal order, flushes at threshold, and truncates the covered WAL prefix only after the new part is durable.
- A torn trailing record is skipped; an unknown magic/version is quarantined and never applied (`003` restore rules).
- Memory-mode containers make no durability claim (FR-083).

## 9. Tombstone and cleanup

`delete_series(matchers, through)` resolves matchers to series ids and WAL-records a tombstone `{series_ids, deleted_through, created_at, lsn}`. Every read hides samples with `ts <= deleted_through`; a later sample for the same series is returned. `clean_tombstones` rewrites/removes affected parts on the blocking pool, WAL-records `CleanTombstones`, and reports `reclaimed_bytes`. Cleanup never resurrects a hidden range (FR-121).

## 10. Snapshot artifact

`POST /api/v1/admin/tsdb/snapshot` writes `snapshots/<id>/manifest.json` referencing only `durable` parts plus the WAL high-water LSN, the container definition, the engine options and the label-index snapshot, and copies/hard-links the referenced part files. The point-in-time bound is the manifest swap plus WAL replay to the recorded LSN. The engine can open the artifact and read every series/sample back. It is explicitly **not** a Prometheus TSDB directory and **not** a remote block; serialization runs on the blocking pool and a partially merged part cannot appear (FR-121/SC-017).

## 11. Restore

```text
open manifest -> load durable parts -> replay WAL past the high-water LSN
  -> rebuild MemTable + label index -> ready
```

A missing/corrupt part quarantines that block and records the error; it never silently drops the container (`003` §6). Key-unresolvable content is `Unavailable{KeyUnresolvable}` with no plaintext access.

## 12. Crash-recovery guarantees

| Crash point | Result |
|-------------|--------|
| before WAL durable ack | write not acknowledged; not recovered |
| after WAL durable ack, before MemTable insert | replayed from WAL |
| during flush | new part is orphan; WAL replay rebuilds it |
| during merge | old manifest authoritative; orphans reaped |
| during retention drop | manifest either has the partition or not; never half |
| during rollup | watermark not advanced; window recomputed idempotently |
| during snapshot | artifact is `failed`/absent; live container unaffected |
