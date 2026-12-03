# Contract — HTTP Surface, Increment 1

**Feature**: `specs/023-opensearch` | **Consumers**: `crates/handler-elasticsearch/src/http/*`, `router.rs`, `routes/*`, conformance `opensearch_core` | **Decision**: R12, R14

This contract pins the HTTP/1.1 behaviour and the **exact** route set that Increment 1 ships. Any route not listed here is either refused with the documented named refusal (if it is a documented OpenSearch route not yet implemented) or `404` (if it is not a route at all). A route that exists returns real engine data; a route that does not is never a `200`.

---

## 1. Transport behaviour

| Concern | Requirement | Refusal |
|---|---|---|
| Protocol | HTTP/1.1; HTTP/1.0 accepted with `Connection: close` | malformed request line → `400` |
| Header limit | 16 KiB total | `431 Request Header Fields Too Large` |
| Body limit | 2 MiB default (`opensearch.http.max_content_length`) | `413` `content_too_long` |
| Framing | `Content-Length` and `Transfer-Encoding: chunked` (request + response) | conflicting framing → `400` |
| `Expect: 100-continue` | respond `100 Continue` before reading the body | oversize → `413` without reading |
| Keep-alive | persistent by default; `Connection: close` honoured; response mirrors | n/a |
| Pipelining | requests processed in order, responses in order | n/a |
| `HEAD` | runs the `GET` path, returns identical status + headers, empty body, correct `Content-Length` | n/a |
| Truncated chunk | connection closed with `400`, never a hang | `400` |
| Client disconnect | cancels the request task and its shard work | n/a |

### 1.1 Headers

Every response carries:

```text
Content-Type: application/json; charset=UTF-8
X-Elastic-Product: Elasticsearch        # compatibility shim, documented
X-Opaque-Id: <echo>                     # when the request supplied it
Content-Length: <bytes>
Connection: keep-alive | close
```

`GET /` additionally carries `X-OpenSearch-Version`? No — the pinned band is reported in the body's `version` block; no invented header.

`405` carries `Allow`. `429` carries `Retry-After` (seconds). `401` carries `WWW-Authenticate: Basic realm="SpaceStorage"` while Basic is enabled.

### 1.2 Media types

Accepted request `Content-Type`:

- `application/json`
- `application/x-ndjson`
- `application/vnd.opensearch+json;compatible-with=3`
- `application/vnd.elasticsearch+json;compatible-with=8`
- absent → treated as `application/json`

Unsupported → `415` naming the accepted set. `Accept` that excludes JSON → `406` naming the produced type.

### 1.3 Compression

- Request: `Content-Encoding: gzip` or `deflate` decoded before parsing; an unsupported encoding → `415`.
- Response: gzip when `Accept-Encoding` includes gzip and the body is > 1 KiB; `Content-Encoding: gzip` set. Toggle `opensearch.http.compression` (default `true`).
- Implementation: `flate2` with `rust_backend` (pure Rust). Never buffer a whole response to compress it — stream when the route allows.

### 1.4 Error envelope

```json
{
  "error": {
    "type": "index_not_found_exception",
    "reason": "no such index [orders]",
    "root_cause": [ { "type": "index_not_found_exception", "reason": "no such index [orders]" } ],
    "stack_trace": "…"        // only when ?error_trace=true
  },
  "status": 404
}
```

`error.type` is the documented token; `reason` names the resource and the rule. The HTTP reason phrase is the documented phrase (never `"Error"`). `root_cause` is present on every error; `stack_trace` only with `?error_trace=true` and never contains a key or credential.

### 1.5 Status codes used in Increment 1

