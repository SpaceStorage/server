# Data Model — Native ClickHouse-Compatible Analytical Database (W1)

**Feature**: `specs/025-clickhouse-analytics` | **Phase 1** | **Date**: 2026-12-03

This document is normative for W1 and the seam for W2–W7. It covers only the entities W1 creates
and reads; entities that exist in `003`/`013`/`006` are referenced, not redefined. The byte layout is
in [`contracts/part-format.md`](contracts/part-format.md); the crash state machine is in
[`contracts/manifest-and-recovery.md`](contracts/manifest-and-recovery.md).

## 1. Entity map

```text
Tenant namespace (007)
└── Database (a logical name inside one namespace; no separate durable object in W1)
    └── Table descriptor          ColumnarTableInfo        (catalog + WAL kind 2)
        ├── Column               ColumnDef                (schema, immutable in W1)
        ├── Partition            PartitionId              (derived from partition_by)
        │   └── Part             PartMeta + CLP1 file       (immutable once durable)
        │       ├── Granule      GranuleMeta                (row range + marks)
        │       │   ├── Mark     Mark                       (offset, sizes per column)
        │       │   ├── KeyTuple SparseKeyIndex entry       (ORDER BY prefix)
        │       │   └── Summary  ColumnSummary              (min/max per column)
        │       └── Footer       PartFooter                 (index, marks, checksums)
        ├── Memtable             MemTable                    (durable blocks not yet in a part)
        └── Manifest             Manifest                   (CLM1, generation, active parts)

Insert request
└── InsertBlock (one per parsed block)  CCP1 kind 1        (WAL record → memtable → part)

Merge
└── MergeJob → MergeCommit (CCP1 kind 4) → new Part → Manifest generation
```

Vocabulary: `CCP1` is the columnar WAL envelope carried inside `WalRecordType::Put` (`version`,
`kind`, `table_id`, `lsn`, body); `CLP1`/`CLF1` are the part and footer magics, `CLM1` the manifest
magic.

## 2. Entities and fields

### 2.1 `ColumnarTableInfo` (table descriptor)

Persisted in the catalog (`ContainerCatalog`) and duplicated in the `CreateTable` WAL record so
replay does not depend on a catalog write having won.

| Field | Type | Invariant |
|---|---|---|
| `table_id` | `Uuid` | stable for the table's life; part/WAL AEAD AAD binds it |
| `namespace` | `String` | the `007` tenant namespace; never a SQL `database` |
| `database` | `String` | logical database name; W1 has no separate database object |
| `name` | `String` | table name, case-sensitive, resolved by exact match |
| `engine` | `String` | exactly `"MergeTree"` in W1 |
| `columns` | `Vec<ColumnDef>` | non-empty; unique names (case-sensitive); order is the on-disk ordinal |
| `order_by` | `Vec<String>` | non-empty; each entry names a non-`Float64` column; defines the sparse key |
| `primary_key` | `Vec<String>` | W1: equals `order_by` (explicit `PRIMARY KEY` must be a prefix of it); also no `Float64` |
| `partition_by` | `PartitionSpec` | `None`, `ToYYYYMM(col)`, `ToYYYYMMDD(col)`; `col` must be `Date`/`DateTime` |
| `schema_version` | `u64` | starts at 1; bumped only by an additive `ALTER` (W3) |
| `index_granularity` | `u32` | `> 0`; default 8192; fixed for a table's life in W1 |
| `settings` | `BTreeMap<String, String>` | validated at DDL; unknown key → `36` |
| `create_query` | `String` | canonical text for `system.tables.create_table_query` |

### 2.2 `ColumnDef`

| Field | Type | Invariant |
|---|---|---|
| `name` | `String` | unique within the table |
| `ordinal` | `u16` | equal to its index in `columns`; never reused |
| `domain` | `ValueDomain` | one of the 13 W1 domains (below) |
| `nullable` | `bool` | always `false` in W1; `Nullable(...)` refuses `48` |
| `default` | `Option<DefaultExpr>` | W1: literal only; `None` means "must be supplied" |
| `comment` | `Option<String>` | metadata only |

W1 domains and their report names (`system.columns.type`):

| Domain | ClickHouse name | Bytes in Native |
|---|---|---|
| `Uint8` | `UInt8` | 1 |
| `Uint16` | `UInt16` | 2 |
| `Uint32` | `UInt32` | 4 |
| `Uint64` | `UInt64` | 8 |
| `Int8` | `Int8` | 1 |
| `Int16` | `Int16` | 2 |
| `Int32` | `Int32` | 4 |
| `Int64` | `Int64` | 8 |
| `Float64` | `Float64` | 8 |
| `Utf8` | `String` | varint + bytes |
| `FixedString { len }` | `FixedString(N)` | N bytes, zero-padded on write |
| `Date` | `Date` | 2 (days since 1970-01-01) |
| `DateTime` | `DateTime` | 4 (seconds since epoch, UTC) |

