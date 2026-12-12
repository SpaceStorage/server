# Research: Namespace-Scoped Tenant Administration

**Feature**: `specs/027-namespace-tenant-admin` | **Date**: 2026-12-12

Clarify closed with no questions. Every item below was a planning risk or a code fact that would otherwise stay a NEEDS CLARIFICATION. None remain open.

## R1. Nodes, map, and the rest of the `018` surface for a namespace principal

**Decision**: For a namespace-scoped principal, remove these surfaces entirely (nav omitted, HTML `403`, JSON `403`, empty `details`): Nodes, node detail, Cluster map (`/ui/map`, `/ui/cluster`’s destination, `/v1/cluster/map`), Jobs (`/ui/jobs`, `/v1/jobs` and job control), unscoped Monitoring, membership, and the cluster admin reads listed in R11. Namespace Overview replaces cluster Overview on `/ui/overview` and `/v1/ui/overview`. Cluster administrators keep every one of those surfaces with the current handlers, including the filtered map when they pass `?namespace=`.

`section_allowed_for_scope` today returns true for Nodes, Jobs, and Map when scope is `namespace`. `MapAuthz::Namespace` still returns `nodes[]` and `replica.node`. `build_overview_input` still counts the membership roster when a namespace filter is set. Those three are the leaks this decision closes. `filter_namespace` in `crates/admin-ui/src/map.rs` stays for `MapAuthz::Cluster`.

**Rationale**: The approved spec modifies `018` only for namespace principals: the filtered Nodes list and the map link are no longer allowed, because a filtered roster is still topology. SC-006 requires the cluster-admin path to keep Nodes, map, and cluster Overview. Keeping the cluster composer and refusing the other principal is how both stay true.

**Alternatives considered**:

- Keep the `018` filtered Nodes list (nodes that host the tenant’s shards). Rejected: the spec removes Nodes and forbids node addresses and membership disclosure.
- Hide the links with the `hidden` attribute in `shell.js` and leave the routes open. Rejected: the spec requires absence, and a bookmark must be refused with no payload.
- Delete `MapAuthz::Namespace` and the cluster `?namespace=` filter together. Rejected: that would weaken the cluster-admin filter `018` already has.

## R2. Browse paths, and search / Cassandra / ClickHouse

**Decision**: The only data console this feature extends is the existing Browse entry (`GET /ui/browse`, `POST /v1/console/query`, `POST /v1/console/config`, `POST /v1/console/containers`), with verb checks on the bound namespace. Inventory of what a namespace session can hit, and the disposition:

| Surface | Existing behavior | Disposition |
| --- | --- | --- |
| Browse / console | `ConsoleAuthz` forbids a namespace the principal is not listed on. `ui_principal` currently lists every `namespace_scopes` entry as `namespace_admin` and `create_namespaces`. | Keep the console. Authorize the bound namespace only, per verb (`READ` / `WRITE` / `CREATE` / `DROP` / `CONFIGURE`). On `POST /v1/console/query`, a read is `READ` and **200**; a mutation uses the statement verb and is **403** before execute when that verb is absent (R6). |
| Search bridge `/v1/ui/os/*` and `/ui/indices`, `/ui/search`, and the other `023` sections | Bridge returns `security_exception` unless `cluster_admin`. `section_allowed_for_scope` is already false. Nav still renders the links (`affordance_key` is `None`). | Named refusal stays. Links omitted from namespace HTML. |
| Cassandra `/ui/cassandra`, `/v1/cassandra/status`, `schema`, `keyspaces/*`, `diagnostics`, `hints`, `query`, `flush`, `compact`, `truncate` | `require_ui_session(..., "/ui/cassandra")` refuses a namespace scope because the section is cluster state. | Named refusal of the whole surface. No new keyspace-scoped Cassandra admin. |
| ClickHouse `/ui/ch`, `/v1/ch/operations/cluster`, `/v1/ch/system`, `/v1/ch/operations/activity` | `operations/cluster` selects `system.clusters` and `system.replicas` (replica names). `scope_of` copies `?database=`. `session()` then sets `session.namespace` from that query. | Named refusal of the HTML page and of the cluster/system/activity routes. |
| ClickHouse catalog, query, explain, browse, insert, export, parts, views, dictionaries, objects, history, permissions | `bind_product_principal` rejects a foreign database for a non-admin login, but only when an identity store is wired, and the following assignment can still point the session at `default_database`. | Allow only when the effective database is the bound namespace and the verb allows it. Any other `database` is `403` before registry lookup. |

