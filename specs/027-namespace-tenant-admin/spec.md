# Feature Specification: Namespace-Scoped Tenant Administration

**Feature Branch**: `027-namespace-tenant-admin`

**Created**: 2026-12-12

**Status**: Draft

**Input**: Namespace-scoped administration and access isolation — the administrative UI and backing authorization must let namespace-level users manage only their own tenant, with strict isolation from cluster-wide visibility and capabilities, while cluster administrators keep the full console.

## Scope Note

This feature closes authorization and presentation gaps for **namespace-scoped principals** on the admin web console and every admin-facing data path those principals can reach. It does **not** replace wire-protocol authentication (SCRAM and siblings remain owned by `014`). It does **not** invent a second tenancy model beside `007`.

**Builds on**

- Tenancy registry, quotas, roles, and bindings — `007`
- Closed permission vocabulary, sessions, principal store — `014`
- Metric names, labels, and namespace-scoped series — `008`
- Modern admin shell, Overview, Namespaces, Monitoring, Browse entry — `018`
- Cluster map and configure/browse console content — `009`

**Delivers**

- End-to-end **least-privilege** namespace administration: what a namespace-bound principal may see and do is limited to their bound namespace(s) and explicit grants from the `014`/`007` vocabulary — not implicit full admin inside the tenant.
- **Strict isolation** enforced at the authorization layer on every relevant read and write, including direct requests that bypass the UI.
- **UI adaptation**: cluster-wide navigation and controls are **absent** for namespace principals (not merely disabled); namespace-specific views replace global dashboards; all listings, search, metrics, and browsers are scoped to authorized namespace(s).
- **Unchanged cluster-admin experience**: principals with cluster-wide administration retain the console as `018` defines it today.

**MODIFIES `018` (namespace principals only)**. Where `018` allowed namespace admins a **filtered Nodes list** and links to the **cluster map** topology view, this feature **removes** those surfaces for namespace-scoped principals entirely. Namespace Overview shows tenant health and usage that does **not** disclose node addresses, membership, Raft roles, or cluster topology. Cluster administrators **keep** Nodes, map links, and cluster Overview unchanged.

**Data browse and manage in scope**: extend the existing **Browse / configure console** (`009` as linked from `018`) so namespace principals work only within their bound namespace. No new per-protocol admin consoles in this feature. Surfaces that cannot be scoped safely (e.g. cluster-wide search, analytics paths that would dump cross-tenant data) remain **refused by name** or **namespace-filtered** only where a safe filtered surface already exists — never a cluster-wide dump.

**Out of scope**

- Replacing or extending protocol wire auth beyond reusing `014`.
- A second tenancy or isolation model beside `007`.
- Visual density, theme, or chrome polish except where navigation must change for isolation.
- A multi-namespace “pick any tenant” switcher for unbound cluster roles pretending to be tenants.
- New per-protocol administration consoles beyond the existing Browse/console entry.

## User Scenarios & Testing *(mandatory)*

### User Story 1 — Namespace operator signs in to a tenant-scoped console (Priority: P1)

A principal authenticated with namespace-level credentials opens the admin UI. After sign-in, the shell shows identity, bound namespace, effective permissions, and session expiry. Navigation offers only sections the principal may use: namespace Overview, their namespace configuration, resource browse/manage entry, namespace-scoped monitoring and usage — not cluster Overview, global Namespaces list, Nodes, cluster map, jobs, audit, membership, or infrastructure actions. Cluster-wide menu items and URLs are **absent** from the shell; opening a bookmark to a cluster route shows an explanatory refusal with no cluster payload.

**Why this priority**: Isolation begins at the shell; a console that still loads cluster data in hidden requests defeats the feature.

**Independent Test**: Sign in as namespace principal for tenant A; confirm navigation contents and network responses contain only A-scoped data; attempt cluster URLs and confirm refusal; sign in as cluster admin and confirm full navigation still appears.

**Acceptance Scenarios**:

1. **Given** a verified session for a namespace-bound principal on tenant A, **When** the shell loads, **Then** the effective scope shows tenant A, cluster-wide sections are absent, and no response includes another tenant's names, counts, or series.
2. **Given** the same session, **When** the operator opens a direct link to cluster administration (e.g. global Namespaces, Nodes, cluster stop), **Then** the action is refused server-side and the response does not disclose other tenants or cluster topology.
3. **Given** a verified `CLUSTER_ADMIN` session, **When** the shell loads, **Then** the full administrative interface remains available as before this feature.
4. **Given** no verified session, **When** any UI route opens, **Then** only the sign-in surface is shown and no tenant or cluster data is requested or rendered.

---

### User Story 2 — Manage and browse resources within one namespace (Priority: P1)

