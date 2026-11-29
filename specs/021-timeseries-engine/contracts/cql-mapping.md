# Contract: Cassandra CQL Mapping

Normative for FR-071 and FR-074. The CQL surface is a thin adapter in `crates/handler-cassandra`; it lowers into the same operations and the same plan as every other dialect.

## 1. Table mapping

| CQL | Engine |
|-----|--------|
| `CREATE TABLE ks.m (...) WITH CLUSTERING ORDER BY (ts ASC)` | `timeseries` container with the declared schema |
| partition key | series identity (default) or a declared time bucket |
| clustering column | `ts` ascending |
| value columns | the container's value fields |

A table maps to exactly one container. A container created through CQL is the same container visible through Prometheus/ClickHouse/`TypeOp`; a container created elsewhere is addressable by the same table shape (FR-074/FR-116). An `INSERT` whose series already carries the container's reserved rollup label is refused naming the reserved label with nothing stored (FR-118/SC-014).

## 2. Statements mapped

| Statement | Engine op |
|-----------|-----------|
| `INSERT INTO m (series, ts, v) VALUES (…[, USING TTL n])` | `append` (per-row TTL) |
| `SELECT … WHERE series = ? AND ts >= ? AND ts < ?` | `range` |
| `SELECT … WHERE token(series) …` | fan-out `range` with the declared read consistency |
| `SELECT avg(v) … WHERE ts >= ? AND ts < ?` | `aggregate_window` with `window` = bucket |
| `DELETE … WHERE series = ? AND ts <= ?` | tombstone (`deleted_through`) |
| `SELECT … LIMIT n` | `range` with a series limit |
| `USING TTL` | per-row TTL (FR-054) |

## 3. Consistency

`ONE` / `LOCAL_ONE` / `QUORUM` / `LOCAL_QUORUM` / `ALL` / `SERIAL` map onto the `004`/`012` quorum level. The mapping is documented per level; the engine never redefines quorum semantics (FR-082). `SERIAL` is accepted only where `004` exposes a serial read; otherwise it is refused naming the level.

## 4. Refusals (FR-074)

A construct with no engine expression is refused as `DialectUnsupported { dialect: "cassandra", element }`:

- secondary indexes that would require a new index model (a label matcher via `ALLOW FILTERING` is still expressible as `range` + matcher; a full-text index is not),
- materialized views and triggers,
- `BATCH` across containers,
- counter columns,
- user-defined types as value columns,
- any aggregation the declared set does not contain.

A refusal names the dialect and the element; it never silently ignores a clause.

## 5. Time and TTL

- `ts` is UTC epoch milliseconds, matching the engine's timestamp domain.
- `USING TTL` sets the per-row TTL; expiry stops returning the row while time retention continues at partition granularity (FR-054).
- `WRITETIME`/`TTL()` functions are refused unless their value is exactly the stored TTL.

## 6. Verification

`ts_protocols.rs` inserts through CQL and reads the same series back through Prometheus, ClickHouse and generic `TypeOp`; the sample sets must be identical on the Supported feature set (FR-116/SC-005).