| Code | When | `error.type` |
|---|---|---|
| `200` | success | — |
| `201` | document created (`PUT|POST /{index}/_doc/{id}`, `_create/{id}`, auto-id, `_bulk` item) | — |
| `400` | malformed JSON, invalid mapping, unknown query, unsupported parameter, documented-but-unimplemented route | `parsing_exception`, `mapper_parsing_exception`, `illegal_argument_exception`, `unsupported_operation` |
| `401` | missing/invalid credentials | `security_exception` |
| `403` | not emitted in Increment 1 — no per-index privilege model exists yet; the Phase-10 `authz` wiring owns it | `security_exception` |
| `404` | unknown index (where documented), unknown route, missing doc (`found: false` is `200`/`404` per route) | `index_not_found_exception`, `document_missing_exception` |
| `405` | method not allowed on a known path; `Allow` header | `method_not_allowed` |
| `406` | `Accept` cannot be satisfied | `not_acceptable` |
| `409` | version conflict, index exists, create-existing | `version_conflict_engine_exception`, `resource_already_exists_exception` |
| `413` | body over limit | `content_too_long` |
| `415` | unsupported media/encoding | `unsupported_media_type` |
| `429` | breaker/queue/concurrency rejection; `Retry-After` | `circuit_breaking_exception`, `es_rejected_execution_exception` |
| `431` | header section over 16 KiB | `request_header_fields_too_large` |
| `500` | shard failure, segment corruption | `search_phase_execution_exception`, `segment_error` |
| `503` | no available shard / segment-memory breaker | `unavailable_shards_exception` |

### 1.6 Parameters honoured in Increment 1

`pretty`, `human`, `error_trace`, `filter_path` (subset: `a.b`, `a.*`, `a.b,c.d`), `refresh` (`true|false|wait_for`), `routing`, `timeout`, `ignore_unavailable`, `allow_no_indices`, `expand_wildcards`, `version`, `version_type` (`internal|external|external_gte`), `if_seq_no`, `if_primary_term`, `op_type`, `wait_for_active_shards` (validated against the single active local shard; an unsatisfiable value is refused naming it), `_source`, `_source_includes`, `_source_excludes`, `from`, `size`, `sort`.

A documented parameter not honoured in Inc-1 is refused naming it (`unsupported_operation`) rather than ignored. A boolean parameter accepts `""` as `true`.

---

## 2. Route table (Increment 1)

`{index}` is a single name in Inc-1; comma lists, wildcards, `_all` and date math land in Inc-4. `{id}` is the document id.

