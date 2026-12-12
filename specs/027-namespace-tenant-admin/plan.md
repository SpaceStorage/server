# Implementation Plan: Namespace-Scoped Tenant Administration

**Branch**: `027-namespace-tenant-admin` | **Date**: 2026-12-12 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/027-namespace-tenant-admin/spec.md`. Clarify returned no questions. The locked defaults in the plan request are binding.

## Summary

A namespace-bound principal who signs in to the existing admin console sees only their tenant: namespace Overview, that namespace’s metadata, Browse when a data verb allows it, monitoring when `METRICS_READ` allows it, and audit when `AUDIT_READ` allows it. Nodes, the cluster map, membership, Raft, jobs, cluster capacity, billing, and every other cluster surface are absent from the shell and refused on the HTTP route, including direct requests. Cluster administrators keep the `018` console, including Nodes, the map, and cluster Overview.

Authorization is the live `014` session plus the `007` role binding. The namespace id comes from that binding. Path, query, and body fields are targets to check, never the source of scope. Verbs are the closed `014` vocabulary; a namespace login is not an implicit cluster admin and is not an implicit `NAMESPACE_ADMIN`. Secondary consoles stay the ones that already exist: Browse is extended with verb checks; search, Cassandra admin, and ClickHouse cluster operations are named refusals; ClickHouse catalog and query stay only where the handler already pins the principal to the bound database.

No new crate, protocol, metric name, verb, or tenancy store.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version = 1.88` (workspace `Cargo.toml`). Tokio async/await. No new language and no new crate.

**Primary Dependencies**: existing workspace crates only — `spacestorage-admin-ui`, `spacestorage-node` (`handler/admin_http`, `handler/session_auth`, `handler/ui_reads`, `handler/clickhouse_ui`, `handler/cassandra_admin`, `handler/ui_os`), `spacestorage-authz` (session, verbs, affordances, audit log), `spacestorage-tenancy` (role, `RoleBinding`, registry), `spacestorage-observability` (`filter_namespace`, `encode_tenant`). No new dependency.

**Storage**: none added. Namespace identity stays the controller `RoleBinding` (`controlplane` `tenancy_bindings`, one row per principal id). Sessions stay the in-memory `SessionTokenStore`. Audit stays the in-memory `AuditLog`. Usage and quota figures stay `007` logical accounting.

**Testing**: `cargo test -p spacestorage-admin-ui` for shell and composer units; `cargo test -p spacestorage-conformance` for the isolation scenarios in [`quickstart.md`](quickstart.md). The merge gate is the conformance package. One existing namespace-admin nodes test changes from “filtered roster” to “refused”, because this feature modifies `018` for that principal only.

**Target Platform**: the same `spacestoraged` process as today (Linux primary, macOS for development). Admin HTTP remains the port `001` already serves.

**Project Type**: changes inside the existing monolith. Server-rendered shell (`maud`) plus the admin-http router. Not a second frontend and not a new service.

**Performance Goals**: no new throughput number. List pages stay at the `018` / `015` bounds (default 50, max 100, 256 KiB page). Authorizing one request looks up that principal’s binding and role; it does not scan other tenants. Monitoring reads the existing in-memory registry and keeps series whose namespace label is in the authorized set.

**Constraints**:

- Tokio async. Authorization is an in-memory controller lookup and a verb check. It does not take a blocking pool and it does not walk every namespace to answer one tenant.
- Closed verb list from `014`. This feature adds no verb.
- Namespace scope is the binding’s namespace id. Untrusted path, query, header, and body values never widen it.
- Cluster-wide navigation is omitted from the HTML for a namespace principal. It is not rendered and then hidden.
- `018` server-side filters for cluster administrators stay in place. The modification is refusal of Nodes and map for namespace principals, not a looser filter.
- Durable writes and quorum are unchanged. Browse mutations keep the existing console path and its CSRF / `Origin` checks.
- Fsync and WAL are not on this feature’s path.

