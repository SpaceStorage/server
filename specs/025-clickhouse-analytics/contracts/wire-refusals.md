# Contract — wire packets, HTTP surface, and the W1 refusal matrix

**Feature**: `specs/025-clickhouse-analytics` | **W1** | **Date**: 2026-12-03
**Owner**: `crates/handler-clickhouse/src/{native,http,chsql_bridge}.rs` +
`crates/columnar/src/format/`
**Normative for**: FR-CH-006/017/024/058/059, FR-CH-124, FR-CH-260–268 (refusal honesty), Q5.

## 1. Transports and protocol revision

| Transport | Port (example) | Feature | Framing |
|---|---|---|---|
| Native TCP | 9000 | `clickhouse` | ClickHouse native packet stream |
| HTTP | 8123 | `clickhouse` | HTTP/1.1, query in URL or body |

The server Hello advertises **revision 54460**, major 24, minor 8, patch 1, timezone `UTC`,
display name `SpaceStorage`. The current encoder
(`crates/handler-clickhouse/src/native.rs:270-280`) emits an extra varint before the timezone; W1
fixes the field order to the documented Hello sequence. This is a wire bug, not a compatibility
choice.

### 1.1 W1 scope statement

W1 implements:

- a conformant server Hello, `Progress` (optional), `Data`, `Exception`, `EndOfStream`;
- the **existing simplified Query frame** (`packet type 1 | len-prefixed SQL string`), extended to
  read and ignore the trailing `FORMAT`-less settings only when they are empty;
- uncompressed `Data` blocks only.

W1 refuses, by name, rather than silently misreading:

| Unsupported native feature | Refusal |
|---|---|
| non-zero `Query.compression` (LZ4/ZSTD/native framing) | `48`, message "native block compression is not implemented (uncompressed Native only)" |
| a full ClickHouse `ClientInfo`/OpenTelemetry Query frame from a stock client | `62` at the first unexpected field, with the byte offset; documented as the W7 compatibility gap |
| `Ping` (packet 4) / `Cancel` (packet 3) | W1 answers `Pong` for Ping; Cancel is accepted and cancelled before execution |
| TLS on the native port | handled by the product TLS terminator, not this handler |

`CH-PROTO-007/008` (native LZ4/ZSTD) are therefore **re-waved to W7** in
`feature-matrix.json`; W1's honest claim is "uncompressed Native blocks". This is recorded as a
matrix wave correction (plan step 15), not a silent omission.

## 2. Error codes

One `ClickHouseError { code: u32, name: &'static str, message: String, span: Option<Span> }`
(`crates/chsql/src/refusal.rs`) is rendered by both transports.

| Code | Name | Used for in W1 |
|---|---|---|
| 36 | `BAD_ARGUMENTS` | limit/offset, `FixedString(N)`, setting value, duplicate/missing INSERT column, `INSERT` width |
| 46 | `UNKNOWN_FUNCTION` | any function call, including `CAST`, `count`, `toDate` |
| 47 | `UNKNOWN_IDENTIFIER` | unknown column, unknown alias, ambiguous name |
| 48 | `NOT_IMPLEMENTED` | unsupported statement/clause/type/engine/format/compression/multi-statement |
| 53 | `TYPE_MISMATCH` | comparison/arithmetic between incompatible domains, partition column not date-like |
| 57 | `TABLE_ALREADY_EXISTS` | `CREATE` without `IF NOT EXISTS` |
| 60 | `UNKNOWN_TABLE` | unknown table, unknown `system.*` name, dropped table |
| 62 | `SYNTAX_ERROR` | lexer/parser error, trailing tokens, malformed packet |
| 81 | `UNKNOWN_DATABASE` | unknown SQL database / namespace presented as database |
| 159 | `TIMEOUT_EXCEEDED` | unsatisfiable read consistency, query deadline |
| 201 | `QUOTA_EXCEEDED` | tenancy quota (`007`) |
| 202 | `TOO_MANY_SIMULTANEOUS_QUERIES` | admission concurrency (`005` schedule) |
| 241 | `MEMORY_LIMIT_EXCEEDED` | memtable/sort/format buffer budget |
| 243 | `NOT_ENOUGH_SPACE` | drive full / WAL write failure |
| 497 | `ACCESS_DENIED` | `014` RBAC denial |
| 1000 | `POCO_EXCEPTION` | internal invariant violation (never a user error; message is fixed, no internals) |

