## 2026-11-28 — specs/020-vector-engine

- Complete-product vector-search engine at Qdrant-class functional parity, in a new library crate `crates/vector` behind the existing `003` abstract datatype interface: dense/named/batch/sparse/multivector vectors; `float32`/`float16`/`uint8` + packed datatypes; `cosine`/`euclid`/`dot`/`manhattan` metrics with canonical score order; plain/HNSW/sparse-inverted/KD-tree (`kiddo`)/ScaNN/on-disk-mmap indexes; scalar int8/PQ/binary/packed quantization with rescore/oversampling/ignore; the full payload-index + filter model (keyword/int/float/geo/datetime/full-text-BM25/bool/uuid/null/facet and the leaf/boolean/nested operators); the whole Query API (recommend/discover/context, RRF+DBSF fusion, sample/order_by/formula, MMR/feedback, text/BM25, search-matrix, grouped, batch); per-collection config/strict mode/atomic aliases/optimizers/snapshots; point lifecycle with versions, optimistic concurrency, and `weak`/`medium`/`strong` write ordering; sharding/replication/read-consistency/shard-transfer/resharding composed over `004`/`008`/`012`; durable WAL + segmented storage + mmap + crash recovery over `013`; and `db_hnsw_*` + per-collection observability with a measured recall gate.
- Implements the vector names `003` already declares (`vector`/`kd_tree`/`hnsw`/`scann` L0, `vector_collection` L2, `vector_search` L3) and extends the inventory through the `003` extension path (FR-045–FR-049); baseline descriptors and the baseline type count (32) stay byte-for-byte unchanged (FR-154). Dimension/metric change stays refused in place with an `010` transform pointer.
- Four mandatory dialects reach the same collections: Elasticsearch `_knn_search`/`_search {"knn"}`, Redis `SS.*`, native pgvector-style PostgreSQL (`vector(d)`/`halfvec(d)`/`sparsevec(d)`, `<->`/`<=>`/`<#>`/`<+>`, `USING hnsw`/`ivfflat`), and generic `TypeOp` via `protocol-core`; each refuses a non-expressible element naming the dialect and the element.
- Conformance under `--features complete-product`: 13 `vector_*` modules, brute-force ground-truth comparisons (nearest/filtered/recall, 0 mismatches), recall gate `recall@10 ≥ 0.95` at `ef ∈ {64,128,256}`, out-of-scope probes with 0 silent successes, descriptor-honesty checks, extension isolation, and the capability-table artifact generator (`specs/020-vector-engine/artifacts/vector-capability-table.{md,json}`). `crates/vector` 129 tests green; the 13 vector suites are 97/0 with 0 mandatory skips. Not in the first binary (`016` unchanged); `017` Redis, ES, and PG stay green. Converge clean.
- Residual (pre-existing, non-vector, out of scope): 4 unchanged environmental conformance failures — membership AZ-label propagation (`_smoke_boot`, `first_binary`) and a hard-coded SigV4 date that rotted past Nov 2026 (`compat_*`); T160/T161 remain open for that reason only.

## 2026-11-27 — specs/017-redis-dialect-coverage

- Complete-product Redis dialect (RESP2) on the Redis port, gated by `REDIS_CAPABILITY_TABLE` (191 rows MUST on `CompleteProduct`, MUST NOT on earlier profiles): strings/expiry, hashes, lists, sets, sorted sets, streams with consumer groups, transactions (`MULTI`/`EXEC`/`WATCH`), namespace-scoped pub/sub, `INFO`/introspection, bitmaps, and HyperLogLog.
- HyperLogLog is a registered L0 `hyperloglog` cardinality-sketch primitive (`add`/`count`/`merge`/`clear`, `1.04/√m` bound at precision 14), reachable only through the shared type interface; `bitmap`/`hyperloglog` keys report `TYPE string`.
- New `protocols.redis.max_block` knob (unset = stock timeout 0) now caps indefinite blocking commands and is surfaced via `CONFIG GET|SET max_block`; non-UTF-8 wire arguments remain out of scope.
- Conformance: per-family `redis_*` suites, a 191-row capability walk, a `quickstart` mirror, a not-supported walk, and a limits suite, all against unmodified stock `redis` clients. Converge clean at 70/70 tasks.
- Post-converge cleanup: fixed the two `quickstart.md` doc defects (Step 3 `HGETALL` order note; Step 4 group created at `0`), removed the unused `render` reply helpers (zero warnings), and tightened the `BITFIELD`/`resolve_offset` cap to `2^32 − 1`.