**Scale/Scope**: two principals in the conformance suite (tenant A and `CLUSTER_ADMIN`), two namespaces (A and B). Surfaces touched are the admin shell, the `/v1/ui/*` reads, Browse (`009`), audit list, and the secondary admin routes a namespace session can already call. Protocol wire auth is not rewritten.

## Constitution Check

*GATE: evaluated before Phase 0. Re-checked after Phase 1. The pre-design table allowed research to start. The post-design table is the gate that lets this plan finish.*

### Pre-design (before research)

Evaluated against `.specify/memory/constitution.md` (1.3.0) and the spec’s CC-001–CC-005, before choosing how the shell omits routes.

| Principle / constraint | Check at the gate | Verdict |
| --- | --- | --- |
| I. Rust-only | Work stays in the existing Rust crates. No new runtime. | **PASS** |
| II. Async Tokio; no worker-blocking data path | Checks and scoped reads must be async lookups and bounded in-memory filters, not a cross-tenant scan on a worker thread (CC-005). | **PASS** (conditional on R9; R9 confirms) |
| III. One process | No sidecar and no second admin daemon. | **PASS** |
| IV. Types, not a second engine | No new L3 model and no second tenancy type. | **PASS** |
| V. Protocols on their ports | No new listener. Admin HTTP stays where it is. | **PASS** |
| VI. Any node coordinates | The node that already serves admin HTTP keeps serving it. | **PASS** |
| VII. Placement labels | Namespace responses must not grow a topology or label view. Cluster placement is unchanged. | **PASS** |
| VIII. Quorum | Browse writes keep the existing quorum path. This feature does not ack a write. | **PASS** |
| IX. Namespace is the tenant | Server-side filter on every namespace response. No other tenant’s names, counts, or series (CC-001). | **PASS** |
| X. Observability contract | Render existing namespace-scoped series. No renamed or substitute cluster aggregate (CC-003). | **PASS** |
| XI. Documented configuration | No new required config block. | **PASS** |
| XII. Controller owns metadata | The shell does not keep a second permission or namespace store (CC-004). Bindings stay in the controller. | **PASS** |
| XIII. Roles in the controller | Closed vocabulary only. Scope comes from the authenticated binding, not from request parameters (CC-002). | **PASS** |
| Spec CC-001–CC-005 | Same rows as IX, XIII, X, XII, and II. | **PASS** |

No pre-design row failed. Research proceeded. Complexity Tracking stays empty.

### Post-design (after Phase 1)

Re-checked against the contracts and [`data-model.md`](data-model.md).

| Principle / constraint | What the design actually does | Verdict |
| --- | --- | --- |
| I. Rust-only | Edits in `admin-ui`, `authz`, `node` handlers, and conformance tests. | **PASS** |
| II. Async; CC-005 | One binding lookup by principal id. Audit filter walks the in-memory log and keeps authorized namespace ids only, then applies `limit` ≤ 100. Monitoring uses `observability::filter_namespace` on the existing snapshot. No catalog scan of other tenants. | **PASS** |
| III. One process | Same admin-http router. | **PASS** |
| IV / V / VI / VIII | No new model, port, coordinator role, or quorum rule. | **PASS** |
| VII | Namespace Overview has no node, placement, or Raft fields. Map and Nodes routes return `forbidden` for this principal. | **PASS** |
| IX. CC-001 | Lists, Browse, metrics, and audit are filtered before the body is built. Foreign identifiers get `403` with empty `details`. | **PASS** |
| X. CC-003 | Namespace monitoring is `GET /v1/ui/monitoring/namespaces/{bound}`. Unscoped monitoring is refused. Missing series stay `unavailable`. | **PASS** |
| XI | No new config language. | **PASS** |
| XII. CC-004 | `EffectiveGrant` is computed per request from the session principal and the controller binding. It is not stored as a second catalog. | **PASS** |
| XIII. CC-002 | Login projects the binding. Handlers compare request targets to that id. `CLUSTER_ADMIN` still implies every verb. | **PASS** |
| Architectural contract | The UI remains a protocol adapter over existing admin operations. It does not become a second type system. | **PASS** |

