# Quickstart — W1 Native ClickHouse-compatible engine

**Feature**: `specs/025-clickhouse-analytics` | **W1** | **Date**: 2026-12-03

This walks the W1 surface end to end through the **real handlers**: `CREATE`, `INSERT`, `SELECT`
(in five formats), `DROP`, persistence across a restart, and the refusal path. It is the manual
counterpart to `contracts/conformance-profiles.md`.

## 1. Prerequisites

- Rust 1.88 (the workspace `rust-toolchain.toml`), `cargo`, `curl`.
- A checkout of this branch. No ClickHouse binary, no Docker, no Keeper, no external database.
- macOS or Linux; the paths below use `$TMPDIR`/`/tmp`.

```bash
cd /Users/g.kashintsev/devel/myrepo/spacestorage/server
cargo build -p spacestoraged --features clickhouse
```

The feature is additive: without it, `spacestoraged` is the same binary as before and a ClickHouse
statement takes the legacy `022` path.

## 2. Config

`/tmp/ss-ch/demo.conf`:

```text
node {
  name ch-demo;
}

disable admin;
disable admin-http;

cluster {
  bootstrap;
  starter_namespace demo;
}

keys {
  master_key_file /tmp/ss-ch/master.key;
  create_master_if_absent on;
}

entrypoint internode {
  address 127.0.0.1;
  port 7702;
  handler internode;
  plaintext;
}

entrypoint replication {
  address 127.0.0.1;
  port 7703;
  handler replication;
  plaintext;
}

entrypoint clickhouse {
  address 127.0.0.1;
  port 9000;
  handler clickhouse;
  plaintext;
}

entrypoint clickhouse-http {
  address 127.0.0.1;
  port 8123;
  handler clickhouse-http;
  plaintext;
}

storage {
  data_dir /tmp/ss-ch/data;
  sync fdatasync;
}

clickhouse {
  enabled on;
  merge_interval 5s;
  flush_interval 1s;
  index_granularity 8192;
  max_memtable 256MiB;
  max_memtable_blocks 64;
  sort_max_bytes 64MiB;
  read_result_max_bytes 64MiB;
  durability per_block;
  read_consistency local;
}
```

Defaults if the `clickhouse { }` block is omitted: `enabled on`, merge tick `5s`, flush age `1s`,
granularity `8192`, memtable `256MiB`/64 blocks, sort and read-result budgets `64MiB`, `per_block`, `local`, WAL at
`<storage.data_dir>/columnar_wal`, table data at
`<storage.data_dir>/columnar/<namespace>/<db>/<table>/`.

## 3. Run

```bash
mkdir -p /tmp/ss-ch
cargo run -p spacestoraged --features clickhouse -- --config /tmp/ss-ch/demo.conf
```

Wait for `ready` in the log. The native and HTTP listeners are `127.0.0.1:9000` and `:8123`.

## 4. HTTP demo (all statements)

The daemon authenticates through the product `014` store. The bootstrap principal is `demo` /
`demo`, bound to the `demo` namespace declared by `starter_namespace demo` in §2, so every request
below carries `-u demo:demo`. A request without credentials is `516 AUTHENTICATION_FAILED`, and a
`?database=` other than `demo` is `497 ACCESS_DENIED` before any table or schema lookup.

### 4.1 Create

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary "
CREATE TABLE events (
  id UInt64,
  day Date,
  ts DateTime,
  level UInt8,
  score Float64,
  name String,
  tag FixedString(4)
) ENGINE = MergeTree()
PARTITION BY toYYYYMM(day)
ORDER BY (day, id)
"
```

- `ENGINE = MergeTree()` is mandatory in W1; `Log`, `Memory`, `Replicated*` and the rest refuse
  `48` with the engine name.
- `ORDER BY (day, id)` defines the sparse key (and the W1 primary key).
- `PARTITION BY toYYYYMM(day)` is optional; `toYYYYMMDD(col)` is also accepted.
- `SETTINGS index_granularity = 1024` is optional per table. It is the only accepted DDL setting;
  `storage_policy` or any other key is `36` naming the key.

### 4.2 Insert

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary "
INSERT INTO events (id, day, ts, level, score, name, tag) VALUES
  (1, '2026-12-01', '2026-12-01 10:00:00', 3, 9.5,  'alpha', 'a'),
  (2, '2026-12-01', '2026-12-01 10:00:01', 1, 2.25, 'beta',  'b'),
  (3, '2026-12-02', '2026-12-02 11:30:00', 2, 7.0,  'gamma', 'c')
"
```

