# CQL reference

The grammar is implemented in `crates/handler-cassandra/src/parser.rs`; the
statement set is the `Statement` enum in `src/ast.rs`. This page describes what
the parser accepts and what the executor actually does with it.

## Types

`CqlType` covers the Cassandra primitive set and the composable types:

```
ascii, bigint, blob, boolean, counter, date, decimal, double, duration, float,
inet, int, smallint, text, time, timestamp, timeuuid, tinyint, uuid, varchar,
varint, list<T>, set<T>, map<K,V>, tuple<...>, frozen<T>, <keyspace>.<udt>
```

Type inference, literal parsing and encoding live in `spacestorage_types::cql`
and are shared with the wire codec. Identifiers are case-insensitive and folded
to lower case unless double-quoted.

## Keyspaces

```sql
CREATE KEYSPACE IF NOT EXISTS app
  WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 3}
   AND durable_writes = true;

ALTER KEYSPACE app WITH replication = {'class': 'NetworkTopologyStrategy', 'dc1': 3};
DROP KEYSPACE IF EXISTS app;
USE app;
```

`SimpleStrategy`, `NetworkTopologyStrategy` and `LocalStrategy` are modelled;
any other class is accepted as `Unsupported` and refused when it must drive
replica placement.

## Tables

```sql
CREATE TABLE IF NOT EXISTS app.events (
  tenant text,
  bucket int,
  id timeuuid,
  kind text STATIC,
  payload text,
  tags set<text>,
  attrs map<text, text>,
  labels list<text>,
  PRIMARY KEY ((tenant, bucket), id)
) WITH CLUSTERING ORDER BY (id DESC)
   AND gc_grace_seconds = 864000
   AND default_time_to_live = 0;
```

`ALTER TABLE` supports `ADD`, `DROP`, `RENAME`, `WITH` options and
`ALTER ... TYPE`. `DROP TABLE`, `TRUNCATE` and `CREATE TABLE ... WITH COMPACT
STORAGE` are accepted; compact storage is recorded as a flag.

### Column roles

- partition key columns are stored once per partition in `Partition.static_cells`,
- clustering columns are encoded into every row's clustering prefix, in declared
  order with per-column `DESC` inversion,
- `STATIC` columns are stored on the partition and read through any row,
- regular columns live in the row cell map.

## Writes

```sql
INSERT INTO app.events (tenant, bucket, id, kind, payload)
  VALUES ('acme', 1, now(), 'login', '{"ok":true}')
  USING TTL 3600 AND TIMESTAMP 1700000000000000;

UPDATE app.events SET payload = 'x', tags = tags + {'a'}
  WHERE tenant = 'acme' AND bucket = 1 AND id = ...;

UPDATE app.counters SET hits = hits + 1 WHERE id = 'x';

DELETE payload FROM app.events WHERE ...;
DELETE FROM app.events WHERE tenant = 'acme' AND bucket = 1 AND id = ...;
DELETE FROM app.events WHERE tenant = 'acme' AND bucket = 1;
```

- `USING TTL` writes per-cell expiry; expired cells are hidden on read and
  dropped by compaction after `gc_grace_seconds`.
- `USING TIMESTAMP` sets the cell write timestamp used by last-write-wins.
- `INSERT ... JSON` is parsed and mapped onto columns.
- `set`/`map` element updates (`tags = tags + {'a'}`, `attrs['k'] = 'v'`) are
  stored as per-element cells; `list` and `tuple`/UDT updates rewrite the whole
  value.
- Counter updates (`c = c + 1`) are supported; a counter table cannot mix
  counters with non-counter regular columns.
- A whole-partition `DELETE` without clustering restrictions writes a partition
  tombstone; a clustered range delete writes per-row tombstones over the rows
  that exist at execution time.

## Reads

```sql
SELECT * FROM app.events WHERE tenant = 'acme' AND bucket = 1;
SELECT id, payload FROM app.events
  WHERE tenant = 'acme' AND bucket = 1 AND id > minTimeuuid('...')
  ORDER BY id DESC LIMIT 50 PER PARTITION LIMIT 5;
SELECT DISTINCT kind FROM app.events WHERE tenant = 'acme' AND bucket = 1;
SELECT JSON * FROM app.events WHERE tenant = 'acme' AND bucket = 1;
SELECT count(*) FROM app.events WHERE tenant = 'acme' AND bucket = 1;
SELECT token(tenant, bucket) FROM app.events;
```

