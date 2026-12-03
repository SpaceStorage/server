# Contract — Segment Format v1 (`SGF1` over `SSB1`)

**Feature**: `specs/023-opensearch` | **Consumers**: `crates/search/src/seg/*`, `crates/codec`, conformance `os_seg_*`, fuzz targets | **Decision**: R2–R5

This contract is normative. A reader that encounters a value outside it MUST refuse with a named error; it MUST NOT guess, reinterpret or partially apply.

---

## 1. File image

```text
offset 0
  ┌─────────────────────────────────────────────┐
  │ SSB1 block 0        (section payload chunk) │  ← codec owns framing
  ├─────────────────────────────────────────────┤
  │ SSB1 block 1 …                              │
  ├─────────────────────────────────────────────┤
  │ SSB1 block N        (CHUNK_INDEX blocks)    │
  ├─────────────────────────────────────────────┤
  │ SGF1 footer                                 │
  └─────────────────────────────────────────────┘ EOF
```

- Every payload chunk is framed by `spacestorage_codec::block::BlockHeader` exactly as defined in `crates/codec/src/block.rs`: `magic "SSB1" | format_version u16 = 1 | encoding_id u16 | codec_id u16 | uncompressed_len u32 | payload_len u32 | crc32 u32 | flags u16`, then the 18-byte AEAD header when `BlockFlags::ENCRYPTED` is set.
- `crc32` is over the payload **before encryption**. A wrong key is therefore distinguishable from a corrupt block.
- Encoding ids are frozen: `0 Plain`, `1 Delta` (delta-of-delta), `2 Delta1` (first-order), `3 Gorilla`, `4 Dictionary`, `5 Rle`.
- Codec ids are frozen: `0 None`, `1 Snappy`, `2 Zstd`, `3 Lz4`.
- The search layer MUST NOT add an encoding id or codec id. Search-specific physical types (e.g. t-digest centroids) are carried in a section payload header, not in `encoding_id`.
- The footer is mandatory and last. A segment without a well-formed `SGF1` footer is unreadable and is reported as such.

### 1.1 Write order and durability

```text
write blocks → write CHUNK_INDEX → write footer → fsync(file) → rename(tmp → final) → fsync(dir)
```

`seg/<uuid>.seg.tmp` is never opened for reading. Orphan `.tmp` files and `.del` files with no segment are reaped at shard open (`contracts/persistence-v1.md` §6).

---

## 2. Footer

All integers little-endian. `SGF1` magic is **first**, so a reader can validate a candidate footer before trusting lengths.

```text
struct Footer {
    magic: [u8;4] = b"SGF1",
    version: u16,                 // MUST be 1
    segment_id: Uuid,             // 16 bytes
    index_uuid: Uuid,             // 16 bytes
    shard_id: u32,
    doc_count: u32,               // live docs at creation
    max_doc: u32,                 // doc ids are 0..max_doc
    created_lsn: u64,
    field_count: u16,
    fields: [FieldEntry; field_count],
    section_count: u16,
    sections: [SectionEntry; section_count],
    chunk_index_off: u64,
    chunk_index_len: u32,
    crc32: u32,                   // over bytes [0 .. crc32_offset)
    footer_len: u32,              // whole footer length; reader seeks EOF-4
}

struct FieldEntry {
    field_id: u16,                // 1..=field_count; 0 reserved
    type_id: u8,                  // §2
    flags: u16,                   // §3
    name_len: u16,
    name: [u8; name_len],         // UTF-8, validated
}

struct SectionEntry {
    section_id: u16,              // §4
    field_id: u16,                // 0xFFFF = segment-wide
    codec_id: u16,                // 0..=3
    encoding_id: u16,             // 0..=5
    first_block_off: u64,
    block_count: u32,
    item_count: u64,              // terms | docs | values | entries
    uncompressed_bytes: u64,
}
```

### 2.1 Reader rules

1. Seek to `len - 4`, read `footer_len`, seek to `len - footer_len`, read the footer.
2. Require `magic == "SGF1"`; otherwise `SegmentError::NotASegment`.
3. Require `version == 1`; otherwise `SegmentError::UnsupportedSegmentVersion { found }` with the documented recovery path (reindex from a reachable source; never reinterpret).
4. Verify `crc32`; mismatch → `SegmentError::FooterChecksum`.
5. Require `crc32_offset + 8 == footer_len`; otherwise `SegmentError::FooterLength`.
6. Validate every `first_block_off + block_count` range lies inside `[0, chunk_index_off)` and every block header's `SSB1` magic/version/CRC on first read.
7. Validate `(section_id, field_id)` uniqueness and that every `field_id` referenced by a section exists in `fields`.
8. Validate `doc_count <= max_doc`.
9. A section that is absent means the capability is absent; `_field_caps` MUST NOT advertise it.

