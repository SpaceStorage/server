# Quickstart — OpenSearch-Compatible Search Subsystem

**Feature**: `specs/023-opensearch` | **Plan**: [plan.md](plan.md) | **Contracts**: [contracts/](contracts/)

This guide builds the workspace, starts a node with an OpenSearch entrypoint, exercises the shipped wire surface with `curl`, and runs the gates. Every command below was run against a real node; the capability matrix remains the authority on what is and is not served.

---

## 1. Prerequisites

- Rust 1.88+ (edition 2024), `cargo`.
- A writable data directory (the examples use `/tmp/os-quickstart`).
- `curl` + `jq` (and optionally `opensearch-py` ≥ 2.4 for the client test).
- Linux or macOS; no JVM, no Docker, no external database.

---

## 2. Build

```bash
cargo build --workspace
cargo build -p spacestorage-search
cargo test -p spacestorage-search
```

Expected: the first build fetches `flate2` with `rust_backend` (pure Rust, no C toolchain) and nothing else new.

---

## 3. Configure and run

`node.conf` — the config language used by `crates/config` is `directive value;`, with no `=` and no quotes:

```text
node {
  name os-quickstart;
}

storage {
  data_dir /tmp/os-quickstart/data;
}

admin {
  token_file /tmp/os-quickstart/admin.token;
}

disable admin;

entrypoint search {
  address 127.0.0.1;
  port 9200;
  handler opensearch;      # input alias for the one `elasticsearch` handler
  plaintext;
}

entrypoint internode {
  address 127.0.0.1;
  port 9300;
  handler internode;
  plaintext;
}

entrypoint replication {
  address 127.0.0.1;
  port 9301;
  handler replication;
  plaintext;
}

entrypoint admin-http {
  address 127.0.0.1;
  port 7701;
  handler admin-http;      # Web UI and /metrics
  plaintext;
}
```

Why each line is there:

- `handler opensearch` is an **input alias** for the one `elasticsearch` handler — one handler, one engine, no second route tree (`FR-OS-009`/`FR-OS-012`).
- The `internode` and `replication` entrypoints are mandatory in this profile even for a single node; without them the loader stops with `internode_required` / `replication_required`.
- Both admin handlers must be explicitly enabled or disabled. This sample enables `admin-http` and disables the TCP `admin` handler; `admin { token_file }` is required once either one is on.
- There is no `protocols { }` block to tune: `protocols.opensearch` and `protocols.elasticsearch` select the same protocol family and carry no tunables today. Any other `protocols.<name>` block is refused at load with `unknown protocol block '<name>'` — the old silent drop is gone.

The advertised version band is compiled in: `GET /` reports `opensearch 2.11.0` for this build. The pinned route inventory follows the 3.0 docs (matrix `band`), but the number itself is not configurable.

Start:

```bash
mkdir -p /tmp/os-quickstart
printf '%s\n' 'os-quickstart-admin-token' > /tmp/os-quickstart/admin.token
cargo run -p spacestoraged -- --config node.conf
```

The log must contain the bound `search` entrypoint, `search engine: ready`, and the same `cluster_uuid` that `GET /` reports. It must not contain a placeholder UUID or a Lucene version.

---

## 4. Smoke test (core CRUD, search, bulk)

Every request is authenticated. This build serves the documented compatibility credential `demo:demo`; a deployment with a wired identity store replaces it.

