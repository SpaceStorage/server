# Vector capability table (020)

Two statuses, no Preview tier. Generated from the spec capability table and conformance results.

| Capability | Status | Conformance |
|---|---|---|
| Dense vector | Supported | `vector_nearest` |
| Named vectors (several per collection/point) | Supported | `vector_nearest` |
| Batch forms | Supported | `vector_nearest` |
| Sparse vector (inverted index) | Supported | `vector_nearest` |
| Multi-dense / multivector (MaxSim) | Supported | `vector_nearest` |
| Distance metrics cosine/euclid/dot/manhattan (+l2/inner_product/l1) | Supported | `vector_nearest` |
| Cosine preprocessing / normalization | Supported | `vector_nearest` |
| Datatypes float32, float16, uint8 | Supported | `vector_nearest` |
| Quantized packed datatypes | Supported | `vector_observability` |
| Dimension/size limits 1..65536 | Supported | `vector_nearest` |
| Plain / brute-force exact search | Supported | `vector_nearest` |
| HNSW | Supported | `vector_nearest` |
| Sparse inverted index | Supported | `vector_nearest` |
| On-disk / mmap / chunked variants | Supported | `vector_durability` |
| KD-tree / ScaNN as ANN primitives | Supported | `vector_nearest` |
| Scalar int8 quantization | Supported | `vector_observability` |
| Product quantization | Supported | `vector_observability` |
| Binary quantization | Supported | `vector_observability` |
| Packed / TurboQuant-style quantization | Supported | `vector_observability` |
| Search-time rescore / oversampling / ignore | Supported | `vector_observability` |
| Payload indexes keyword/integer/float/bool/uuid/null/datetime | Supported | `vector_filter` |
| geo payload index | Supported | `vector_filter` |
| full-text / BM25 payload index | Supported | `vector_query_api` |
| facet payload index | Supported | `vector_filter` |
| must / should / must_not / min_should | Supported | `vector_filter` |
| match (value/text/text-any/phrase/prefix/substring/any/except) | Supported | `vector_filter` |
| range, values_count, is_empty/is_null, has_id, has_vector, nested, slice | Supported | `vector_filter` |
| geo_bounding_box / radius / polygon | Supported | `vector_filter` |
| nearest search, scroll, count, retrieve, facet | Supported | `vector_nearest` |
| recommend (average-vector / best-score / sum-scores) | Supported | `vector_query_api` |
| discover, context | Supported | `vector_query_api` |
| hybrid fusion (RRF, DBSF) | Supported | `vector_query_api` |
| sample, order_by, formula | Supported | `vector_query_api` |
| MMR, relevance feedback, text/BM25 query | Supported | `vector_query_api` |
| search-matrix (pairs/offsets) | Supported | `vector_query_api` |
| grouped search/query, batch | Supported | `vector_query_api` |
| Per-collection config (vector/hnsw/optimizer/WAL/quantization/strict/sparse) | Supported | `vector_collection_mgmt` |
| Aliases | Supported | `vector_collection_mgmt` |
| Optimizers (indexing/memmap/deleted thresholds, segment count/size, vacuum) | Supported | `vector_collection_mgmt` |
| Point lifecycle (upsert/delete/update vectors/payload/batch) | Supported | `vector_lifecycle` |
| Point versions + optimistic concurrency | Supported | `vector_lifecycle` |
| Write ordering weak/medium/strong | Supported | `vector_lifecycle` |
| Collection snapshot / full-storage snapshot | Supported | `vector_collection_mgmt` |
| Sharding (shard number, method auto/custom, shard keys) | Supported | `vector_distributed` |
| Replication factor + write consistency | Supported | `vector_distributed` |
| Read consistency (majority/quorum/all) | Supported | `vector_distributed` |
| Shard transfer, resharding | Supported | `vector_distributed` |
| Durable WAL for point/vector mutations + crash recovery | Supported | `vector_durability` |
| mmap option | Supported | `vector_durability` |
| HNSW/graph metrics, recall/quality gates | Supported | `vector_observability` |
| Elasticsearch kNN (_knn_search / _search {"knn"}) | Supported | `vector_protocols` |
| Redis SS.* command family | Supported | `vector_protocols` |
| Native pgvector-style PostgreSQL surface | Supported | `vector_protocols` |
| Generic vector TypeOp (S3/WebDAV/Cassandra/ClickHouse) | Supported | `vector_protocols` |
| GPU-accelerated ANN build/search | Out-of-scope-for-now | `vector_out_of_scope` |
| io_uring / async-I/O storage backend | Out-of-scope-for-now | `vector_out_of_scope` |
| Server-side embedding inference | Out-of-scope-for-now | `vector_out_of_scope` |
| Edge / WASM / in-process FFI embedding surface | Out-of-scope-for-now | `vector_out_of_scope` |
| Telemetry / anonymized analytics endpoint | Out-of-scope-for-now | `vector_out_of_scope` |
| Storage quotas API | Out-of-scope-for-now | `vector_out_of_scope` |
| gRPC vector API mirroring a foreign product's protobufs | Out-of-scope-for-now | `vector_out_of_scope` |
| Byte-for-byte foreign product request/response schema | Out-of-scope-for-now | `vector_out_of_scope` |
| A parallel vector type hierarchy / second type system | Out-of-scope-for-now | `vector_out_of_scope` |
| In-place dimension/metric change or destructive re-indexing | Out-of-scope-for-now | `vector_out_of_scope` |
