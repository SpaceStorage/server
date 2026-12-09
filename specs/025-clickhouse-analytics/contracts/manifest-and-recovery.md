# Contract — `CLM1` manifest, publication, and crash recovery

**Feature**: `specs/025-clickhouse-analytics` | **W1** | **Date**: 2026-12-03
**Owner**: `crates/columnar/src/{manifest,recovery,memtable}.rs`
**Normative for**: FR-CH-070–075, FR-CH-087, FR-CH-090, Q3/Q4.

## 1. Purpose

The manifest is the **only** authority on which parts are visible. A part file existing on disk
means nothing; only a manifest generation that lists it with a matching checksum makes it readable.
This is what turns "write file then update metadata" into an atomic publish without a second
consensus system.

The manifest is a pure value. The live state is:

```rust
pub struct ManifestSnapshot {
    pub manifest: Arc<Manifest>,       // generation N
    pub parts: Arc<Vec<Arc<Part>>>,    // resolved, immutable part handles
}
// live: ArcSwap<ManifestSnapshot>
```

A reader pins one `Arc<ManifestSnapshot>` for the whole statement. A writer builds generation
`N+1` from `N`, writes it, then `ArcSwap::store`. There is no in-place mutation and no reader lock.

## 2. `CLM1` byte layout

Little-endian. `strings` are `len u16 | bytes`.

```text
magic              [u8;4]  = "CLM1"
version            u16     = 1
flags              u16     = 0 (reserved)
generation         u64     = strictly increasing, starts at 1
table_id           [u8;16]
schema_version     u64
next_part_seq      u64
next_block_seq     u64
flushed_lsn        u64
part_count         u32
parts              part_count * PartEntry
crc32              u32     // over every preceding byte
```

`PartEntry`:

| Field | Type | Meaning |
|---|---|---|
| `part_name` | string | relative path `<partition_id>/<level>-<seq>.part` |
| `partition_id` | string | `""` or `YYYYMM`/`YYYYMMDD` |
| `level` | `u8` | |
| `seq` | `u64` | |
| `rows` | `u64` | |
| `bytes` | `u64` | file length |
| `min_key_len` | `u32` + bytes | encoded per part-format §5 |
| `max_key_len` | `u32` + bytes | |
| `min_ts` | `i64` (`i64::MIN` = none) | partition column lower bound |
| `max_ts` | `i64` (`i64::MAX` = none) | partition column upper bound |
| `flushed_lsn` | `u64` | highest lsn covered |
| `footer_crc32` | `u32` | copied from the part footer |

`parts` is sorted by `(partition_id, level, seq)`. The manifest carries no free-form JSON, no
timestamps of its own and no host names: those belong in `system.parts` (derived) or the WAL.

### 2.1 Validation at load

1. `magic`, `version`, `crc32`. A newer version is refused with a named error; a CRC mismatch
   quarantines this file (`.manifest.bad-<gen>`) and recovery falls back to WAL replay.
2. `generation >= 1`, `part_count` fits the remaining bytes, every string length fits.
3. No duplicate `(partition_id, level, seq)` and no duplicate `part_name`.
4. `schema_version == descriptor.schema_version`; otherwise the table is refused with a named
   schema-mismatch error (W7 upgrade path).
5. `flushed_lsn >= max(part.flushed_lsn)`; a lower value is a torn write and is repaired (§6.3).
6. `next_part_seq > max(seq)`, `next_block_seq` monotonic (cannot be validated against parts; the
   WAL check in §5 covers it).

## 3. Publication protocol

### 3.1 Flush (insert path)

```text
A. encode L0 part file at <partition>/0-<seq>.part.tmp
B. fsync file
C. rename .tmp -> .part
D. fsync directory
E. manifest' = manifest with part added, next_part_seq+1,
                flushed_lsn = max(part.flushed_lsn)
F. write manifest.tmp, fsync, rename -> manifest, fsync directory
G. ArcSwap::store(snapshot(manifest', parts'))
H. drop the flushed memtable blocks
I. client ack (the insert records were already durable in step 0)
```

Ordering that matters:

- **B/C/D before F**: a manifest must never reference bytes that are not on disk.
- **F before G**: a reader can only see a part after the durable manifest names it.
- **G before H**: dropping memtable blocks before readers see the part would lose rows for a
  snapshot taken between E and G.