The response is empty on success. The ack means the block is durable in the columnar WAL
(`fdatasync`), not merely buffered. `INSERT … SELECT` works too:

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary "
INSERT INTO events SELECT id + 10, day, ts, level, score, name, tag FROM events
"
```

### 4.3 Select

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary "
SELECT id, name, score FROM events
WHERE day >= '2026-12-01' AND level >= 2
ORDER BY day DESC, id ASC
LIMIT 10
"
```

Expected (tab-separated):

```text
3	gamma	7
13	gamma	7
1	alpha	9.5
11	alpha	9.5
```

Formats:

```bash
# CSV (no header)
curl -sS -u demo:demo 'http://127.0.0.1:8123/?default_format=CSV' --data-binary \
  'SELECT id, name, score FROM events ORDER BY id LIMIT 2'

# JSONEachRow
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary \
  'SELECT id, name, day, ts FROM events ORDER BY id LIMIT 1 FORMAT JSONEachRow'
# {"id":1,"name":"alpha","day":"2026-12-01","ts":"2026-12-01 10:00:00"}

# Native (columnar block stream)
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary \
  'SELECT id, name FROM events ORDER BY id LIMIT 2 FORMAT Native' -o /tmp/ss-ch/out.native
xxd /tmp/ss-ch/out.native | head

# RowBinary
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary \
  'SELECT id, score FROM events ORDER BY id LIMIT 2 FORMAT RowBinary' | xxd
```

### 4.4 Read consistency

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary "
SELECT id FROM events SETTINGS spacestorage_read_consistency = 'quorum'
"
```

W1 has no aggregation, so the consistency setting is shown on a plain `SELECT`. On a
single-replica table `quorum` is satisfied by the durable local replica; `current_replica` behaves
as `local`; an unknown value is `36`; a value that cannot be met is `159`.

### 4.5 System tables

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT * FROM system.tables FORMAT TSV'
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT * FROM system.columns FORMAT TSV'
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT * FROM system.parts FORMAT TSV'
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT * FROM system.merges FORMAT TSV'
```

`system.databases` and `system.parts_columns` are W2: they return `48` with the table name, not an
empty success.

### 4.6 Refusals

```bash
curl -sS -D - -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT count() FROM events' | head
# HTTP/1.1 500
# X-ClickHouse-Exception-Code: 46
# Code: 46. UNKNOWN_FUNCTION: function `count` is not implemented in this build

curl -sS -D - -u demo:demo 'http://127.0.0.1:8123/' --data-binary \
  'CREATE TABLE t (x Nullable(UInt64)) ENGINE = MergeTree() ORDER BY x' | head
# X-ClickHouse-Exception-Code: 48
# Code: 48. NOT_IMPLEMENTED: type `Nullable` ...
```

### 4.7 Drop

```bash
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'DROP TABLE events'
```

## 5. Native demo

W1 does not speak the full stock-client Query frame yet (see
`contracts/wire-refusals.md` §1.1). The native path is exercised by the conformance client, which
uses the same `Hello`/`Data`/`Exception` packets a real client will use. The Hello user/password
must be `demo` / `demo` (the same `014` bootstrap principal as §4); a Hello without them is `516`.

```bash
cargo test -p spacestorage-conformance --features ch-core --test ch_core_wire -- --nocapture
```

To poke a live process manually, reuse the test's `write_var_uint`/`write_string` helpers, or wait
for the W7 compatibility sweep.

## 6. Persistence and crash safety

### 6.1 Restart

```bash
# after inserting, stop the daemon (Ctrl-C) and start it again
cargo run -p spacestoraged --features clickhouse -- --config /tmp/ss-ch/demo.conf
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT id, name FROM events ORDER BY id'
```

Every acknowledged row is present. The WAL is replayed, the durable parts are validated (footer
CRC, schema version, table id), and only then is the table served.

### 6.2 Failpoint (developer build)

```bash
SPACESTORAGE_TEST_FAILPOINT=s6_part_fsync_before_manifest \
  cargo run -p spacestoraged --features clickhouse,ch-failpoints \
  -- --config /tmp/ss-ch/demo.conf
# insert, then kill -9 the process
kill -9 <pid>
# restart without the failpoint
cargo run -p spacestoraged --features clickhouse -- --config /tmp/ss-ch/demo.conf
curl -sS -u demo:demo 'http://127.0.0.1:8123/' --data-binary 'SELECT id, name FROM events ORDER BY id'
```

