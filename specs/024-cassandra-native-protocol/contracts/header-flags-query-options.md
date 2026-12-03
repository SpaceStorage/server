# Contract: envelope header flags and query options

**Feature**: `specs/024-cassandra-native-protocol` | **Surface**: request
envelope flags, reply decoration, and the option blocks of `QUERY` /
`EXECUTE` / `BATCH` | **Code**: `crates/handler-cassandra/src/native.rs`,
`handler.rs`

## Envelope header flags

Parsed on requests (`native.rs`):

| Flag | Value | Behaviour |
| --- | --- | --- |
| `TRACING` | `0x02` | Statement is traced; reply is decorated (see tracing contract) |
| `CUSTOM_PAYLOAD` | `0x04` | Body is prefixed with a `[bytes map]`; parsed, then **dropped** |

Set on replies only:

| Flag | Value | Behaviour |
| --- | --- | --- |
| `TRACING` | `0x02` | Body begins with the `[uuid]` trace id |
| `WARNING` | `0x08` | Body carries a `[string list]` of warnings |

`0x08` has no request meaning in the envelope header (inside the *query options*
flags the same bit is `Paging_state`, a different field — see the table below).

Reply body prefix order — cross-checked against `python-driver`
`decode_message`: **`[uuid]` trace id first, then `[string list]` warnings**
(`handler.rs::decorate_replies`); the custom-payload position exists in the
protocol order but this build never emits one. Both reply flags are set only
when the corresponding prefix is actually present.

## Custom payloads — FR-CNP-055

`QUERY`, `PREPARE`, `EXECUTE`, and `BATCH` all parse the `[bytes map]` when
`0x04` is set so the message stays in sync, then drop it. No keys are honoured
(`spacestorage.*` keys included — see `002-reconciliation.md`), nothing is
echoed. The drop is a documented limitation, not an accident.

## QUERY / EXECUTE option block — FR-CNP-030

After the query long-string (and, for `EXECUTE`, the statement id and v5
result-metadata id): `[consistency short]` then flags — one byte on v4, `[int]`
on v5 — then the flag-ordered optional fields:

| Flag | Value | Field | Rule |
| --- | --- | --- | --- |
| Values | `0x01` | `[n][value_1..n]` (concatenated array) | named values with `0x40` |
| Skip_metadata | `0x02` | — | sets `META_NO_METADATA` on the ROWS reply |
| Page_size | `0x04` | `[int]` | `0` → `PROTOCOL_ERROR` "The page size cannot be 0"; negative refused; flag absent ⇒ unlimited (FR-CNP-032) |
| Paging_state | `0x08` | `[bytes]` | opaque; echoed with `META_HAS_MORE_PAGES` when rows remain |
| Serial_consistency | `0x10` | `[short]` | must be `SERIAL 0x0008` or `LOCAL_SERIAL 0x0009`, else `PROTOCOL_ERROR`; behaviour-neutral, documented (FR-CNP-034) |
| Default_timestamp | `0x20` | `[long]` | applied only when the statement has no `USING TIMESTAMP` (FR-CNP-033, `apply_default_timestamp`) |
| Names_for_values | `0x40` | named values | accepted |
| Keyspace (v5) | `0x80` | `[string]` | honoured per statement (FR-CNP-036 analogue for QUERY) |
| Now_in_seconds (v5) | `0x100` | `[int]` | **refused** with `PROTOCOL_ERROR` naming the option — the executor has no injectable clock (FR-CNP-035) |
| Page_size_in_bytes | `0x400` | `[int]` | byte budget; requires `PAGE_SIZE` (`0x04`) to be set too (`0x404`); always returns ≥ 1 row and sets a paging state when rows remain; **refused on aggregation** with `INVALID` (`0x2200`) and Cassandra's message "Paging in bytes cannot be specified for aggregation queries" (FR-CNP-031; Java `SelectStatement` raises `InvalidRequestException`, which is `INVALID`, not a protocol error) |

### Byte paging is a Cassandra 6.0 extension gated on `PAGE_UNIT`