---

## 3. Field flags

| Bit | Name | Meaning |
|---|---|---|
| `0x0001` | `INDEXED` | participates in term/numeric query |
| `0x0002` | `DOC_VALUES` | has a `DV_*` section |
| `0x0004` | `STORED` | value retrievable (`_source` or `store: true`) |
| `0x0008` | `NORMS` | has a `NORMS` section (text similarity) |
| `0x0010` | `FREQS` | postings carry term frequency |
| `0x0020` | `POSITIONS` | postings carry positions |
| `0x0040` | `OFFSETS` | postings carry offsets |
| `0x0080` | `MULTI_FIELD` | child of a multi-field parent |
| `0x0100` | `RUNTIME` | runtime/derived, never indexed or stored |
| `0x0200` | `NESTED_ROOT` | nested scope root (parent/child join) |

Unknown bits are preserved and ignored. A flag that contradicts the section set (e.g. `DOC_VALUES` set with no `DV_*`) is `SegmentError::FlagSectionMismatch`.

---

## 4. Section ids

| id | Name | Per | Payload |
|---|---|---|---|
| `1` | `TERMS` | field | front-coded sorted terms + ord + postings offset + doc_freq |
| `2` | `POSTINGS` | field | doc-id deltas, freqs, positions, offsets |
| `3` | `POSITIONS` | field | position/offset streams when separated from `POSTINGS` |
| `4` | `NORMS` | field | `u32` token count per doc, `Delta1` |
| `5` | `DV_ORD` | field | dictionary ordinals per doc (`Delta1`/`Rle`) |
| `6` | `DV_NUM` | field | doc-order values (`Plain` / `Gorilla`) |
| `7` | `DV_SORTED` | field | value-order `(value, doc_id)` pairs |
| `8` | `STORED` | segment | per-doc `_source` / stored fields |
| `9` | `LIVE` | segment | base `roaring` bitmap (one block) |
| `10` | `CHUNK_INDEX` | section | block directory entries |
| `11` | `FIELD_STATS` | segment | per-field doc count, sum length, sum df |
| `12` | `COMPLETION` | field | completion prefix map (term → weight → doc ids) |
| `13` | `PERCOLATOR` | field | term → percolator-query-id postings |
| `14` | `GEO_CELLS` | field | morton cell → doc ids |

A section id outside `1..=14` is `SegmentError::UnknownSection`.

---

## 5. Section payloads

### 5.1 `TERMS`

Per block (≤ 128 terms or 4 KiB of term bytes):

```text
term_count: u16
entries: [TermEntry; term_count]
  shared_prefix_len: u8
  suffix_len: u8
  suffix: [u8; suffix_len]
  term_ord: u32                 // dense, 0-based, stable within the segment
  postings_off: u64             // absolute file offset of the term's postings block
  doc_freq: u32
```

The first term of a block has `shared_prefix_len = 0`. Terms are byte-lexicographic (`Vec<u8>` ordering), not locale collation. `CHUNK_INDEX` for `TERMS` stores `(first_term_prefix[16], block_off)`; a lookup binary-searches on the 16-byte prefix and then scans the block. Prefix queries are a range scan from `prefix` to `prefix ‖ 0xFF…`; wildcard/regexp enumerate the same range and are bounded by `search.max_expand_terms` (default 1 024, refusal `too_many_clauses`).

### 5.2 `POSTINGS`

Per doc block (≤ 4 096 docs):

```text
doc_count: u16
doc_ids: delta1 varint stream (first = absolute, rest = delta)
freqs:   varint stream, present iff FREQS          (freq >= 1)
positions: per doc, position_count varint then delta1 varints, iff POSITIONS
offsets:   per doc, (start, end) delta pairs, iff OFFSETS
```

`index_options` selects: `docs` → ids only; `freqs` → ids + freqs; `positions` → + positions; `offsets` → + offsets. A postings section whose flags disagree with its streams is `SegmentError::PostingsShape`.

### 5.3 `NORMS`

```text
doc_count: u32
lengths: delta1 varint stream (u32 token counts, doc order)
```

`norm(d) = 1 / sqrt(max(1, length(d)))`. Exact `u32`, no 256-entry table (R5). A `NORMS` section with a count ≠ `max_doc` is `SegmentError::NormCount`.

### 5.4 `DV_ORD`

