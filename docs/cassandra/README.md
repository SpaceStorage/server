# Cassandra subsystem

A native, CQL-speaking column store that lives inside SpaceStorage. It is not a
proxy and not a second product: the CQL type system is the product type system
(`spacestorage_types::cql`), durability is the product WAL
(`spacestorage_storage::DriveWal`), and the node, admin API and console host it
like every other protocol handler.

| Piece | Crate | Path |
|-------|-------|------|
| CQL type system | `spacestorage-types` | `crates/types/src/cql.rs` |
| Lexer / parser / AST | `spacestorage-handler-cassandra` | `src/lexer.rs`, `src/parser.rs`, `src/ast.rs` |
| Schema registry | same | `src/schema.rs` |
| Tokens and ring | same | `src/keys.rs` |
| Storage (memtable, SSTable, WAL) | same | `src/store.rs` |
| Execution (read / write / DDL) | same | `src/exec.rs`, `src/exec/*.rs` |
| Engine, consistency, hints, repair | same | `src/engine.rs`, `src/cluster.rs` |
| Native protocol v4 | same | `src/native.rs`, `src/frame.rs` |
| System tables | same | `src/system.rs` |
| Admin JSON | `spacestorage-node` | `crates/node/src/handler/cassandra_admin.rs` |
| Console SPA | `spacestorage-admin-ui` | `crates/admin-ui/src/assets/cassandra-ui.{js,css}` |

## Where it is reachable

| Surface | Address |
|---------|---------|
| CQL native protocol | the node's configured Cassandra port |
| Admin JSON | `/v1/cassandra/*` on the admin HTTP port |
| Console | `/ui/cassandra` |
| System tables | `system.*`, `system_schema.*`, `system_auth.*` through CQL |

The legacy classification-gated dialect (`CassandraHandler` without an engine)
still exists and still refuses the statements the compatibility matrix marks
`must_not`. When an engine is wired (`CassandraHandler::with_engine`), the
native protocol path serves the real engine and the matrix no longer gates CQL
statements. See [limitations.md](limitations.md) for the exact seam.

## Capability summary

The authoritative honesty list is [limitations.md](limitations.md). In short:

- **Implemented**: native protocol v4 and v5 (CRC24/CRC32 framing, LZ4,
  tracing, `EVENT` pushes, warnings), CQL DDL/DML, static and clustering
  columns, collections, UDTs, tuples, TTL and tombstones, lightweight
  transactions, prepared statements, batches, paging, system tables, Murmur3
  token ring, simple and network-topology replication, consistency levels,
  hinted handoff, read repair, SSTable/memtable/commit log/compaction/bloom,
  admin JSON API, console.
- **Partial**: materialized views (read mapping only), secondary indexes
  (schema-visible, relax `ALLOW FILTERING`, no index lookup), cross-node fan-out
  (in-process peers only), read consistency on full scans.
- **Unsupported**: cross-daemon replication transport, schema replication
  between daemons, `snappy` compression, the v5 `now_in_seconds` option, SASL
  mechanisms other than `PLAIN`.

## Reading order

1. [architecture.md](architecture.md) — layers and request flow.
2. [cql.md](cql.md) — supported CQL.
3. [native-protocol.md](native-protocol.md) — wire protocol.
4. [storage-format.md](storage-format.md) — what is on disk.
5. [cluster-and-consistency.md](cluster-and-consistency.md) — ring, replicas,
   consistency, hints, repair.
6. [admin-ui.md](admin-ui.md) — `/v1/cassandra/*` and `/ui/cassandra`.
7. [limitations.md](limitations.md) — the honest gap list.

## Tests

| Suite | Command |
|-------|---------|
| Engine + parser + storage + protocol unit tests | `cargo test -p spacestorage-handler-cassandra` |
| Admin API + console shell | `cargo test -p spacestorage-conformance --test cassandra_admin` |
| Whole merge gate | `cargo test -p spacestorage-conformance` |