`Timestamp`/`Uuid`/`Bool` are existing domains but **not** W1 column types; `chsql` refuses them by
name so no writer has to guess an encoding.

### 2.3 `InsertBlock`

| Field | Type | Invariant |
|---|---|---|
| `block_seq` | `u64` | monotonic per table, allocated under the table lock; gap-free not required |
| `table_id` | `Uuid` | matches the record's `container_id` |
| `row_count` | `u32` | `1..=index_granularity` in W1 (`INSERT` splits larger input) |
| `columns` | `Vec<BlockColumn>` | one per table column, in ordinal order |
| `command_id` | `Uuid` | v7; identifies the client request/retry (dedup is W4) |
| `lsn` | `u64` | assigned by `DriveWal`; the visibility watermark uses it |

`BlockColumn { column_id: u16, domain: ValueDomain, plain: Vec<u8> }` — the plain encoding is the
same order-preserving form as the part (contract §4), so recovery and part writing share one codec.

### 2.4 `Part` and `PartMeta`

| Field | Type | Invariant |
|---|---|---|
| `part_name` | `String` | `"<partition_id>/<level>-<seq>.part"`; unique per table |
| `table_id` | `Uuid` | matches the descriptor |
| `partition_id` | `String` | `""` when unpartitioned; otherwise the `YYYYMM`/`YYYYMMDD` text |
| `level` | `u8` | `0` for an insert flush, `1+` for merges |
| `seq` | `u64` | allocated by the manifest; monotonic per `(partition, level)` |
| `rows` | `u64` | sum of granule rows |
| `bytes` | `u64` | on-disk file length |
| `min_key` / `max_key` | `Option<Vec<u8>>` | key tuples in encoded order; `None` only for an empty part (never written) |
| `min_ts` / `max_ts` | `Option<i64>` | derived from the partition column if it is `Date`/`DateTime`; used for partition pruning |
| `flushed_lsn` | `u64` | highest WAL lsn fully represented by this part |
| `footer_crc32` | `u32` | CRC over the footer body; mismatch quarantines the part |
| `state` | `PartState` | `Writing → Durable → Obsolete` |
| `granules` | `Vec<GranuleMeta>` | at least one for a non-empty part |

`GranuleMeta { first_row: u64, rows: u32, data_offset: u64, marks: Vec<Mark>, key: KeyTuple,
summaries: Vec<ColumnSummary> }`.

`Mark { column: u16, offset: u64, compressed_len: u32, uncompressed_len: u32 }`.

`ColumnSummary { present: bool, min: Vec<u8>, max: Vec<u8> }` — `present = false` disables pruning
(never prunes away).

### 2.5 `Manifest`

| Field | Type | Invariant |
|---|---|---|
| `magic` / `version` | `CLM1` / `u16` | version 1; newer is refused, never guessed |
| `generation` | `u64` | strictly increasing; every publication is `gen + 1` |
| `table_id` | `Uuid` | matches the descriptor |
| `schema_version` | `u64` | must equal the descriptor's; a mismatch is a recovery error |
| `next_part_seq` | `u64` | monotonic; never reused even after a drop |
| `next_block_seq` | `u64` | monotonic; never reused |
| `flushed_lsn` | `u64` | highest lsn covered by any active part |
| `parts` | `Vec<PartMeta>` | only `Durable`; sorted by `(partition_id, level, seq)` |
| `crc32` | `u32` | over the body; mismatch quarantines the manifest generation |

`Manifest` is a pure value. The live object is `ArcSwap<ManifestSnapshot>` where
`ManifestSnapshot { manifest: Arc<Manifest>, parts: Arc<Vec<Arc<Part>>> }`; a reader pins one
snapshot for the whole query.

### 2.6 `MemTable` (per table)

| Field | Type | Invariant |
|---|---|---|
| `blocks` | `BTreeMap<u64, MemBlock>` | keyed by `block_seq`; each carries `lsn`, rows, decoded columns |
| `bytes` | `u64` | sum of decoded sizes; never exceeds `max_memtable_bytes` without refusing `241` |
| `flushed_lsn` | `u64` | equals the parent manifest's; advanced only after a part is published |
| `state` | `MemState` | `Accumulating → Flushing → Accumulating` |

`flush` drains blocks with `lsn <= target_lsn` into one L0 part, so a concurrent insert is never
lost or included twice. Memory is accounted before WAL append; a block that cannot fit is refused
`241` **before** it becomes durable.

Partial `INSERT`: if a later block fails, every block already at `D1` stays in the memtable (and
later in its own part) while the statement returns the failed remainder's error; the failed block is
never admitted, so no `block_seq`/`lsn` describes it. The full choice, and what `system.query_log`
(refused `48` in W1) and the HTTP summary report for such a statement, are in
`contracts/manifest-and-recovery.md` §3.1.1.

