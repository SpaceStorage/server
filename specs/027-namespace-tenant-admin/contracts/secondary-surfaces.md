# Contract: Secondary admin surfaces

**Feature**: `027-namespace-tenant-admin`

Browse is specified in [`namespace-admin-http.md`](namespace-admin-http.md). This contract is every other admin surface a namespace session can already reach. “Named refusal” means HTTP **403**, JSON body:

```json
{
  "code": "forbidden",
  "message": "This section is not available for your scope.",
  "details": {}
}
```

The search bridge may keep its existing `security_exception` object instead, provided the status is **403**, the reason states that the search console requires a cluster-scoped session, and the body contains no cluster health, node, or index payload. That is the refusal the bridge already returns. Do not replace a successful cluster payload with a trimmed one.

HTML for these sections is the **403** document in [`shell-isolation.md`](shell-isolation.md).

Cluster-admin behavior is unchanged on every row.

## Search (`023`)

Named refusal for a namespace grant. No namespace-filtered search admin in this feature.

| Path | Namespace grant |
| --- | --- |
| `GET /ui/indices`, `/ui/indices/*`, `/ui/shards`, `/ui/data-streams`, `/ui/ingest`, `/ui/search`, `/ui/discover`, `/ui/visualize`, `/ui/dashboards`, `/ui/snapshots`, `/ui/security`, `/ui/settings` | **403** HTML |
| `ANY /v1/ui/os/*` | **403** named refusal. The bridge allow list is not consulted for a payload |

There is no safe filtered subset: the bridge’s allow list is cluster health, stats, state, nodes, cat, index admin, and cluster search.

## Cassandra admin

Named refusal for a namespace grant on the whole surface. Keyspace names are not treated as a tenant filter here. Data access is Browse.

| Path | Namespace grant |
| --- | --- |
| `GET /ui/cassandra`, `/ui/cassandra/*` | **403** HTML |
| `GET /v1/cassandra/status` | **403** |
| `GET /v1/cassandra/schema` | **403** |
| `GET /v1/cassandra/keyspaces/{keyspace}` | **403** |
| `GET /v1/cassandra/keyspaces/{keyspace}/tables/{table}` | **403** |
| `GET /v1/cassandra/diagnostics` | **403** |
| `GET /v1/cassandra/hints`, `POST /v1/cassandra/hints/replay` | **403** |
| `POST /v1/cassandra/query` | **403** |
| `POST /v1/cassandra/flush`, `/compact`, `/truncate` | **403** |

`schema`, `diagnostics`, `hints`, and `status` describe the process, not one namespace. Filtering only the keyspace routes would leave those dumps in place, so none of the routes are opened.

## ClickHouse console

The HTML console and the cluster operations routes are a named refusal. Data routes stay, pinned to the bound namespace.

### Refused

| Path | Namespace grant |
| --- | --- |
| `GET /ui/ch`, `/ui/ch/*` | **403** HTML. The ClickHouse page script is not sent |
| `GET /v1/ch/operations/cluster` | **403**. No `system.clusters` and no replica names |
| `GET /v1/ch/operations/activity` | **403** |
| `POST /v1/ch/operations/cancel` | **403** |
| `GET /v1/ch/system` | **403** |

These payloads identify replicas or process-wide activity. They are not a tenant usage panel.

### Allowed only on the bound database

The effective database is the grant’s namespace name. `?database=`, a JSON database field, and `USE` inside the statement are targets. A value other than the bound name is **403** before a registry lookup and before `UNKNOWN_DATABASE`. Omitting the database means the bound namespace, not `default_database` and not “first registered namespace”.

| Path | Verb | Namespace grant |
| --- | --- | --- |
| `GET /v1/ch/catalog/databases` | `READ` | **200** listing the bound name only |
| `GET /v1/ch/catalog/tables`, `/catalog/table` | `READ` | **200** inside the bound database, else **403** |
| `GET /v1/ch/completion` | `READ` | bound database only |
| `POST /v1/ch/query`, `/explain` | `READ` for reads; `WRITE` when the statement writes | **403** if the statement addresses another database |
| `GET /v1/ch/history`, `/history/{query_id}` | `READ` | this principal’s history inside the bound database. Another principal’s query id is **403** |
| `POST /v1/ch/browse` | `READ` | bound database |
| `POST /v1/ch/insert`, `/export` | `WRITE` for insert; `READ` for export | bound database |
| `GET /v1/ch/parts`, `POST /v1/ch/parts/action` | `READ` / `CONFIGURE` for the action | bound database |
| `GET /v1/ch/views`, `/dictionaries` | `READ` | bound database |
| `POST /v1/ch/objects/action` | the action’s verb (`CREATE`, `DROP`, or `CONFIGURE`) | bound database |
| `GET /v1/ch/permissions` | any namespace grant | **200** describing this grant’s verbs. Not the cluster role list |

A node without a ClickHouse engine still mounts none of these routes (`025`). This feature does not add a mount.

`ChUiService::session` must leave the tenant session on the bound namespace after `bind_product_principal`. It must not overwrite `session.namespace` from the query string.

## Other admin routes

Named refusal for a namespace grant. Cluster admin and the admin-token bearer stay on the current handlers.

| Path | Why it is not a tenant surface |
| --- | --- |
| `GET /v1/status`, `/v1/config`, `/v1/threads`, `/v1/buffers` | Process and cluster configuration |
| `GET /v1/jobs`, `POST /v1/jobs`, `/v1/jobs/{id}`, cancel, resume | Cluster job administration |
| `GET /v1/snapshots` | Cluster snapshot list |
| `POST /v1/migrate`, `/v1/transform`, `/v1/backup`, `/v1/restore` | Cluster data movement |
| `GET/POST /v1/l0/containers`, `GET /v1/l0/containers/{namespace}/{name}` | Unscoped container admin |
| `POST /v1/legal/holds`, `DELETE /v1/legal/holds/{id}`, `POST /v1/legal/erase` | Cluster legal operations |
| `POST /v1/cdc/streams`, `POST /v1/compositions` | Cluster control-plane writes |
| `POST /v1/billing/estimate` | Billing, forbidden by FR-008 |
| `GET /v1/kms/status` | Key infrastructure |
| `GET/POST /v1/ingest/kafka`, `DELETE /v1/ingest/kafka/{id}` | Ingest administration. A namespace grant does not gain it through this feature |
| `POST /v1/admin` ops already marked cluster-only (`Membership`, voter changes, `JoinTokenMint`, `Drain`, `Reload`, `Stop`, namespace lifecycle, `QuotaReplace`, `RoleList`, `RoleBindingList`) | Stay **403** `operation requires CLUSTER_ADMIN` |

`POST /v1/admin` `NamespaceDescribe` for a name other than the bound namespace stays **403** and does not describe it. Describe of the bound namespace is allowed for a grant that has `READ` or `NAMESPACE_ADMIN`.

None of these refusals include the target’s configuration, a job id from another tenant, or a billing figure.