```bash
BASE=http://127.0.0.1:9200
AUTH=demo:demo

# info — band, real UUID, no Lucene version
curl -s -u "$AUTH" $BASE/ | jq '{version, cluster_uuid}'

# create an index with a mapping
curl -s -u "$AUTH" -XPUT $BASE/orders -H 'Content-Type: application/json' -d '{
  "settings": {"number_of_shards": 1, "number_of_replicas": 0},
  "mappings": {"properties": {
    "sku":     {"type": "keyword"},
    "title":   {"type": "text"},
    "qty":     {"type": "integer"},
    "price":   {"type": "double"},
    "created": {"type": "date"}
  }}
}' | jq

# index a document
curl -s -u "$AUTH" -XPUT "$BASE/orders/_doc/1?refresh=true" \
  -H 'Content-Type: application/json' -d '{
  "sku": "A-1", "title": "blue widget", "qty": 3,
  "price": 9.99, "created": "2026-11-30T10:00:00Z"
}' | jq '{result, _seq_no, _primary_term, _version}'

# get it back
curl -s -u "$AUTH" $BASE/orders/_doc/1 | jq '{found, _source, _seq_no, _primary_term}'

# search
curl -s -u "$AUTH" -XPOST $BASE/orders/_search -H 'Content-Type: application/json' -d '{
  "query": {"bool": {"must": [{"match": {"title": "widget"}}],
                     "filter": [{"term": {"sku": "A-1"}}]}},
  "sort": [{"created": "desc"}],
  "_source": ["sku", "title"]
}' | jq '.hits.hits'

# bulk (NDJSON)
printf '%s\n' \
 '{"index":{"_id":"2"}}' \
 '{"sku":"B-2","title":"red widget","qty":1,"price":4.5,"created":"2026-11-29T09:00:00Z"}' \
  | curl -s -u "$AUTH" -XPOST "$BASE/orders/_bulk?refresh=true" \
      -H 'Content-Type: application/x-ndjson' --data-binary @- | jq '.items'

# cat + health
curl -s -u "$AUTH" "$BASE/_cat/indices?v"
curl -s -u "$AUTH" $BASE/_cluster/health | jq '{status, number_of_nodes, active_primary_shards}'

# refresh / flush
curl -s -u "$AUTH" -XPOST $BASE/orders/_refresh | jq
curl -s -u "$AUTH" -XPOST $BASE/orders/_flush | jq
```

A documented route this build refuses answers a **named refusal** that cites its capability-matrix row, not a bare `404`:

```bash
curl -s -u "$AUTH" -XPOST $BASE/_search/template \
  -H 'Content-Type: application/json' -d '{"id":"stored"}' \
  | jq '{status, reason: .error.reason}'
# {"status":400,"reason":"route [POST /_search/template] is not implemented in this build; see the capability matrix row OS-D6-057"}
```

Other refusals name their own row the same way: `_rank_eval` (`OS-D6-058`), `_search/point_in_time` (`OS-D6-059`; the served PIT form is `_pit`), `_clone`/`_split`/`_shrink` (`OS-D2-017`). A request *parameter* this build does not implement is refused by name too — `?q=widget` answers `parameter [q] is not implemented in this build; it is refused rather than ignored` instead of silently ignoring the query string.

A path that matches no route at all answers a plain `404` — `POST /orders/_nonsense` returns `no route for [POST /orders/_nonsense]`, and a path that only looks like an index is read as one (`GET /_nonsense` → `no such index [_nonsense]`).

`HEAD` must match `GET` with an empty body:

```bash
curl -sI -u "$AUTH" $BASE/orders | head -5
```

---

## 5. Capability map — one command per area

`artifacts/capability-matrix.json` is the authority, not this guide:

| Status | Rows | Meaning |
|---|---:|---|
| `implemented` | 96 | names a passing `os_*` conformance test as evidence; may not carry a limitation |
| `partial` | 11 | serves a documented subset and lists every limitation on the row |
| `unsupported` | 33 | refused by name; the row carries the probe that observes the refusal |
| `not_applicable` | 3 | out of scope for this product (for example the JVM plugin ZIP API) |

143 rows across 14 domains. `cargo run -p spacestorage-search --bin os-capability-matrix -- --check` exits non-zero when a row and its artifact diverge, when an evidence or probe name does not resolve, or when a refusal cites an `implemented` row.

The shortest real proof of each area — all continue from `$BASE` and `$AUTH` in §4:

