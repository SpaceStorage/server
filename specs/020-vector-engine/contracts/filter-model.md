# Contract: Payload Indexes and Filter Model

Normative for FR-060–FR-065, SC-002. The filter model is the boolean predicate tree over payloads and ids; payload field indexes accelerate it and are forward-only.

## 1. Payload index kinds (FR-060)

| Kind | Queryable by |
|------|--------------|
| `keyword` | `match(value/text/text_any/phrase/prefix/substring/any/except)`, `range`, `values_count` |
| `integer` | `range`, `match`, `values_count` |
| `float` | `range`, `values_count` |
| `bool` | `match` |
| `uuid` | `match`, `has_id`-style equality |
| `null` | `is_null`, `is_empty` |
| `datetime` | `range` (timestamp/date) |
| `geo` | `geo_bounding_box`, `geo_radius`, `geo_polygon` |
| `fulltext_bm25` | `match(text)` / `text` query (feeds BM25 and hybrid fusion) |
| `facet` | `facet` query counts |

- Created per field (nested paths allowed); effect is **forward-only** on later writes (`003` FR-028 spirit) — no backfill rewrite.
- A filter over an unindexed field is still correct via a **fallback path**; the response reports whether an index was used (FR-064).

## 2. Filter tree (FR-061/FR-062)

```
Filter {
  must:      [Filter],   // AND
  should:    [Filter],   // OR
  must_not:  [Filter],   // NOT
  min_should: u32?,      // minimum should clauses that must match
  leaf:      FilterLeaf?
}
```

Semantics (returned set MUST equal the boolean ground truth — FR-062):
- `must` = AND of all clauses.
- `should` = OR; when `min_should` is set, at least `min_should` should-clauses must match.
- `must_not` = NOT of all clauses.

## 3. Leaf operators (FR-061)

| Leaf | Args | Notes |
|------|------|-------|
| `match` | mode: `value \| text \| text_any \| phrase \| prefix \| substring \| any \| except`, field(s), needle | mode must fit the field kind |
| `range` | field, `gt/gte/lt/lte` | integer/float/datetime |
| `geo_bounding_box` | field, top-left + bottom-right | requires `geo` index |
| `geo_radius` | field, center + radius | requires `geo` index |
| `geo_polygon` | field, exterior + interiors | requires `geo` index |
| `values_count` | field, range over the number of values | arrays/multi-valued fields |
| `is_empty` | field | field absent or empty |
| `is_null` | field | explicit null |
| `has_id` | ids[] | point identity predicate |
| `has_vector` | vector_name | point carries that named vector |
| `nested` | path, conditions | conditions match within **one** nested object (FR-063) |
| `slice` | offset, limit | positional slice over the matched set |

## 4. Correctness rules

- `nested` matches within a single nested object, not across separate objects of the same point (FR-063).
- The returned set equals the boolean ground truth computed in memory for the same predicate (FR-062 / SC-002).
- Index used vs fallback is observable per query (FR-064); an index added after earlier writes leaves earlier results correct (edge case).
- Filtering is correct whether pushed into the ANN traversal (filtered-HNSW) or applied post-search; the strategy is reported (FR-044).

## 5. Payload writes (FR-065)

`update payload` supports:
- `set` — set/add fields (nested paths create intermediate objects),
- `delete` — delete fields (nested paths),
- `overwrite` — replace the whole payload,
- `clear` — remove the payload entirely.

Each write advances the point version (FR-101); semantics are exact per the documented rule.
