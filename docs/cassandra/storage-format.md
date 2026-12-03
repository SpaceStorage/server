# Storage format

All engine state lives under `<storage_data_dir>/cassandra/`:

```
cassandra/
├── schema.json                    # Schema registry (keyspaces, tables, UDTs, views)
├── auth.json                      # Roles and permissions
├── hints.jsonl                    # Hinted handoff queue
├── wal/…                          # DriveWal segments (product WAL, drive id "cassandra")
└── tables/<keyspace>/<table>/
    ├── <table-id>-00000001-<ts>.sst
    └── <table-id>-00000002-<ts>.sst
```

`EngineConfig::new(dir)` uses `dir` as the base; the engine appends `cassandra`.
The node passes `storage.data_dir` (or `<config-dir>/data`) as the base.

## Commit log

The commit log is the product `DriveWal`, opened with drive id `cassandra`,
`SyncMode` from the engine config (default `Fdatasync`), and `WalRecordType::Put`
records whose payload is a serde-encoded `Mutation`. There is exactly one commit
log for every Cassandra table on the node; a write is durable when the WAL append
is synced, before the memtable apply is acknowledged.

At boot, `replay_commit_log` decodes every mutation in LSN order and applies it to
the memtables, so the memtable is rebuilt from the log plus the SSTables already
on disk. Replay is idempotent: mutations carry write timestamps and cells are
last-write-wins.

## Mutation model

```rust
Mutation {
  keyspace, table, partition_key: Vec<u8>, timestamp: i64,
  partition_tombstone: Option<i64>,
  cells: Vec<(CellKey, Cell)>,
  range_tombstones: Vec<RangeTombstone>,
}

CellKey { clustering: Vec<u8>, column: String, path: Vec<u8> }
Cell    { value: Option<Vec<u8>>, timestamp: i64, expires_at: Option<i64> }
```

- `partition_key` is the order-preserving encoded key (`keys::encode_partition_key`).
- `clustering` is the encoded clustering prefix of the row.
- `path` distinguishes collection members: a `set`/`map` element is its own cell,
  addressed by an encoded path, so element add/remove is a single-cell write.
  `list`, `tuple` and UDT members are stored as whole values.
- `value = None` is a cell tombstone.

## Memtable

`BTreeMap<Vec<u8>, Partition>` keyed by encoded partition key. `Partition` keeps
`static_cells`, row cell maps keyed by clustering prefix, a partition tombstone
and range tombstones. The memtable tracks its approximate byte size and flushes
to an SSTable when it crosses `memtable_flush_bytes` (default 4 MiB) or when
`flush_table` is called from the admin API.

## SSTable

Binary layout, big-endian throughout:

```
magic           8 bytes  "SSCQL1\0\0"
format version  2 bytes  1
data            …        partitions, each encoded as
                           key length (u32) + key bytes + partition payload
index offset    u64      absolute offset of the index block
index block     u32 count, then [key bytes][offset u64] repeated
bloom offset    u64
bloom filter    bit count (u32), hash count (u32), bits
footer          index_offset (u64), bloom_offset (u64), created_at_ms (i64), crc32 (u32)
```

The CRC32 covers every byte before the trailing checksum. `SSTable::open`
verifies the magic, the format version and the checksum; a mismatch is a hard
error and the table will not open silently. The per-partition index is loaded
into a `BTreeMap`, and the bloom filter answers "definitely not here" before a
partition read touches the data block.

Every SSTable is immutable. Its filename is
`<table-id>-<sequence:08>-<created-at>.sst`.

## Reads

1. Bloom-filter check on each SSTable.
2. Index lookup to the partition offset, then decode the partition payload.
3. Merge the memtable partition with every SSTable partition by cell timestamp.
4. Apply the partition tombstone, range tombstones and row tombstones.
5. Hide cells whose `expires_at` is in the past; drop them on compaction.

## Compaction

Compaction merges all SSTables of a table into one, keeping the newest cell per
`CellKey`, dropping shadowed cells, and dropping tombstones that are older than
`gc_grace_seconds`. It runs when the SSTable count reaches
`max_sstables_before_compaction` (4) and can be forced with
`POST /v1/cassandra/compact`.

`flush_table` writes the current memtable to a new SSTable and clears it, leaving
the WAL intact until the next replay boundary. `truncate_table` removes rows and
rewrites the schema-backed data files; it does not drop the table.

## Snapshots

`snapshot_table` copies the table's SSTables into a caller-supplied directory and
returns the number of files copied. It is a file-level copy, not an engine-wide
snapshot with a manifest.
