# Contract: Namespace admin HTTP

**Feature**: `027-namespace-tenant-admin` | Reads compose in `crates/admin-ui`; served by `admin-http`

Applies to a namespace-scoped grant. Cluster-admin bodies stay [`018` ui-read-models](../../018-admin-ui-modernization/contracts/ui-read-models.md) and [`009` ui-http](../../009-admin-ui-ingest/contracts/ui-http.md). Refusal shape is the isolation refusal in [`data-model.md`](../data-model.md).

Page bounds: `limit` default 50, max 100, else `400` `limit_exceeded`. Cursor opaque. Page JSON ≤ 256 KiB. A panel that cannot be filled is `status` `unavailable` with `reason` and is not a zero.

## GET /v1/ui/overview

Namespace overview. **200**.

```json
{
  "generated_at": "2026-12-12T12:00:00Z",
  "scope": "namespace",
  "namespace": "acme",
  "health": { "status": "ok", "value": "ok" },
  "usage": {
    "status": "ok",
    "logical_bytes": 0,
    "objects": 0
  },
  "quota": { "status": "ok", "bytes": 1073741824 },
  "containers": {
    "status": "ok",
    "count": 0,
    "container_count_complete": true
  }
}
```

`usage` and `quota` use `007` logical accounting. Replica factor does not multiply `logical_bytes`. `quota` is `null` when `007` has no quota. An empty namespace is `count` 0 and `status` `ok`.

When usage cannot be read:

```json
{ "status": "unavailable", "reason": "usage unavailable" }
```

That object replaces `usage`. It is not `logical_bytes: 0` and it does not include a cluster total.

The body has no `members`, `node_id`, `node_name`, `raft`, `controller`, `jobs`, `billing`, or `source` of a membership roster. `logical_bytes` / `objects` may be named to match the `007` counters the implementation already exposes; the requirement is those two quantities, not a new metric family.

## GET /v1/ui/namespaces

**200**. `namespaces` has the bound namespace, or `[]` when the grant has no binding. No other names. No create link in the shell for this grant.

```json
{
  "generated_at": "2026-12-12T12:00:00Z",
  "limit": 50,
  "next_cursor": null,
  "namespaces": [
    {
      "name": "acme",
      "container_count": 0,
      "container_count_complete": true,
      "quota": { "bytes": 1073741824 },
      "health": "ok"
    }
  ]
}
```

## GET /v1/ui/namespaces/{name}

**200** only when `{name}` is the bound namespace’s current name. Otherwise **403** and the handler does not return a record. After a rename, the new name is **200** and the previous name is **403** (the binding id did not move; the old name is not this tenant).

Detail adds the container page:

```json
{
  "name": "acme",
  "container_count": 1,
  "container_count_complete": true,
  "quota": { "bytes": 1073741824 },
  "health": "ok",
  "containers": {
    "limit": 50,
    "next_cursor": null,
    "items": [
      { "name": "orders", "model": "kv_store", "mode": "persistent" }
    ]
  }
}
```

Item fields stay the `018` container summary fields the composer already emits (`shards`, `replicas_degraded` included when the composer has them). `replicas_degraded` is a count. It is not a node name. If the only way to fill a field is a host name, the field is omitted on this grant.

Namespace create, rename, delete, cascade delete, and quota replace are not offered and are **403** if posted, including when the grant includes `NAMESPACE_ADMIN`.

## GET /v1/ui/monitoring/namespaces/{name}

Requires `METRICS_READ` and a bound `{name}`. **200**.

```json
{
  "generated_at": "2026-12-12T12:00:00Z",
  "scope": "namespace",
  "namespace": "acme",
  "series": [],
  "unavailable": ["spacestorage_storage_bytes"]
}
```

`series` is `observability::filter_namespace` for `acme`. A label set that names another namespace is not included. A requested family with no sample is listed in `unavailable` and is not emitted as `0`.

`GET /v1/ui/monitoring` with this grant is **403**.

Query parameters that name another namespace, a cluster aggregator, or a label matcher outside `acme` do not change the filter. The filter source is the binding. A conflicting parameter is **403** if it names a different namespace, and ignored if it only repeats the bound name.

## Browse

`POST` bodies are the existing `009` console bodies. CSRF and `Origin` are required, unchanged. Failure there is `403` `csrf_rejected` and nothing is written.

`POST /v1/console/query`

The body is the existing `009` console query. SQL is submitted as `AdHocSql`. An empty SQL body is a container scan. The handler classifies the statement by its leading verb, the same verb `execute_adhoc_sql` already switches on, and checks that verb before execute.

- Namespace in the body must be the bound namespace. The container is resolved only in that namespace.
- A read (`SELECT`, `SHOW`, or a container scan with no SQL) requires `READ`. Success **200** is the current console page (`rows`, `offset`, `limit`).
- `INSERT`, `UPDATE`, and `DELETE` require `WRITE`. `CREATE` requires `CREATE`. `DROP` requires `DROP`. `ALTER` requires `CONFIGURE`. Any other mutating statement requires that same matching data verb.
- When the statement’s verb is absent, the response is **403** `forbidden` before execute and nothing is written. `READ` authorizes the read call. `WRITE` authorizes `INSERT`, `UPDATE`, and `DELETE`. `DROP`, `CREATE`, and `ALTER` are separate calls and follow `DROP`, `CREATE`, and `CONFIGURE`.
- A container id or name that is not in the bound namespace is **403** before a read or a mutation, whether or not a container with that id exists elsewhere.
- Missing `READ` on a read statement is **403**, including when `METRICS_READ` is held.

`POST /v1/console/config`

- `scope` `cluster` → **403**.
- `scope` `namespace` and namespace not bound → **403**.
- `scope` `namespace`, bound, and `CONFIGURE` or `NAMESPACE_ADMIN` → **200** with the current config result.
- Otherwise **403**. No cluster settings document is returned on the failure.

`POST /v1/console/containers`

- Bound namespace and `CREATE` → **201**.
- This creates a container inside the namespace. It does not create a namespace.
- Any other namespace, or missing `CREATE` → **403**.

`GET /ui/browse` is **200** shell when `READ` is held. The script’s data calls are the posts above. Without `READ` the HTML is the **403** shell refusal.

## Metrics scrape when a namespace cookie is present

| Request | Namespace cookie | Result |
| --- | --- | --- |
| `GET /metrics` | absent | current `008` scrape, **200** |
| `GET /metrics` | namespace session | **403** |
| `GET /metrics/namespaces/{bound}` | namespace session with `METRICS_READ` | **200** `encode_tenant` for that name |
| `GET /metrics/namespaces/{other}` | namespace session | **403** |
| `GET /metrics/namespaces/{name}` | absent | current tenant-scrape rule (`008`), unchanged |
| `GET /metrics` | cluster-admin session | current scrape, **200** |

The cookie does not select the namespace. `{bound}` is checked against the grant.

## Headers

Namespace-scoped **200** and **403** responses on `/v1/ui/*`, `/v1/console/*`, `/v1/cluster/map`, and `/v1/ch/*` do not include `X-SpaceStorage-Node`. Cluster-admin responses on those routes still include it when `with_headers` does today.