Post-design gate passes. No Complexity Tracking row.

## Design

Decisions and rejected alternatives are in [`research.md`](research.md). This section is the shape implementers build. Field-level records are in [`data-model.md`](data-model.md). HTTP behavior is in [`contracts/`](contracts/).

### Who is a namespace principal

A session is namespace-scoped when `cluster_admin` is false and the controller has a `RoleBinding` for that principal id with a namespace id. The admin-token bearer and a session whose role includes `CLUSTER_ADMIN` stay cluster-scoped. An authenticated session with no binding is unprivileged: shell shows identity and expiry, every data route is `403`, and no tenant list is invented.

`014` stores one `RoleBinding` per principal id (`tenancy_bindings` is keyed by principal id). This feature does not add a second binding and does not render a tenant switcher. The shell shows that one namespace’s current name. A control that listed every cluster namespace, or let a cluster admin pretend to be a tenant, is out of scope.

On each request the handler loads the binding and the role again. Disable, generation mismatch, and grant reduction apply on the next call. The session remembers principal id and generation; it does not freeze verb bits at login. `namespace_scopes` on the session, if still copied at login, is only a hint. The authorize step overwrites the effective namespace from the live binding.

### Verbs, not “has a namespace”

`affordances_for_session` today turns any non-empty `namespace_scopes` into `map`, `browse`, and `metrics_read`, and `ui_principal` copies those names into `namespace_admin` and `create_namespaces`. That is the gap. Replace it with a per-request `EffectiveGrant` from the role’s verb bits on the bound namespace:

| Affordance / capability | Namespace principal | Cluster principal |
| --- | --- | --- |
| `map`, Nodes, membership, Raft | never | unchanged (`018` / `009`) |
| `browse` read | `READ` | unchanged |
| Browse mutation | the matching verb: `WRITE`, `CREATE`, `DROP`, `CONFIGURE` | unchanged |
| `metrics_read` | `METRICS_READ` on the binding | unchanged |
| `audit_read` | `AUDIT_READ` on the binding | unchanged |
| namespace create / rename / delete / cascade / quota replace | never (these stay `CLUSTER_ADMIN` in `007`, including for a principal who also has `NAMESPACE_ADMIN`) | unchanged |
| `NAMESPACE_ADMIN` | in-namespace configuration `007` already allows for that verb; not a bypass of cluster lifecycle | implied by `CLUSTER_ADMIN` |
| jobs, drain, stop, reload, billing | never | unchanged |

`CLUSTER_ADMIN` still implies every verb. The first-binary implicit tenant grant (`READ|WRITE|CREATE|DROP|CONFIGURE`) applies only when that is the grant the role record actually has. It does not add `NAMESPACE_ADMIN`, `METRICS_READ`, `AUDIT_READ`, `MIGRATE`, or map.

A principal with `METRICS_READ` and without `READ` sees monitoring and does not see Browse. Each verb is enforced on the route, not only in the nav.

### Shell

`section_allowed_for_scope` today still allows Overview, Namespaces, Nodes, Jobs, Map, and Browse for `scope=namespace`, and `filterNav` only sets `hidden` on a few links. Change both.

For a verified namespace session the server-rendered `<nav>` contains only the sections the grant allows:

- Overview (the namespace variant)
- Namespaces (the bound namespace only; no create control)
- Monitoring, only with `METRICS_READ`, and the href is `/ui/monitoring/namespaces/{name}` of the bound namespace
- Audit, only with `AUDIT_READ`
- Browse, only with a data verb (`READ` at minimum for the link)

Omitted, not hidden: Nodes, node detail, Cluster map, Jobs, unscoped Monitoring, Cassandra, ClickHouse, and every `023` search section (indices, shards, data streams, ingest, search, discover, visualize, dashboards, snapshots, security, settings). Cluster Overview is the same URL as namespace Overview (`/ui/overview`); the JSON shape depends on the principal, and the HTML does not embed either payload.