Rules:

1. A refusal message contains the identifier and the clause/type name, never the whole SQL text,
   a path, a key, or a `Debug` dump.
2. `span` is included as `at position N` in the message; the native packet has no span field, so
   the text carries it.
3. An internal error is logged with its real cause and returned as `1000` with a generic message.
4. The same `ClickHouseError` produces the same code on both transports; a conformance test asserts
   it row by row.

## 3. Native server packets

### 3.1 Packet ids (server → client)

W1 uses the documented ClickHouse ids:

| Id | Packet | W1 |
|---|---|---|
| 0 | Hello | yes |
| 1 | Data | yes |
| 2 | Exception | yes |
| 3 | Progress | yes (rows/bytes only) |
| 4 | Pong | yes (reply to Ping) |
| 5 | EndOfStream | yes |

The current code uses `2` for Data and `3` for Progress
(`crates/handler-clickhouse/src/native.rs:300-335`), which is off by one and would make any
conformant client misread the first result byte. W1 fixes the ids; the conformance client is
updated with them. This is a wire bug fix, not a new protocol.

### 3.2 Hello (0)

```text
u8 0
String server_name        "SpaceStorage"
varint major              24
varint minor              8
varint revision           54460
String timezone           "UTC"
String display_name       "SpaceStorage"
varint version_patch      1
```

### 3.3 Data (1)

```text
u8 1
String table_name                 "" for a result set
BlockInfo:
    varint 1 | u8 is_overflows (0)
    varint 2 | i32 bucket_num  (-1)
    varint 0
varint column_count
varint row_count
repeat column_count:
    String name
    String type_name              // exact ClickHouse spelling, §4
    u8 custom_serialization = 0   // revision >= 54454
    bytes column_data             // §4
```

A `CREATE`/`INSERT`/`DROP` returns no Data packet, only `EndOfStream`.

### 3.3.1 Progress (3)

W1 sends `Progress` only for a columnar `SELECT`: one before the first Data block (the scan
counters, `written_* = 0`) and one after the last block (the rows/bytes the body actually carried),
then `EndOfStream`. DDL and `INSERT` carry no `Progress` — W1 has no counters to report for them,
so a zero packet is never invented.

Revision 54460 layout (six varints, matching what a stock client reads):

```text
u8 3
varint read_rows
varint read_bytes
varint total_rows        // total_rows_approx; W1 reports the rows the scan read
varint written_rows
varint written_bytes
varint elapsed_ns
```

W1 emits no `ProfileEvents`, `TotalRowsToReadApprox` or extremes packets. `read_*` agree with the
`X-ClickHouse-Summary` counters for the same statement; a mid-stream encoder failure writes the
first `Progress` and then an `Exception` (`2`), never a final `Progress` or `EndOfStream`.

### 3.4 Exception (2)

```text
u8 2
i32 code
String name
String message
String stack_trace     "" (never a real backtrace)
u8 has_nested          0
```

After an Exception the server sends no `EndOfStream` and closes the query (the connection may stay
open for the next query).

### 3.5 EndOfStream (5)

```text
u8 5
```

## 4. Native column encodings (W1)

`type_name` is exactly the descriptor's ClickHouse spelling; `column_data` for `row_count` rows:

