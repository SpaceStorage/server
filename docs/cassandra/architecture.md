# Architecture

## Shape

```
CQL client (driver or hand-rolled)
        │ native protocol v4
        ▼
CassandraHandler (crates/handler-cassandra/src/handler.rs)
        │  engine wired?  ── no ──▶ legacy classification dialect (dispatch.rs)
        │ yes
        ▼
native.rs  (framing, opcodes, paging, typed errors)
        │
        ▼
CassandraEngine (engine.rs)
   ├── Schema registry (schema.rs)            ── schema.json
   ├── TokenRing (keys.rs)                    ── Murmur3, replicas
   ├── Executor (exec.rs / exec/*.rs)         ── reads, writes, DDL
   ├── TableStore per table (store.rs)        ── memtable + SSTables
   ├── DriveWal (spacestorage_storage)        ── one commit log for all tables
   ├── HintStore (cluster.rs)                 ── hints.jsonl
   └── AuthStore (auth.rs)                    ── auth.json
```

The engine is owned by the node
(`Node.cassandra: Arc<RwLock<Option<Arc<CassandraEngine>>>>`). `Node::run`
opens it eagerly before the node reports ready, so a broken data directory is a
startup failure rather than a first-request surprise. `Node::cassandra_engine`
opens it lazily for tests and tools.

## Why it is not a parallel stack

- **Types.** `CqlType`/`CqlValue` are defined once in
  `spacestorage_types::cql` and used by the parser, executor, storage
  key encoder and the native codec. There is no second Cassandra type enum.
- **Durability.** Writes go through `spacestorage_storage::DriveWal` with drive
  id `cassandra` and `WalRecordType::Put`. The Cassandra commit log *is* the
  product WAL; it is replayed at boot through `replay_commit_log`.
- **Schema registration.** A keyspace and a table are registered additively in
  the product type catalog as extension descriptors (`cassandra_keyspace` L2,
  `cassandra_table` L3) with `L3Model::CassandraTable`. This keeps inventory,
  admin listing and the type registry aware of the objects without changing the
  existing model.
- **Hosting.** The protocol listener is a normal port handler; the admin surface
  is a normal axum route group behind the product session auth; the console is a
  normal shell section.

## Request flow: a native query

1. `handler.rs` reads a 9-byte v4 header, negotiates version 4 (v5 is refused
   with a real protocol error), and decodes the body with `native.rs`.
2. `QUERY`/`EXECUTE` produce a `Statement` and, for `EXECUTE`, parameter bytes.
   `BATCH` concatenates values and shifts each statement's `?` markers with
   `ast::shift_statement_markers` so marker numbering stays per statement.
3. `CassandraEngine::execute` dispatches:
   - `SELECT` resolves the statement, consults `system.rs` first, then builds an
     `Executor` and calls `select` with `SelectOptions` (page size, paging state,
     limit).
   - Mutations acquire `write_gate` (a `tokio::sync::Mutex`), compute the
     mutation, append to the WAL, apply it to the memtable, then fan out to
     replicas.
   - DDL acquires the same gate and runs `exec::ddl::apply`, then persists
     `schema.json` and opens/drops table stores.
4. The result is encoded back with the correct metadata order: flags, column
   count, paging state, global table spec, column specs, rows.

## Read path

`Executor::select` resolves key restrictions into partition addresses
(`keys::encode_partition_key`), reads partitions from the `TableStore`, merges
memtable and SSTables by cell timestamp, applies partition/range/row tombstones
and TTL expiry, then filters and projects. Point reads call
`TableAccess::on_partition_read`, which is where the engine enforces read
consistency and schedules read repair.

Full scans (`SELECT * FROM t` with no key restriction) walk `store.scan` and do
not enforce a read consistency level; the limitation is recorded in
[limitations.md](limitations.md).

## Write path

The coordinator:

1. builds a `Mutation` (partition key, cells, tombstones, write timestamp),
2. appends it to the shared `DriveWal` and waits for durability,
3. applies it to the local memtable (last-write-wins per cell),
4. sends `partition_mutation` to each replica through the in-process peer list,
   recording a hint for a replica that is down,
5. returns, honouring the write consistency level.

`BATCH` uses `TableStore::write_all`, which appends every statement to the WAL
before applying any of them, so a batch is atomic at the memtable boundary.

## Consistency and LWT

`EngineSession.consistency` defaults to `ONE`. `Consistency::required(rf)` maps
a level to the number of acknowledgements. Lightweight transactions take
`write_gate` for the read-modify-write window: the `IF` condition is evaluated
against the current merged value and the write is applied only if it holds. The
gate is per coordinator, which is exactly the atomicity a single-node
coordinator can offer; cross-node LWT serialisation is not implemented.

## Failure behaviour

- WAL append failure fails the write; the memtable is not touched.
- Replica write failure records a hint and, if the consistency level cannot be
  met, returns `UNAVAILABLE`/`WRITE_TIMEOUT` with the real required/alive
  numbers.
- Read digest disagreement triggers best-effort asynchronous read repair to the
  stale replicas and increments `read_repairs`.
- A corrupt SSTable CRC or magic is a hard open error, not a silent skip.