A namespace operator views their namespace configuration and metadata (name, quota summary, usage against quota where `007` exposes it). They open the existing Browse/console path and list, inspect, and perform permitted operations on containers and data belonging to tenant A only. Operations denied by their role (e.g. write without `WRITE`) are refused with the server's reason. They cannot create, rename, or delete the namespace itself unless explicitly granted `NAMESPACE_ADMIN` / equivalent namespace-administration verbs per `007`/`014`.

**Why this priority**: Core tenant value is self-service within the boundary without cluster visibility.

**Independent Test**: As tenant A principal with READ-only custom role, browse and read resources in A, confirm write refused; as principal with WRITE, perform an allowed mutation in A; attempt access to container IDs belonging to B via URL or API and confirm refusal.

**Acceptance Scenarios**:

1. **Given** a principal permitted to read tenant A, **When** they open namespace detail and Browse for A, **Then** only A's containers and permitted data appear.
2. **Given** a principal without write permission on A, **When** they attempt a mutating operation on A's data, **Then** the server refuses before any change and the UI shows the reason.
3. **Given** a principal for tenant A, **When** they request a resource identifier known to belong to tenant B (via UI deep link, pagination, search, or direct admin request), **Then** access is refused without revealing B's contents or existence beyond what `007` already allows for cross-tenant existence checks.
4. **Given** a principal with only namespace-scoped grants, **When** they attempt namespace create, delete, cascade delete, or quota mutation reserved for cluster administration, **Then** the attempt is refused.

---

### User Story 3 — Namespace usage and monitoring without cluster leakage (Priority: P1)

A namespace operator opens usage and monitoring views scoped to tenant A: storage usage, object or row counts, and operational statistics defined for namespace scope in `008`. They see health summaries that do not require node addresses or placement topology. They do not see cluster-wide capacity, billing aggregates, other tenants' series, or global dashboards.

**Why this priority**: Metrics are a common isolation leak if filtering is UI-only.

**Independent Test**: Record traffic for tenants A and B; as A's principal, open monitoring and usage; confirm only A's series and counts; attempt query parameters or alternate paths to request B's or cluster-wide metrics and confirm refusal or empty authorized scope only.

**Acceptance Scenarios**:

1. **Given** metrics exist for tenants A and B, **When** A's principal opens monitoring, **Then** only series and labels for A are returned and rendered.
2. **Given** A's principal, **When** they request cluster-wide or unscoped monitoring, **Then** the server refuses and no other tenant's values appear in the response.
3. **Given** A's principal, **When** they view usage summary, **Then** figures reflect logical tenant usage per `007` and do not include cluster capacity, other namespaces' usage, or billing exports.
4. **Given** an unavailable series for A, **When** the panel loads, **Then** it is reported as unavailable, not as zero, and does not substitute cluster aggregates.

---

### User Story 4 — Authorization survives restarts and membership changes (Priority: P2)

After server restart or cluster membership change, namespace principals sign in again (or continue within session lifetime per `014`) and retain the same isolation guarantees. Namespace binding comes from authenticated principal bindings, not from client-supplied tenant selectors.

**Why this priority**: Isolation must be durable property of credentials and server enforcement, not session cache luck.

**Independent Test**: Establish sessions for A and cluster admin; restart node or complete a controlled membership operation; re-exercise cross-tenant and cluster-admin denial tests; confirm cluster admin unchanged.

**Acceptance Scenarios**:

1. **Given** active namespace sessions before restart, **When** the cluster returns to service, **Then** namespace principals still cannot access B or cluster endpoints, and cluster admins still have full access.
2. **Given** a namespace principal, **When** they send a request with a forged or alternate namespace in parameters, headers, or path, **Then** the server derives scope only from the authenticated context and refuses out-of-scope access.
3. **Given** grant reduction or principal disable per `014`, **When** the next request arrives, **Then** expanded access is not retained beyond what current grants allow.

---

### User Story 5 — Cluster administrator experience unchanged (Priority: P2)

A cluster administrator uses the same full console: cluster Overview, all namespaces, Nodes, cluster map link, global monitoring, jobs, audit (where granted), and guarded cluster writes. This feature must not regress their workflows or permissions.

**Why this priority**: Regression risk on the primary operator persona must be explicitly guarded.

**Independent Test**: Run `018` acceptance paths as `CLUSTER_ADMIN`; confirm Nodes, map, and cluster Overview still work; confirm namespace isolation tests do not alter cluster-admin responses.

**Acceptance Scenarios**:

1. **Given** `CLUSTER_ADMIN`, **When** they list namespaces, nodes, and cluster metrics, **Then** behavior matches pre-feature cluster-wide visibility.
2. **Given** `CLUSTER_ADMIN`, **When** they open the cluster map and Nodes views, **Then** those surfaces remain available (contrast with namespace principals, who must not see them).

