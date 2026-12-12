# Contract: Shell isolation

**Feature**: `027-namespace-tenant-admin` | Modifies `018` for namespace principals only

Cluster administrators keep [`018` shell-http](../../018-admin-ui-modernization/contracts/shell-http.md) and [`009` ui-http](../../009-admin-ui-ingest/contracts/ui-http.md). This contract is the difference for a session whose grant is namespace-scoped, and the regression list that protects the cluster administrator.

Authentication, cookie, and CSRF rules are unchanged (`018` session-cookie). Unauthenticated `GET` of a `/ui/...` section is still the login document: no data `<nav>`, no `/v1/ui/*` fetch.

## Navigation

The namespace shell document’s `<nav>` contains only sections the grant allows. A section that is not allowed has no element. It is not present with `hidden`, `aria-disabled`, or `display: none`.

| Section | In the namespace nav when | Href |
| --- | --- | --- |
| Overview | always (a bound namespace) | `/ui/overview` |
| Namespaces | always (a bound namespace) | `/ui/namespaces` and `/ui/namespaces/{bound name}` |
| Monitoring | `METRICS_READ` | `/ui/monitoring/namespaces/{bound name}` |
| Audit | `AUDIT_READ` | `/ui/audit` |
| Browse | `READ` | `/ui/browse` |

Never in that nav: Nodes, Jobs, Cluster map, unscoped Monitoring, Cassandra, ClickHouse, Indices, Shards, Data streams, Ingest, Search, Discover, Visualize, Dashboards, Snapshots, Security, Settings.

The cluster-admin nav is the full set the node already renders, including Nodes and Cluster map.

`GET /ui` → **308** `/ui/overview` and the two permanent redirects (`/ui/cluster` → `/ui/map`, `/ui/console` → `/ui/browse`) stay for every caller, session or not. The destination applies the table below. Redirects do not copy a namespace out of the query string into the grant.

## HTML of a removed section

`GET` of a section that is not in the namespace nav, by a namespace session:

- **403**
- `Content-Type: text/html; charset=utf-8`
- Body contains the refusal sentence `This section is not available for your scope.`
- Body contains only the allowed nav links
- Body does not contain `cluster-map.js`, a nodes poll URL, `/v1/cluster/map`, `/v1/ui/nodes`, `/v1/ui/os`, `/v1/cassandra`, or `/v1/ch/operations/cluster`
- Body does not contain another tenant’s name or a node name

`GET` of the same path by `CLUSTER_ADMIN` remains **200** and the current shell document.

## Route matrix

`403` means the isolation refusal in [`data-model.md`](../data-model.md): JSON `code` `forbidden`, empty `details`, no cluster payload. “Bound” means the path or body target resolves to the grant’s namespace id.

| Method and path | Namespace grant | Cluster admin (SC-006) |
| --- | --- | --- |
| `GET /ui/overview` | **200** namespace shell | **200** cluster shell |
| `GET /v1/ui/overview` | **200** namespace overview | **200** cluster overview (`018`) |
| `GET /ui/namespaces`, `GET /v1/ui/namespaces` | **200**, the bound namespace only | **200** cluster list |
| `GET /ui/namespaces/{name}`, `GET /v1/ui/namespaces/{name}` | **200** if bound, else **403** | **200** or the current not-found |
| `GET /ui/nodes`, `/ui/nodes/{id}` | **403** HTML | **200** |
| `GET /v1/ui/nodes`, `/v1/ui/nodes/{id}` | **403** | **200** current roster and detail |
| `GET /ui/map`, `GET /v1/cluster/map` | **403** | **200**. `?namespace=` still filters containers for this caller |
| `GET /ui/jobs`, `/ui/jobs/{id}`, `GET /v1/ui/jobs`, `/v1/ui/jobs/{id}`, `GET /v1/jobs` | **403** | **200** |
| `GET /ui/monitoring`, `GET /v1/ui/monitoring` | **403** | **200** |
| `GET /ui/monitoring/namespaces/{name}`, `GET /v1/ui/monitoring/namespaces/{name}` | **200** if `METRICS_READ` and bound, else **403** | **200** for a namespace that exists |
| `GET /ui/audit`, `GET /v1/ui/audit` | **200** if `AUDIT_READ`, else **403** | **200** |
| `GET /ui/browse` | **200** if `READ`, else **403** HTML | **200** |
| `POST /v1/console/query` | **200** for a read when `READ` and bound. `INSERT` / `UPDATE` / `DELETE` need `WRITE`; `CREATE` needs `CREATE`; `DROP` needs `DROP`; `ALTER` needs `CONFIGURE`. Missing verb or unbound target → **403** before execute | unchanged `009` |
| `POST /v1/console/config` | namespace scope if `CONFIGURE` or `NAMESPACE_ADMIN` and bound; cluster scope **403** | unchanged `009` |
| `POST /v1/console/containers` | **201** if `CREATE` and bound, else **403** | unchanged `009` |
| Search HTML and `ANY /v1/ui/os/*` | **403** | **200** / current bridge |
| Cassandra HTML and `/v1/cassandra/*` | **403** | current Cassandra admin |
| `GET /ui/ch` and ClickHouse cluster routes in [secondary-surfaces.md](secondary-surfaces.md) | **403** | current ClickHouse console when the engine is mounted |
| ClickHouse data routes in that contract | verb + bound database, else **403** | unchanged |

`POST /v1/reload`, `/v1/stop`, drain, undrain, job cancel, job resume, and namespace create / rename / delete / quota replace stay **403** for a namespace grant (they already require `CLUSTER_ADMIN`). Cluster admin behavior is unchanged.

Namespace-scoped responses omit `X-SpaceStorage-Node`. Cluster-admin responses keep it.

## SC-006 regression matrix

These cluster-admin checks must still succeed after the feature. They are the guard that the namespace refusals did not become unconditional.

| Check | Expected |
| --- | --- |
| Session view `scope` | `cluster` |
| Nav text | includes Nodes and Cluster map |
| `GET /ui/nodes` and `GET /v1/ui/nodes` | **200**, roster present |
| `GET /ui/nodes/{id}` and `GET /v1/ui/nodes/{id}` | **200** for a known node |
| `GET /ui/map` and `GET /v1/cluster/map` | **200**, `scope` `cluster` when no namespace query |
| `GET /v1/cluster/map?namespace={name}` | **200**, containers limited to that namespace, nodes still the map’s host set for those containers |
| `GET /v1/ui/overview` | **200**, body has `members` and `controller.raft` |
| `GET /v1/ui/namespaces` | **200**, includes namespaces the admin created, not only one |
| `GET /v1/ui/monitoring` | **200** |
| `GET /v1/ui/jobs` | **200** |
| `GET /v1/ui/audit` | **200** |
| Search bridge and Cassandra and ClickHouse, when those engines are on | same status as before this feature |

A namespace-principal assertion must not be implemented by changing the cluster-admin status codes above.

## Existence

A namespace grant that requests namespace B (or an unknown name) gets **403** with empty `details`. The body does not contain B’s name, container names, counts, or the words that distinguish “missing” from “present”. Cluster admin is not held to that collapse; their not-found behavior stays the owning contract’s.