**Rationale**: The spec forbids new per-protocol admin consoles. Search and Cassandra admin are cluster dumps with no safe subset that still matches the pages they ship. ClickHouse already has a tenant pin on the data statements; the cluster operations page does not. Splitting that page into a new tenant console is out of scope, so the page is refused and the data routes stay under the existing pin.

**Alternatives considered**:

- Namespace-filter Cassandra `schema` and `diagnostics`. Rejected: those payloads are process-wide (hints, every keyspace, engine diagnostics). Filtering one keyspace route while leaving `schema` open fails FR-017.
- Serve `/ui/ch` and rely on `403` from `operations/cluster`. Rejected: the page would still be a cluster console with a dead panel, which is a disabled tease, and the script would request topology.
- Refuse every `/v1/ch/*` route. Rejected: catalog and query already have a bound-database check. FR-017 allows a safe filtered surface to stay.

## R3. `AUDIT_READ` and `audit_list`

**Decision**: A namespace principal with `AUDIT_READ` on the binding reads audit entries whose `namespace_id` is that binding’s namespace id. Cluster entries (`namespace_id` absent: join, membership, key bind, cluster config) are not in the result. Without the verb, `GET /v1/ui/audit` and `AdminOp::AuditList` are `403` and return no entries.

Request field `namespace`: omitted means the bound namespace. Any other value is `403` `forbidden`, empty `details`, and the log is not read for a payload. The field never widens scope.

`AuditLog::list` applies that id filter before paging. Limit stays 1–100. A cursor whose id is outside the authorized set, or unknown, is `400` `invalid_cursor` with `entries: []` — the same response for both, so a foreign id is not confirmed. A cursor inside the set returns strictly older authorized ids.

The UI route must pass the authorized id into the list. Today `get_ui_audit` forwards the query string and `AuditLog::list` ignores `params.namespace` while emitting `"namespace": null`. `caller_audit_read` is false for every namespace session because `affordances_for_session` sets `audit_read` only for `cluster_admin`. Both are fixed by reading the live verb.

**Rationale**: `018`’s audit contract already says a namespace principal with `AUDIT_READ` is limited to their namespace and that null means “my namespace”. `014` says tenants do not see cluster audit without `AUDIT_READ`. FR-018 adds that the grant is scope-limited. Filtering before the page is taken avoids a cursor that walks foreign rows. Treating a foreign cursor as invalid matches the existing unrecognized-cursor rule and does not reveal that the id exists.

**Alternatives considered**:

- Return `403` when the cursor id exists in another namespace and `400` when it does not. Rejected: the status would be an existence oracle.
- Let a namespace principal with `AUDIT_READ` see cluster-scoped rows. Rejected: FR-010 and `014` keep the cluster stream cluster-only.
- Trust `?namespace=` as the filter source. Rejected: CC-002. The binding is the source.

## R4. Cross-tenant existence leakage

**Decision**: For a namespace principal, a name or id outside the binding produces one response: `403`, `code` `forbidden`, `details` `{}`, message `You do not have access to this namespace.` for a namespace target and `This section is not available for your scope.` for a cluster section. The message does not include the requested name. The handler does not use `404` or ClickHouse `UNKNOWN_DATABASE` / `497` for a foreign name, because those distinguish missing from unauthorized. Comparison against the bound id happens before a payload is assembled. Cluster administrators keep the `018` not-found behavior on their own routes.