| Area | Surface | Rows |
|---|---|---|
| Core CRUD, bulk, `_cat` | §4 | `OS-D2-*`, `OS-D3-*`, `OS-D1-014` |
| Query DSL, aggregations | `POST /{index}/_search` | `OS-D6-*`, `OS-D7-001` |
| Scroll and PIT | `POST /{index}/_search?scroll=1m`, `POST /_search/scroll`, `POST /_pit` | `OS-D6-012` |
| SQL and PPL | `POST /_plugins/_sql`, `POST /_plugins/_ppl` | `OS-D12-001` |
| Ingest pipelines | `PUT /_ingest/pipeline/{id}`, `POST /_ingest/pipeline/{id}/_simulate` | `OS-D11-001`, `OS-D11-003` |
| Transforms | `PUT /_plugins/_transform/{id}`, `POST /_plugins/_transform/{id}/_start` | `OS-D11-008` |
| Vector / k-NN | `knn_vector` mapping + a `knn` clause | `OS-D8-001` |
| Time series (TSDS) | `index.mode: time_series` + `date_histogram` | `OS-D9-001` |
| Snapshots | `PUT /_snapshot/{repo}` (`type: fs` only) + `PUT /_snapshot/{repo}/{snap}` | `OS-D13-003` (partial) |
| Cluster ops | `POST /_cluster/allocation/explain`, `POST /_cluster/reroute` | `OS-D13-013` |
| Slow logs | `index.search.slowlog.threshold.*` + the recorded log line | `OS-D13-015` |
| Security pages | `GET /_plugins/_security/api/{roles,audit}` — needs a wired identity store | `OS-D13-002` |
| Web UI | `GET /ui` on the `admin-http` listener | — |

```bash
# --- SQL and PPL: two front ends, one query plan --------------------------
curl -s -u "$AUTH" -XPOST $BASE/_plugins/_sql -H 'Content-Type: application/json' -d @- <<'JSON' | jq -c '{schema, datarows}'
{"query": "SELECT sku, qty FROM orders WHERE sku = 'A-1' ORDER BY qty ASC LIMIT 4"}
JSON
# {"schema":[{"name":"sku","type":"text"},{"name":"qty","type":"long"}],"datarows":[["A-1",3]]}

curl -s -u "$AUTH" -XPOST $BASE/_plugins/_ppl -H 'Content-Type: application/json' -d @- <<'JSON' | jq -c '.datarows'
{"query": "source=orders | where sku='A-1' | fields sku, qty | sort qty | head 10"}
JSON
# [["A-1",3]]
```

```bash
# --- ingest: a pipeline and its dry run -----------------------------------
curl -s -u "$AUTH" -XPUT $BASE/_ingest/pipeline/p1 -H 'Content-Type: application/json' -d @- <<'JSON'
{"processors":[{"trim":{"field":"kind"}},{"uppercase":{"field":"kind"}},
               {"set":{"field":"pipeline","value":"p1"}}]}
JSON
curl -s -u "$AUTH" -XPOST $BASE/_ingest/pipeline/p1/_simulate -H 'Content-Type: application/json' \
  -d '{"docs":[{"_source":{"kind":" book "}}]}' | jq -c '.docs[0].doc._source'
# {"kind":"BOOK","pipeline":"p1"}
```

```bash
# --- transforms: a definition, then the lifecycle switch ------------------
curl -s -u "$AUTH" -XPUT $BASE/_plugins/_transform/copy -H 'Content-Type: application/json' \
  -d '{"transform":{"source_index":"orders","target_index":"dst","batch_size":2}}'
curl -s -u "$AUTH" -XPOST $BASE/_plugins/_transform/copy/_start
# {"acknowledged":true} twice; the target index fills one batch per tick
```

```bash
# --- scroll: one page list, then the next page ----------------------------
SID=$(curl -s -u "$AUTH" -XPOST "$BASE/orders/_search?scroll=1m" \
  -H 'Content-Type: application/json' -d '{"size":1}' | jq -r '._scroll_id')
curl -s -u "$AUTH" -XPOST $BASE/_search/scroll -H 'Content-Type: application/json' \
  -d "{\"scroll\":\"1m\",\"scroll_id\":\"$SID\"}" | jq -c '[.hits.hits[]._id]'
curl -s -u "$AUTH" -XDELETE $BASE/_search/scroll -H 'Content-Type: application/json' \
  -d "{\"scroll_id\":\"$SID\"}" | jq -c .num_freed

# --- point in time: a pinned generation across searches -------------------
PIT=$(curl -s -u "$AUTH" -XPOST "$BASE/orders/_pit?keep_alive=1m" | jq -r '.id')
curl -s -u "$AUTH" -XPOST $BASE/_search -H 'Content-Type: application/json' \
  -d "{\"pit\":{\"id\":\"$PIT\",\"keep_alive\":\"1m\"},\"size\":2}" | jq -c '[.hits.hits[]._id]'
curl -s -u "$AUTH" -XDELETE $BASE/_pit -H 'Content-Type: application/json' \
  -d "{\"pit_id\":\"$PIT\"}" | jq -c .num_freed
```

