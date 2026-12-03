# Contract: result metadata, prepared statements, and the metadata id

**Feature**: `specs/024-cassandra-native-protocol` | **Surface**: `RESULT`
bodies | **Code**: `crates/handler-cassandra/src/native.rs`
(`encode_rows`, `metadata_block`, `result_metadata_id`, `encode_prepared`)

## ROWS metadata block — FR-CNP-040

`RESULT` kind `0x0002` (rows), then **in this order**:

```
[int] flags
[int] column count
[bytes] paging state          — only when flags & 0x0002 (has_more_pages)
[short bytes] new metadata id — only when flags & 0x0008 (metadata_changed, v5)
[string] keyspace, [string] table — only when flags & 0x0001 (global spec)
  per column: [string] ks, [string] table (when not global), [string] name,
              [option] type
[int] row count
rows…
```

| Flag | Value |
| --- | --- |
| Global_tables_spec | `0x0001` |
| Has_more_pages | `0x0002` |
| No_metadata | `0x0004` |
| Metadata_changed (v5) | `0x0008` |

`META_NO_METADATA` is set when the client sent `SKIP_METADATA` and the
metadata has not changed, or when the column list is empty (DDL, plain
`INSERT`) — in which case no id is fabricated either (spec edge case).

## Result-metadata id — FR-CNP-041/042

- `result_metadata_id(columns)` = SHA-256 over the metadata block, first 16
  bytes. **Cassandra uses MD5; truncated SHA-256 is the documented deviation** —
  drivers treat the id as opaque and compare for equality, and the id is
  stable for an unchanged result shape and changes when the columns change.
- `EXECUTE` echoes the client's cached id; the server compares it with the
  id computed from the columns actually returned.
  - Match + `SKIP_METADATA` → rows without a metadata block, no
    `METADATA_CHANGED`.
  - Stale or **null** id → full metadata, `METADATA_CHANGED` set, and the new
    `[short bytes]` id emitted after the paging state.
- `PREPARE` metadata names each result column with the table's keyspace so a
  fully qualified statement's id matches the id computed at execution time
  (FR-CNP-044).
- LWT (`INSERT … IF NOT EXISTS`, `… IF …`) results **always carry metadata**
  and **never** set `METADATA_CHANGED` (CASSANDRA-13992) — FR-CNP-043.

## PREPARED — FR-CNP-036/037

`RESULT` kind `0x0004`:

```
[short bytes] statement id
[bytes] result_metadata_id       — v5 only
bind metadata: [int] flags, [int] bind column count, [int] pk_index count,
               [short] pk_index_1..n, then column specs (as above)
result metadata: as ROWS (flags, count, specs)
```

An `EXECUTE` naming an unknown statement id returns `ERROR UNPREPARED
(0x2500)` carrying that id so the driver can re-prepare (spec edge case).

## Column type ids — ⚠ DEFECT (research F-1)

Column specs carry the `[option]` type id from `native.rs`'s `TYPE_*` table.
**The block from `Timestamp` through `Duration` is off by one versus the
authoritative protocol table** (verified against the Cassandra 4.1 v4, 4.1 v5,
and 5.0 v5 spec docs):

| Type | This build emits | Protocol says |
| --- | --- | --- |
| (unassigned) | — | `0x000A` is not a type id |
| Timestamp | `0x000A` | `0x000B` |
| Uuid | `0x000B` | `0x000C` |
| Varchar/Text | `0x000C` | `0x000D` |
| Varint | `0x000D` | `0x000E` |
| Timeuuid | `0x000E` | `0x000F` |
| Inet | `0x000F` | `0x0010` |
| Date | `0x0010` | `0x0011` |
| Time | `0x0011` | `0x0012` |
| Smallint | `0x0012` | `0x0013` |
| Tinyint | `0x0013` | `0x0014` |
| Duration | `0x0014` | `0x0015` |

`0x0000`–`0x0009` (Custom…Int) and the collection types (`0x0020` List,
`0x0021` Map, `0x0022` Set, `0x0030` UDT, `0x0031` Tuple) are correct. A real
driver receiving `0x000A` treats it as an unknown type code and skips the
entire result set (verified in `python-driver`'s `read_type`). This affects
**v4 and v5 alike**, and the unit test
`type_ids_match_the_protocol_table` asserts the wrong table
(`Text == 0x000C`), which is exactly the FR-CNP-081 shared-misreading class —
now caught by cross-verification. **Fixing this is work item W-1**; the fix
touches constants and the unit test, not the layout in this contract.

## Evidence

| Claim | Test |
| --- | --- |
| Metadata id match / stale / null | `v5_execute_reports_stale_result_metadata` |
| LWT metadata always present, flag never set | `lwt_result_always_carries_metadata` (task T046b) |
| Prepared statements + paging (v4) | `prepare_execute_and_paging` |
| LWT `[applied]` results | `batch_and_lwt_results` |
| Rows decode over the wire | `negotiate_authenticate_and_run_cql`, `system_tables_are_queryable_over_the_wire` |

**Gap carried to the work list**: no wire test decodes a *typed* row and
asserts the spec's type ids (that test would have caught F-1 and guards the
fix).