## 2026-11-26 — specs/019-s3-protocol, specs/013-durability-and-recovery

- Fixed an S3 routing bug: a request carrying `x-amz-checksum-crc64nvme` (sent by default by current AWS SDK/CLI clients and mandatory for `DeleteObjects`) was diverted into the SSE-KMS refusal → `501 compat_must_not`, which broke `PutObject` under default client settings and every `DeleteObjects`. The header is now accepted but not verified; the refusal stays keyed on `x-amz-server-side-encryption` alone.
- Fixed a durable-put deadlock: the durable hook nested a sync↔async bridge (`block_in_place` + `Handle::block_on`) inside a held catalog `RwLock`, wedging the whole Tokio runtime on concurrent durable writes. Durable hooks now append and fsync in a single blocking region (`run_blocking`) with no held application lock.
- Spec sync: `019` Checksums/SSE decisions, acceptance scenario, capability matrix, `contracts/{operations,sigv4,capability-matrix}.md`, and `artifacts/s3-compatibility-matrix.{md,json}`; `013` FR-005 and acceptance scenario now state the off-worker-pool, non-nested-bridge, no-held-lock blocking-region contract.
- Regression tests: `dialect_s3_ops::crc64nvme_header_is_accepted_and_not_diverted_to_sse_kms` (accept-and-ignore + SSE still refused) and `durable_put_concurrency`.

## 2026-11-23 — specs/019-s3-protocol

- Complete-product S3 dialect on a dedicated entrypoint: SigV4 (header, presigned, streaming payload modes), namespace-bound credentials, path-style and virtual-hosted addressing, bucket/object CRUD, listing, CopyObject, DeleteObjects, and multipart with a durable upload registry.
- Streaming puts/gets and UploadPart in chunk windows without requiring a full-object buffer; fail-closed quorum/timeout options and durable `exec` acknowledgements on supported writes and deletes.
- Suite A `dialect_s3_*` conformance against a live server; Suite B Docker harness for rclone, AWS CLI, boto3, s3fs, clickhouse-backup, Elasticsearch snapshots, pgBackRest, Restic, plus aws-sdk-go-v2 smoke, with SHA256 verify on writes.
- Three-status compatibility matrix (`docs/s3-compatibility-matrix.{md,json}`) regenerated from the capability table and harness results. FirstBinary still forbids S3. Converge clean through Phase 19.

## 2026-11-22 — specs/018-admin-ui-modernization

- Modern admin shell on `/ui` (Overview, Namespaces, Nodes, Monitoring, Jobs, Audit) with permanent redirects from `/ui/cluster` and `/ui/console` into hosted `009` map/browse views.
- Product goal fixed as Cerebro/Kibana-class operator capability over SpaceStorage entities (namespace, container, shard, replica, job, principal) — not an Elasticsearch UI clone.
- Session moves to an `HttpOnly; Secure; SameSite=Strict` cookie with Origin/CSRF on cookie-authenticated mutations; `audit_list` and drain/undrain admin ops; server-side tenant isolation for namespace-scoped principals.
- Converge clean after Phases 11–14; UI conformance suites under `crates/conformance/tests/ui_*.rs`.

## 2026-10-28 — specs/015-compatibility-and-limits

- Stock-client wire conformance for Cassandra native, Elasticsearch HTTP, ClickHouse native and HTTP, S3 SigV4, and WebDAV, beside the existing dispatch checks.
- MUST NOT paths no longer succeed: Elasticsearch search and aggregations, ClickHouse materialized views and replicated engines, S3 bucket subresources and key-less object calls, WebDAV HEAD/OPTIONS, Cassandra LWT deletes and CDC, PostgreSQL FDW and forbidden COPY/cursors.
- Isolation `SET` applies Snapshot or refuses serializable; `ALTER TABLE` maps onto a container; `TypeDescriptor.introduced_in` refuses a type newer than the local product version.

## 2026-10-28 — specs/007-tenancy-security

- Namespace, quota, and role changes commit on the cluster majority, and the CLI calls admin instead of printing a request body.
- Quotas admit per datatype, with a one-second ops bucket, internodes usage deltas, rollback, and a repeating catalog reconcile. Writes and sessions on the tenant protocols run the same role, policy, and quota checks.
- Cassandra and ClickHouse namespace DDL use that commit path. A first-binary build does not turn on quota enforcement. Private metrics and logs export stays with feature 08.