- **Step 0** (WAL `fdatasync` of the insert records) happened before the whole sequence; the part is
  a cache of durable WAL rows, so a crash anywhere in A–H is recoverable by replay.

### 3.1.1 Partial `INSERT` (documented durability choice)

An `INSERT` is parsed into blocks, and each block is one WAL `InsertBlock` record (`D1`). Blocks
are appended in statement order. If block *k* fails — parse/type validation, admission, or client
cancellation — then:

- blocks `1..k-1` were already `fdatasync`ed and inserted into the memtable: they stay durable and
  become visible as their own parts (the §5 replay rules apply unchanged);
- block *k* was never admitted to the WAL, so a failed block never leaves a partially visible block
  (FR-CH-074 per-block atomicity);
- the statement returns the error for the failed remainder; cancellation releases admission and
  handles without rolling back the durable prefix (FR-CH-035).

W1 does **not** roll back the durable prefix and does not rewrite the statement into a smaller one.
This is the "durably recorded as partial per the declared semantics" arm of the `spec.md`
client-cancellation edge case, not the all-or-nothing arm.

W1 has **no insert idempotency key** and no per-statement insert identity, so retrying the same
statement can duplicate the rows that already landed: the prefix is inserted again and the server
cannot tell the copy from the original. This is the same limitation `wire-refusals.md` §7.3 records
for an ambiguous retry, and it stays until W4 (`FR-CH-146`). A caller that retries must therefore
inspect the table (a `SELECT` of the rows that should have landed) and retry only the failed
remainder, or accept the duplicates. There is no server-side dedup to rely on in W1.

Observability of such a statement in W1:

- `system.query_log` is a known-but-unbuilt W1 name, refused `48` (`wire-refusals.md` §6.2), so no
  per-statement log row is written.
- HTTP: the failure is `500` with `Code: …` in the body and the ClickHouse code in
  `X-ClickHouse-Exception-Code`; the summary header reports zeros, not the rows of the durable
  prefix.
- Native: an `Exception` packet (`2`) without `EndOfStream`; an `INSERT` carries no `Progress`
  packet (only a columnar `SELECT` does).
- The durable prefix is visible to a subsequent `SELECT` regardless of the error.

### 3.1.2 Distributed insert durability (`025` W4, T179)