The same response is used for: another namespace on `/v1/ui/namespaces/{name}` and monitoring; a console body whose `namespace` is not the binding; a container id that resolves outside the binding; a ClickHouse `database` that is not the binding; an audit `namespace` that is not the binding.

`018` FR-016 already requires refusal without disclosing whether the other namespace exists. `007` does not grant a namespace admin a cluster namespace list. This feature does not add an existence check beyond that.

**Rationale**: US2 scenario 3 allows only what `007` and `018` already allow. `018` is the stricter rule on the admin HTTP surface, and the console is that surface. One status code for foreign and unknown targets is the way to keep it.

**Alternatives considered**:

- `404` when the namespace is absent and `403` when it exists. Rejected: that is the oracle `018` FR-016 forbids.
- Include the bound namespace name in a ClickHouse error that also echoes the presented name (`bound to {bound}, not {presented}`). Rejected for the admin UI: the presented name is caller-supplied and must not be reflected. The protocol port’s `497` text stays owned by `025`; the admin route answers `403` first.

## R5. Multiple bindings and the shell switcher

**Decision**: No namespace switcher. `014` binds a non-admin principal to one namespace. The controller stores that as one `RoleBinding` per principal id. The session view’s `namespaces` array has that one current name (length 1), or is empty when there is no binding. The shell prints the name. It does not offer a control that selects a different tenant, and it does not offer a control that lets `CLUSTER_ADMIN` impersonate one.

**Rationale**: The spec’s edge case allows a switcher only when the product allows multiple bindings, and only among authorized namespaces. The product does not allow multiple bindings. Adding a picker would be a second tenancy model or a cluster impersonation control, both out of scope.

**Alternatives considered**:

- A switcher of every namespace for cluster admins. Rejected: the spec forbids a “pick any tenant” control. Cluster admins use the existing cluster Namespaces view, which lists tenants as tenants, not as an impersonation session.
- Honor `set_namespace_scopes` with several names as a supported multi-bind mode. Rejected: that helper is a test seam. The durable store is one binding. Authorize reads the store.

## R6. Least privilege inside the namespace

**Decision**: Effective verbs are the role’s bits on the live binding, re-read on each request. `CLUSTER_ADMIN` implies the full set and the cluster console. For everyone else:

- Data verbs gate Browse only (`READ`, `WRITE`, `CREATE`, `DROP`, `CONFIGURE`).
- `POST /v1/console/query` submits `AdHocSql` (a container scan when SQL is omitted). The handler classifies the leading verb before execute, the same token `execute_adhoc_sql` already switches on. A read (`SELECT`, `SHOW`, or a scan) needs `READ` and is **200** when the namespace is bound. `INSERT`, `UPDATE`, and `DELETE` need `WRITE`. `CREATE` needs `CREATE`. `DROP` needs `DROP`. `ALTER` needs `CONFIGURE`. When that verb is absent the response is **403** before execute and nothing is written. `READ` authorizes the read call. `WRITE` authorizes `INSERT` / `UPDATE` / `DELETE`. Each other mutation is its own call and its own verb.
- `METRICS_READ` gates monitoring only.
- `AUDIT_READ` gates audit only.
- `NAMESPACE_ADMIN` gates in-namespace configuration that `007` already allows. It does not grant namespace create, rename, delete, cascade delete, or quota replace. Those remain `CLUSTER_ADMIN` in `007`, and `018` affordances already map `namespace_write` and `quota_replace` to `CLUSTER_ADMIN`.
- Map, Nodes, jobs, drain, stop, and reload are never granted by a namespace binding.

The implicit first-binary tenant grant (`READ|WRITE|CREATE|DROP|CONFIGURE`) applies only when the stored role is that grant. It is not OR-ed on top of a custom role, and it does not include `METRICS_READ` or `AUDIT_READ`.