| Method | Path | Verb (compat) | Behaviour |
|---|---|---|---|
| `GET`, `HEAD` | `/` | `INFO` | cluster info: `name`, `cluster_name`, `cluster_uuid` (real UUID), `version.number` = configured band, `version.distribution` = `opensearch`, `tagline` |
| `PUT` | `/{index}` | `CREATE_INDEX` | create from `settings`/`mappings`/`aliases`; `200` (OpenSearch's own status); existing → `409`; see §2.1 for the shard-count rule |
| `GET`, `HEAD` | `/{index}` | `GET_INDEX` | settings, mappings, aliases; `404` if absent |
| `DELETE` | `/{index}` | `DELETE_INDEX` | delete index + data; `404` if absent and not `ignore_unavailable` |
| `GET`, `PUT` | `/{index}/_mapping` | `MAPPING_GET`, `MAPPING_PUT` | read; additive merge; incompatible change → `400` naming field |
| `GET` | `/{index}/_mapping/field/{field}` | `MAPPING_GET` | one field's effective mapping |
| `PUT`, `POST` | `/{index}/_doc/{id}` | `INDEX` | index with id; `?refresh`, `?routing`, `?version`, `?version_type`, `?if_seq_no`, `?if_primary_term`, `?wait_for_active_shards` |
| `PUT`, `POST` | `/{index}/_create/{id}` | `CREATE_DOC` | create only; existing → `409` |
| `POST` | `/{index}/_doc` | `INDEX` | auto id |
| `GET`, `HEAD` | `/{index}/_doc/{id}` | `GET` | `_source`, `_seq_no`, `_primary_term`, `_version`, `_routing`, `found`; missing doc → `404` with `found: false` |
| `GET`, `POST` | `/_mget`, `/{index}/_mget` | `MGET` | id list or document list; per-document `found`/`error` in request order; `_source` filtering and `routing` honoured |
| `DELETE` | `/{index}/_doc/{id}` | `DELETE` | `result: deleted|not_found`; honours versioning |
| `POST` | `/{index}/_update/{id}` | `UPDATE` | `doc`, `doc_as_upsert`, `detect_noop`, `_source`; `script` → `unsupported_operation` in Inc-1 |
| `POST`, `PUT` | `/_bulk`, `/{index}/_bulk` | `BULK` | NDJSON `index`/`create`/`update`/`delete`; per-item status; no rollback |
| `GET`, `POST` | `/{index}/_search` | `SEARCH_*` | Inc-1 query subset (§3) |
| `GET`, `POST` | `/_search` | `SEARCH_*` | same, over the default index set (Inc-1: exactly one index must be resolvable or `400`) |
| `GET` | `/{index}/_count` | `COUNT` | count for the query; agrees with `hits.total` |
| `GET`, `POST` | `/{index}/_refresh` | `REFRESH` | publish a generation before returning |
| `GET`, `POST` | `/{index}/_flush` | `FLUSH` | fsync + translog checkpoint |
| `GET` | `/_cat/indices`, `/_cat/indices/{index}` | `CAT_INDICES` | `health`, `status`, `index`, `uuid`, `pri`, `rep`, `docs.count`, `docs.deleted`, `store.size`, `pri.store.size`; `?format=json|text`, `?h=`, `?v` |
| `GET` | `/_cluster/health`, `/_cluster/health/{index}` | `CLUSTER_HEALTH` | computed `green|yellow|red`, counts, `relocating_shards`, `initializing_shards`, `unassigned_shards` |
| `GET` | `/_cluster/health` with `?level=indices` | `CLUSTER_HEALTH` | per-index status |
| `GET` | `/_nodes` | `NODES_INFO` | the real node identity, roles, labels, version, entrypoints |
| `GET` | `/_plugins` | `PLUGINS` | native subsystems only; never a plugin whose routes are absent |
| `GET`, `HEAD` | `/_cat` | `CAT` | route help (`?help`), 200 |
| `POST` | `/{index}/_delete_by_query` | `DELETE_BY_QUERY` | the Inc-1 query subset (§3); any other clause refused naming it; parameters per §2.1 |
| `POST` | `/{index}/_update_by_query` | `UPDATE_BY_QUERY` | the Inc-1 query subset (§3); no `script`; parameters per §2.1 |

Documented OpenSearch routes **not** in the table (aliases, templates, `_field_caps`, `_msearch`, `_pit`, `_scroll`, `_analyze`, `_termvectors`, `_data_stream`, `_ingest`, `_plugins/_sql`, `_snapshot`, `_cat/*` beyond `indices`, …) are refused in Increment 1 with:

```json
{"error":{"type":"unsupported_operation","reason":"route [GET /_field_caps] is not implemented in this build; see the capability matrix row OS-D4-003"},"status":400}
```

The `reason` names the matrix row. This is the probe every `unsupported` row cites (FR-OS-1811).

### 2.1 Create and by-query rules (Increment 1)

**`PUT /{index}` — single shard only.** Increment 1 has one shard per index. `number_of_shards` greater than `1` is refused, not silently coerced:

```json
{"error":{"type":"illegal_argument_exception","reason":"[number_of_shards] is [5] but this build serves exactly 1 shard per index until sharding lands"},"status":400}
```

`number_of_shards: 1` and an absent value are accepted. `number_of_replicas` is accepted and stored; a value greater than `0` makes the index `yellow` (no replica is allocated yet) and is reported honestly by `_cluster/health`, `_cat/indices` and `_recovery` (T112a).

**`_update_by_query` / `_delete_by_query` parameters** (FR-OS-308/309). Honoured in Increment 1:

| Parameter | Inc-1 behaviour |
|---|---|
| `query` | the Inc-1 query subset (§3); anything else is `parsing_exception` with the pointer |
| `conflicts` | `abort` (default) and `proceed` honoured; the response reports `version_conflicts` truthfully |
| `refresh` | `true` / `false` / `wait_for` honoured |
| `max_docs` | honoured; the response reports the capped `updated`/`deleted` count |
| `script` | refused with `unsupported_operation` naming `script` (scripts land in Phase 9) |
| `slices` | refused with `illegal_argument_exception` naming `slices` until a sliced execution exists |

A parameter not listed here is refused naming it (§1.6) rather than ignored, and the response always carries `updated`/`deleted`, `version_conflicts`, `noops`, `failures` and `timed_out`.

---

## 3. `_search` subset (Increment 1)

Accepted body keys: `query`, `from`, `size`, `sort`, `_source`, `track_total_hits`, `version`, `seq_no_primary_term`, `aggs`/`aggregations` (only `value_count` and `terms` in Inc-1).

Accepted `query` clauses:

| Clause | Inc-1 support |
|---|---|
| `match_all` | `{}`, `{ "boost": n }` |
| `term` | `{ "field": { "value": v } }` and `{ "field": v }` |
| `terms` | `{ "field": [v1, v2, …] }` |
| `ids` | `{ "values": [ "a", "b" ] }` |
| `range` | `gte`, `gt`, `lte`, `lt`, `format`, `time_zone` on numeric/date |
| `bool` | `must`, `filter`, `should`, `must_not`, `minimum_should_match` (integer only in Inc-1) |
| `exists` | `{ "field": "f" }` |
| `match` | on `text` with the field's analyzer, `operator: or|and` |
| `match_phrase` | on `text` with the field's analyzer, `slop` accepted |
| `constant_score` | `{ "filter": <clause>, "boost": n }`, score is the boost |

Anything else is `parsing_exception` with the JSON pointer:

```json
{"error":{"type":"parsing_exception","reason":"unknown query [fuzzy] at /query/fuzzy","root_cause":[…]}, "status":400}
```

Response shape (Inc-1):

```json
{
  "took": 3,
  "timed_out": false,
  "_shards": {"total": 1, "successful": 1, "skipped": 0, "failed": 0, "failures": []},
  "hits": {
    "total": {"value": 42, "relation": "eq"},
    "max_score": 1.0,
    "hits": [
      {"_index":"orders","_id":"1","_score":1.0,"_seq_no":0,"_primary_term":1,
       "_source":{…},"_version":1}
    ]
  },
  "aggregations": {…}
}
```

`timed_out: true` with partial hits when `?timeout` expires (FR-OS-111). `_shards.failed > 0` includes real `failures[]`; a failed shard never yields a silently empty result.

Sorting in Inc-1: `_score`, `_doc`, and a `keyword`/numeric/date field with `order`; a sort on a field without `DV_SORTED` is refused naming the field.

---

## 4. `_bulk` (Increment 1)

- NDJSON: action line + optional source line; a trailing `\n` is optional; an empty line is an error.
- Actions: `index`, `create`, `update`, `delete`. `update` supports `doc` and `doc_as_upsert` only; `script` → per-item error `unsupported_operation`.
- The response has one item per action **in request order**; a later failure never rolls back earlier successes.
- `?refresh` applies to the whole request; `items[i].status` is the real per-item status; `items[i].error` carries the documented envelope.
- A rejected item (breaker/queue) reports `429` in its own item and does not fail the request.

```json
{"took":12,"errors":true,"items":[
  {"index":{"_index":"orders","_id":"1","_version":1,"result":"created","_seq_no":0,"_primary_term":1,"status":201}},
  {"create":{"_index":"orders","_id":"2","status":409,"error":{"type":"version_conflict_engine_exception","reason":"[2]: version conflict","root_cause":[…]}}}
]}
```

---

## 5. `_cluster/health` computation (Increment 1)

- **Increment 1 has exactly one local shard per index**, so health is computed from a real `ShardState` accessor on that shard, not from a constant and not from a fabricated shard row:
  - `green`: the shard is open and assigned, and every declared replica is active (`number_of_replicas > 0` therefore yields `yellow`, not `green`).
  - `yellow`: the primary is open and assigned, at least one replica is unassigned.
  - `red`: the single primary is not open or not assigned.
- `docs.count` comes from the engine (live docs minus the delete delta), never from a request counter.
- Counts come from the real shard set (`placement` + shard manifests) as far as Increment 1 has one; `relocating_shards`, `initializing_shards` and `unassigned_shards` are computed from the same accessor.
- `?level=indices` reports the per-index status from the same accessor.
- A conformance test forces each of the three states and asserts the computed value (FR-OS-1317).
- **Phase 4 replaces this with multi-shard/multi-node health (T112a)**; the Inc-1 test is extended there rather than deleted, and `_cluster/health` never returns a status the shard table does not support.

---

## 6. Authentication and authorization (Increment 1)

- **Increment 1 keeps the existing path exactly as-is**: Basic auth resolved through `tenancy`, plus the namespace binding that already exists. No new auth store, no role model, no claims engine.
- The current `demo:demo` credential is **preserved solely as a compatibility fixture** for stock clients and the existing handler tests. It is not a security claim, no Increment-1 capability row depends on it, and removing it (`FR-OS-005`) is a **Phase-10 exit gate** (T187/T194), not an Inc-1 deliverable.
- An unauthenticated request to a data route → `401` `security_exception`; a request for an index outside the principal's namespace resolves as `404` (the documented hiding rule). Increment 1 does **not** claim per-index privilege evaluation (`403`) — that arrives with the Phase-10 `authz` wiring.
- An index in another namespace never resolves, and no Inc-1 route reads across a namespace boundary.

---

## 7. Version and header shim

- `GET /` body: `version.distribution = "opensearch"`, `version.number` = the configured band (default `3.0.0`), `version.build_type`. `version.lucene_version` is **absent in Increment 1 and stays absent**: we are not Lucene, and a fabricated Lucene version is a conformance failure. Task T061 and test `os_http_root_info_band` agree with this — the field is neither required nor invented.
- `cluster_name` and `cluster_uuid` come from the real node/cluster identity (control-plane cluster UUID), never the literal `"demo"`; `version.number` is never the literal `8.15.0`.
- `X-Elastic-Product: Elasticsearch` is emitted and documented as a client-compatibility shim, not a claim of Elasticsearch.
- `X-Opaque-Id` is echoed verbatim and included in the slow-log line.

---

## 8. Inc-1 acceptance tests (named)

| Test | Asserts |
|---|---|
| `os_http_root_info_band` | `distribution`, `number`, real UUID, no Lucene version |
| `os_http_head_matches_get` | identical status/headers, empty body |
| `os_http_chunked_bulk` | chunked NDJSON accepted, per-item order |
| `os_http_gzip_request` | gzip body decoded |
| `os_http_gzip_response` | `Content-Encoding: gzip` when advertised |
| `os_http_expect_100_continue` | `100 Continue` before body |
| `os_http_pipelining_order` | two pipelined requests answered in order |
| `os_http_method_not_allowed_allow` | `405` + `Allow` |
| `os_http_unsupported_media_type` | `415` naming accepted set |
| `os_http_body_too_large` | `413` at the configured limit |
| `os_http_error_reason_phrase` | `429` phrase is `Too Many Requests`, not `Error` |
| `os_http_filter_path` | subset filtering |
| `os_index_create_get_delete` | round-trip + `404` after delete |
| `os_index_create_conflict` | `409 resource_already_exists_exception` |
| `os_index_shards_refused` | `number_of_shards > 1` → `illegal_argument_exception` naming the setting |
| `os_index_metadata_restart` | `settings`/`mappings`/`aliases` identical after a restart (catalog rows, T053b) |
| `os_mapping_additive_update` | new field accepted; type change refused naming field |
| `os_mapping_field_get` | `/{index}/_mapping/field/{field}` returns one field; unmapped path `404` |
| `os_doc_index_get_delete` | `_source`, `_seq_no`, `_primary_term`, `_version` |
| `os_doc_create_conflict` | `409` no mutation |
| `os_doc_create_only` | `_create/{id}` on a free id → `201`; no update semantics |
| `os_doc_auto_id_unique` | two auto ids differ |
| `os_doc_version_external_conflict` | `version_type=external` / `external_gte` → `409` on a stale or low version, no mutation |
| `os_mget_per_doc_found` | mixed found/missing in request order |
| `os_bulk_per_item_status` | mixed success/conflict, order preserved |
| `os_search_match_all_from_size` | pagination |
| `os_search_term_keyword` | exact term |
| `os_search_match_phrase` | phrase with `slop` |
| `os_search_constant_score` | score equals boost |
| `os_search_bool_must_filter` | composition |
| `os_search_range_date` | bounds |
| `os_search_unknown_clause_pointer` | `parsing_exception` with pointer |
| `os_search_refresh_visibility` | `refresh=true` then visible; `false` then not |
| `os_cat_indices_real_counts` | doc counts match |
| `os_cluster_health_computed` | forced green/yellow/red from real shard state |
| `os_delete_by_query_params` | `conflicts`/`refresh`/`max_docs` honoured, `script`/`slices` refused by name |
| `os_unsupported_route_probe` | named refusal + matrix row |

`401`/`403` denial is **not** an Inc-1 acceptance test: Increment 1 preserves the existing Basic-auth + namespace-binding path as a compatibility fixture and claims no authorization model. The denial matrix is Phase 10 (`opensearch_security`, T194).
