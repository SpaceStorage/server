# Contract — Analysis v1

**Feature**: `specs/023-opensearch` | **Consumers**: `crates/search/src/analysis/*`, mapping, segment term writer, `_analyze`, `_termvectors`, highlight, conformance `opensearch_analysis` | **Decision**: R3, R4

Analysis is the only place text becomes terms. It must be deterministic for a pinned version + configuration, and its positions/offsets must be correct enough for phrase queries and highlighting.

---

## 1. Token model

```rust
struct Token {
    term: String,        // post-filter term, UTF-8
    position: u32,       // absolute position; gaps allowed (stop words, synonyms)
    position_length: u16,// >1 for multi-word synonyms
    start_offset: u32,   // byte offset into the original text
    end_offset: u32,
    kind: TokenKind,     // Word | Number | Punctuation | Symbol | Email | Url | Ideographic | Emoji
}
```

`start_offset`/`end_offset` always refer to the **original** text, not an intermediate form; a char filter may change the text but must remap offsets or mark the token `offsets_approximate` (an internal flag that disables highlighting for that token rather than returning a wrong span).

---

## 2. Chain

```text
char_filter_1 … char_filter_n → tokenizer → token_filter_1 … token_filter_m
```

- Char filters produce a `String` plus an optional offset map.
- The tokenizer produces `Token`s with `position`, `start_offset`, `end_offset`, `kind`.
- Token filters may change `term`, `position`, `position_length`; a filter that consumes a position (`stop`) leaves a gap, it does not shift later positions.
- A filter that emits a multi-word expansion (`synonym`) sets `position_length > 1` for the first token and increments positions for the rest.
- A normalizer is a chain with **no char filter and no tokenizer**: it applies only keyword-level token filters to a single term.

Validation at declaration:

| Invalid | Refusal |
|---|---|
| char filter in a normalizer | `illegal_argument_exception` naming the filter |
| tokenizer in a normalizer | `illegal_argument_exception` naming the tokenizer |
| unknown component name | `illegal_argument_exception` naming it |
| unknown analyzer name | `illegal_argument_exception` naming it |
| `synonym` file missing/unreadable | `illegal_argument_exception` naming the path (no fallback) |
| circular custom analyzer reference | `illegal_argument_exception` naming the cycle |

---

## 3. Increment 1 components

### 3.1 Char filters

| Name | Parameters | Behaviour |
|---|---|---|
| `html_strip` | `escaped_tags` | removes tags, decodes the five named entities; offsets remapped |
| `mapping` | `mappings`, `mappings_path` | ordered `a=>b` rules, longest match first |
| `pattern_replace` | `pattern`, `replacement`, `flags` | `regex` replacement |

### 3.2 Tokenizers

| Name | Parameters | Behaviour |
|---|---|---|
| `standard` | `max_token_length` | UAX #29 word boundaries via `unicode-segmentation`; keeps numbers; lowercases? **No** — lowercasing is the `lowercase` filter |
| `whitespace` | `max_token_length` | split on Unicode whitespace |
| `keyword` | — | one token, whole input |
| `letter` | — | runs of Unicode letters |
| `pattern` | `pattern`, `flags`, `group` | `regex` split/capture |
| `simple_pattern` | `pattern` | restricted pattern (no lookaround) |

### 3.3 Token filters

| Name | Parameters | Behaviour |
|---|---|---|
| `lowercase` | `language` | Unicode lowercase; `turkish`/`irish` special cases |
| `uppercase` | `language` | Unicode uppercase |
| `asciifolding` | `preserve_original` | `unicode-normalization` NFKD + strip marks; `preserve_original` emits both positions |
| `stop` | `stopwords`, `ignore_case` | removes terms, leaves a position gap |
| `trim` | — | trims whitespace on the term |
| `length` | `min`, `max` | drops terms outside the length window (UTF-8 code points) |
| `truncate` | `length` | truncates the term |
| `unique` | `only_on_same_position` | dedups identical terms at the same position |

### 3.4 Built-in analyzers (Inc-1)

`standard` (standard tokenizer + lowercase), `simple` (letter + lowercase), `whitespace` (whitespace), `stop` (standard + stop), `keyword` (keyword), `pattern`, `fingerprint` (lowercase + asciifolding + sort + unique + `join(" ")`).