Unauthenticated `GET /ui/...` stays the `018` login document: no data nav, no fetch of `/v1/ui/*`.

`GET` of an omitted section returns **403** HTML: the namespace nav (allowed links only), the refusal sentence, and no section script (`cluster-map.js`, nodes poll, search bridge, Cassandra, ClickHouse). Cluster administrators still receive **200** and the current document.

`/ui/cluster` → **308** `/ui/map` and `/ui/console` → **308** `/ui/browse` stay, including for anonymous clients (`018`). The destination then applies the rule above. Query strings are preserved and are not authorization.

### Namespace Overview

`compose_overview` plus `filter_overview_for_namespaces` is the wrong document for this principal. The filter only drops foreign lag lines. The builder still fills member counts, degraded `node_id` / `node_name`, `raft`, cluster job counts, and replica host names.

Add a namespace overview document ([`contracts/namespace-admin-http.md`](contracts/namespace-admin-http.md)). It carries readiness of the tenant’s own usage and quota, container count inside the bound namespace, and logical usage from `007`. It does not carry members, node ids, node names, addresses, Raft role, placement, cluster namespace count, cluster capacity, billing, or jobs. A panel whose source is down is `unavailable` with a reason, not a zero and not a cluster substitute.

Cluster `GET /v1/ui/overview` stays the current `018` snapshot, including members and controller.

`X-SpaceStorage-Node` is a node name on every `with_headers` response today. Namespace-scoped UI and console responses omit that header. Cluster-admin and admin-token responses keep it.

### Routes namespace principals lose

Full matrix, regression list, and the routes they keep: [`contracts/shell-isolation.md`](contracts/shell-isolation.md).

In short, a namespace session receives `403` `forbidden` with empty `details` and no cluster payload on Nodes, node detail, map (`/ui/map` and `/v1/cluster/map`), jobs (UI and `/v1/jobs`), membership and admin ops that `authorize_admin_op` already reserves for `CLUSTER_ADMIN`, plus `/v1/status`, `/v1/config`, `/v1/threads`, `/v1/buffers`, `/v1/l0/*`, `/v1/billing/estimate`, `/v1/kms/status`, legal-hold and CDC and composition admin routes, and unscoped `/v1/ui/monitoring`. Those status and config routes today call `auth()` and then return the cluster document to any session. That is in scope for FR-010.

`GET /v1/cluster/map` for this principal is `403` before compose. `MapAuthz::Namespace` stops being used for the console. `MapAuthz::Cluster` and `filter_namespace` stay for the cluster administrator, including `?namespace=`. That is the “do not weaken `018` filtering” rule: the filter remains for the principal who is still allowed to see the map.

### Browse

Browse stays `009`’s console. No new per-protocol admin UI.

| Call | Namespace principal |
| --- | --- |
| `GET /ui/browse` | **200** shell when a data verb is held; otherwise the same **403** HTML as any omitted section |
| `POST /v1/console/query` | Read statement (`SELECT`, `SHOW`, or a container scan): `READ` on the bound namespace → **200**. `INSERT` / `UPDATE` / `DELETE` require `WRITE`; `CREATE` requires `CREATE`; `DROP` requires `DROP`; `ALTER` requires `CONFIGURE`. Absent verb → **403** before execute. Body `namespace` must equal the bound namespace. Foreign namespace or foreign container id → `403` before a read or a mutation |
| `POST /v1/console/config` `scope=namespace` | `CONFIGURE` or `NAMESPACE_ADMIN` on the bound namespace. `scope=cluster` → `403` |
| `POST /v1/console/containers` | `CREATE` on the bound namespace. This creates a container, not a namespace |

CSRF and `Origin` stay the `018` mutate checks and run before the verb check’s side effects. Existing `ConsoleAuthz` cross-namespace `forbidden` stays; the change is that `namespace_admin` on the principal is no longer “every name in `namespace_scopes`”. It is the bound namespace, and only the verbs the role has.

Container pages stay bounded (`015`, limit max 100). An empty namespace is an empty list, not an error and not another tenant’s rows.