```bash
# --- vector / k-NN: a projection over the 020 engine ----------------------
curl -s -u "$AUTH" -XPUT $BASE/vec -H 'Content-Type: application/json' -d @- <<'JSON'
{"mappings": {"properties": {
  "kind": {"type": "keyword"},
  "embedding": {"type": "knn_vector", "dimension": 2,
                "method": {"name": "flat", "space_type": "l2"}}}}}
JSON
curl -s -u "$AUTH" -XPUT "$BASE/vec/_doc/d1?refresh=true" \
  -H 'Content-Type: application/json' -d '{"kind":"a","embedding":[0.0,0.0]}' > /dev/null
curl -s -u "$AUTH" -XPUT "$BASE/vec/_doc/d2?refresh=true" \
  -H 'Content-Type: application/json' -d '{"kind":"b","embedding":[1.0,0.0]}' > /dev/null
curl -s -u "$AUTH" -XPOST $BASE/vec/_search -H 'Content-Type: application/json' \
  -d '{"knn":{"field":"embedding","vector":[0.0,0.0],"k":2}}' \
  | jq -c '[.hits.hits[] | {_id, _score}]'
# [{"_id":"d1","_score":1},{"_id":"d2","_score":0.5}]
```

```bash
# --- TSDS: time-series index, one point, one bucketed metric --------------
curl -s -u "$AUTH" -XPUT $BASE/metrics -H 'Content-Type: application/json' -d @- <<'JSON'
{"settings": {"index": {"mode": "time_series", "routing_path": ["host", "region"],
  "time_series": {"start_time": "2024-01-01T00:00:00Z", "end_time": "2024-01-02T00:00:00Z"}}},
 "mappings": {"properties": {
   "@timestamp": {"type": "date_nanos"},
   "host": {"type": "keyword", "time_series_dimension": true},
   "region": {"type": "keyword", "time_series_dimension": true},
   "latency": {"type": "double", "time_series_metric": "gauge"}}}}
JSON
curl -s -u "$AUTH" -XPUT "$BASE/metrics/_doc/1?refresh=true" -H 'Content-Type: application/json' \
  -d '{"@timestamp":"2024-01-01T00:00:30Z","host":"a","region":"eu","latency":1.5}'
curl -s -u "$AUTH" -XPOST $BASE/metrics/_search -H 'Content-Type: application/json' -d @- <<'JSON' \
  | jq -c '.aggregations.by_minute'
{"size": 0, "aggs": {"by_minute": {"date_histogram": {"field": "@timestamp", "fixed_interval": "1m"},
  "aggs": {"avg_latency": {"avg": {"field": "latency"}}}}}}
JSON
# {"buckets":[{"avg_latency":{"value":1.5},"doc_count":1,"key":1704067200000,…}]}
```

```bash
# --- snapshots: a filesystem repository (S3 is refused by name) -----------
curl -s -u "$AUTH" -XPUT $BASE/_snapshot/fs -H 'Content-Type: application/json' \
  -d '{"type":"fs","settings":{"location":"/tmp/os-quickstart/snapshots"}}'
curl -s -u "$AUTH" -XPUT "$BASE/_snapshot/fs/snap1?wait_for_completion=true" \
  -H 'Content-Type: application/json' -d '{"indices":"orders"}' \
  | jq -c '{snapshot: .snapshot.snapshot, state: .snapshot.state, shards: .snapshot.shards}'
# {"snapshot":"snap1","state":"SUCCESS","shards":{"failed":0,"successful":1,"total":1}}
```

```bash
# --- cluster ops: a real placement decision, never an invented one --------
curl -s -u "$AUTH" -XPOST $BASE/_cluster/allocation/explain -H 'Content-Type: application/json' \
  -d '{"index":"orders","shard":0,"primary":true}' | jq -c '{current_state, can_allocate}'
# {"current_state":"started","can_allocate":"no"}
```

`POST /_cluster/reroute` applies `allocate_empty_primary` to a shard the manifest reports as `red` (`?dry_run=true` reports the same decision without changing it). `move`, `allocate_replica` and `cancel` answer with the `010` planner's decision instead of being accepted and ignored — on a single-node deployment that decision is `one data node`.