```text
term_count: u32               // matches the field's TERMS term_count
doc_count: u32
ordinals: delta1 varint stream (doc order, 0 = missing/no value)
encoding_note: u8             // 0 = Delta1, 1 = Rle (writer choice, recorded)
```

A value that is missing is ordinal `0`; the dictionary's term 0 is the reserved "missing" sentinel and is never returned by a query.

### 5.5 `DV_NUM`

```text
value_width: u8               // 1|2|4|8|16
doc_count: u32
values: [value_width bytes; doc_count]   // doc order, zero-filled for missing
present: roaring bitmap (optional, when the field is sparse)
```

`value_width` and interpretation come from `type_id` (§2). `Gorilla` is permitted only when the writer records `encoding_id = 3` and the column is not sparse.

### 5.6 `DV_SORTED`

```text
value_width: u8
item_count: u64
entries: [(value[value_width], doc_id u32); item_count]   // ascending by value, then doc_id
```

Binary search on `value` finds the first block; the reader decodes only blocks intersecting the requested range (R17). A duplicate `(value, doc_id)` is `SegmentError::SortedDuplicate`.

### 5.7 `STORED`

```text
entry_count: u32
entries: [ (doc_id u32, len u32, bytes[len]) ; entry_count ]   // doc-id ascending
```

`bytes` is the stored document: `_source` JSON (verbatim, compressed by the block codec) when stored, or a `field → value` map for `store: true` fields. `_source` filtering is applied after decode; the stored bytes are never rewritten. A doc with no `_source` has no entry.

### 5.8 `LIVE`

One `roaring` serialized bitmap (`RoaringBitmap::serialize_into`). Bit `d` set = doc `d` live at segment creation. Deletions since are in the shard `.del`; effective liveness is `base AND NOT delta`. A base bitmap whose length disagrees with `max_doc` is `SegmentError::LiveShape`.

### 5.9 `CHUNK_INDEX`

```text
entry_count: u32
entries: [ (key u64, block_off u64, item_count u32) ; entry_count ]   // ascending by key
```

`key` semantics per section: first doc id (`POSTINGS`, `POSITIONS`, `NORMS`, `STORED`), first value index (`DV_*`), or first-term prefix (`TERMS`). Entries are fixed width so a lookup is a binary search with no decode of the payload.

### 5.10 `FIELD_STATS`

```text
field_count: u16
entries: [ (field_id u16, doc_count u32, sum_total_term_freq u64, sum_doc_freq u64) ]
```

Used by BM25 `idf` without scanning `TERMS`. A `FIELD_STATS` entry for a field with no `TERMS` is `SegmentError::FieldStatsShape`.

---

## 6. Doc-value / postings matrix

| `type_id` | Type | Indexed as | `DV_ORD` | `DV_NUM` | `DV_SORTED` | `STORED` |
|---|---|---|---|---|---|---|
| 1 | `text` | terms+freq+pos | opt (`doc_values`) | — | — | `_source` |
| 2 | `match_only_text` | terms+freq | — | — | — | `_source` |
| 3 | `keyword` | term | ✔ | — | — | `_source` |
| 4 | `constant_keyword` | term | ✔ | — | — | `_source` |
| 5 | `wildcard` | term | ✔ | — | — | `_source` |
| 6 | `long` | sorted | — | ✔ | ✔ | `_source` |
| 7 | `integer` | sorted | — | ✔ | ✔ | `_source` |
| 8 | `short` | sorted | — | ✔ | ✔ | `_source` |
| 9 | `byte` | sorted | — | ✔ | ✔ | `_source` |
| 10 | `double` | sorted | — | ✔ | ✔ | `_source` |
| 11 | `float` | sorted | — | ✔ | ✔ | `_source` |
| 12 | `half_float` | sorted | — | ✔ | ✔ | `_source` |
| 13 | `scaled_float` | sorted | — | ✔ | ✔ | `_source` |
| 14 | `unsigned_long` | sorted | — | ✔ | ✔ | `_source` |
| 15 | `date` | sorted (ms) | — | ✔ | ✔ | `_source` |
| 16 | `date_nanos` | sorted (ns) | — | ✔ | ✔ | `_source` |
| 17 | `boolean` | terms + sorted | ✔ | ✔ | ✔ | `_source` |
| 18 | `ip` | term + sorted | ✔ | — | ✔ (16 B) | `_source` |
| 19 | `binary` | — | — | — | — | ✔ |
| 20 | `geo_point` | cells + lat/lon | — | ✔ (2×f64) | ✔ | `_source` |
| 21 | `geo_shape` | — | — | — | — | ✔ |
| 22 | `object` | children | — | — | — | `_source` |
| 23 | `nested` | children + scope | — | — | — | `_source` |
| 24 | `join` | scope + parent id | ✔ | ✔ | — | `_source` |
| 25 | `rank_feature` | term | — | ✔ | — | `_source` |
| 26 | `rank_features` | term | — | ✔ | — | `_source` |
| 27 | `completion` | `COMPLETION` | — | — | — | `_source` |
| 28 | `token_count` | — | — | ✔ | ✔ | `_source` |
| 29 | `percolator` | `PERCOLATOR` | — | — | — | ✔ |
| 30 | `flat_object` | term | ✔ | — | — | `_source` |
| 31 | `alias` | target | — | — | — | — |
| 32 | `knn_vector` | `vector` engine | — | — | — | `_source` |
| 33 | `derived` | runtime | — | — | — | — |

