# Contract — `CLP1` part format

**Feature**: `specs/025-clickhouse-analytics` | **W1** | **Date**: 2026-12-03
**Owner**: `crates/columnar/src/part/` | **Block framing**: `crates/codec`
**Normative for**: FR-CH-064–070, FR-CH-086–090, NFR-CH-003.

## 1. Conventions

- All integers are **little-endian** unless a section explicitly says big-endian.
- Offsets are absolute byte offsets from the start of the part file.
- Strings are `len u32 | bytes` (UTF-8), except inside the key encoding (§5).
- A part is immutable once the manifest references it. The writer never edits a published file.
- `SSB1` is the block framing from `crates/codec/src/block.rs:1-30`:
  `magic(4) | format_version(2) | encoding_id(2) | codec_id(2) | uncompressed_len(4) |
  payload_len(4) | crc32(4) | flags(2) | [encryption header]`. The part format does not redefine it.

## 2. File layout

```text
offset 0                header
header_len              block region        (granule 0 col 0 .. granule G-1 col C-1)
granules_offset         granule table       (row ranges)
key_index_offset        sparse key index
marks_offset            mark table
summaries_offset        min/max summaries
footer_offset           footer body
file_len - 8            footer_crc32 u32 | footer_len u32
```

`footer_len` counts the footer body + the trailing 8 bytes, so a reader locates the footer from the
last four bytes even when the header is unreadable.

## 3. Header

| Field | Type | Value / invariant |
|---|---|---|
| `magic` | `[u8;4]` | `CLP1` |
| `format_version` | `u16` | `1`; a newer version is refused, never guessed |
| `flags` | `u16` | bit 0 = encrypted, bit 1 = has partition, bits 2–15 reserved 0 |
| `header_len` | `u32` | `>= 40`, equals `blocks_offset` |
| `table_id` | `[u8;16]` | table UUID |
| `part_name` | string | `<partition_id>/<level>-<seq>.part` |
| `partition_id` | string | `""` when unpartitioned |
| `level` | `u8` | `0..=7` in W1 |
| `seq` | `u64` | per `(partition, level)` |
| `schema_version` | `u64` | must match the descriptor at read time |

`table_id` + `part_name` are the AEAD associated data prefix when `flags.encrypted = 1`.

## 4. Block region

For each granule `g` in `0..G` and column `c` in `0..C`, in that order, one `SSB1` block:

```text
SSB1 header (from crates/codec)
payload (compressed per codec_id; may be encrypted per flags)
```

After decompression/decryption the payload is:

```text
row_count       u32      // must equal granule.rows
null_len        u32      // 0 in W1; > 0 is refused until W3
null_bitmap     [u8; null_len]   // LSB-first, bit i = row i is NULL
encoded_rows    bytes    // encoding_id from the SSB1 header
```

`row_count` is repeated so a corrupt/mismatched mark is caught before decoding. `encoding_id` and
`codec_id` are per block; a part may mix encodings and codecs (the `021` T133 property).

### 4.1 W1 encodings (`encoding_id`)

| Domain | Encoding id | Payload |
|---|---|---|
| `Uint8` | `Plain` | `rows` bytes |
| `Uint16` | `Plain` | `2*rows` LE |
| `Uint32` | `Plain` | `4*rows` LE |
| `Uint64` | `Plain` | `8*rows` LE |
| `Int8` | `Plain` | `rows` bytes, two's complement |
| `Int16` | `Plain` | `2*rows` LE |
| `Int32` | `Plain` | `4*rows` LE |
| `Int64` | `Plain` | `8*rows` LE |
| `Float64` | `Plain` | `8*rows` IEEE-754 LE bits |
| `Utf8` | `Plain` | per row `len u32 | bytes` |
| `FixedString{len}` | `Plain` | `len*rows`, zero-padded on write |
| `Date` | `Plain` | `2*rows` LE, days since 1970-01-01 |
| `DateTime` | `Plain` | `4*rows` LE, seconds since epoch UTC |

A block whose payload length disagrees with its domain/row count is a format error: quarantine the
part, do not truncate the read.

`Delta`/`Delta1`/`Gorilla`/`Dictionary` ids are accepted by the reader for forward compatibility but
W1 writes `Plain` only. A part containing an encoding the reader cannot decode is quarantined with
the encoding id, never served partially.

## 5. Key encoding (order-preserving)