```bash
# --- slow logs: set a threshold, then read the recorded request -----------
curl -s -u "$AUTH" -XPUT $BASE/orders/_settings -H 'Content-Type: application/json' \
  -d '{"index":{"search":{"slowlog":{"threshold":{"warn":"0ms"}}}}}'
curl -s -u "$AUTH" -XPOST $BASE/orders/_search \
  -H 'Content-Type: application/json' -d '{"query":{"match_all":{}}}' > /dev/null
# the daemon output now carries one line per request above the threshold:
# … WARN … opensearch slowlog [search] {"query":{"match_all":{}},"from":0,"size":10,…}
```

The `opensearch_slowlog_records_total{kind,level}` counters are rendered by the engine (`IndexEngine::slowlog_metrics()`) and asserted by `os_slowlog_threshold_records_real_request`; the node's `/metrics` listener does not scrape them yet.

```bash
# --- Web UI: the admin-http listener, never port 9200 ---------------------
# open http://127.0.0.1:7701/ui and paste /tmp/os-quickstart/admin.token into the sign-in panel
TOKEN=$(cat /tmp/os-quickstart/admin.token)
curl -s -c /tmp/os-quickstart/ui.cookies -XPOST http://127.0.0.1:7701/v1/auth/login \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d '{}'
curl -s -b /tmp/os-quickstart/ui.cookies \
  http://127.0.0.1:7701/v1/ui/os/_cluster/health | jq -c '{status, docs}'
```

The security pages are the one area the map names but cannot demonstrate here: without a wired identity store they answer `the read-only security API needs a wired identity store; this node serves the compatibility credential only` (`unsupported_operation`, row `OS-D13-002`).

---

## 6. Gates

### 6.1 Unit and handler

```bash
cargo test -p spacestorage-search
cargo test -p spacestorage-types
cargo test -p spacestorage-config
cargo test -p spacestorage-compat
cargo test -p spacestorage-node
cargo test -p spacestorage-handler-elasticsearch
```

### 6.2 Conformance (merge gate)

```bash
cargo test -p spacestorage-conformance --features complete-product
```

Targeted:

```bash
cargo test -p spacestorage-conformance --features complete-product opensearch_core
cargo test -p spacestorage-conformance --features complete-product os_http_
cargo test -p spacestorage-conformance --features complete-product os_index_
cargo test -p spacestorage-conformance --features complete-product os_doc_
cargo test -p spacestorage-conformance --features complete-product os_search_
```

### 6.3 Crash proof

Always-on (WAL replay, truncated tail):

```bash
cargo test -p spacestorage-search --test wal_replay
```

End-to-end (`SIGKILL` the daemon after an acknowledged bulk, restart, assert no acknowledged loss):

```bash
OS_CRASH_E2E=1 cargo test -p spacestorage-conformance --features complete-product --test os_crash
```

### 6.4 Capability matrix

```bash
cargo run -p spacestorage-search --bin os-capability-matrix -- --check
```

Exit `0` means the committed artifacts match the source table and every row's evidence/probe resolves. Exit `2` is a row-schema or command-line error, exit `3` is an evidence/probe name that does not resolve, exit `4` is a byte diff; regenerate only with `--write` in CI.

The gate is the `complete-product` conformance job, alongside
`cargo test -p spacestorage-conformance --features complete-product`. This
repository ships no CI definition file — the pipeline is configured outside the
tree — so the job runs exactly this command and fails on any non-zero exit:

```bash
cargo run -p spacestorage-search --bin os-capability-matrix -- --check
```

Locally, `--check` is the same gate: run it before handing work over. `--write`
is CI-only because it rewrites both artifacts from
`crates/search/src/capability/mod.rs`; a hand edit of either artifact is a
defect (FR-OS-010).

The matrix is complete for the pinned inventory: **143 rows across 14 domains —
96 `implemented`, 11 `partial`, 33 `unsupported`, 3 `not_applicable`**. An
`implemented` row may not carry a limitation, every `partial` row lists its
subset on the row itself, and every `unsupported`/`partial` row names the probe
that observes the refusal; a conformance scan rejects a citation that points at
an `implemented` row.

### 6.5 Regression fence

```bash
cargo test -p spacestorage-conformance --features complete-product \
  --test os_regression_fence
```