| Domain | `type_name` | Bytes |
|---|---|---|
| `Uint8` | `UInt8` | 1 each |
| `Uint16` | `UInt16` | 2 LE each |
| `Uint32` | `UInt32` | 4 LE each |
| `Uint64` | `UInt64` | 8 LE each |
| `Int8` | `Int8` | 1 each |
| `Int16` | `Int16` | 2 LE each |
| `Int32` | `Int32` | 4 LE each |
| `Int64` | `Int64` | 8 LE each |
| `Float64` | `Float64` | 8 LE IEEE-754 bits |
| `Utf8` | `String` | per row `varint len | bytes` |
| `FixedString{n}` | `FixedString(n)` | `n` bytes per row, zero-padded |
| `Date` | `Date` | 2 LE, days since 1970-01-01 |
| `DateTime` | `DateTime` | 4 LE, seconds since epoch UTC |

Notes:

- `Date` is `UInt16` in ClickHouse; values before 1970 or after 2149-06-06 are refused `36` at
  write/parse.
- `DateTime` is `UInt32` seconds; the textual form is `YYYY-MM-DD hh:mm:ss` in UTC (no timezone
  suffix, matching W1's zone-less type).
- Strings are UTF-8; invalid UTF-8 in a `String` column is stored as bytes but reported as text by
  CSV/TSV/JSON (lossy replacement is refused for `JSONEachRow`, which requires valid UTF-8; CSV/TSV
  write the raw bytes).
- Column order is the descriptor order, regardless of projection order; the projection is a
  separate list in the result schema. A `SELECT b, a` returns columns `b, a` in that order (the
  block's column order is the result order, not the table order), and each column's name is the
  alias/column name.

## 5. HTTP surface

### 5.1 Request

```http
POST /?database=<db>&query=<urlencoded SQL>&default_format=<fmt>
Content-Type: text/plain
X-ClickHouse-User: <principal>        (optional; product auth also accepts basic auth)
```

- The SQL is `query` if present, otherwise the request body. A body with both `query` and a data
  payload is `36` in W1 (`INSERT … FORMAT` is W2).
- `database` is resolved through the tenant registry; an unregistered name is `81`/`516` per the
  existing auth path.
- `default_format` sets the output format when the statement has no `FORMAT`; an unknown value is
  `48`.
- `max_result_rows`, `max_execution_time` and other ClickHouse settings are **refused by name**
  `48` in W1 rather than ignored; the product settings are `spacestorage_*` (see §5.4).

### 5.2 Response

| Case | Status | Body | Headers |
|---|---|---|---|
| success, `FORMAT` absent | 200 | `TSV` (default), `text/tab-separated-values; charset=UTF-8` | `X-ClickHouse-Summary: {"read_rows":"N","read_bytes":"N","written_rows":"N","written_bytes":"N"}` |
| success, `FORMAT CSV/TSV/JSONEachRow` | 200 | encoded rows | matching `Content-Type` |
| success, `FORMAT Native` | 200 | one or more Native Data blocks (no packet id; the HTTP body is the block stream) | `application/octet-stream` |
| success, `FORMAT RowBinary` | 200 | concatenated row-major values | `application/octet-stream` |
| `CREATE`/`INSERT`/`DROP` | 200 | empty | `X-ClickHouse-Summary` |
| any `ClickHouseError` | 500 | `Code: <code>. <name>: <message>` + newline | `X-ClickHouse-Exception-Code: <code>`, `X-ClickHouse-Summary` |
| auth failure | 403 or 401 (existing path) | `Code: 516. AUTHENTICATION_FAILED` | — |
| request framing failure | 400 | short reason | — |

`write_http` changes from `&str` to `&[u8]` and takes a `content_type`; this is required for
`Native`/`RowBinary`. The current `render` returning `(400, String)`
(`crates/handler-clickhouse/src/http.rs:305-320`) is replaced.

### 5.3 Output formats

| Format | Header | Value rendering |
|---|---|---|
| `TSV` | none | integers bare; floats shortest round-trip; strings with `\t`/`\n`/`\\` escaped; `Date` `YYYY-MM-DD`; `DateTime` `YYYY-MM-DD hh:mm:ss` |
| `CSV` | none | RFC 4180 quoting; `\N` for NULL (never in W1) |
| `JSONEachRow` | — | one object per row, keys in projection order, numbers as JSON numbers, strings as JSON strings, dates as strings |
| `Native` | — | §4 blocks, `column_count`/`row_count` per block |
| `RowBinary` | — | §4 values concatenated row-major, no names/types/counts |

W1 writes one block per granule for `Native`; `RowBinary`/`CSV`/`TSV`/`JSONEachRow` stream row by
row with a bounded buffer (`max_format_buffer_bytes`, default 1 MiB), flushing when full.

### 5.4 Statement settings (Q5)

| Setting | Values | Default | Effect |
|---|---|---|---|
| `spacestorage_read_consistency` | `local`, `quorum`, `current_replica` | config `local` | `quorum` on a single-replica table is satisfied by the durable local replica; on a replicated table it is `159`; `current_replica` ≡ `local` in W1 |

Result-size limits (`max_result_rows`, `max_execution_time` and the ClickHouse settings set) are not
silently ignored: an unknown `SETTINGS` key is `36` at parse time, so a W1 statement that names one
is refused before execution. `spacestorage_max_result_rows` is W2 (it needs a spill/stop contract),
and W1 refuses it `36` with "setting not implemented".

`select_sequential_consistency` is accepted as an alias for `spacestorage_read_consistency=quorum`
(Q5). An unknown value is `36`; a value that cannot be met is `159`, never a silent downgrade.

DDL settings are a different, smaller set: only `index_granularity` is accepted in `CREATE TABLE`;
`storage_policy` and every other key are `36 BAD_ARGUMENTS` naming the key (see §8).

## 6. `system.*` surface

### 6.1 W1 tables and columns

| Table | Columns (W1) |
|---|---|
| `system.tables` | `database String`, `name String`, `engine String`, `is_temporary UInt8`, `create_table_query String`, `total_rows UInt64`, `total_bytes UInt64`, `parts UInt64`, `active_parts UInt64`, `sorting_key String`, `partition_key String`, `primary_key String` |
| `system.columns` | `database String`, `table String`, `name String`, `type String`, `position UInt64`, `default_kind String`, `default_expression String`, `compression_codec String` |
| `system.parts` | `database String`, `table String`, `part_name String`, `partition_id String`, `level UInt64`, `rows UInt64`, `bytes_on_disk UInt64`, `active UInt8`, `modification_time UInt64`, `checksum UInt32`, `min_key String`, `max_key String` |
| `system.merges` | `database String`, `table String`, `elapsed Float64`, `progress Float64`, `num_parts UInt64`, `source_part_names String`, `result_part_name String`, `is_mutation UInt8`, `memory_usage UInt64` |

`system.tables`/`columns` read the live catalog; `parts` reads the manifest snapshot; `merges` reads
the scheduler's live jobs. No row is invented: a table with no manifest has `parts = 0`, not a fake
part. `system.columns` omits `is_low_cardinality` and `is_nullable` until W3: W1 has neither
`LowCardinality` nor `Nullable`, and emitting a constant column would be a fabricated row.

Wave corrections are explicit in both directions. `system.merges` is a matrix W2 row **promoted into
W1**: merges already run in W1 (§`contracts/part-format.md`), and without `system.merges` the only
observable of the merge scheduler would be files on disk. `system.databases` and
`system.parts_columns` are matrix W1 rows **demoted to W2**. Both changes are carried into the
matrix-update step of the W0/W1 task list (`plan.md` step 15) with a note, so the tracker and the
gate agree.

### 6.2 Known-but-unbuilt and unknown

| Name | Result |
|---|---|
| `system.databases` | `48` (matrix W1 row re-waved to W2: it needs a database object model) |
| `system.parts_columns` | `48` (matrix W1 row re-waved to W2: derived per-column part stats) |
| `system.settings`, `functions`, `metrics`, `events`, `asynchronous_metrics`, `processes`, `query_log`, `part_log`, `mutations`, `disks`, `storage_policies` | `48`, names the table |
| `system.replicas`, `replication_queue`, `distributed_ddl_queue`, `clusters`, `zookeeper` | `48`, names the table (W4) |
| `system.dictionaries`, `data_skipping_indices` | `48`, names the table (W5) |
| any other `system.<name>` | `60` |

This satisfies CH-SYSTEM-022/024: a table with no backing is omitted from `SELECT *`-style listing
and refused by name on direct access; it is never synthesized.

### 6.2 W4 distributed frames and named refusals

The coordinator and every shard speak the **one** relational IR over `crates/internode`:

| Frame | Type | Payload |
|---|---|---|
| `MSG_DISTRIBUTED_FRAGMENT` | `41` | `DistributedReadRequest { plan_version, shard, query_id, plan, auth }` — a versioned fragment, the caller's principal/namespace/grants, and the statement id |
| `MSG_DISTRIBUTED_CANCEL` | `42` | `DistributedCancel { query_id }` — cancel the in-flight statement the shard registered under that id |

A shard refuses a foreign namespace or missing `READ`/`WRITE` grant as `497 access_denied`
**before** the execution counter moves. A plan/frame version mismatch is `36
plan_version_mismatch` before any shard executes.

W4 coordinator refusals (each names the shard(s) involved):

| Situation | Code | Name |
|---|---|---|
| insert quorum above a shard's ready replica count, or a durable ack missing | `159` | `insert_quorum_not_met` |
| a contacted shard returned an error (default, `skip_unavailable_shards = 0`) | `159` | `distributed_shard_failure` |
| a shard exceeded `spacestorage_distributed_shard_timeout_ms` | `159` | `shard_timeout` (carried in the `distributed_shard_failure` detail) |
| no ready replica for a shard, or no endpoint on the fabric | `159` | `shard_unavailable` |
| failed shards above `spacestorage_max_unavailable_shards` with the opt-in | `159` | `partial_shard_budget_exceeded` |
| shard result column count/name/type cannot be unified | `53` | `distributed_schema` (`TYPE_MISMATCH`) |
| merge shape with no correct partial-state protocol (argMin/argMax, `-State`/`-Merge` input, `DISTINCT` aggregate, ROLLUP/CUBE/TOTALS) | `48` | `distributed_merge` |
| `INSERT … SELECT` into a `Distributed` table (needs T183 dedup identity) | `48` | `distributed_insert` |

A shard's schema is validated and unified (`implicit_unify`) before a row is merged; there is no
per-row cast failure that silently drops a column.

## 7. W1 limitations (stated, not hidden)

1. **Native Query frame**: only the simplified frame is parsed; a stock `clickhouse-client` will not
   complete a query (W7). Hello/Data/Exception are conformant so our conformance client and HTTP are
   not the only proof.
2. **Native compression**: refused `48`; `CH-PROTO-007/008` re-waved to W7.
3. **Duplicate on ambiguous retry**: if the WAL is durable and the ack is lost, a retry inserts the
   rows again. This is ClickHouse's own non-replicated behaviour; replicated-insert dedup identity
   is W4 (FR-CH-146). A partial `INSERT` retry has the same limitation, and W1 has no insert
   idempotency key (`manifest-and-recovery.md` §3.1.1).
4. **`system.databases`/`parts_columns`**: refused `48`, re-waved from matrix W1 to W2.
5. **`system.merges`**: shipped in W1 although the matrix lists it as W2 (see §6.1).
6. **`FORMAT` on native**: `Native` (or absent) only; any other value is `36`, because the native
   protocol is always columnar.
7. **HTTP compression** (`Accept-Encoding: gzip`): not implemented; the response is identity. A
   client requesting gzip is served identity, which is legal HTTP; it is not a silent downgrade of a
   ClickHouse-specific feature.
8. **No query parameters** (`{name:Type}`): `48` (FR-CH-021 is W2); the server never interpolates a
   value into SQL.

## 8. Refusal matrix (one row per W1 unsupported surface)

| Surface | Example | Code | Message contains |
|---|---|---|---|
| statement | `ALTER TABLE …`, `TRUNCATE`, `RENAME`, `EXCHANGE`, `OPTIMIZE` | 48 | statement name |
| select clause | `GROUP BY`, `HAVING`, `DISTINCT`, `JOIN`, `PREWHERE`, `ARRAY JOIN`, `FINAL`, `SAMPLE`, `WITH`, `UNION`, `OVER` | 48 | clause name |
| subquery | `FROM (SELECT …)`, `IN (SELECT …)`, `EXISTS` | 48 | "subquery" |
| function (unknown) | `count()`, `sum(x)`, `toDate(x)`, `CAST(x AS T)` | 46 | function name |
| partition helper outside `PARTITION BY` | `toYYYYMM(x)` / `toYYYYMMDD(x)` in `SELECT`/`WHERE`/`ORDER BY` | 46 | function name (they are accepted only inside `PARTITION BY`) |
| table function | `url()`, `file()`, `s3()`, `hdfs()`, `jdbc()`, `mysql()`, `postgresql()`, `sqlite()`, `odbc()`, `remote()`, `remoteSecure()` | 48 | function name; no path/socket opened |
| output redirect | `INTO OUTFILE`, `INTO S3`, `FORMAT … INTO` | 48 | clause |
| operator | `LIKE`, `ILIKE`, `REGEXP`, `IS NULL` | 48 | operator |
| type | `Nullable`, `LowCardinality`, `Decimal`, `Enum8/16`, `IPv4/6`, `Date32`, `DateTime64`, `Float32`, `Bool`, `UUID`, arrays/tuples/maps/JSON | 48 | type name as written |
| table key | `CREATE … ORDER BY f` / `PRIMARY KEY f` with `f Float64` | 36 | column name |
| engine | `Log`, `TinyLog`, `StripeLog`, `Memory`, `Null`, `Set`, `Join`, `Buffer`, `Distributed`, `Replicated*`, `File`, `URL`, `S3`, `HDFS`, `JDBC`, `MySQL`, `PostgreSQL`, `SQLite`, `ODBC` | 48 | engine name |
| DDL clause | `TTL`, `SAMPLE BY`, `AS SELECT`, `ON CLUSTER`, `ADD/DROP INDEX`, `PROJECTION` | 48 | clause name |
| DDL setting | `SETTINGS storage_policy = …` or any key other than `index_granularity` | 36 | key name |
| insert form | `INSERT … FORMAT`, `INSERT … SETTINGS`, parameterized values | 48 | form |
| format | any not in §5.3 | 48 | format name |
| system | §6.2 | 48/60 | table name |
| multi-statement | two statements in one request | 48 | "multi-statement" |
| native compression | non-zero compression | 48 | "native block compression" |
| read consistency | `quorum` on a replicated descriptor (never W1) | 159 | requested/available |
| admission | concurrency limit | 202 | limit and current |
| quota | namespace bytes/objects/ops | 201 | quota unit |
| RBAC | missing verb on table | 497 | verb and object |
| memory | sort/memtable over budget | 241 | observed and limit |

Every row is exercised by a conformance test on both transports (`ch_core_gate`,
`ch_core_wire`). The escape-hatch rows are the evidence for FR-CH-106 (external engines/table
functions refused with no attempt to open the target), FR-CH-192 (`FORMAT`/`INTO OUTFILE`
semantics), and FR-CH-245 (no SQL surface reads/writes a product-internal file, socket, secret, or
metadata path). W1 refuses every table function, including the product-native safe subset
(`numbers()`, `values()`); FR-CH-180's safe subset is W2.

## 9. Test obligations

1. Native Hello bytes match the documented field order (golden hex).
2. A `SELECT` over all 13 types produces a Data block whose bytes decode with an independent
   reader implemented in the test; column order/names/types match the projection.
3. An `Exception` for each code in §2 has the right `code`, `name`, and no stack trace.
4. HTTP: status/header/body for success and for one error of each class; `Native`/`RowBinary`
   bodies are byte-identical to the format encoder's output.
5. The refusal matrix runs twice (native, HTTP) and asserts code equality.
6. `system.tables|columns|parts|merges` reflect a create/insert/flush/merge in order, and an
   unbacked name refuses.
7. A `quorum` read on a single-replica table succeeds; an unknown value is `36`.
