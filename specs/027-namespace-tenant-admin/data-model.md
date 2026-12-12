# Data Model: Namespace-Scoped Tenant Administration

**Feature**: `specs/027-namespace-tenant-admin` | **Date**: 2026-12-12

These are request-time views. They are not a second namespace registry, role store, or audit log. The controller `RoleBinding` and the `014` principal remain the stored records. Validation of names, quotas, and verbs stays with `007` and `014`. The shell displays the server’s reason.

Shared list bounds, from `018` and `015`: `limit` 1–100, default 50; opaque `cursor`; `next_cursor` null on the last page; JSON page ≤ 256 KiB.

## Effective grant

Computed on each admin request. Not persisted.

| Field | Type | Rules |
| --- | --- | --- |
| `principal_id` | UUID | From the resolved session. Immutable `014` id |
| `login` | string | Current login label, for display |
| `cluster_admin` | bool | True when the live role includes `CLUSTER_ADMIN`, or the caller is the admin-token bearer |
| `namespace_id` | UUID or absent | From `RoleBinding.namespace_id` when `cluster_admin` is false. Absent when the principal has no binding |
| `namespace_name` | string or absent | Registry name for `namespace_id` at this request. Changes when `007` renames the namespace. Never a name taken from the request |
| `verbs` | closed `014` bitset | Role bits on that binding. `CLUSTER_ADMIN` implies every verb. Not widened by request fields |
| `generation` | integer | Session generation. Mismatch or a disabled principal yields no grant |

**Relationships**: one principal id → at most one `RoleBinding` (`014`). One binding → one namespace id. One namespace id → one current name in the `007` registry.

**Validation**:

- A namespace-scoped grant with no `namespace_id` authorizes no data route.
- `verbs` contains only bits defined in `crates/authz/src/permission.rs`.
- `namespace_name` is read from the registry after the id is known. If the id no longer resolves, data routes refuse; the session is not pointed at another namespace.

**Transitions**:

- Login: anonymous → grant (cluster or namespace) or `401`.
- Each later request: recompute the grant. A reduced role, a removed binding, a disabled principal, or a generation mismatch takes effect on that request.
- Logout or expiry: grant is absent; the next call is `401` `session_invalid`.
- Restart: in-memory session is absent; the binding is still in the controller for the next login.

## UI session view

`POST /v1/auth/login` and `GET /v1/auth/session`. Same cookie rules as `018` `contracts/session-cookie.md`. The session secret is not a field.

| Field | Type | Rules |
| --- | --- | --- |
| `principal` | string | Login |
| `principal_id` | UUID | |
| `scope` | `cluster` or `namespace` | `cluster` iff `cluster_admin` |
| `namespaces` | string[] | Empty when `scope` is `cluster` or there is no binding. Otherwise one element: `namespace_name`. Never another tenant’s name |
| `expires_at` | RFC3339 | Issue time + 12 h, unchanged from `018` |
| `expires_in` | integer seconds | Remaining lifetime |
| `csrf_token` | hex | Unchanged. Not the session secret |
| `affordances` | object of booleans | From `verbs` on this grant. See below |

Affordances for `scope=namespace`. Each is true only when the verb is on the grant. The route checks the verb again; the flag only decides whether the control exists in the HTML.

| Key | True when |
| --- | --- |
| `namespace_write` | never (namespace create / rename / delete stay `CLUSTER_ADMIN`) |
| `quota_replace` | never |
| `config_reload` | never |
| `cluster_stop` | never |
| `node_drain` | never |
| `job_control` | never |
| `audit_read` | `AUDIT_READ` |
| `metrics_read` | `METRICS_READ` |
| `map` | never |
| `browse` | `READ` (mutations still require their own verb) |

For `scope=cluster` the object is the current `018` affordance object (`map`, `browse`, `metrics_read`, `audit_read`, and the cluster write flags all follow `CLUSTER_ADMIN` as they do today).

There is no `impersonate` field and no list of other namespaces to switch to.

## Tenant console shell

Not stored. The nav is a function of the session view.

| Field | Type | Rules |
| --- | --- | --- |
| `section` | enum | `overview`, `namespaces`, `monitoring`, `audit`, `browse`. Cluster-only ids (`nodes`, `jobs`, `map`, search ids, `cassandra`, `clickhouse`) are not in the namespace nav |
| `href` | string | Monitoring’s href is `/ui/monitoring/namespaces/{namespace_name}` |
| `present` | bool | False sections are not in the document. They are not `hidden` and not `disabled` |

Cluster shell sections stay the `018` set plus the search, Cassandra, and ClickHouse links the node already mounts.

## Namespace Overview

`GET /v1/ui/overview` when `scope=namespace`. Not the cluster snapshot.