### 2.7 `Partition`

| Field | Type | Invariant |
|---|---|---|
| `id` | `String` | `""` (none) or the partition function's text (`YYYYMM`, `YYYYMMDD`) |
| `start` / `end` | `i64` | half-open UTC range used by pruning; derived from `id` |
| `parts` | derived from manifest | never stored separately |

A partition is not a durable object in W1: dropping a table removes its directory; dropping a
partition is W2.

### 2.8 `MergeJob` and `MergeCommit`

`MergeJob { job_id: Uuid, table_id, partition_id, input_parts: Vec<String>, output_level: u8,
output_seq: u64, output_part: String }`.

`MergeCommit { job_id, output_part, input_parts, rows, min_key, max_key, footer_crc32,
flushed_lsn }` is the WAL body (kind 4). A commit whose output file is missing or whose footer CRC
differs is ignored at recovery; the job is then re-planned from the still-active inputs.

### 2.9 `ReadSnapshot`

| Field | Type | Invariant |
|---|---|---|
| `manifest_generation` | `u64` | pinned; the part set cannot change under the reader |
| `parts` | `Arc<Vec<Arc<Part>>>` | active only |
| `mem_blocks` | `Vec<MemBlock>` | `lsn > flushed_lsn`, ordered by `block_seq` |
| `read_consistency` | `ReadConsistency` | `Local` in W1; `Quorum` satisfied by the single replica, `CurrentReplica` equal to `Local` |

A snapshot is built once per statement; every operator reads it. It is dropped at statement end,
releasing pinned parts. Deleting an obsolete part is deferred while any snapshot pins it (Arc
refcount), which is how a reader never sees a torn file.

## 3. Invariants

1. **Durability before visibility**: no `MemBlock` is visible, and no ack is emitted, before its
   WAL lsn is durable (FR-CH-071/072).
2. **Part immutability**: a `Durable` part's bytes never change; merge/rewrite produces a new part
   (FR-CH-064).
3. **Single publication point**: a reader sees manifest generation `N` or `N+1`, never a mixture
   (FR-CH-070). The only swap is `ArcSwap::store`.
4. **Watermark monotonicity**: `flushed_lsn` never decreases across generations; a manifest with a
   lower value than the current one is refused at load.
5. **Key order**: rows in a part are sorted by `ORDER BY` tuple; a granule's `key` is the first
   row's tuple; `key_index` is strictly increasing (duplicates are allowed only across granules,
   never inside the index array).
6. **Name stability**: `part_name` is unique and never reused; `next_part_seq` is persisted.
7. **Tenant isolation**: every path from `(namespace, database, table)` to a directory is
   validated; a descriptor from another namespace is indistinguishable from "not found" (`60`).
8. **Bounded memory**: memtable, sort buffer, format buffer, merge fan-in and replication queue all
   have a configured cap; exceeding it refuses, never grows silently (NFR-CH-003).
9. **No untyped column**: a column's `ValueDomain` is the only encoder selector; a part block whose
   domain tag disagrees with the descriptor is quarantined, not coerced.

## 4. State transitions

### 4.1 Part

| From | Event | To | Side effect |
|---|---|---|---|
| — | flush/merge output file written + fsynced | `Writing` (on disk, unreferenced) | none; crash → orphan reap |
| `Writing` | `MergeCommit` durable (merge) or manifest publish (flush) | `Durable` | referenced by manifest generation `N+1` |
| `Durable` | merge/retention replaces it, new manifest published | `Obsolete` | file delete attempted; failure → orphan reaper |
| `Obsolete` | file deleted | (gone) | none |

A flush part has no separate commit record: the manifest publication itself is the commit, because
the insert records are already durable and the part is a pure cache of them. A merge part **does**
need `MergeCommit`, because its inputs may be deleted and the output is not a cache of a single
insert record.

### 4.2 MemTable

| From | Event | To | Guard |
|---|---|---|---|
| `Accumulating` | block durable + inserted | `Accumulating` | bytes ≤ cap |
| `Accumulating` | size (`max_memtable`/`max_memtable_blocks`) or age (`flush_interval`, default 1s) trigger | `Flushing` | one flusher wins a compare-and-swap |
| `Flushing` | part durable + manifest published | `Accumulating` | `flushed_lsn` advanced; drained blocks dropped |
| `Flushing` | crash | (rebuilt) | WAL replay restores blocks > manifest `flushed_lsn` |

Both the size and age triggers are owned by the same bounded scheduler that runs merges; a table has
at most one flusher and one merge job in flight.

### 4.3 Table