### Monitoring

Unscoped `GET /v1/ui/monitoring` is cluster-only, as the handler already enforces for non-cluster sessions. With `METRICS_READ`, `GET /v1/ui/monitoring/namespaces/{name}` succeeds only when `{name}` resolves to the bound namespace id. Series come from `observability::filter_namespace`. A family with no sample for that namespace is `unavailable`, not `0`, and not the cluster series.

Without `METRICS_READ` the monitoring link is absent and the route is `403`.

`GET /metrics` stays the unauthenticated `008` process scrape so Prometheus without a cookie keeps working. If the request also presents a namespace-scoped `ss_session`, the handler refuses `/metrics` and `/metrics/namespaces/{other}`. A cluster-admin cookie may still scrape. `/metrics/namespaces/{bound}` with that namespace cookie and `METRICS_READ` returns `encode_tenant` for the bound name only. The cookie is not what grants the namespace; the binding is. The path name is checked against the binding.

### Audit

`AUDIT_READ` on the binding allows `GET /v1/ui/audit` and `audit_list` for entries whose namespace id is the bound namespace. Entries with no namespace id (join, membership, key rotate, cluster config) stay on the cluster stream. A namespace principal never receives them.

The `namespace` field on the request is not a grant. Omitted, it means “the bound namespace”. Any other name is `403` with empty `details`, before the log is filtered. `AuditLog::list` today ignores `params.namespace` and emits `"namespace": null`. The list method gains a filter by authorized namespace id and emits the authorized name. Cursor rules are in [`contracts/audit-list-scope.md`](contracts/audit-list-scope.md). Privileged actions this principal is allowed to perform are still appended, unchanged.

Without `AUDIT_READ`, the audit link is absent and both the UI route and `audit_list` are `403` with no entries. `caller_audit_read` must consult the live grant. The affordance default of `audit_read: false` for every namespace session is the bug.

### Secondary consoles

Inventory and the named refusals: [`contracts/secondary-surfaces.md`](contracts/secondary-surfaces.md).

- **Search** (`/ui/indices`, `/ui/search`, the rest of the `023` sections, `/v1/ui/os/*`): already refused for non-cluster sessions at the bridge. Keep that named refusal. Remove the links from namespace HTML so the refusal is not a visible-but-disabled item.
- **Cassandra** (`/ui/cassandra`, `/v1/cassandra/*`): the module already treats the section as cluster state (`status`, full `schema`, `diagnostics`, `hints`). There is no safe filtered admin surface that does not also expose those routes. Named refusal for the whole Cassandra admin surface. Data access stays Browse. Do not add a keyspace browser.
- **ClickHouse**: `GET /v1/ch/operations/cluster` returns `system.clusters` and replica rows (node identity). Named refusal for namespace principals, along with `/v1/ch/system` and `/v1/ch/operations/activity` when they are not limited to the bound database. Catalog, query, explain, browse, insert, export, parts, views, and dictionaries stay usable only when the effective database is the bound namespace and the verb allows the operation. `?database=` and the JSON body do not select a foreign database: a name other than the binding is `403` before registry lookup, not ClickHouse `497` and not `UNKNOWN_DATABASE`. `ChUiService::session` must not assign `session.namespace` from the query after `bind_product_principal` in a way that leaves a tenant on `default_database`. `/ui/ch` is omitted from namespace nav. Direct `GET /ui/ch` is the **403** HTML refusal so the page script cannot call the cluster endpoint. The safe JSON routes remain for direct calls and are checked the same way.

### Existence leakage

Aligned with `018` FR-016 and `007`’s rule that a namespace admin does not learn other namespaces. For a namespace principal, unknown and foreign namespace names, foreign container ids, and foreign audit cursors all produce the same `403` `forbidden` with empty `details`. The message does not contain the requested name, does not say “not found”, and does not say “exists”. Lookup of a foreign name happens only to compare it to the bound id, and the comparison fails closed before a payload is built. Cluster administrators keep their current `200` / not-found behavior.