---

### Edge Cases

- Principal bound to exactly one namespace vs. multiple bindings (if product allows multiple): UI shows only authorized set; no tenant picker beyond that set; no cluster switcher.
- Principal with `METRICS_READ` but not `READ` on data: monitoring may show allowed series while data browse remains refused — each verb enforced independently.
- Empty namespace: explanatory empty states for containers and usage, not errors or cluster-wide placeholders.
- Namespace renamed while session open: subsequent requests use immutable namespace identity from binding; UI reflects current name without exposing other tenants.
- Large container inventory: paginated bounded lists; no unbounded scan to render a page.
- Partial backend unavailability: failing panel shows reason; other permitted panels stay usable; no fabricated cross-tenant data to fill gaps.
- Attempt to escalate via CSRF, missing `Origin`, or session fixation: mutating routes refuse before state change per `018`/`014`.
- Analytics or secondary admin surfaces (search, columnar, wide-column paths): if no safe namespace filter exists, refuse rather than return cluster data.

## Constitution-Informed Constraints *(mandatory for planning)*

Planning MUST verify these; violations need Complexity Tracking or the change does not proceed.

- **CC-001 — Multi-tenant namespaces (Principle IX).** Namespace-scoped responses MUST be filtered server-side. Another tenant's resources, metadata, counts, names, labels, or metric series MUST NOT appear in namespace-scoped payloads.
- **CC-002 — Security defaults (`014`, Principle XIII).** Authorization uses the closed vocabulary only. Namespace identity in the security context MUST come from authenticated bindings, not from untrusted request parameters. No client-side-only enforcement.
- **CC-003 — Observability surface (`008`, Principle X).** Namespace monitoring renders existing namespace-scoped series; no parallel metric vocabulary and no cluster aggregates substituted for tenant views.
- **CC-004 — Controller-owned truth (Principle XII).** The UI does not maintain a second tenancy or permission store; it reflects control-plane and `014` session state.
- **CC-005 — Async, non-blocking data paths (Principle II).** Authorization checks and scoped queries MUST NOT introduce unbounded cross-tenant scans on worker threads.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The system MUST treat namespace-bound principals as **namespace-scoped** in the authenticated security context. Accessible namespace(s) MUST be derived only from principal bindings and session state established by `014`, not from client-supplied namespace selectors, path segments, query parameters, or filter fields unless cluster administration explicitly allows namespace selection per `014`.
- **FR-002**: Every admin HTTP read and write reachable from the console or equivalent admin interfaces MUST enforce `014`/`007` permissions for the **effective namespace scope** before returning data or applying mutations.
- **FR-003**: Namespace-scoped principals MUST be able to view configuration and metadata for namespace(s) they are permitted to administer or read, per their grants.
- **FR-004**: Namespace-scoped principals MUST be able to browse and manage resources and data in their namespace through the existing Browse/console entry and any namespace-safe admin panels already mounted, subject to explicit verbs (`READ`, `WRITE`, `CREATE`, `DROP`, `CONFIGURE`, `NAMESPACE_ADMIN`, etc.) — not implicit full administrative power inside the namespace.
- **FR-005**: Namespace-scoped principals MUST be able to view namespace-specific storage usage, object or row counts, and usage metrics exposed for tenant scope.
- **FR-006**: Namespace-scoped principals MUST be able to view namespace-scoped monitoring and operational statistics per `008`, without cluster-wide or peer-tenant series.
- **FR-007**: Namespace-scoped principals MUST NOT list, discover, or read metadata of namespaces outside their authorized set.
- **FR-008**: Namespace-scoped principals MUST NOT view cluster-wide storage usage, capacity, billing, or infrastructure configuration.
- **FR-009**: Namespace-scoped principals MUST NOT view other tenants' resources, objects, metadata, jobs, or operational activity.
- **FR-010**: Namespace-scoped principals MUST NOT access cluster-wide monitoring dashboards, global audit logs, administrative jobs, membership views, node addresses, internal topology, or Raft/controller configuration.
- **FR-011**: Namespace-scoped principals MUST NOT perform cluster-wide mutations (namespace lifecycle, quota policy reserved for cluster admin, membership, node drain, cluster stop, global config reload, etc.).
- **FR-012**: The admin UI MUST adapt to permissions: for namespace-scoped principals, cluster-wide navigation and controls MUST be **absent** (not shown as disabled teases). Namespace Overview MUST replace cluster Overview. Tables, search, metrics, and browsers MUST be scoped to authorized namespace(s).
- **FR-013**: **Modification of `018`**: For namespace-scoped principals, the Nodes section, node detail, and cluster **map** topology entry MUST NOT be offered. Namespace Overview MUST present tenant health and usage without disclosing node addresses, placement map, membership roster, or Raft state. Cluster administrators MUST retain Nodes, map links, and cluster Overview unchanged.
- **FR-014**: Direct API or admin requests that bypass the UI MUST receive the same authorization decisions as UI-initiated requests. Cross-namespace access via resource identifiers, pagination cursors, search terms, or alternate routes MUST be refused.
- **FR-015**: Metrics and monitoring admin endpoints MUST NOT return series or labels for namespaces outside the caller's authorized scope, including when callers attempt filtering or aggregation tricks to infer other tenants' data.
- **FR-016**: Principals with `CLUSTER_ADMIN` / cluster-wide administration MUST retain existing permissions and console surfaces defined in `018` and owning specs; this feature MUST NOT remove cluster-operator capabilities.
- **FR-017**: Secondary analytics or protocol-adjacent admin surfaces MUST either apply the same namespace scope and permission checks, or refuse with a clear, named refusal — never return cluster-wide tenant data to a namespace principal.
- **FR-018**: Privileged actions permitted to namespace principals MUST still be audit-logged per `014`; namespace principals MUST NOT gain access to cluster audit streams without `AUDIT_READ` on authorized scope only.