The fence fingerprints the first-binary, `017` Redis, `019` S3, `020` vector,
`021` time-series and Prometheus-handler suites, and
`artifacts/regression-fence.md` lists the exact `cargo test … --test …` command
for each together with the last measured run. Running the whole
`complete-product` suite covers them as well.

---

## 7. Benchmark (measured artifact)

```bash
OS_PERF=1 OS_PERF_WRITE=1 \
cargo test -p spacestorage-conformance --features complete-product --release \
  --test os_perf -- --nocapture
```

The harness installs the `os_perf_v1` corpus at the smaller scale stated in
`crates/conformance/tests/os_perf.rs` and measures the declared ceilings
(`artifacts/perf-profile.json`). `OS_PERF_WRITE=1` rewrites
`artifacts/os-perf-v1.json`; without it the same JSON is printed. A number
without that artifact — and without the host, toolchain and build profile beside
it — is not evidence (FR-OS-1701/1706).

---

## 8. Differential (opt-in)

```bash
export OS_DIFFERENTIAL_ENDPOINT=https://reference.example:9200
export OS_DIFFERENTIAL_USER=…
export OS_DIFFERENTIAL_PASSWORD=…
cargo test -p spacestorage-conformance --features complete-product opensearch_differential
```

Without the endpoint, the suite records `unverified`; it never reports `pass` and never promotes a row (FR-OS-013/1803).

---

## 9. Inspect the on-disk state

```bash
find /tmp/os-quickstart/data -maxdepth 8 -type f | sort
```

You should see, per shard (the container directory is the index UUID, the shard directory is five digits):

```text
…/ns/<namespace>/<index-uuid>/search/<index-uuid>/00000/manifest.json
…/ns/<namespace>/<index-uuid>/search/<index-uuid>/00000/seg/<segment-uuid>.seg
…/ns/<namespace>/<index-uuid>/search/<index-uuid>/00000/deletes/<segment-uuid>.del   # only after a delete
…/ns/<namespace>/<index-uuid>/search/<index-uuid>/00000/wal/<lsn>.wal
```

A segment is read back by the engine on the next open. There is no shipped
segment-inspection CLI: the `os-seginfo` entry in `plan.md` is not built, and the
only reader in the tree is the one the conformance tests use. The footer layout
— version, doc count, fields, sections, and the `unsupported_segment_version`
refusal for a version other than `1` — is pinned by
[`contracts/segment-format-v1.md`](contracts/segment-format-v1.md) and exercised
by `cargo test -p spacestorage-search --test wal_replay`.

---

## 10. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `401 security_exception` | no credentials | send `-u demo:demo`, or wire an identity store |
| `unknown protocol block '<name>'` | a `protocols.<name>` block other than `opensearch`/`elasticsearch` | remove it; the two known names select the same family |
| `internode_required` / `replication_required` | entrypoints omitted | add both, even for one node |
| `admin_handler_undeclared` | neither enabled nor disabled | add the entrypoint or `disable admin;` |
| `411 Length Required` | request without `Content-Length` and without chunked | send one |
| `413 content_too_long` | body over `max_content_length` | raise the setting or send less |
| `415 unsupported_media_type` | wrong `Content-Type` | use `application/json` or `application/x-ndjson` |
| `429 circuit_breaking_exception` | breaker budget exceeded | reduce `size`/`terms.size`, or raise the documented breaker |
| `429 too_many_scroll_contexts` | `search.max_open_scroll_context` reached | close a context with `DELETE /_search/scroll` |
| `500 unsupported_segment_version` | segment written by a newer release | reindex from a reachable source; do not downgrade the format |
| `parameter [q] is not implemented` | query-string DSL is not served | send the JSON body |
| `_search/template` refuses | search templates are refused by name (`OS-D6-057`) | send the resolved query body; there is no template engine |
| search returns `timed_out: true` | `?timeout` exceeded | expected: partial results, not an error |

---

## 11. What "done" means for an increment

1. The increment's conformance module is green in `complete-product`.
2. Every changed matrix row resolves to a passing test or a probe that observes the refusal.
3. `os-capability-matrix -- --check` exits `0`.
4. The first-binary / `017` / `019` / `020` / `021` suites are unchanged and green.
5. No hardcoded version, UUID, credential, status or metric remains on the new path.