### Restart and membership

Sessions are in-memory and die with the process. After restart the principal signs in again. The binding is controller state and survives. Membership changes do not copy another tenant into the binding. SC-007 is re-login (or a session that is still inside `014` lifetime on a node that did not lose the store) plus the same refusals. No operator step rewrites bindings.

### Login

`POST /v1/auth/login` keeps the admin-token path that issues a `CLUSTER_ADMIN` session. It also accepts the existing `014` principal verifier (`PrincipalRecord::verify_basic`) for a login and password already in the principal store. Success copies `cluster_admin` from the role and the namespace id from the binding. The body has no namespace field that sticks. A `replication` principal is refused, as on tenant protocols. Cookie flags stay `HttpOnly; Secure; SameSite=Strict`. The JSON view gains no session secret. CSRF on mutations is unchanged.

## Project Structure

### Documentation (this feature)

```text
specs/027-namespace-tenant-admin/
├── plan.md
├── research.md
├── data-model.md
├── quickstart.md
├── contracts/
│   ├── shell-isolation.md
│   ├── namespace-admin-http.md
│   ├── audit-list-scope.md
│   └── secondary-surfaces.md
├── spec.md
└── tasks.md                 # /speckit-tasks — not created here
```

### Source Code (repository root)

```text
crates/admin-ui/src/
├── shell.rs                 # section_allowed_for_scope, nav omission
├── pages.rs                 # nav rendered from the grant, not the full list
├── overview.rs              # namespace overview document; cluster overview kept
├── assets/shell.js          # stop using hidden for cluster links; server already omitted them
└── lib.rs                   # UiPrincipal / map_authz no longer grants map from a namespace name

crates/authz/src/
├── affordances.rs           # flags from verb bits, not from “scopes nonempty”
├── audit.rs                 # filter list by authorized namespace id
└── session.rs               # session still carries principal id; verbs re-read

crates/node/src/handler/
├── admin_http.rs            # login projection, route refusals, header strip, metrics cookie rule
├── session_auth.rs          # session view from EffectiveGrant
├── ui_reads.rs              # section_refusal for removed sections; overview input split
├── console_backend.rs       # verb check on the bound namespace (existing forbidden stays)
├── cassandra_admin.rs       # keep cluster-only refusal; cover every /v1/cassandra route
├── clickhouse_ui/           # pin database to the binding; refuse cluster operations
└── ui_os.rs                 # keep the cluster-session refusal

crates/conformance/tests/
├── ui_nodes.rs              # namespace case becomes 403 (018 modification)
└── ui_namespace_tenant.rs   # new: SC-001–SC-008 scenarios in quickstart.md
```

**Structure Decision**: this is the existing single Cargo workspace. The admin shell and its HTTP router already live in `crates/admin-ui` and `crates/node`. Tenancy and verbs already live in `crates/tenancy` and `crates/authz`. The feature edits those crates and adds conformance coverage. It does not add a crate, a frontend package, or a second router.

## Complexity Tracking

No constitution violations. This section is intentionally empty.

## Phase 0 and Phase 1 outputs

| Artifact | Role |
| --- | --- |
| [`research.md`](research.md) | R1–R12. No remaining NEEDS CLARIFICATION |
| [`data-model.md`](data-model.md) | Session grant, namespace overview, scoped views, isolation refusal |
| [`contracts/shell-isolation.md`](contracts/shell-isolation.md) | Nav omission, removed routes, SC-006 regression matrix |
| [`contracts/namespace-admin-http.md`](contracts/namespace-admin-http.md) | Overview, namespace detail, Browse, monitoring, existence rule |
| [`contracts/audit-list-scope.md`](contracts/audit-list-scope.md) | `AUDIT_READ` filter and cursor rule |
| [`contracts/secondary-surfaces.md`](contracts/secondary-surfaces.md) | Search, Cassandra, ClickHouse, cluster admin routes |
| [`quickstart.md`](quickstart.md) | Validation scenarios and cargo commands |
