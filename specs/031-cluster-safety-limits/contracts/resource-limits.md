# Contract: Frame, idle, Pub/Sub, pagination limits

**Feature**: `031-cluster-safety-limits` | **Satisfies**: FR-021–FR-025, INV-005–INV-008, SC-011–SC-015

## Configuration keys (representative)

| Key | Default | Protocol |
| --- | --- | --- |
| `protocols.redis.max_frame_bytes` | 512 MiB | Redis RESP |
| `protocols.redis.idle_timeout` | 5m | Redis |
| `protocols.redis.pubsub_queue_depth` | 1024 | Pub/Sub per subscriber |
| `protocols.postgresql.max_message_bytes` | 64 MiB | PostgreSQL |
| `protocols.postgresql.idle_timeout` | 5m | PostgreSQL |
| `protocols.clickhouse.max_body_bytes` | 64 MiB | ClickHouse HTTP |
| `protocols.clickhouse.idle_timeout` | 2m | ClickHouse HTTP |
| `protocols.s3.max_request_bytes` | 64 MiB | S3 |
| `protocols.s3.idle_timeout` | 2m | S3 |
| `protocols.webdav.max_request_bytes` | 64 MiB | WebDAV |
| `protocols.webdav.idle_timeout` | 2m | WebDAV |
| `protocols.cassandra.idle_timeout` | 5m | Cassandra |
| `protocols.cassandra.max_frame_bytes` | 256 MiB | Cassandra CQL frame |
| `protocols.mongodb.idle_timeout` | 5m | MongoDB |
| `protocols.opensearch.idle_timeout` | 2m | OpenSearch / Elasticsearch |
| `mongodb.rename_inventory` | `committed` | Mongo rename (`local_catalog` lab only) |

ClickHouse native uses `protocols.clickhouse.idle_timeout` (default 2m), the same key as ClickHouse HTTP.

Defaults MUST be ≥ `015` documented maxima for legitimate keys/values/queries/results.

## Behaviour

### Oversize (INV-008, SC-011)

Abort read/decode once cumulative bytes exceed cap. Response:

- Redis: `-ERR protocol limit exceeded`
- PostgreSQL: SQLSTATE-style error message
- HTTP families: 4xx with protocol-appropriate body
- Harness: must not observe RSS growth proportional to declared oversized payload. Process tests sample RSS for Redis, PostgreSQL, ClickHouse HTTP, S3, and WebDAV oversize refusals.

### Idle (INV-008, SC-012)

After successful authentication/handshake, if no complete request arrives within `idle_timeout`, close TCP. FR-022 process tests cover Redis, PostgreSQL, S3, WebDAV, and ClickHouse HTTP. FR-027 also requires idle close on Cassandra, MongoDB, OpenSearch, and ClickHouse native.

### Pub/Sub (INV-007, SC-013)

Bounded queue per subscriber; on saturation **disconnect slow subscriber**; other subscribers continue. Metric: `spacestorage_redis_pubsub_slow_disconnect_total`.

### Pagination (INV-006, SC-014)

MongoDB `find` + `limit`, Cassandra paging, S3 `ListObjectsV2` on fixture > one page:

- First page correct; continuation token when defined
- Harness bounded-memory contract (counter or RSS ceiling)

### Coordinator page paths (INV-005, SC-015)

Catalog list page, version-log query page, OpenSearch search page on large fixture:

- Complete without loading entire backing dataset into RAM for that request

## MongoDB rename (INV-004)

See [`production-profile.md`](production-profile.md) + `mongodb.rename_inventory = committed` with `commit_path_production` + `production_profile` for SC-004 test `mongodb_rename_replica_visible_inventory_production`.