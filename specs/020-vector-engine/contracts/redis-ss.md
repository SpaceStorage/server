# Contract: Redis `SS.*` Vector Family

Normative for FR-130/FR-132/FR-134 and US5.2/SC-009. The current 2-line stub `crates/handler-redis/src/commands/ss.rs` becomes the real family. The `017` Redis dialect family MUST NOT regress (FR-134) — these are **added** commands, not substitutions.

## 1. Command family

| Command | Purpose |
|---------|---------|
| `SS.CREATE` | create a collection (named vectors: dimension/metric/datatype/index/quantization) |
| `SS.UPSERT` / `SS.ADD` | upsert points (vectors + payload) |
| `SS.SEARCH` / `SS.KNN` | nearest / filtered-knn search |
| `SS.GET` | retrieve a point (payload/vector) |
| `SS.DELETE` / `SS.DEL` | delete by id / by filter |
| `SS.SCROLL` | paged points |
| `SS.COUNT` | point count |
| `SS.INFO` / `SS.DESCRIBE` | collection description (named vectors, config default vs explicit) |
| `SS.ALIAS` | create/repoint an alias (atomic) |
| `SS.DROP` | drop a collection |

Exact command text and argument grammar are pinned in tasks; the shape follows RESP: bulk arrays/replies, errors in the Redis `-ERR`/`-WRONGTYPE` forms.

## 2. Mapping

Every `SS.*` command translates to a vector op ([vector-operations.md](vector-operations.md)) or lifecycle operation and returns the canonical value / collection description. Options (`QUORUM`, `TIMEOUT`, `LIMIT`, `WITHPAYLOAD`, `WITHVECTOR`, `FILTER`, `EXACT`, `EF`) map to `QueryOptions` and search params; a missing quorum option uses the session/server default (constitution VIII).

## 3. Semantics

- Create/upsert/search/delete round-trip correctly (US5.2).
- A reply for a search uses Redis-native encoding of `{id, score, payload?, vector?}`; `score_order` is reported in the reply metadata.
- One namespace's Redis key-space container (the `017` model) is untouched; `SS.*` collections are separate containers in the same namespace.

## 4. Refusals

- A `SS.*` request naming an unsupported element (filter operator, index/quantization mode) is refused naming the dialect and the element (FR-132) — never a silent downgrade.
- Existing `017` commands and their `WRONGTYPE`/not-supported errors are unchanged (FR-134); the `017` conformance suite MUST stay green.