| Field | Type | Rules |
| --- | --- | --- |
| `generated_at` | RFC3339 | Snapshot time |
| `scope` | `namespace` | Constant |
| `namespace` | string | `namespace_name` |
| `usage` | panel | Logical bytes and object or row counts from `007` when the grant has `READ`, `NAMESPACE_ADMIN`, or `METRICS_READ`. Replica factor is not a multiplier. `unavailable` with `reason` when `007` cannot answer. Never cluster capacity and never another namespace’s usage |
| `quota` | panel | `007` quota summary for this namespace, or `null` when none is set. Not a fabricated zero |
| `containers` | panel | Count of containers in this namespace and `container_count_complete` under the existing 10 000 descriptor cap. Empty namespace → count 0, `status` `ok` |
| `health` | panel | `ok`, `degraded`, or `unavailable` from this namespace’s usage and quota only. `unavailable` is not replaced with a cluster aggregate |

Forbidden on this document: `members`, `node_id`, `node_name`, addresses, `raft`, `controller` role, cluster `namespaces` count, jobs, billing, placement, shard host names.

Cluster `GET /v1/ui/overview` keeps the `018` Cluster Overview Snapshot (`members`, `controller.raft`, cluster counts, jobs).

## Scoped namespace view

`GET /v1/ui/namespaces` and `GET /v1/ui/namespaces/{name}` for a namespace grant.

| Field | Type | Rules |
| --- | --- | --- |
| `name` | string | The bound namespace’s current name |
| `container_count` | integer | Descriptors in this namespace during the capped scan |
| `container_count_complete` | bool | False when the cap stopped the scan |
| `quota` | object or null | Same as Overview |
| `containers` | page | On the detail route. Items are this namespace’s containers. Page bounds as above |

The list route returns that one namespace, or an empty page when the grant has no binding. It does not return a cluster total. Create, rename, delete, and quota controls are absent.

A `{name}` that is not `namespace_name` does not produce this record. The response is an isolation refusal. The handler does not include a body that says whether the name exists.

## Scoped resource view

Browse, backed by the `009` console. One container reference is `(namespace_id, container name)`.

| Field | Type | Rules |
| --- | --- | --- |
| `namespace` | string | Must resolve to `namespace_id`. Otherwise isolation refusal, before a catalog read |
| `container` | string | Looked up inside that namespace only |
| `verb` | `READ`, `WRITE`, `CREATE`, `DROP`, or `CONFIGURE` | The operation’s verb. Missing verb → isolation refusal, no write |

An empty container list is a successful empty page. A write without `WRITE` (or the specific verb) is refused before the mutation. CSRF failure is the existing `018` `csrf_rejected` and also happens before the mutation.

## Scoped monitoring view

`GET /v1/ui/monitoring/namespaces/{name}` with `METRICS_READ`, `{name}` equal to `namespace_name`.

| Field | Type | Rules |
| --- | --- | --- |
| `scope` | `namespace` | |
| `namespace` | string | Bound name |
| `series` | array | Output of `observability::filter_namespace` for that name. Labels for other namespaces are not present |
| `unavailable` | names | Families with no sample for this namespace. Not filled with `0` and not filled from an unscoped snapshot |

Unscoped `GET /v1/ui/monitoring` is not this record for a namespace grant. It stays the cluster panel for `CLUSTER_ADMIN` and an isolation refusal otherwise.

## Scoped audit page

`GET /v1/ui/audit` with `AUDIT_READ`. Entry shape stays the `018` audit page (`id`, `principal`, `action`, `target`, `time`, `namespace`).

| Rule | |
| --- | --- |
| Rows | `namespace_id` equals the bound id. Rows with no namespace id are excluded |
| `namespace` on the row | The bound name, when the id matches. Never another name |
| `namespace` request field | Omitted → bound namespace. Any other value → isolation refusal, no rows |
| Order | `id` descending, within the authorized subset |
| Cursor | In-scope id → the next older in-scope page. Unknown or out-of-scope id → `400` `invalid_cursor`, `entries: []` |

Without `AUDIT_READ` there is no page; the response is an isolation refusal and `entries` is absent.

## Isolation refusal

The error record for every out-of-scope admin read or write by a namespace principal.

| Field | Type | Rules |
| --- | --- | --- |
| `code` | `forbidden` | Constant |
| `message` | string | `You do not have access to this namespace.` when the target is a namespace, container, database, or audit namespace. `This section is not available for your scope.` when the target is a cluster section. Neither message contains a tenant name, a node name, or a container id from the request |
| `details` | object | Empty |

HTTP status is 403. The body is JSON for `/v1/*` and a short HTML document for `/ui/*` (allowed namespace nav plus the message, no data script). No second object in the response carries foreign counts, names, or series.

`401` `session_invalid` stays the unauthenticated / expired case and is not used as a substitute for this refusal. `403` `csrf_rejected` stays the CSRF failure and is not used as a substitute either.

## What is not a new entity

- No new verb, role name, or binding cardinality.
- No switcher selection stored in the session.
- No namespace overview cache. The document is composed per request from `007` and the metric registry.
- No copy of the membership roster on the namespace path.