- `WHERE` supports `=`, `<`, `<=`, `>`, `>=`, `IN`, `CONTAINS`, `CONTAINS KEY`
  and `token(...)` restrictions.
- `ORDER BY` is allowed on clustering columns in the table's clustering order.
- `ALLOW FILTERING` is required for restrictions that are not a key prefix. A
  secondary index on a restricted non-key column relaxes that requirement, but
  the executor still scans the candidate partitions — indexes are not a lookup
  path.
- `SELECT JSON`, `DISTINCT`, `GROUP BY` and the `count`, `sum`, `min`, `max`
  and `avg` aggregates are executed; an aggregate that does not fit its column
  type is refused by name rather than returning a wrong number.
- `token(pk)` returns the real Murmur3 token of the Cassandra-serialized
  partition key, so it matches a real Cassandra ring, while storage keys remain
  order-preserving.

## Collections and UDTs

```sql
CREATE TYPE app.address (street text, city text, zip int);

CREATE TABLE app.people (
  id uuid PRIMARY KEY,
  home frozen<app.address>,
  phones map<text, text>
);
```

Nested collections are stored as whole values; updates to a nested member
rewrite the containing value. `frozen<...>` is accepted and preserved in the
schema description.

## Lightweight transactions

```sql
INSERT INTO app.users (id, email) VALUES ('u1', 'a@b')
  IF NOT EXISTS;

UPDATE app.users SET email = 'c@d' WHERE id = 'u1'
  IF email = 'a@b';

DELETE FROM app.users WHERE id = 'u1' IF EXISTS;
```

The engine evaluates the condition against the merged current value under
`write_gate` and returns `[applied]` plus the current row on failure. Atomicity
is per coordinator; cross-node LWT serialisation is out of scope (see
[limitations.md](limitations.md)).

## Batches

```sql
BEGIN BATCH
  INSERT INTO app.events (...) VALUES (...);
  UPDATE app.counters SET hits = hits + 1 WHERE id = 'x';
APPLY BATCH;
```

`BEGIN UNLOGGED BATCH` and `BEGIN COUNTER BATCH` are accepted. All statements in
a batch are appended to the WAL before any is applied to the memtable. Batches
are not a transaction across partitions beyond that durability ordering.

## Secondary indexes and materialized views

```sql
CREATE INDEX ON app.events (kind);
DROP INDEX app.events_kind_idx;

CREATE MATERIALIZED VIEW app.events_by_kind AS
  SELECT * FROM app.events
  WHERE tenant IS NOT NULL AND bucket IS NOT NULL AND kind IS NOT NULL
    AND id IS NOT NULL
  PRIMARY KEY ((tenant, bucket, kind), id);
```

Indexes are recorded in the schema and shown in `system_schema.indexes`. Views
are served by rewriting a `SELECT` on the view onto the base table with the
view's filter; a view whose partition key differs from the base table is refused
with `Unsupported` instead of returning the wrong rows.

## System tables

`system.local`, `system.peers`, `system.peers_v2`, `system.size_estimates`,
`system.views`, `system_schema.{keyspaces,tables,columns,types,indexes,views,
functions,aggregates,triggers,dropped_columns}` and
`system_auth.{roles,role_permissions}` are answered from live engine state.
`system_distributed.*`, `system_traces.*` and `system_views.*` return empty
result sets with the right shape.

## Errors

Errors carry Cassandra protocol codes (`INVALID`, `SYNTAX_ERROR`,
`ALREADY_EXISTS`, `UNAVAILABLE`, `WRITE_TIMEOUT`, `READ_TIMEOUT`, `UNPREPARED`,
`BAD_CREDENTIALS`, `UNAUTHORIZED`, `IS_BOOTSTRAPPING`, `OVERLOADED`,
`PROTOCOL_ERROR`, `SERVER_ERROR`). The message text is the engine's own
diagnosis, for example the exact required and alive replica counts for
`UNAVAILABLE`.