`INSERT INTO <Distributed> VALUES …` is routed per row (`sharding_key` when declared, otherwise the
row's canonical bytes) and never broadcast. Each touched shard receives **one** insert fragment over
`MSG_DISTRIBUTED_FRAGMENT`; the shard resolves its own local table and runs the normal local insert,
so the W1 durability rules above apply unchanged on every replica.

- **Quorum**: `spacestorage_insert_quorum` (default `1`) is the number of **durable replica acks**
  a shard must return. The coordinator writes the fragment to that many distinct ready replicas (a
  replica is an independent copy, so this is replication, not a duplicate row). A quorum above a
  shard's ready replica count is `159 insert_quorum_not_met` **before** any write; it is never
  downgraded.
- **Success** is reported only when every routed shard met its quorum. A short shard lists every
  replica without a durable ack; the coordinator never reports a partial success for an insert.
- **Retry**: a W4 insert is not idempotent (`retry_allowed(Write, NonIdempotent) == false`), so a
  replica that may already hold the row is never re-sent. Replicated-insert dedup identity and
  `INSERT … SELECT` into a `Distributed` table are `T183+`; W4 refuses the latter `48
  distributed_insert`.
- **Cancellation** sends one `MSG_DISTRIBUTED_CANCEL` per contacted node, so a cancelled
  coordinator does not leave a shard writing.

### 3.1.3 Distributed read merge, retry, and partial results (`025` W4, T180–T182)

A distributed `SELECT` ships a fragment per shard and assembles one result on the coordinator:

- **Aggregates** use the two-stage protocol: the shard runs the same `GROUP BY` with each
  accumulator forced to emit its aggregate-state literal, and the coordinator runs `{base}Merge`
  over those states through the one local `emit` (so `HAVING`, `DISTINCT`, the output projection and
  the empty-input rule are identical to one node). `argMin`/`argMax` (the state drops the comparison
  key), an input already naming `-State`/`-Merge`, `agg(DISTINCT)`, and ROLLUP/CUBE/TOTALS are
  refused `48 distributed_merge`.
- **Order/limit** are never pushed below the merge: the coordinator sorts the union and then applies
  `LIMIT`/`OFFSET` (`shards_sorted = false`), so a shard's local top-N cannot hide a global row.
- **Types** are unified with `implicit_unify`; a column count/name/type mismatch is `53
  distributed_schema` before any row is merged.
- **Retry** (`FR-CH-130`): a read may try the next ready replica up to
  `spacestorage_distributed_read_retries` (default `1`) additional replicas. A write is not retried
  unless it carries an idempotency identity.
- **Timeout/cancel**: a shard that exceeds `spacestorage_distributed_shard_timeout_ms` (default
  `30000`) receives a `MSG_DISTRIBUTED_CANCEL` frame and the failure names `shard_timeout`; a
  cancelled statement cancels every in-flight fragment.
- **Partial**: with `spacestorage_skip_unavailable_shards = 1` and at most
  `spacestorage_max_unavailable_shards` failed shards, the result carries `tag = "select_partial"`
  and the finish row appends `distributed_partial_result=1` to `system.query_log.settings`. Outside
  the budget, or with the default `0`, the statement fails `159` listing the failed shards. A
  silent truncation is never returned.

### 3.2 Merge

```text
A. plan job from the pinned manifest (inputs, output level/seq)
B. write output part .tmp, fsync, rename, fsync dir
C. append CCP1 MergeCommit (durable)          // job_id, output, inputs, footer_crc32
D. manifest' = inputs removed, output added, generation+1
E. write/rename/fsync manifest
F. ArcSwap::store
G. delete input files (best effort)
```

`MergeCommit` is required because the inputs may be deleted in G and the output is not derivable
from a single insert record. If the process dies after C but before F, recovery reads the commit,
verifies the output footer CRC, and publishes D–F itself. If the output is missing/corrupt, the
commit is discarded and the job is re-planned from the still-active inputs.

### 3.3 DDL

```text
CREATE: validate descriptor → append CCP1 CreateTable (durable) → catalog create
        → append_definition (013) → ack
DROP:   mark table dropping → append CCP1 DropTable (durable) → catalog drop
        → remove directory (best effort) → ack
```

A `CREATE` is visible only after both the WAL record and the catalog entry exist. Recovery
completes a missing catalog entry from the WAL record. A `DROP` is visible when the catalog entry is
gone; leftover files are reaped against the tombstone.

## 4. Generation rules

1. Exactly one writer per table holds the `TableWriteGuard` (`tokio::sync::Mutex`) for E–G. Part
   encoding (A–D) may happen outside the guard; the guard covers seq allocation + manifest swap.
2. `generation` is `current + 1`; a writer that lost the race re-reads and retries, it never
   overwrites a higher generation.
3. `next_part_seq` is allocated under the guard and persisted in the same generation that uses it.
   A crash after allocation but before publication simply skips a seq; seq reuse is forbidden.
4. `next_block_seq` is allocated under the same guard before WAL append; a crash can skip a value,
   never reuse one.
5. `flushed_lsn` is non-decreasing. A reader may hold an older generation; that is correct and
   bounded by statement lifetime.
6. A table is identified by `table_id`, not by path. Dropping and recreating the same name produces
   a new `table_id` and a new directory; old files are not adoptable.

## 5. WAL replay

Replay is the recovery source of truth, ordered by `lsn` ascending:

```text
effective_watermark = manifest.flushed_lsn
if manifest.flushed_lsn > max(part.flushed_lsn):        # §7.1 degraded mode
    effective_watermark = max(part.flushed_lsn)

for record in wal.replay_all() where record.ty == Put:
    decode CCP1(record.payload):
      version mismatch            -> quarantine record, stop this table with a named error
      table_id != descriptor      -> ignore (belongs to another table / dropped)
      InsertBlock:
          if record.lsn <= effective_watermark: skip (already in a durable part)
          if block_seq <= last_applied_block_seq: skip (idempotent replay)
          validate row_count, columns, domains
          insert into memtable as (block_seq, lsn)
          last_applied_block_seq = block_seq
      CreateTable:
          if catalog has no entry: recreate descriptor
          verify descriptor bytes match the catalog if both exist; mismatch -> quarantine table
      DropTable:
          ensure table is not recreated after the tombstone lsn
      MergeCommit:
          verify output file exists and footer_crc32 matches; record the pending publish
      Mutation:
          W1 refuses with 48 (never written by W1)
```

The memtable after replay contains exactly the blocks with `lsn > effective_watermark`. In the normal
case `effective_watermark = manifest.flushed_lsn`; in the §7.1 degraded case it is
`max(part.flushed_lsn)`, so the blocks the manifest wrongly claims are re-inserted rather than lost.
Blocks at or below the watermark are already represented by a durable part and are **not**
re-inserted, so a restart does not duplicate rows.

`last_applied_block_seq` is kept in memory for the replay (derived by scanning part footers for the
max `flushed_lsn`, not from a separate file). A duplicate `block_seq` with a different lsn is a
writer bug: keep the lower lsn, quarantine the higher record, and report it in the metrics/log.

## 6. Crash seams

| # | Crash point | Durable state | Client saw | Recovery action |
|---|---|---|---|---|
| S0 | during block parse/validate, before WAL append | nothing | error or no reply | nothing; retry is a new request |
| S1 | after `append_pending`, before `flush_pending` | nothing (queue lost) | no ack | nothing; the client retries |
| S2 | during `flush_pending` (partial write) | a torn tail | no ack | `013` torn-tail quarantine; the record is absent; retry |
| S3 | after `flush_pending` returns, before `await_durable` | all N records durable | no ack | replay inserts blocks; a client retry may duplicate (W1 limitation) |
| S4 | after ack, before memtable insert | records durable | ack | replay inserts blocks |
| S5 | during part write (A–C) | WAL records + `.tmp`/final part | ack (from S3) | orphan reaper deletes the unreferenced part; memtable/WAL still holds rows |
| S6 | after part fsync, before manifest write | part file, old manifest | ack | part is an orphan; rows stay in memtable via replay; it is rewritten on the next flush |
| S7 | during manifest tmp write/rename | old manifest or new manifest (rename atomic) | ack | load the surviving generation; if the new one is complete, use it |
| S8 | after manifest swap, before memtable drop | new manifest | ack | replay skips blocks `<= flushed_lsn`; no duplication |
| S9 | during merge output write | inputs + `.tmp` | ack (insert path unaffected) | delete `.tmp`; inputs still active; job re-planned |
| S10 | after merge output fsync, before MergeCommit | output file, inputs active | ack | orphan reaper deletes output; job re-planned |
| S11 | after MergeCommit, before manifest publish | commit + output | ack | replay verifies CRC and publishes the merged part |
| S12 | after manifest publish, before input delete | new manifest | ack | inputs are unreferenced; reaper deletes them |
| S13 | during `CREATE` after WAL, before catalog | WAL record | no ack (DDL acks after catalog) | recreate descriptor from the WAL; the client retry sees `57` or success with `IF NOT EXISTS` |
| S14 | during `DROP` after WAL, before catalog | tombstone | no ack | complete the drop on boot; the table is not served |

The invariant behind every row: **an acked row is either in a durable WAL record or in a durable
part**, and **a readable part is in a durable manifest**. S5–S8 preserve both.

## 7. Boot sequence

```text
1. read config; resolve table directories for the namespace(s) this node serves
2. for each table directory:
     a. load manifest if present, validate (§2.1)
     b. validate every listed part: header/footer/CRC, schema_version, table_id
        - good: keep
        - bad: move to quarantine/, remove from the in-memory generation
     c. if any part was removed, publish a repaired generation (same parts minus bad) before ready
     d. scan directory for *.part / *.tmp not referenced by the manifest -> orphan list
     e. delete orphans older than `orphan_grace` (default 60 s) or all on a single-node boot
3. replay the columnar WAL (§5) into memtables
4. apply pending MergeCommit records (§3.2) in lsn order
5. repair `flushed_lsn` (§6.3 below)
6. start the merge scheduler and the flush timer
7. mark the table Ready; only now may a request be served
```

The node calls this from `restore_storage` before `NodeState::Ready`
(`crates/node/src/lifecycle.rs:84-180` is the existing pattern). A table that fails validation is
not served; a request for it returns `60` (unknown) or a named corruption error, never rows from a
quarantined part.

### 7.1 Watermark repair

If `manifest.flushed_lsn < max(part.flushed_lsn)`, the manifest write was torn even though its CRC
passed (possible only on a filesystem that reordered; treated defensively): take the max, publish a
repaired generation, and log a warning. If `manifest.flushed_lsn > max(part.flushed_lsn)`, blocks
between the two values would be lost; the manifest is **not** trusted, the table is marked
`Degraded`, and replay uses `effective_watermark = max(part.flushed_lsn)` (§5) so it re-inserts
those blocks from the WAL (which W1 never truncates, so they are present). The repaired generation
then writes the true watermark.

### 7.2 Quarantine

`quarantine/<part_name>.<crc32>` is a move, not a copy. The quarantined file is never read; the
reason (`bad_magic`, `bad_crc`, `bad_version`, `bad_offsets`, `schema_mismatch`,
`unknown_encoding`) is logged with the table and the metric
`spacestorage_clickhouse_refusals_total{reason="corruption"}` (the corruption bucket of the canonical
refusal counter). Quarantine is reported in `system.parts` (a
`quarantined` row) so the operator sees it; it is not silently deleted.

## 8. Concurrency

| Operation | Lock | Held across |
|---|---|---|
| insert WAL append | none (DriveWal) | — |
| seq allocation + memtable insert | `TableWriteGuard` | no await inside the guarded section except WAL append? **No**: seq is allocated under the guard, then the guard is released; the block is appended with the pre-allocated seq, and memtable insertion re-takes the guard |
| flush drain | `TableWriteGuard` (short) to take blocks, then encode outside | encode/fsync outside the lock |
| manifest publish | `TableWriteGuard` | manifest write + swap |
| merge plan | manifest snapshot | no lock |
| merge publish | `TableWriteGuard` | same as flush |
| read | none | pins `Arc<ManifestSnapshot>` |

The guarded sections are synchronous and never hold a `parking_lot` guard across `.await`; this is
the `021` memtable discipline (`crates/timeseries/src/memtable.rs:7-12`) restated for W1.

## 9. Metrics and system visibility

Published by `columnar::observability` — this is the canonical set; `plan.md` principle X publishes
the same nine names and labels, and there is no second list:

| Metric | Type | Labels |
|---|---|---|
| `spacestorage_columnar_wal_append_seconds` | histogram | `tenant`, `table`, `op` |
| `spacestorage_columnar_wal_bytes_total` | counter | `tenant`, `table`, `op` |
| `spacestorage_columnar_part_write_seconds` | histogram | `tenant`, `table`, `op` |
| `spacestorage_columnar_merge_seconds` | histogram | `tenant`, `table`, `op`, `reason` |
| `spacestorage_columnar_merge_parts_total` | counter | `tenant`, `table`, `op`, `reason` |
| `spacestorage_columnar_memtable_bytes` | gauge | `tenant`, `table`, `op` |
| `spacestorage_columnar_read_parts_total` | counter | `tenant`, `table`, `op` |
| `spacestorage_columnar_read_granules_total` | counter | `tenant`, `table`, `op` |
| `spacestorage_clickhouse_refusals_total` | counter | `tenant`, `table`, `op`, `reason` |

`reason` is the closed enum `error|quota|cancel|lag|corruption`; it is present only on the
merge/refusal series above. Manifest generation, active/quarantined part counts, orphan reaps,
recovery time and `flushed_lsn` are not separate series: they are read from `system.parts`/
`system.merges` (live state) or folded into the counters above.

`system.parts` reads the same snapshot and adds `active`/`quarantined` rows; it never invents a part
that the manifest does not list.

## 10. Test obligations

1. **Crash matrix**: one fault-injected subprocess per seam S1–S14. Each asserts: no acked row lost,
   no row visible twice, and the table serves only after recovery completes.
2. **Manifest atomicity**: kill between `manifest.tmp` write and rename; boot must load the old
   generation and reap the new `.tmp`.
3. **Torn manifest**: corrupt the CRC; boot must fall back to WAL replay and publish a repaired
   generation, naming the reason.
4. **Orphan policy**: an unreferenced `.part` older than the grace period is deleted; a referenced
   part is never deleted even if its mtime is old.
5. **Quarantine**: a part with one bad block CRC is quarantined and excluded from `system.parts`
   active rows; the rest of the table still reads.
6. **Merge crash**: kill after `MergeCommit`; boot publishes the output and deletes inputs exactly
   once (a second boot is a no-op).
7. **Watermark**: manifest with a stale `flushed_lsn` is repaired; no duplicate rows after replay.
8. **No truncation**: with W1's WAL never truncated, replay after 10 restarts is idempotent.
