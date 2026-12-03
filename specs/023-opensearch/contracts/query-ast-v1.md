# Contract — Query AST v1

**Feature**: `specs/023-opensearch` | **Consumers**: `crates/search/src/query/*`, SQL/PPL lowering (Inc-9), `_explain`/`_translate`, conformance `opensearch_search` | **Decision**: R9, R16, R18

One typed tree, one executor. The DSL parser, SQL and PPL all produce `QueryAst`; only `query::exec` reads it. A clause that cannot be represented is refused at parse time with a JSON pointer (DSL) or byte offset (SQL/PPL). No clause is ever dropped.

---

## 1. Types

```rust
struct SearchRequest {
    index: Vec<IndexExpr>,          // resolved before execution
    query: QueryNode,               // default MatchAll
    post_filter: Option<QueryNode>,
    sort: Vec<SortField>,
    from: u32, size: u32,
    source: SourceFilter,
    stored_fields: Option<Vec<String>>,
    track_total_hits: TrackTotal,
    timeout: Option<Duration>,
    terminate_after: Option<u32>,
    min_score: Option<f64>,
    search_after: Option<Vec<SortValue>>,
    pit: Option<PitRef>,
    collapse: Option<Collapse>,
    highlight: Option<Highlight>,
    rescore: Vec<Rescore>,
    aggs: BTreeMap<String, Aggregation>,
    script_fields: BTreeMap<String, ScriptExpr>,
    runtime_mappings: Mapping,
    explain: bool,
    profile: bool,
}

enum QueryNode {
    MatchAll { boost: f32 },
    Term { field: FieldRef, value: TermValue, boost: f32, case_insensitive: bool },
    Terms { field: FieldRef, values: Vec<TermValue>, boost: f32 },
    Ids { values: Vec<String>, boost: f32 },
    Range { field: FieldRef, lower: Bound, upper: Bound, format: Option<String>,
            time_zone: Option<String>, boost: f32 },
    Exists { field: FieldRef, boost: f32 },
    Prefix { field: FieldRef, value: String, rewrite: Rewrite, boost: f32 },
    Wildcard { field: FieldRef, value: String, case_insensitive: bool, boost: f32 },
    Regexp { field: FieldRef, value: String, flags: RegexFlags, boost: f32 },
    Fuzzy { field: FieldRef, value: String, fuzziness: Fuzziness, prefix_length: u32, boost: f32 },
    Match { field: FieldRef, query: String, operator: Operator, analyzer: Option<String>,
            minimum_should_match: ShouldMatch, fuzziness: Option<Fuzziness>, boost: f32 },
    MatchPhrase { field: FieldRef, query: String, slop: u32, analyzer: Option<String>, boost: f32 },
    MatchPhrasePrefix { … }, MatchBoolPrefix { … }, MultiMatch { … },
    Bool { must: Vec<QueryNode>, filter: Vec<QueryNode>, should: Vec<QueryNode>,
           must_not: Vec<QueryNode>, minimum_should_match: ShouldMatch, boost: f32 },
    ConstantScore { filter: Box<QueryNode>, boost: f32 },
    DisMax { queries: Vec<QueryNode>, tie_breaker: f32, boost: f32 },
    Boosting { positive: Box<QueryNode>, negative: Box<QueryNode>, negative_boost: f32 },
    FunctionScore { query: Box<QueryNode>, functions: Vec<ScoreFunction>, score_mode: ScoreMode,
                    boost_mode: BoostMode, max_boost: f32, min_score: Option<f64> },
    Script { script: ScriptExpr, context: ScriptContext },
    ScriptScore { query: Box<QueryNode>, script: ScriptExpr, min_score: Option<f64> },
    Nested { path: String, query: Box<QueryNode>, score_mode: NestedScoreMode,
             ignore_unmapped: bool, inner_hits: Option<InnerHits> },
    HasChild { … }, HasParent { … }, ParentId { … },
    GeoDistance { … }, GeoBoundingBox { … }, GeoPolygon { … }, GeoShape { … },
    SpanNear { … }, SpanTerm { … }, SpanOr { … }, SpanNot { … }, SpanFirst { … },
    Intervals { … }, MoreLikeThis { … }, RankFeature { … }, Pinned { … },
    DistanceFeature { … }, Wrapper { … }, Percolate { … },
    Knn { field: FieldRef, vector: Vec<f32>, k: u32, filter: Option<Box<QueryNode>>,
          min_score: Option<f64>, max_distance: Option<f64>, radius: Option<f64>, boost: f32 },
}

enum SortField {
    Score { order: Order },
    Doc,
    ShardDoc,
    Field { field: FieldRef, order: Order, mode: SortMode, missing: Missing,
            unmapped_type: Option<FieldTypeId>, nested: Option<NestedPath> },
    GeoDistance { field: FieldRef, origin: GeoPoint, order: Order, unit: DistanceUnit },
    Script { script: ScriptExpr, ty: SortType, order: Order },
}

struct SourceFilter { enabled: bool, includes: Vec<Pattern>, excludes: Vec<Pattern> }
```