Used by the sparse key index, min/max summaries, and `ColumnarPrune::Bound`. It is **big-endian**
and deliberately different from the data encoding.

| Domain | Encoding |
|---|---|
| `Uint8/16/32/64` | big-endian, no padding |
| `Int8/16/32/64` | big-endian of `value XOR sign_bit` (MSB flipped) |
| `Date` | big-endian `u16` days |
| `DateTime` | big-endian `u32` seconds |
| `Utf8` | each `0x00` byte becomes `0x00 0xFF`; terminate with `0x00 0x00` |
| `FixedString{len}` | exactly `len` raw bytes (width known from the descriptor) |
| `Float64` | **not allowed** as a table key in W1 (DDL refuses it `36`); on a data column no min/max summary is written (`present = 0`) |

A composite key concatenates its columns in `ORDER BY` order. Because strings self-terminate and
fixed types have known widths, the concatenation is unambiguous and byte comparison equals ClickHouse
ordering for these types. `-0.0`/`NaN` never reach a key.

## 6. Granule table

`G` entries of:

| Field | Type |
|---|---|
| `first_row` | `u64` |
| `rows` | `u32` (1..=index_granularity; the last may be short) |

`first_row` is cumulative; `first_row + rows` equals the next entry's `first_row`, and the last
equals the part's `row_count`. A gap or overlap is a format error.

## 7. Sparse key index

`G` entries of:

| Field | Type |
|---|---|
| `key_len` | `u32` |
| `key` | `key_len` bytes (encoded per §5) |
| `data_offset` | `u64` (absolute offset of granule `g`, column 0's `SSB1` header) |

The index is sorted ascending by key bytes. Lookup: `partition_point(|e| e.key <= target)`, then
scan from that granule. Duplicate keys are allowed (two rows with the same key in different
granules); the index never contains two entries for the same first row.

## 8. Mark table

`G * C` entries, row-major by `(granule, column)`:

| Field | Type | Meaning |
|---|---|---|
| `offset` | `u64` | absolute offset of the `SSB1` header |
| `block_len` | `u32` | header + compressed payload length |
| `compressed_len` | `u32` | payload length as stored |
| `uncompressed_len` | `u32` | payload length after decompress/decrypt |

A mark is valid only if `offset + block_len <= summaries_offset`. The reader checks this before
allocating a buffer from `uncompressed_len` (bounded by `max_block_bytes`).

## 9. Summary table

`G * C` entries, row-major:

| Field | Type | Meaning |
|---|---|---|
| `present` | `u8` | `1` = min/max usable; `0` = no summary (disables pruning) |
| `min_len` | `u32` | 0 when `present = 0` |
| `min` | bytes | encoded per §5 |
| `max_len` | `u32` | 0 when `present = 0` |
| `max` | bytes | encoded per §5 |

`present = 0` is written for `Float64` (NaN risk) and for an empty granule (never produced). A
summary never causes a granule to be skipped unless the executor's predicate range is fully outside
`[min, max]` **and** the column's domain is in the safe set (integers, dates, strings).

## 10. Footer

Footer body:

| Field | Type | Value |
|---|---|---|
| `magic` | `[u8;4]` | `CLF1` |
| `footer_version` | `u16` | `1` |
| `part_format_version` | `u16` | `1` |
| `table_id` | `[u8;16]` | repeated for self-description |
| `column_count` | `u16` | `C` |
| `granule_count` | `u32` | `G` |
| `index_granularity` | `u32` | table value |
| `row_count` | `u64` | total rows |
| `schema_version` | `u64` | descriptor version |
| `flushed_lsn` | `u64` | highest lsn represented |
| `level` | `u8` | |
| `seq` | `u64` | |
| `partition_id` | string | |
| `min_ts` | `i64` | partition-column lower bound; `i64::MIN` = none |
| `max_ts` | `i64` | partition-column upper bound; `i64::MAX` = none |
| `blocks_offset` | `u64` | `header_len` |
| `granules_offset` | `u64` | |
| `key_index_offset` | `u64` | |
| `marks_offset` | `u64` | |
| `summaries_offset` | `u64` | |
| `footer_body_len` | `u32` | bytes before `footer_crc32` |
| `parts_count` | `u16` | 1 in W1 (reserved for a future multi-part container) |

Then `footer_crc32 u32` over the footer body, then `footer_len u32`.

Validation order at open:

1. last 4 bytes → `footer_len`; `footer_len <= file_len`; footer starts at `file_len - footer_len`.
2. `footer_crc32` over the body; mismatch → quarantine.
3. `CLF1`/version/`part_format_version`; newer → quarantine with "format version".
4. Section offsets are monotonic, within the file, and each section's implied length fits.
5. `header.table_id == footer.table_id`, `header.part_name` parses to `level`/`seq`/`partition_id`
   equal to the footer, and `min_ts <= max_ts` unless both are the "none" sentinels.
6. `granule_count * column_count` equals the mark/summary entry counts (overflow-checked).
7. `row_count`, granule ranges, and every block's `row_count` agree.

Any failure is a quarantine, never a best-effort read (FR-CH-087).

## 11. Encryption seam

W1 writes `flags.encrypted = 0` (cleartext). The seam is:

- `PartWriterConfig { cipher: Option<SharedPartCipher>, .. }` from day one.
- When a cipher is present, each `SSB1` block is sealed with the `crates/codec` AEAD header, and
  the associated data is `table_id || part_name || granule u32 LE || column u16 LE`.
- A wrong key fails the block CRC/AEAD tag and quarantines the part; it never returns plaintext.
- `flags.encrypted` is set iff every block carries an encryption header; a mixed part is invalid.

This satisfies FR-CH-089 without enabling encryption in W1; enabling it later is a per-table config
change, not a format rewrite. **W7 is the wave that enables it**: turn on `SharedPartCipher`, assert
the correct key round-trips, and assert a wrong key fails closed (quarantine, no partial plaintext).
The AEAD header position is already fixed in §3, so W7 adds no format version bump.

## 12. Writer and reader algorithms

### 12.1 Write

```text
1. validate: row_count > 0, every column block encodes, key columns non-float,
   rows sorted by key (stable), index_granularity > 0
2. build blocks in memory per granule (bounded by max_block_bytes)
3. write header placeholder, then blocks; record marks and offsets
4. write granule table, key index, marks, summaries
5. write footer body, compute footer_crc32, write crc + footer_len
6. fsync file
7. rename <part>.tmp -> <part> (same directory), fsync directory
8. return PartMeta; the caller publishes it via the manifest
```

A crash before step 7 leaves a `.tmp`; before manifest publication the final file is an orphan. The
reaper deletes both (manifest is the only authority).

### 12.2 Read

```text
1. open + validate footer (§10); quarantine on failure
2. binary-search the key index for the first candidate granule (if key bounds exist)
3. for each candidate granule:
     a. skip if summary range excludes the predicate (safe domains only)
     b. read only projected columns' marks
     c. slice block_len, verify SSB1 header, decompress, verify CRC
     d. decode into ColumnBatch
4. return batches plus counters { parts_read, granules_read, rows_read, bytes_read }
```

A read never loads a column that is not projected, and never decodes a granule whose summary proves
it irrelevant. Those two facts are asserted by counters, not by a comment.

## 13. Limits

| Limit | Value | Refusal |
|---|---|---|
| `index_granularity` | `1..=1_048_576` | `36` at DDL |
| `row_count` per part | `u32::MAX` granules × granularity, practical cap by config | `36`/`241` |
| `uncompressed_len` per block | `max_block_bytes` (default 64 MiB) | quarantine / `241` on write |
| `key_len` | `<= 4096` bytes | `36` at DDL |
| `FixedString(N)` | `1..=65535` | `36` |
| `column_count` | `<= 1024` | `36` at DDL |

## 14. Test obligations

1. Round-trip every W1 domain at `rows = 1`, `rows = granularity - 1`, `rows = granularity`,
   `rows = granularity + 1`.
2. Golden bytes for a two-column, two-granule part (header, one block, marks, footer) checked into
   the test as a hex fixture; a format change breaks it intentionally.
3. Corrupt one byte in: header magic, block CRC, mark offset, summary, footer CRC. Each must
   quarantine and report the reason; none may panic or return partial rows.
4. A part with a `Delta`-encoded block reads correctly; a part with an unknown encoding id is
   quarantined.
5. Key index binary search returns the correct granule for low/high/exact/missing keys, including a
   duplicate key across granules.
6. A string key with embedded `0x00` sorts and round-trips (escaping test).
7. Encryption seam: with a test cipher, a correct key round-trips and a wrong key quarantines.