### Key Entities

- **Namespace security context**: The authenticated principal, immutable namespace binding(s), and effective permission verbs used for every authorization decision.
- **Tenant console shell**: The navigation and layout presented after sign-in, differing between cluster-wide and namespace-scoped principals.
- **Namespace Overview**: Tenant-scoped health, usage, and status summary without cluster topology disclosure.
- **Scoped resource view**: Containers, data, and configuration visible within one authorized namespace.
- **Scoped monitoring view**: Metric series and operational statistics labeled for one authorized namespace only.
- **Isolation refusal**: Server response to out-of-scope access that does not leak other tenants' contents or cluster infrastructure details beyond existing product rules.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: In isolation test suites with at least two namespaces A and B, **100%** of attempted cross-namespace **read** operations by A's principal are refused or return only A-scoped data, with **zero** B resource payloads observed in responses.
- **SC-002**: In the same suites, **100%** of attempted cross-namespace **modify/delete** operations by A's principal are refused with no mutation applied to B.
- **SC-003**: **100%** of exercised cluster-wide administrative endpoints reject namespace-scoped principals without returning cluster configuration, membership, or global aggregates.
- **SC-004**: **100%** of exercised metric and usage requests by A's principal that attempt B's or cluster scope via alternate paths or filters do not return B's or cluster-only series/counts.
- **SC-005**: **100%** of direct API attempts mirroring UI-restricted actions (forbidden routes, forged namespace parameters, foreign resource IDs) are refused server-side in conformance scenarios.
- **SC-006**: Cluster administrator regression scenarios from `018` complete successfully with no loss of Nodes, map, or cluster Overview access.
- **SC-007**: After controlled restart and membership-change exercises, isolation scenarios SC-001–SC-005 pass again without manual reconfiguration of bindings.
- **SC-008**: Namespace-scoped operators can complete primary tenant tasks — view namespace metadata, open Browse for their namespace, and read namespace monitoring — in a single session without encountering cluster navigation or another tenant's data, verified in user-acceptance walkthroughs.

## Assumptions

- Session establishment, cookie policy, CSRF rules, and permission vocabulary remain owned by `014`; this feature adds no new verbs unless planning discovers a gap and routes it through `014`/`007` change control.
- Namespace principals are bound per `014`/`007`; the common case is exactly one namespace per non-cluster principal.
- Least privilege inside the namespace uses custom roles and grants from `007` slice semantics — namespace login is not automatically “mini cluster admin” for all operations.
- Cluster Overview, global Namespaces management, Nodes, map, jobs, audit, and infrastructure writes remain cluster-administrator surfaces only.
- Browse/console behavior for data operations remains owned by `009`; this feature only ensures namespace scoping and authorization on the paths namespace principals can reach.
- Usage and quota figures follow `007` logical accounting; replica factor does not multiply tenant usage displays.
- Where `018` used “absent or clearly disabled” for namespace admins, this feature standardizes on **absent** for cluster-wide items to avoid misleading affordances.
- No multi-tenant impersonation switcher: cluster admins who need a tenant view use namespace-bound credentials or native protocol namespace selection per `014`, not a console tenant picker.

## Dependencies

- `007-tenancy-security` — namespace registry, quotas, role bindings.
- `014-authz-keys` — authentication, sessions, permission vocabulary.
- `008-observability` — namespace-scoped metrics definitions.
- `018-admin-ui-modernization` — admin shell and primary views (modified for namespace principals as stated above).
- `009` — Browse/configure console content linked from the shell.
- `015-compatibility-and-limits` — bounded page sizes and refusal behavior for large listings.