The accepted values are the S0–S14 crash seams of `contracts/manifest-and-recovery.md` §6,
as named in `crates/columnar/src/failpoint.rs` (`site`): `s0_parse` through
`s14_drop_before_catalog` (for example `s3_after_flush_before_durable`,
`s5_part_write`, `s6_part_fsync_before_manifest`, `s7_manifest_rename`). Any other value
is ignored, so the process runs without stopping.

The part written after the WAL ack is either published by the manifest or reaped as an orphan; the
rows are replayed from the WAL either way. No acknowledged row is lost, and a second restart is a
no-op.

On-disk layout to inspect:

```text
/tmp/ss-ch/data/columnar_wal/wal/                     # 013 segments
/tmp/ss-ch/data/columnar/demo/default/events/manifest
/tmp/ss-ch/data/columnar/demo/default/events/202612/0-1.part
```

## 7. Developer commands

```bash
# unit tests for the new crates
cargo test -p spacestorage-chsql
cargo test -p spacestorage-columnar
cargo test -p spacestorage-query

# W1 gate
cargo test -p spacestorage-conformance --features ch-core

# one binary
cargo test -p spacestorage-conformance --features ch-core --test ch_core_select

# non-regression: no ch-* feature
cargo test -p spacestorage-conformance

# feature isolation
scripts/check-ch-isolation.sh
```

## 8. Configuration reference (W1)

| Key | Values | Default |
|---|---|---|
| `enabled` | `on`/`off` | `on` when the `clickhouse` feature is on |
| `wal_path` | path | `<storage.data_dir>/columnar_wal` |
| `merge_interval` | duration (`5s`) | `5s` |
| `flush_interval` | duration (`1s`) | `1s` (age trigger, same bounded scheduler) |
| `index_granularity` | `1..=1048576` | `8192` |
| `max_memtable` / `max_memtable_bytes` | size (`256MiB`) | `256MiB` per table |
| `max_memtable_blocks` | integer | `64` |
| `sort_max_bytes` | size (`64MiB`), `> 0` | `64MiB` per scan sort |
| `read_result_max_bytes` | size (`64MiB`), `> 0` | `64MiB` per materialized read result |
| `max_block_bytes` | size (`64MiB`), not a DSL key; fixed W1 parse bound | `64MiB` |
| `durability` | `per_block`, `per_statement` | `per_block` |
| `read_consistency` | `local`, `quorum`, `current_replica` | `local` |

`per_statement` only changes how many blocks share one group-commit flush; it never acks before
durability. Unknown keys are refused at startup by the existing strict validator.

## 9. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `Code: 48 ... type Nullable` | W1 has no `Nullable` | use the base type; `Nullable` is W3 |
| `Code: 46 ... count` | W1 has no functions or aggregation | `SELECT` columns; aggregation is W2 |
| `Code: 36 ... Float64` | W1 refuses a float table key (`ORDER BY`/`PRIMARY KEY` in `CREATE`) | use an integer or string key; a query `ORDER BY` on a float column is allowed |
| `Code: 60 ... system.databases` | system table is W2 | use `system.tables/columns/parts/merges` |
| `Code: 36 ... setting` | unknown/unsupported setting | W1 supports `index_granularity` and `spacestorage_read_consistency` |
| `Code: 202` | admission concurrency | retry; the limit is node-wide, not per statement |
| `Code: 241` | scan-sort or read-result budget | raise `sort_max_bytes` / `read_result_max_bytes`, or return fewer rows; `max_memtable` is the ingest budget, not this one |
| `Code: 243` | disk full | free space; the WAL write failed and nothing was acked |
| `Code: 159` | consistency unsatisfiable | use `local`/`current_replica` on a single replica |
| `Code: 497` | RBAC | grant the verb on the table through `014` |
| HTTP 500 with empty body | pre-W1 handler bug | check `X-ClickHouse-Exception-Code`; W1 always sets it |
| stock `clickhouse-client` hangs after Hello | simplified Query frame | W7; use HTTP or `ch_core_wire` |

## 10. What this demo deliberately does not show

Aggregation, joins, windows, subqueries, `Nullable`, `LowCardinality`, `Decimal`, replicas,
`Distributed`, `ALTER`, TTL, mutations, projections, the admin UI, and native compression. Each is
refused by name in W1 and belongs to a later wave with its own gate
(`contracts/conformance-profiles.md` §7).