**Rationale**: The spec says a namespace login is not a mini cluster admin. The code does the opposite: any non-empty `namespace_scopes` receives map, browse, metrics, and container-create. `007` already refuses namespace lifecycle for `NAMESPACE_ADMIN`. Following that refusal resolves FR-004 (“unless `NAMESPACE_ADMIN`”) and FR-011 (lifecycle reserved for cluster admin) without a new verb: `NAMESPACE_ADMIN` means what `007` already implements, and lifecycle stays cluster-only.

**Alternatives considered**:

- Let `NAMESPACE_ADMIN` create and delete the namespace from the console. Rejected: `007` refuses those operations for that verb, and FR-011 reserves them for cluster admin.
- Keep granting browse and metrics to every bound principal. Rejected: the spec’s edge case splits `METRICS_READ` from `READ`, and custom roles are the least-privilege mechanism.
- Snapshot verb bits into the session at login. Rejected: US4 requires grant reduction and disable to apply on the next request. `Session::recheck` already compares generation; the grant must be loaded beside that.

## R7. Namespace Overview contents

**Decision**: A separate namespace overview document, not the cluster snapshot with fields stripped after the fact. Fields: tenant readiness derived from the bound namespace’s quota and usage, logical usage and quota from `007` (replica factor does not multiply the figure), container count for that namespace only, and panel `status` `ok` or `unavailable`. No `members`, no `node_id`, no `node_name`, no addresses, no `raft`, no cluster namespace count, no cluster capacity, no billing, no jobs, no replica host names.

Cluster Overview for `CLUSTER_ADMIN` remains `compose_overview` as `018` defines it.

**Rationale**: `filter_overview_for_namespaces` only retains lag lines. The member roster and `input.raft = "leader"` are filled whenever membership and the control plane answer. A post-filter is one missed field away from leaking a node name. A separate composer does not read the roster.

**Alternatives considered**:

- Reuse `compose_overview` and delete keys in the handler. Rejected: the cluster document’s shape is the leak, and `018` tests should keep asserting that shape for cluster admins.
- Show “nodes hosting this tenant” without addresses. Rejected: that is still a membership subset, which R1 removes.

## R8. Where the namespace id comes from

**Decision**: The authorize step loads `RoleBinding` by the session’s principal id and uses `namespace_id`. The current name is the registry name for that id, so a rename is visible and the old name stops matching. Path segments, query parameters (`namespace`, `database`, `q`), JSON body fields, and headers are the target of the check. If the target’s id is not the bound id, the answer is the R4 refusal. Login accepts no namespace field.

Admin-token login stays a `CLUSTER_ADMIN` session, unchanged. Password login for a console principal uses `PrincipalRecord::verify_basic` against the existing store and then the same binding load. `replication` cannot obtain a console session.

**Rationale**: CC-002 and FR-001. The session cookie proves who called. The controller binding proves which namespace. Request data is attacker-controlled even on a cookie-authenticated call. Rename-by-id matches the spec edge case that the binding is immutable identity and the UI shows the current name.

**Alternatives considered**:

- Trust `namespace_scopes` copied at login and skip the binding load. Rejected: a stale copy survives grant and rename changes that US4 requires to be visible on the next request.
- Accept `?namespace=` for a namespace principal when it equals their name, as the source of scope. Rejected: equality can be checked, but the source is still the binding. The parameter is only a target.

## R9. Restart, membership, and worker-thread cost

**Decision**: No new session persistence. After process restart the in-memory session is gone; the principal signs in again and the binding is read from the controller, which already restored it. A membership change does not alter the binding. Each authorize is one map lookup by principal id plus one role lookup, on the async handler, with no cross-tenant iteration and no `spawn_blocking`. Audit filtering iterates the in-memory log and stops at `limit` after the id predicate. Monitoring filters the existing snapshot by the namespace label.