`FieldRef` is a resolved `(field_id, type_id, capabilities)` triple after mapping validation; an unmapped field where the DSL requires mapping is a `query_shard_exception` naming the field (FR-OS-618). The AST keeps the user-visible name for error messages and `_explain`.

---

## 2. Parsing rules

1. **Unknown node** → `parsing_exception`, `reason` contains `unknown query [<name>] at <json-pointer>`.
2. **Unknown parameter inside a known node** → `parsing_exception`, `reason` contains `unknown parameter [<name>] at <json-pointer>/<name>`.
3. **Wrong type** (e.g. `term` value is an object with `value` and `boost` only; any other key is unknown) → `parsing_exception` with the pointer.
4. **Empty array where a value is required** → `parsing_exception`.
5. **`bool` with no clauses** → matches all (`match_all`), per the documented behaviour; an empty `must_not` has no effect.
6. **`minimum_should_match`**: Inc-1 accepts an integer; a string percentage is `unsupported_operation` naming the parameter until Inc-2.
7. **Field resolution** happens before execution: an unmapped field in `term`/`range`/`exists` is an empty result **only** where the DSL documents it; `exists` on an unmapped field is an empty result, `term` on an unmapped field is `query_shard_exception` unless `ignore_unmapped: true`.
8. **JSON pointer** is RFC 6901 (`/query/bool/must/0/term`), so a client can locate the failure.

Execution refuses an unsupported clause/parameter **before** touching a shard; a per-shard failure is reported in `_shards.failures` with `index`, `shard`, `reason`.

---

## 3. Increment 1 accepted set

| Node | Parameters accepted |
|---|---|
| `match_all` | `boost` |
| `term` | `value`, `boost`, `case_insensitive` (keyword only) |
| `terms` | array of values, `boost` |
| `ids` | `values` |
| `range` | `gte`, `gt`, `lte`, `lt`, `format`, `time_zone`, `boost` |
| `exists` | `field` |
| `match` | `query`, `operator`, `analyzer`, `boost` |
| `bool` | `must`, `filter`, `should`, `must_not`, `minimum_should_match` (int) |
| `constant_score` | `filter`, `boost` |
| `match_phrase` | `query`, `slop`, `analyzer` (on `text` with positions) |

Everything else → `unsupported_operation` naming the clause and the matrix row (`OS-D6-###`), so the refusal is probeable.

`sort`: `_score`, `_doc`, and a `keyword`/numeric/date field; `order`; `missing` (`_last`/`_first`). A sort on a field without `DV_SORTED` is refused naming the field. `from`/`size` bounded by `index.max_result_window` (default 10 000) with the documented exception.

`_source`: `false`, `true`, string, array, `{includes, excludes}`. Wildcards and nested paths supported; filtering is read-side.

---

## 4. Scoring

- **BM25** per field: `idf = ln(1 + (N - df + 0.5)/(df + 0.5))`, `tf` with `k1`/`b` from the field's `similarity` (defaults `k1=1.2`, `b=0.75`), `norm = 1/sqrt(max(1, field_len))` from `NORMS`.
- `bool` combines `must`/`should` scores by sum; `filter`/`must_not` contribute no score; a `bool` with only `filter` scores `0.0` unless `boost` is set (then `boost`).
- `constant_score` → `boost`; `dis_max` → `max + tie_breaker * sum(others)`; `boosting` → `positive * (negative ? negative_boost : 1)`.
- `function_score` applies functions then `boost_mode` (`multiply|replace|sum|avg|max|min`), clamped by `max_boost`.
- `_score` is larger-better everywhere. Ties break by shard index then doc id (stable, documented), unless `sort` supplies a total order.
- `explain` returns a tree whose `value` arithmetic reproduces the score exactly (children sum/product as documented); a mismatch is a conformance failure (FR-OS-609).

Declared tolerance (R18): BM25 scores are exact for this engine but are **not** compared bit-for-bit to Lucene; the differential harness compares ranking and a relative score tolerance of `1e-6` against the same engine, and marks reference-endpoint comparison as tolerance-based.

---

## 5. Script grammar (bounded expression language)

Grammar (EBNF, precedence low → high):

