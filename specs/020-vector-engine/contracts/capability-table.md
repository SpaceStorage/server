# Contract: Vector Capability Table

Normative for FR-011, FR-150–FR-153, SC-010. This feature **owns** the vector capability table and the published capability artifact.

## 1. Statuses (exactly two)

| Status | Meaning |
|--------|---------|
| **Supported** | MUST work in v1 as a compatibility promise; has dedicated conformance coverage; appears in the published capability table. |
| **Out-of-scope-for-now** | MUST be refused with an explicit not-supported answer naming the capability; conformance probes it; MAY be promoted by a later spec revision. |

There is **no Preview tier**. Every row in the spec's capability table is Supported except the explicit out-of-scope rows.

## 2. Rows (from `spec.md`)

**Supported**: dense / named / batch / sparse / multivector vectors; metrics `cosine`,`euclid`/`l2`,`dot`/`inner_product`,`manhattan`/`l1`; cosine preprocessing; datatypes `float32`,`float16`,`uint8`; packed datatypes; dim limits 1..65536; plain/brute-force; HNSW; sparse inverted; on-disk/mmap/chunked; KD-tree/ScaNN primitives; scalar int8 / PQ / binary / packed quantization + rescore/oversampling/ignore; payload indexes keyword/integer/float/bool/uuid/null/datetime/geo/fulltext-bm25/facet; full filter model; all Query-API ops; collection config/strict/aliases/optimizers/snapshots; point lifecycle/versions/write-ordering; sharding/replication/read-consistency/transfer/resharding; durable WAL + segmented storage + mmap; `db_hnsw_*` + recall gates.

**Out-of-scope-for-now**: GPU ANN; `io_uring`/async-I/O backend; server-side embedding inference; edge/WASM/FFI embedding; telemetry endpoint; storage quotas API; gRPC-mirroring a foreign protobuf; byte-for-byte foreign wire schema; a parallel vector type hierarchy; in-place dimension/metric change or destructive re-indexing.

## 3. Artifact

- Produced at implement: `specs/020-vector-engine/artifacts/vector-capability-table.md` (human) and `.json` (machine).
- Generated from the spec table **plus** conformance results: each Supported row links its dedicated test module/case; each Out-of-scope row links its probe.
- The table MUST match implementation and test status at release tag (SC-010); a mismatch is a defect.

## 4. Rules

- A descriptor/catalog entry that overstates a capability, datatype, metric, quantization mode, or operation fails conformance (FR-153 / `003` FR-049).
- Silent success for any Out-of-scope row is a conformance failure (FR-152 / SC-007).
- Adding a capability means adding a Supported row with coverage; removing one means demoting to Out-of-scope with a probe — never a silent drop.