`type_id` values are stable; a new type appends the next id. A type whose row has no section MUST NOT report the corresponding capability in `_field_caps`.

### 6.1 Aggregation dependencies

| Aggregation | Requires |
|---|---|
| `terms`, `rare_terms`, `significant_terms`, `composite(terms)` | `DV_ORD` + `TERMS` + `FIELD_STATS` |
| `histogram`, `range`, `date_range`, `ip_range`, `date_histogram`, `auto_date_histogram` | `DV_SORTED` (numeric/date/ip) |
| `avg`, `sum`, `min`, `max`, `stats`, `extended_stats`, `value_count`, `median_absolute_deviation`, `weighted_avg`, `matrix_stats`, `boxplot` | `DV_SORTED` |
| `cardinality` | `DV_ORD` (or `DV_SORTED` for numeric) + HLL |
| `percentiles`, `percentile_ranks` | `DV_SORTED` + t-digest |
| `top_hits` | `STORED` + `DV_SORTED` for sort |
| `geo_distance`, `geohash_grid`, `geotile_grid`, `geo_bounds`, `geo_centroid` | `GEO_CELLS` + `DV_NUM` |
| `nested`, `reverse_nested`, `children`, `parent` | nested scope/join sections |
| Pipeline aggs | parent bucket output only |

An aggregation whose dependency is absent is refused with `aggregation_execution_exception` naming the field and the missing column; it never silently returns `0` or `null` (FR-OS-714).

---

## 7. Merge

```text
merge(inputs: [SegmentReader], live: LiveView) -> SegmentWriter
  ├─ union TERMS by byte order, remap ordinals
  ├─ concat POSTINGS with doc-id remap, drop deleted docs
  ├─ concat DV_NUM in new doc order, re-sort DV_SORTED
  ├─ concat DV_ORD, remap dictionaries
  ├─ concat NORMS, STORED, FIELD_STATS
  ├─ LIVE = all live in the new segment (deletes baked)
  └─ write new segment → publish generation → drop inputs
```

- Tiered policy parameters and reclamation bound: R6 (`index.merge.policy.*`).
- A merge whose projected output exceeds `max_merged_segment` is not admitted (no failure).
- A crash during merge leaves the pre-merge generation intact; the partial output is a `.tmp` and is reaped (§1.1).
- Merge never blocks a search: it reads `Arc<SegmentReader>` inputs that a live generation also holds.

---

## 8. Refusals (named errors)

| Condition | Error | HTTP |
|---|---|---|
| bad magic | `not_a_segment` | `500` (corruption; index is red for that shard) |
| `version != 1` | `unsupported_segment_version` | `500` with the recovery path in `reason` |
| footer CRC mismatch | `footer_checksum_failed` | `500` |
| footer length inconsistent | `footer_length_invalid` | `500` |
| block `SSB1` version ≠ 1 | `unsupported_block_version` | `500` |
| block CRC mismatch | `block_checksum_failed` | `500` |
| section id unknown | `unknown_section` | `500` |
| section/field inconsistency | `section_field_mismatch` | `500` |
| postings shape ≠ flags | `postings_shape_invalid` | `500` |
| sorted duplicate | `sorted_duplicate` | `500` |
| truncated file | `truncated_segment` | `500` |

A `500` here is a **shard failure**, reported in `_shards.failures` with the real reason; it is never converted to an empty result.

---

## 9. Versioning policy

- `SGF1` version 1 is the only version written and read by this release.
- A future version MUST bump `version`, MUST keep the trailing `footer_len`, and MUST be refused by this release rather than partially read.
- `SSB1` blocks keep `FORMAT_VERSION = 1`; unknown flag bits are preserved and ignored so a newer block remains readable.
- Encoding/codec ids are append-only in `codec`; search never reuses or renumbers one.
- `type_id` values are append-only (§6).