```ebnf
expr        = ternary ;
ternary     = coalesce ( "?" expr ":" expr )? ;
coalesce    = logic_or ( "??" logic_or )* ;
logic_or    = logic_and ( "||" logic_and )* ;
logic_and   = equality ( "&&" equality )* ;
equality    = comparison ( ("==" | "!=") comparison )* ;
comparison  = additive ( ("<" | "<=" | ">" | ">=") additive )* ;
additive    = multiplicative ( ("+" | "-") multiplicative )* ;
multiplicative = unary ( ("*" | "/" | "%") unary )* ;
unary       = ("!" | "-") unary | postfix ;
postfix     = primary ( "[" expr "]" | "." ident | "(" args? ")" )* ;
primary     = number | string | "true" | "false" | "null"
            | "(" expr ")" | list | path ;
list        = "[" (expr ("," expr)*)? "]" ;
path        = ident ("." ident)* ;
args        = expr ("," expr)* ;
```

**Allowed**:

- identifiers in the current context only: `params`, `doc`, `_source`, `_score`, `_now`, `ctx`.
- `doc['field'].value` (and `.values`, `.size`, `.empty`), `_source.path`, `ctx._source.path`.
- whitelisted functions: `abs ceil floor round sqrt log exp pow min max length substring toLowerCase toUpperCase trim split join replace contains size knn_score cosineSimilarity dotProduct l1norm l2norm toEpochMilli dateFormat`.
- list literals and indexing.

**Refused at parse time with byte offset and construct name**: `def`, `for`, `while`, `do`, `class`, `new`, `import`, `try`, `catch`, `throw`, `return`, function definitions, assignments outside `ctx._source.*` in the `update` context, property access outside the whitelist, and any call not whitelisted.

**Limits**: 1 024 AST nodes; 4 096 evaluations per document; 1 ms CPU per document; 50 ms per request. A limit breach → `script_exception` with `script_stack` naming the node and offset, and `lang: "spacescript"`.

**Contexts and published paths**:

| Context | Paths | Used by |
|---|---|---|
| `query` | `doc`, `_score`, `params`, `_now` | `script`, `script_score` |
| `sort` | `doc`, `params`, `_now` | script sort |
| `aggregation` | `params`, bucket values | `bucket_script`, `bucket_selector` |
| `ingest` | `ctx`, `params` | ingest `script` processor |
| `update` | `ctx._source`, `params`, `doc` | `_update` |

A path from another context is refused at parse time naming the context. The same source compiled for a different context is recompiled, not reused.

`lang` values: `spacescript` (native) and `painless` (accepted as an alias for the same bounded language, documented). Any other `lang` → `unsupported_operation` naming it. Stored scripts (`_scripts/{id}`) resolve through the same compiler.

---

## 6. `_explain` and `_translate`

- `POST /{index}/_explain/{id}` and `?explain=true` return `_explanation` with `value`, `description`, `details`; the tree arithmetic equals `_score`.
- `POST /_plugins/_sql/_explain`, `POST /_plugins/_ppl/_explain`, and `POST /_plugins/_sql/_translate` return the **lowered `QueryAst` rendered as the DSL body** the same request would produce. A source-text echo is a conformance failure (FR-OS-1207).
- `POST /{index}/_validate/query` parses and resolves without executing; `valid`, `error`, `explanations[]`; it must agree with actual execution (FR-OS-613).

---

## 7. Aggregation AST (shape pinned, subset in Inc-1)

```rust
enum Aggregation {
    Terms { field: FieldRef, size: u32, shard_size: Option<u32>, min_doc_count: u32,
            missing: Option<TermValue>, order: Vec<BucketOrder>, include: Option<TermFilter>,
            exclude: Option<TermFilter>, aggs: BTreeMap<String, Aggregation> },
    ValueCount { field: FieldRef, missing: Option<Value> },
    // Inc-3+: Histogram, DateHistogram, Range, Filters, Global, Missing, Nested,
    //         ReverseNested, Composite, Avg, Sum, Min, Max, Stats, ExtendedStats,
    //         Cardinality, Percentiles, PercentileRanks, TopHits, Pipeline(..)
}
```

`terms` orders by `_count`/`_key`/sub-agg path; `doc_count_error_upper_bound` is `0` only when every term was seen. `value_count` counts values (not documents) and reports `value` as `f64` in JSON.

---

## 8. Refusals (named)

| Condition | Type | HTTP |
|---|---|---|
| unknown query | `parsing_exception` | `400` |
| unknown parameter | `parsing_exception` | `400` |
| unmapped field requiring mapping | `query_shard_exception` | `400` |
| clause not in this increment | `unsupported_operation` | `400` |
| sort field without doc values | `illegal_argument_exception` | `400` |
| result window exceeded | `illegal_argument_exception` | `400` |
| script parse error | `script_exception` | `400` |
| script budget exceeded | `script_exception` | `400` |
| aggregation over missing column | `aggregation_execution_exception` | `400` |
| bucket limit exceeded | `too_many_buckets_exception` | `429` |
| breaker trip | `circuit_breaking_exception` | `429` |