An unknown analyzer name → `illegal_argument_exception` naming it (FR-OS-505).

### 3.5 Normalizers (Inc-1)

`lowercase` and `asciifolding` only; a char filter or tokenizer inside one is refused (§2).

---

## 4. Later increments (declared, not Inc-1)

- **Tokenizers**: `ngram`, `edge_ngram`, `path_hierarchy`, `classic`, `uax_url_email`, `char_group`, `simple_pattern` (full).
- **Token filters**: `stemmer`, `snowball`, `porter_stem`, `keyword_marker`, `synonym`/`synonym_graph`, `ngram`, `edge_ngram`, `shingle`, `word_delimiter`/`_graph`, `pattern_replace`, `elision`, `decimal_digit`, `reverse`, `apostrophe`, `cjk_width`/`cjk_bigram`, `fingerprint` (full).
- **Language analyzers**: the documented stemmer sets; each is a named chain, not a fork of the tokenizer.
- **Synonyms**: inline and file, `synonym` (index-time) and `synonym_graph` (query-time), multi-word, `updateable` reload through `POST /{index}/_synonyms/{set}/_reload` (FR-OS-507). Reload swaps an `Arc<SynonymSet>` without reindexing existing terms; existing indexed terms are **not** reinterpreted (FR-OS-510).

Each later component is a matrix row with its own test; until then the component name is refused naming it.

---

## 5. `_analyze` contract

`POST /_analyze`, `POST /{index}/_analyze`; body: `text` (string or array), `analyzer`, `field`, `char_filter`, `tokenizer`, `filter`, `explain`, `attributes`, `normalizer`.

Response:

```json
{
  "tokens": [
    {"token":"quick","start_offset":0,"end_offset":5,"type":"<ALPHANUM>","position":0}
  ],
  "detail": { "custom_analyzer": true, "charfilters": [], "tokenizer": {"name":"standard","tokens":[…]},
              "tokenfilters": [{"name":"lowercase","tokens":[…]}] }   // when explain=true
}
```

`attributes` selects extra token attributes (`positionLength`, `keyword`, `bytes`); an unknown attribute is refused naming it. `field` resolves the field's search analyzer; `analyzer` overrides it; supplying both `analyzer` and `field` is allowed and `analyzer` wins for the request, with `field` still validating the field exists.

---

## 6. Determinism and versioning

- Given `(component set, parameters, input, pinned version)`, the token stream is byte-identical across runs, platforms and restarts. The conformance suite pins a golden vector per component.
- Changing a field's analyzer is an incompatible mapping change: refused on an open index and requiring reindex (FR-OS-411/510). Existing indexed terms are never reinterpreted.
- A synonym-set reload does not change the analysis of already-indexed documents; only new writes and query-time `synonym_graph` see the new set.
- The analysis output feeds `TERMS` directly: `token.term` is the term bytes; `TERMS` ordering is byte-lexicographic, independent of analysis order.

---

## 7. Positions, offsets, and highlighting

- `stop` leaves a gap: positions are `0, 2, 3` for a 4-token input where token 1 was stopped. Phrase queries use positions, so `"a c"` matches when the gap is 1.
- `synonym` multi-word sets `position_length`; a phrase query treats the expansion as occupying that many positions.
- Offsets map to the original text; a char filter that cannot remap sets `offsets_approximate` and highlighting returns the whole field rather than a wrong fragment.
- Highlighting uses positions + offsets from `_termvectors`/the stored terms; a highlighter that cannot resolve a span refuses that field naming it rather than returning a wrong fragment (FR-OS-511/608).

---

## 8. Errors

| Condition | Type | HTTP |
|---|---|---|
| unknown analyzer/component | `illegal_argument_exception` | `400` |
| char filter in normalizer | `illegal_argument_exception` | `400` |
| invalid pattern | `illegal_argument_exception` | `400` |
| synonym file missing | `illegal_argument_exception` | `400` |
| analyzer on a non-text field | `illegal_argument_exception` | `400` |
| unknown `attributes` value | `illegal_argument_exception` | `400` |

An analysis error never yields an empty token list; it either returns the tokens or a named refusal.