| From | Event | To | Side effect |
|---|---|---|---|
| — | `CREATE TABLE` | `Active` | descriptor in catalog; kind-2 WAL record durable before ack |
| `Active` | `DROP TABLE` | `Dropped` | kind-3 record durable; manifest/parts removed; readers of older generations finish |
| `Dropped` | `CREATE TABLE` same name | `Active` (new `table_id`) | old directory is unreachable; no id reuse |

### 4.4 Merge job

`Planned → Running → Committed → Published → InputsDeleted`, with `Failed → Planned` on retry.
Cancellation is allowed in `Planned`/`Running`; it deletes the partial output and leaves inputs
untouched. A crash after `Committed` but before `Published` is completed by recovery from the
`MergeCommit` record.

## 5. On-disk layout

```text
<storage_data_dir>/columnar_wal/                 # DriveWal drive path (R15)
└── wal/                                         # 013 segment files, drive_id = "columnar"

<storage_data_dir>/columnar/                     # Q3 table data root
└── <namespace>/<database>/<table>/
    ├── manifest                                 # CLM1, tmp+rename
    ├── <partition_id>/<level>-<seq>.part        # CLP1
    ├── <partition_id>/<level>-<seq>.part.orphan # reap candidate after a failed publish
    └── quarantine/<part_name>.<crc>             # checksum/format mismatch
```

Directory names are escaped (`%2F`, `%00`, `%2E%2E`) so a tenant/database/table name cannot escape
its root; the escaping is reversible and asserted by a conformance case.

## 6. Durability points

| # | Point | What is durable | Ack allowed after |
|---|---|---|---|
| D1 | `flush_pending` returns | N `InsertBlock` records (`fdatasync`) | yes, per block whose record is durable (group flush) |
| D2 | part file fsync | immutable part bytes | no (not yet visible) |
| D3 | manifest tmp+rename+dir fsync | new generation | yes for the flush operation |
| D4 | `MergeCommit` record durable | merge intent + output checksum | no |
| D5 | manifest after merge | merged part active, inputs obsolete | yes for the merge operation |
| D6 | `CreateTable`/`DropTable` record durable | descriptor/tombstone | yes for the DDL |
| D7 | `append_definition` (`013` hook) | catalog restore hint | DDL ack also requires D6 |

`D7` is redundant with `D6` by design: `definitions.jsonl` restores the container shell, the WAL
restores the columnar descriptor. Neither alone is trusted.

## 7. Recovery actions

| Observed at boot | Meaning | Action |
|---|---|---|
| WAL record `InsertBlock`, lsn > manifest `flushed_lsn` | acknowledged block not yet in a part | decode, validate `table_id`/`schema_version`, insert into memtable in lsn order |
| duplicate `block_seq` in WAL | impossible under one writer; a second writer is a bug | keep the lower lsn, quarantine the duplicate, report it |
| `CreateTable` record with no catalog entry | crash after WAL, before catalog write | recreate the descriptor from the record |
| catalog entry with no `CreateTable` record | crash before WAL (not ackable) | drop the entry; it was never visible |
| `DropTable` record | table dropped | ensure the directory is removed; ignore later records |
| `MergeCommit` with missing/CRC-mismatched output | crash after commit, output lost | discard commit, re-plan from inputs |
| `MergeCommit` with valid output, manifest older | crash between commit and publish | publish a new generation with the merged part, drop inputs |
| part file with bad footer CRC / magic / version | corrupt or truncated | move to `quarantine/`, remove from manifest, continue replay from WAL |
| `*.part` not referenced by any generation and not newer than the last commit | orphan (pre-publish crash) | delete |
| manifest missing, parts present | not a valid state (manifest is written before parts are visible) | move parts to `quarantine/orphan-<gen>/`, rebuild from WAL |
| manifest `flushed_lsn` lower than a part's | torn write | take the max part `flushed_lsn`, publish a repaired generation |
| schema version mismatch between descriptor and part | mixed upgrade | quarantine the part; refuse the table read with a named error (W7 upgrade path) |

Recovery runs before the node is `Ready` (`crates/node/src/lifecycle.rs:84-180` is the precedent),
and it never acks or serves a request.

## 8. Versioning

| Artifact | Version field | Compatibility rule |
|---|---|---|
| `CLP1` part | `format_version: u16` = 1 | newer refused, never guessed; `CLF1` footer version independent |
| `CLM1` manifest | `version: u16` = 1 | newer refused; missing → rebuild from WAL if possible |
| `CCP1` WAL payload | `version: u16` = 1 | newer record → quarantine, refuse table start |
| relational IR | `ir_version: u16` = 1 | mismatch between planner and executor is `60`/`1000`, never reinterpreted |
| system table schema | implicit by W1 | adding a column is additive; renaming/removing needs a profile bump |
| config block | strict parser | unknown key refused; removed key refused with a migration hint |

There is no in-place upgrade in W1: every durable artifact either parses at version 1 or is
quarantined with a named reason. W7 owns cross-version migration.