**Rationale**: SC-007. Isolation is a property of the binding, not of a warm session. CC-005 forbids a scan of every tenant on the worker pool; a keyed lookup is the existing controller access pattern.

**Alternatives considered**:

- Rebuild “last known affordances” from a file at boot. Rejected: that is a second permission store (Principle XII) and would freeze a reduced grant.
- Scan all namespaces and drop the ones that do not match. Rejected: the binding already names the one id.

## R10. Prometheus scrape versus admin monitoring

**Decision**: `GET /metrics` without a session cookie stays the unauthenticated `008` scrape. `GET /metrics/namespaces/{name}` without a cookie stays the existing tenant scrape (`tenant_scrape_enabled`, then `encode_tenant`). When a namespace-scoped `ss_session` is present, `/metrics` and `/metrics/namespaces/{other}` are `403`, and `/metrics/namespaces/{bound}` requires `METRICS_READ` and returns only that namespace’s series. A cluster-admin cookie does not change the scrape.

Admin monitoring the console renders is only `/v1/ui/monitoring` (cluster) and `/v1/ui/monitoring/namespaces/{name}` (bound name, `METRICS_READ`).

**Rationale**: Prometheus on this port does not send `ss_session`. Refusing every unauthenticated scrape would break `008`. A browser on the admin origin does send the cookie (`SameSite=Strict` still sends it to the same host). FR-015 covers that bypass. The cookie is the signal that the caller is a console principal; the binding is still the scope.

**Alternatives considered**:

- Require cluster admin for every `/metrics` request. Rejected: it changes the `008` scrape contract for operators who are not logged into the UI.
- Leave `/metrics` open to a namespace cookie. Rejected: the console origin would leak cluster series to a tenant operator.

## R11. Cluster routes any authenticated session can call today

**Decision**: A namespace-scoped session receives R4’s cluster refusal on these routes, which currently authenticate and then return cluster data: `GET /v1/status`, `GET /v1/config`, `GET /v1/threads`, `GET /v1/buffers`, `GET /v1/jobs`, `GET /v1/snapshots`, `GET/POST /v1/l0/containers`, `GET /v1/l0/containers/{namespace}/{name}`, `POST /v1/billing/estimate`, `GET /v1/kms/status`, legal-hold, erase, CDC, and composition routes, and ingest routes that are not already limited to the caller’s containers. Mutations that already require `CLUSTER_ADMIN` (`reload`, `stop`, drain, job cancel, job resume, namespace lifecycle admin ops) stay as they are. Cluster admin and the admin-token bearer are unchanged.

**Rationale**: FR-002 and FR-014. A tenant session that can `GET /v1/config` or `POST /v1/billing/estimate` has cluster visibility the shell no longer shows. Closing the shell links without closing these routes does not meet the spec.

**Alternatives considered**:

- Treat only `/ui/*` and `/v1/ui/*` as in scope. Rejected: the spec includes direct admin requests that bypass the UI.
- Filter `/v1/jobs` to the tenant’s jobs. Rejected: US1 and the assumptions keep jobs as a cluster-admin surface. A filtered job list is still an administrative job view this feature does not offer.

## R12. Response header `X-SpaceStorage-Node`

**Decision**: `with_headers` continues to set `X-SpaceStorage-Node` and `X-SpaceStorage-State` for cluster-admin and admin-token responses. Namespace-scoped UI, console, monitoring, and audit responses omit `X-SpaceStorage-Node`. `X-SpaceStorage-State` may stay; it is the process readiness word, not a roster.

**Rationale**: The node name is membership identity on every JSON response today, including a tenant overview. FR-013 forbids node identity on the namespace view. Omitting the header is local to the response builder and does not change the cluster-admin contract.

**Alternatives considered**:

- Strip the header for every caller. Rejected: cluster operators use it, and SC-006 says their responses stay.
- Rename the node in the header to a constant. Rejected: that is a fake identity, not an omission.