The v5 spec in the reference tree (6.0-alpha3, §4.1.4) assigns
`0x00000400: Page_size_in_bytes` and calls it "an extension introduced in
Cassandra 6.0"; Java `QueryOptions.Flag.PAGE_SIZE_IN_BYTES` is `1 << 10` =
`0x400`, i.e. the constant is right. Two obligations follow, neither met yet:

1. The same section requires the client to "check that the server advertises
   `BYTES` in `PAGE_UNIT`" (§4.2.4), and Java's `OptionsMessage` puts
   `PageSize.PageUnit.values()` (`ROWS`, `BYTES`) into `SUPPORTED`. Our
   `SUPPORTED` carries no `PAGE_UNIT`, so no conforming client sets `0x400`
   and the byte-paging path is undiscoverable. **Work item W-9** adds
   `PAGE_UNIT: ROWS` (plus `BYTES` on v5).
2. `SelectStatement` refuses a byte budget on an aggregation query
   (`InvalidRequestException`); accepting and ignoring it is the silent no-op
   FR-CNP-070 forbids. **Work item W-9** adds the refusal.

The v4 spec has neither the bit nor `PAGE_UNIT` (verified: 0 matches), so a v4
session must never be offered `BYTES`. Byte requests may still fall back to
row pages when a cluster is mixed-version; this build is single-coordinator,
so it does not need the fallback warning.

Validation is centralized in `handler.rs::validate_query_options` and applies
identically to `QUERY`, `EXECUTE`, and `BATCH` (FR-CNP-038).

## PREPARE (v5) — FR-CNP-036

`PREPARE` = `[long string] query`, then (v5) `[int] flags` and optional
keyspace `[string]` when the `0x01` prepare-flags bit is set; both are parsed.
Reply: `RESULT PREPARED` (see result-metadata contract).

## BATCH — FR-CNP-038

`[byte] type` (`0` logged, `1` unlogged, `2` counter), `[short] n`, then per
query either kind-0 (`[long string]` CQL) or kind-1 (`[short bytes]` prepared
id) with the protocol's concatenated `[value]` array; then the same
consistency + flags + optional fields block as `QUERY`, validated by the same
rules.

## Warnings — FR-CNP-054

`statement_warnings` (`handler.rs`) produces warning strings at least for an
aggregation without a partition key and for `ALLOW FILTERING`; the reply sets
header flag `0x08` and prefixes the `[string list]`. A fully keyed read
carries neither the flag nor the bytes.

## Evidence

| Claim | Test |
| --- | --- |
| v5 flags decoded (incl. skip_metadata, page_size) | `native.rs` unit tests (`type_ids…` neighbours: options decode asserts) |
| Byte-budget paging | `v5_page_size_in_bytes_limits_the_page_by_size` |
| Default timestamp applied | `v5_default_timestamp_is_applied_to_writes` |
| `now_in_seconds` refused | `v5_now_in_seconds_is_refused_explicitly` |
| Warnings on aggregation | `aggregate_without_partition_key_returns_a_warning` |
| Batch + LWT over the wire | `batch_and_lwt_results` |

**Gaps carried to the work list**: STARTUP `KEYSPACE` honoured end to end
(FR-CNP-005); v5 `PREPARE` flags+keyspace over the wire (FR-CNP-036); `BATCH`
option validation over the wire (FR-CNP-038).

## Deviations

- `now_in_seconds`: unsupported **by decision** (refused, named) — capability
  row "Unsupported by decision".
- Serial consistency: validated only, behaviour-neutral — capability row
  "Partial".
- Custom payloads: parsed then dropped — capability row "Partial".
- `Page_size_in_bytes` bit `0x400`: a Cassandra 6.0 extension carried in v5;
  currently unadvertised, and the aggregation refusal is missing (W-9).
- Page size `0`: refused with Cassandra's own message ("The page size cannot be
  0", `QueryMessage.java`). A negative size is refused here too; Cassandra
  rejects it via `Preconditions.checkArgument`, which is stricter than a
  protocol error, so this build's `PROTOCOL_ERROR` is a documented equivalent,
  not a byte-identical reproduction.
- `PAGE_UNIT`: absent from `SUPPORTED` today; W-9 adds `ROWS`/`BYTES`.
