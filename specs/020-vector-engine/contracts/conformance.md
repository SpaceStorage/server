# Contract: Vector Conformance Suite (the merge gate)

Normative for FR-150–FR-155, SC-001–SC-013. Runs under `cargo test -p spacestorage-conformance --features <profile>`. Mandatory cases MUST NOT be mock-only; they exercise a live server (in-process and/or live-TCP node).

## 1. Feature gating

- New feature `complete-product` (already exists) covers the vector engine; the vector suites are named `vector_*`.
- `FirstBinary` MUST NOT link or run them; the vector engine stays out of the first binary (R29).

## 2. Modules and coverage

| Module | Covers | Success criterion |
|--------|--------|-------------------|
| `vector_nearest.rs` | US1: create/upsert/nearest, per-named-vector validation, `exact` ground truth, `with_payload`/`with_vector` | SC-002/SC-003 |
| `vector_filter.rs` | US2 + [filter-model.md](filter-model.md): every filter operator vs boolean ground truth; index-used reporting | SC-002 |
| `vector_collection_mgmt.rs` | US3: config groups, strict mode, atomic alias repoint, collection/full-storage snapshots, optimizer pass | SC-012 |
| `vector_lifecycle.rs` | US4: upsert/delete(id/filter/vector)/update vectors/payload/batch, versions, write ordering | FR-100–FR-103 |
| `vector_protocols.rs` | US5 + the four dialect contracts: ES kNN, Redis `SS.*`, pgvector-style PG, generic `TypeOp` | SC-009/FR-134 |
| `vector_query_api.rs` | US6: recommend/discover/context/fusion(RRF,DBSF)/sample/order_by/formula/MMR/feedback/text/search-matrix/grouped/batch | SC-013 |
| `vector_distributed.rs` | US7: sharding/replication/read-consistency/transfer/resharding (multi-node gate) | SC-011 |
| `vector_observability.rs` | US8: `db_hnsw_*` emitted with labels; recall gate fails with measured recall | SC-004/SC-005 |
| `vector_out_of_scope.rs` | every Out-of-scope row probe returns explicit refusal | SC-007 |
| `vector_extension_isolation.rs` | registering the vector additions leaves pre-existing descriptors + baseline count byte-for-byte unchanged | SC-008/FR-154 |
| `vector_durability.rs` | acknowledged mutations recovered after restart (WAL replay) with versions intact | SC-006/FR-155 |

## 3. Mandatory properties

- **Brute-force ground truth**: nearest, filtered, and recall gates compare to the exact path; 100% match required (SC-002).
- **Live, not mock-only**: mandatory cases hit a real server/node; no mock-only mandatory coverage (FR-150).
- **Per-dialect**: each of the four dialects has a positive round-trip and a negative (refusal) case; cross-dialect id sets agree (SC-009).
- **Extension isolation**: a snapshot of the pre-existing catalog (descriptor set + baseline count) is compared before/after registration (FR-154).
- **No silent success**: every Out-of-scope probe must observe an explicit refusal (SC-007).
- **Descriptor honesty**: a descriptor/catalog entry overstating a capability fails the suite (FR-153).

## 4. Non-regression

- The `017` Redis dialect suite (`redis_*`), existing ES coverage (`compat_wire_*`), PostgreSQL (`dialect_pg.rs`), and first-binary tests MUST keep passing (FR-134).
- Vector suites are **added**; no existing module is replaced or deleted.

## 5. Multi-node gate

- Uses the existing in-process / live-TCP multi-node harness; exercises shard routing, replication factor + write consistency, read consistency (`majority`/`quorum`/`all`), shard transfer, and resharding.
- Asserts no point loss and continued query availability during a transfer (SC-011).
- A sub-case the harness cannot cover is written and marked with an explicit reason (never silently skipped), and the capability table reflects the honest status.
