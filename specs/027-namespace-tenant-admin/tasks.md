---
description: "Task list for namespace-scoped tenant administration (027)"
---

# Tasks: Namespace-Scoped Tenant Administration

**Input**: Design documents from `specs/027-namespace-tenant-admin/`

**Prerequisites**: `plan.md`, `spec.md`, `research.md`, `data-model.md`, `contracts/`, `quickstart.md`

**Tests**: Isolation conformance (SC-001–SC-007) and `quickstart.md` scenarios are required. Within each user-story phase, write tests first; they must fail until the implementation tasks in that phase land.

**Organization**: Phases follow user-story priority from `spec.md` (US1–US5).

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Can run in parallel (different files, no dependencies on incomplete tasks in the same phase)
- **[Story]**: Maps to user stories US1–US5 in `spec.md`
- Every task includes at least one concrete file path

## Path Conventions

- Rust workspace root: `server/` (this repo)
- Crates: `crates/admin-ui/`, `crates/authz/`, `crates/node/`, `crates/conformance/`

---

## Phase 1: Setup (Shared Infrastructure)

**Purpose**: Pin the feature directory and scaffold conformance coverage before authz changes.

- [X] T001 Confirm `.specify/feature.json` points at `specs/027-namespace-tenant-admin` and skim `specs/027-namespace-tenant-admin/contracts/` as the implementation checklist
- [X] T002 Scaffold `crates/conformance/tests/ui_namespace_tenant.rs` with HTTP helpers and `boot_tenancy_one_node` pattern from `crates/conformance/tests/ui_nodes.rs`
- [X] T003 [P] Register the `ui_namespace_tenant` integration test target in `crates/conformance/Cargo.toml` if not already present

---

## Phase 2: Foundational (Blocking Prerequisites)

**Purpose**: Per-request `EffectiveGrant` from live `RoleBinding` + role verbs; replace affordances inferred from non-empty `namespace_scopes`. **No user-story work until this phase completes.**

- [X] T004 Add `EffectiveGrant` and `compute_effective_grant` in `crates/authz/src/grant.rs` per `specs/027-namespace-tenant-admin/data-model.md` (principal_id, cluster_admin, namespace_id, namespace_name from registry only, closed verb bitset, generation)
- [X] T005 Export `EffectiveGrant` from `crates/authz/src/lib.rs`
- [X] T006 Rewrite `affordances_for_session` in `crates/authz/src/affordances.rs` to derive flags from verb bits (`map` never for namespace scope; `browse` iff `READ`; `metrics_read` iff `METRICS_READ`; `audit_read` iff `AUDIT_READ`; cluster write flags never for namespace scope)
- [X] T007 [P] Extend unit tests in `crates/authz/src/affordances.rs` for namespace sessions: `map` false, `audit_read` only with `AUDIT_READ`, implicit tenant grant does not add `METRICS_READ`/`AUDIT_READ`
- [X] T008 Add shared isolation refusal builders (JSON `code` `forbidden`, empty `details`, messages per `data-model.md`) in `crates/admin-ui/src/refusal.rs` and export from `crates/admin-ui/src/lib.rs`
- [X] T009 Load `EffectiveGrant` on each admin request in `crates/node/src/handler/session_auth.rs` (binding by principal_id; registry name; generation/disabled mismatch → no grant)
- [X] T010 Rewrite `section_allowed_for_scope` in `crates/admin-ui/src/shell.rs` per `specs/027-namespace-tenant-admin/contracts/shell-isolation.md` (namespace: no Nodes, Jobs, Map, search ids, Cassandra, ClickHouse, unscoped Monitoring; Audit/Monitoring/Browse gated by affordances)
- [X] T011 [P] Update `crates/admin-ui/tests/shell_scope.rs` for new gates (Nodes/Map/Jobs false for `namespace`; Audit true only when affordance would allow)
- [X] T012 Fix `ui_principal` / console authorization in `crates/node/src/handler/session_auth.rs` so `namespace_admin` is the single bound namespace id, not every `namespace_scopes` entry
- [X] T013 Stop granting cluster map via `MapAuthz::Namespace` for console map calls in `crates/admin-ui/src/lib.rs` and `crates/node/src/handler/ui_reads.rs` (cluster admin keeps `MapAuthz::Cluster` + `filter_namespace`)
- [X] T014 Wire `caller_audit_read` and monitoring authorization in `crates/node/src/handler/session_auth.rs` to live grant verbs instead of stale affordance defaults
- [X] T015 [P] Align `crates/conformance/tests/ch_ui_catalog.rs` `section_allowed_for_scope` expectations with the new namespace shell rules

**Checkpoint**: Foundation ready — user story phases can start.

---

## Phase 3: User Story 1 — Tenant-scoped console shell (Priority: P1) — MVP

**Goal**: Namespace principals see only allowed nav sections, namespace Overview JSON/HTML, and server-side refusal of cluster routes; cluster admins unchanged.

**Independent Test**: `quickstart.md` scenario 1 — `scope` `namespace`, nav without `/ui/nodes` and `/ui/map`, cluster URLs **403** with empty `details`, no `beta` or node names in bodies.

### Tests for User Story 1

> **NOTE: Write these tests FIRST; they must FAIL until implementation below completes.**

- [X] T016 [P] [US1] Add scenario 1 (shell + direct cluster URLs) in `crates/conformance/tests/ui_namespace_tenant.rs` covering SC-003, SC-005, SC-008; assert `POST /v1/billing/estimate` returns **403** with empty `details` and no billing figure in the body
- [X] T017 [P] [US1] Change `namespace_admin_nodes_subset_of_replica_hosts` in `crates/conformance/tests/ui_nodes.rs` to expect **403** and assert response has no `node_name` (027 modifies `018` for namespace principals only)
- [X] T018 [P] [US1] Add nav composer tests in `crates/admin-ui/tests/shell_scope.rs` asserting namespace HTML omits `href="/ui/nodes"`, `href="/ui/map"`, Jobs, and `023` search sections
- [X] T019 [US1] Add scenario 4 (audit list scope) tests in `crates/conformance/tests/ui_namespace_tenant.rs` for FR-018 per `specs/027-namespace-tenant-admin/quickstart.md`

### Implementation for User Story 1

- [X] T020 [US1] Render namespace `<nav>` from session affordances only in `crates/admin-ui/src/pages.rs` (disallowed sections absent from DOM, not `hidden`)
- [X] T021 [US1] Implement `compose_namespace_overview` in `crates/admin-ui/src/overview.rs` per `specs/027-namespace-tenant-admin/contracts/namespace-admin-http.md` (no `members`, `raft`, `node_id`, `node_name`, cluster counts, billing, jobs)
- [X] T022 [US1] Branch `GET /v1/ui/overview` in `crates/node/src/handler/ui_reads.rs` to namespace overview vs existing cluster `compose_overview` for `CLUSTER_ADMIN`
- [X] T023 [US1] Implement HTML `section_refusal` (**403**, allowed nav only, message `This section is not available for your scope.`, no `cluster-map.js` / nodes poll scripts) in `crates/node/src/handler/ui_reads.rs` per `specs/027-namespace-tenant-admin/contracts/shell-isolation.md`
- [X] T024 [US1] Return **403** isolation refusal for namespace grant on Nodes, map, jobs UI/JSON routes in `crates/node/src/handler/ui_reads.rs` and `crates/node/src/handler/admin_http.rs` (`/v1/ui/nodes`, `/ui/map`, `/v1/cluster/map`, `/v1/jobs`, `/v1/ui/jobs`, etc.)
- [X] T025 [P] [US1] Return **403** for namespace grant on cluster dumps in `crates/node/src/handler/admin_http.rs`: `GET /v1/status`, `/v1/config`, `/v1/threads`, `/v1/buffers`, `/v1/snapshots`, `/v1/kms/status`, `POST /v1/billing/estimate`, L0 containers, legal-hold, CDC, composition, ingest kafka — per `specs/027-namespace-tenant-admin/contracts/secondary-surfaces.md`
- [X] T026 [US1] Project controller `RoleBinding` on `POST /v1/auth/login` in `crates/node/src/handler/admin_http.rs` (password principal via `PrincipalRecord::verify_basic`; no client namespace selector; refuse `replication` principals)
- [X] T027 [US1] Build `GET /v1/auth/session` JSON from `EffectiveGrant` in `crates/node/src/handler/session_auth.rs` (`namespaces` length 0 or 1 current name only)
- [X] T028 [US1] Omit `X-SpaceStorage-Node` on namespace-scoped `/v1/ui/*`, `/v1/console/*`, and related **200**/**403** responses in `crates/node/src/handler/admin_http.rs`; keep header for cluster-admin and admin-token
- [X] T029 [P] [US1] Remove client-side `hidden` teases for omitted links in `crates/admin-ui/src/assets/shell.js` (server omission is authoritative)
- [X] T030 [US1] Filter `AuditLog::list` by bound `namespace_id` in `crates/authz/src/audit.rs` with cursor rule (`invalid_cursor` + `entries: []` for foreign/unknown ids) per `specs/027-namespace-tenant-admin/contracts/audit-list-scope.md`
- [X] T031 [US1] Apply `AUDIT_READ` and namespace request field rules on `GET /v1/ui/audit` and `audit_list` in `crates/node/src/handler/ui_reads.rs` and `crates/node/src/handler/admin_http.rs` (omit `namespace` query widening; emit bound name on rows)

**Checkpoint**: User Story 1 independently testable via scenario 1 + audit scenario 4.

---

## Phase 4: User Story 2 — Browse and namespace metadata (Priority: P1)

**Goal**: Namespace principals read/manage only bound tenant data via Browse and namespace detail; cross-tenant and lifecycle mutations refused with uniform **403** empty `details`.

**Independent Test**: `quickstart.md` scenario 2 — SC-001, SC-002; foreign name must not appear in refusal body.

### Tests for User Story 2

- [X] T032 [P] [US2] Add scenario 2 cross-tenant and `POST /v1/console/query` verb-split tests in `crates/conformance/tests/ui_namespace_tenant.rs` (SC-001, SC-002): READ-only principal **200** on a read statement for the bound namespace; same principal **403** on INSERT/UPDATE/DELETE without `WRITE`; `CREATE`/`DROP`/`ALTER` gated per plan before execute
- [X] T033 [US2] Assert foreign namespace name is not a substring of **403** bodies in `crates/conformance/tests/ui_namespace_tenant.rs` (R4 existence rule)

### Implementation for User Story 2

- [X] T034 [US2] Scope `GET /v1/ui/namespaces` to the bound namespace only in `crates/node/src/handler/ui_reads.rs` (empty page when no binding; no cluster total)
- [X] T035 [US2] Enforce bound current name on `GET /v1/ui/namespaces/{name}` with isolation refusal before payload in `crates/node/src/handler/ui_reads.rs`; conformance (with T032): after registry rename, bound `namespace_id` unchanged — detail **200** on current name, **403** on old name (no foreign name in body)
- [X] T036 [US2] Enforce body `namespace` equals bound namespace on `POST /v1/console/query` in `crates/node/src/handler/console_backend.rs` (foreign container id → **403** before execute); read statements require `READ` → **200**; mutating AdHocSql verbs require matching `WRITE`/`CREATE`/`DROP`/`CONFIGURE` or **403** before execute (INSERT/UPDATE/DELETE → `WRITE`; DDL gates per plan)
- [X] T037 [US2] Enforce `CREATE` on bound namespace for `POST /v1/console/containers` in `crates/node/src/handler/console_backend.rs`
- [X] T038 [US2] Refuse `scope=cluster` and require `CONFIGURE` or `NAMESPACE_ADMIN` for `scope=namespace` on `POST /v1/console/config` in `crates/node/src/handler/console_backend.rs`
- [X] T039 [US2] Keep namespace lifecycle, quota replace, and cluster admin ops **403** for namespace grant in `crates/node/src/handler/admin_http.rs` `authorize_admin_op` (including `NAMESPACE_ADMIN` without cluster lifecycle)
- [X] T040 [P] [US2] Serve `GET /ui/browse` **403** HTML when `READ` absent in `crates/node/src/handler/ui_reads.rs`

**Checkpoint**: User Stories 1 and 2 independently testable.

---

## Phase 5: User Story 3 — Monitoring and usage without leakage (Priority: P1)

**Goal**: Namespace monitoring and overview usage panels show only bound tenant series and `007` logical usage; unscoped monitoring and cookie scrape bypass refused.

**Independent Test**: `quickstart.md` scenario 3 — SC-004; `METRICS_READ` without `READ` still blocks Browse.

### Tests for User Story 3

- [X] T041 [P] [US3] Add scenario 3 monitoring and `/metrics` cookie tests in `crates/conformance/tests/ui_namespace_tenant.rs` (SC-004)
- [X] T042 [US3] Add verb-split test (`METRICS_READ` without `READ`: monitoring allowed, Browse **403**) in `crates/conformance/tests/ui_namespace_tenant.rs`

### Implementation for User Story 3

- [X] T043 [US3] Refuse unscoped `GET /v1/ui/monitoring` for namespace grant in `crates/node/src/handler/ui_reads.rs`
- [X] T044 [US3] Authorize `GET /v1/ui/monitoring/namespaces/{name}` with `METRICS_READ` and bound name; compose with `observability::filter_namespace` in `crates/node/src/handler/ui_reads.rs` and `compose_monitoring_panel` in `crates/admin-ui/src/monitoring.rs`
- [X] T045 [US3] List missing families in `unavailable` (not `0`, not cluster substitute) in namespace monitoring JSON in `crates/admin-ui/src/monitoring.rs` (`compose_monitoring_panel`)
- [X] T046 [US3] Implement `/metrics` session cookie rules in `crates/node/src/handler/admin_http.rs` per `specs/027-namespace-tenant-admin/contracts/namespace-admin-http.md` (unauthenticated scrape unchanged; namespace cookie → refuse `/metrics` and foreign `/metrics/namespaces/{other}`)
- [X] T047 [P] [US3] Fill namespace overview `usage`, `quota`, and `containers` panels from `007` in `crates/admin-ui/src/overview.rs` only when grant includes `READ`, `NAMESPACE_ADMIN`, or `METRICS_READ` per `data-model.md` (`unavailable` with reason when backend cannot answer; replica factor does not multiply usage)

**Checkpoint**: User Stories 1–3 independently testable.

---

## Phase 6: User Story 4 — Durable isolation across restart and grant change (Priority: P2)

**Goal**: Scope comes from bindings on every request; forged parameters refused; grant reduction and restart re-login preserve SC-001–SC-005.

**Independent Test**: `quickstart.md` scenario 7 — SC-007; forged `namespace` fields **403**; reduced verbs apply on next request.

### Tests for User Story 4

- [X] T048 [P] [US4] Add forged scope tests (`?namespace=beta`, JSON body, path segment) in `crates/conformance/tests/ui_namespace_tenant.rs`
- [X] T049 [US4] Add grant-reduction / disabled-principal and process-restart re-login tests in `crates/conformance/tests/ui_namespace_tenant.rs` (SC-007); use process restart + re-login as the SC-007 proxy for membership/binding change (R9: membership does not rewrite `RoleBinding` — controller state persists; no separate membership-harness step required unless one already exists)

### Implementation for User Story 4

- [X] T050 [US4] Verify `Session::recheck` plus `compute_effective_grant` reload on every admin handler path in `crates/node/src/handler/session_auth.rs` and `crates/node/src/handler/admin_http.rs` (no frozen verb bits at login; `namespace_scopes` test seam does not override controller binding)

**Checkpoint**: Restart and forgery scenarios pass without manual binding edits.

---

## Phase 7: User Story 5 — Cluster administrator unchanged (Priority: P2)

**Goal**: SC-006 regression — full `018` console for `CLUSTER_ADMIN` including Nodes, map, cluster Overview, global namespaces, and `X-SpaceStorage-Node` on cluster responses.

**Independent Test**: `quickstart.md` scenario 6; existing `ui_nodes` cluster case still **200**.

### Tests for User Story 5

- [X] T051 [P] [US5] Add scenario 6 cluster-admin regression block in `crates/conformance/tests/ui_namespace_tenant.rs` (nav includes Nodes/Map; overview has `members`; map **200**; `GET /v1/cluster/map?namespace=` still filters to that tenant; node detail **200**; both tenants in namespace list; header presence)
- [X] T052 [P] [US5] Confirm `cluster_admin_sees_all_member_nodes` in `crates/conformance/tests/ui_nodes.rs` still expects **200** roster (no change to cluster path)
- [X] T053 [P] [US5] Run and adjust if needed `crates/conformance/tests/ui_overview.rs`, `crates/conformance/tests/ui_monitoring.rs`, and `crates/conformance/tests/ui_jobs.rs` so cluster-admin expectations remain **200** with full payloads

### Implementation for User Story 5

- [X] T054 [US5] Audit cluster-admin code paths in `crates/node/src/handler/ui_reads.rs` and `crates/admin-ui/src/overview.rs` so namespace refusal branches do not alter `CLUSTER_ADMIN` or admin-token behavior (fix only if regression tests fail)

**Checkpoint**: SC-006 green; namespace tests did not weaken cluster handlers.

---

## Phase 8: Polish & Cross-Cutting Concerns

**Purpose**: Secondary admin surfaces (FR-017), search/Cassandra/ClickHouse refusals, and merge-gate validation.

- [X] T055 [P] Omit search/`023` nav links for namespace HTML in `crates/admin-ui/src/pages.rs`; keep named refusal on `ANY /v1/ui/os/*` in `crates/node/src/handler/ui_os.rs`
- [X] T056 Add scenario 5 secondary-surface tests in `crates/conformance/tests/ui_namespace_tenant.rs` (search bridge, Cassandra, ClickHouse cluster vs catalog pin) — write/land before T057–T059
- [X] T057 Refuse entire Cassandra admin surface for namespace grant on all `/v1/cassandra/*` handlers in `crates/node/src/handler/cassandra_admin.rs`
- [X] T058 Refuse `GET /ui/ch` and cluster ClickHouse routes (`/v1/ch/operations/cluster`, `/v1/ch/system`, `/v1/ch/operations/activity`, cancel) for namespace grant in `crates/node/src/handler/clickhouse_ui/`
- [X] T059 Pin ClickHouse data routes to bound database (`?database=` and body targets → **403** before registry) and fix `ChUiService::session` in `crates/node/src/handler/clickhouse_ui/` per `specs/027-namespace-tenant-admin/contracts/secondary-surfaces.md`
- [X] T060 [P] Update `crates/conformance/tests/ch_ui_catalog.rs` for namespace database pin and refused cluster operations if behavior changes
- [X] T061 Run `cargo test -p spacestorage-admin-ui` from workspace root and fix failures
- [X] T062 Run `cargo test -p spacestorage-conformance --test ui_namespace_tenant --test ui_nodes --test ui_overview --test ui_monitoring --test ui_jobs --test ui_session_auth` and `cargo test -p spacestorage-authz` per `specs/027-namespace-tenant-admin/quickstart.md` (T023 `section_refusal` applies only to namespace session scope, not the anonymous login document)
- [X] T063 [P] Document any remaining deferred wire-protocol isolation in test comments inside `crates/conformance/tests/ui_namespace_tenant.rs` (SCRAM ports stay `014`; per quickstart scenario 8)

---

## Dependencies & Execution Order

### Phase Dependencies

- **Setup (Phase 1)**: No dependencies — start immediately
- **Foundational (Phase 2)**: Depends on Setup — **blocks all user stories**
- **User Stories (Phases 3–7)**: Depend on Foundational; recommended order US1 → US2 → US3 → US4 → US5 (P1 before P2)
- **Polish (Phase 8)**: Depends on US1–US5 implementation; conformance gate last

### User Story Dependencies

- **US1 (P1)**: After Foundational — no dependency on US2–US5
- **US2 (P1)**: After Foundational — uses EffectiveGrant and refusal helpers from Phase 2; logically after US1 shell but testable alone once console routes exist
- **US3 (P1)**: After Foundational — overview composer from US1; monitoring routes independent of Browse verbs
- **US4 (P2)**: Tests validate behaviors from Phases 2–5; minimal extra code
- **US5 (P2)**: Regression after namespace branches exist — must run after US1–US3 refusal wiring

### Within Each User Story

- Tests listed above **before** implementation in that phase
- Models/grants (Phase 2) before handlers
- Handlers before full conformance green
- Do not mark tasks `[X]` until the guarded tests pass

### Parallel Opportunities

- Phase 1: T003 parallel with T002 after T001
- Phase 2: T007, T011, T015 parallel after T004–T006
- US1: T016–T018 parallel (T019 after T016 — same `ui_namespace_tenant.rs` file); T025 parallel with T024; T029 parallel with T028
- US2: T032 then T033 (same file); T040 parallel with T039
- US3: T041 then T042 (same file); T047 parallel with T046
- US4: T048 then T049 (same file)
- US5: T051–T053 parallel
- Polish: T056 before T057–T059; T055, T060, T063 parallel where files differ

---

## Parallel Example: User Story 1

```bash
# Tests first (fail until implementation lands):
# T016 scenario 1 in crates/conformance/tests/ui_namespace_tenant.rs
# T017 update in crates/conformance/tests/ui_nodes.rs
# T018 nav tests in crates/admin-ui/tests/shell_scope.rs
# T019 audit scenario in crates/conformance/tests/ui_namespace_tenant.rs

# Then parallel implementation splits:
# T025 cluster JSON route refusals in crates/node/src/handler/admin_http.rs
# T029 shell.js in crates/admin-ui/src/assets/shell.js
```

---

## Implementation Strategy

### MVP First (User Story 1 Only)

1. Complete Phase 1: Setup
2. Complete Phase 2: Foundational (**critical**)
3. Complete Phase 3: User Story 1 (shell, overview, cluster route refusals, audit read scope)
4. **STOP and VALIDATE**: `cargo test -p spacestorage-conformance --test ui_namespace_tenant` scenario 1 + audit; `ui_nodes` namespace case **403**

### Incremental Delivery

1. Setup + Foundational → grant model ready
2. US1 → tenant shell + isolation refusals (MVP)
3. US2 → Browse and namespace detail
4. US3 → monitoring and usage panels
5. US4 → restart/forgery conformance
6. US5 → cluster regression guard
7. Polish → secondary surfaces + full conformance gate

### Parallel Team Strategy

1. Team completes Setup + Foundational together
2. After Foundational:
   - Developer A: US1
   - Developer B: US2 (after T023 refusal helper exists) or US3 monitoring
   - Developer C: US5 regression tests (red until US1 lands)
3. Polish and T062 merge gate together

---

## Notes

- Task IDs are sequential T001–T063; do not renumber when marking complete
- Namespace principal modification to `018` is **403** on Nodes/map, not filtered roster — `ui_nodes.rs` must change
- Cluster admin paths must remain **200**; namespace refusals are branch-specific (SC-006)
- `limit` 1–100 (default 50), page JSON ≤ 256 KiB — quote in handler tasks when touching list endpoints
- Agents do not commit; human runs Speckit implement loop after `/speckit-analyze`

## Phase 9: Convergence

- [X] T064 CRITICAL: Await `ui_session_grant` from the async Kafka ingest handlers instead of `Handle::current().block_on` in `ingest_authz` (`crates/node/src/handler/admin_http.rs`), so a cluster-admin ingest call does not block or panic a Tokio worker per Constitution II (contradicts)
- [X] T065 Enforce `/metrics/namespaces/{name}` session rules in `crates/node/src/handler/admin_http.rs`: a namespace cookie with `METRICS_READ` on the bound name returns `encode_tenant` for that name, any other name is **403**, and a request with no cookie keeps the current `008` tenant-scrape rule per `contracts/namespace-admin-http.md` (missing)
- [X] T066 Omit `X-SpaceStorage-Node` on namespace-scoped **200** and **403** responses that still call `with_ui_json` or `with_headers`, including `GET /v1/ui/namespaces`, `GET /v1/ui/namespaces/{name}`, Cassandra refusals, the search-bridge refusal, and `POST /v1/admin` audit list and namespace describe, per `contracts/shell-isolation.md` and research R12 (partial)
- [X] T067 Render the namespace Monitoring `<nav>` href as `/ui/monitoring/namespaces/{bound name}` in server HTML (`crates/admin-ui/src/pages.rs`), not `/ui/monitoring`, per `contracts/shell-isolation.md` (partial)

## Phase 10: Convergence

- [X] T068 Return **200** `encode_tenant` from `GET /metrics/namespaces/{bound}` in `metrics_namespace` (`crates/node/src/handler/admin_http.rs`) when the namespace cookie’s grant holds `METRICS_READ` on that name, and do not apply `tenant_scrape_enabled` on that path; keep the `008` gate only when no cookie is present, and keep any other name or a missing `METRICS_READ` as **403** per FR-015 (partial)
- [X] T069 Refuse unscoped `GET /ui/monitoring` with **403** HTML for every namespace grant, including one that holds `METRICS_READ`, in `section_refusal` (`crates/node/src/handler/ui_reads.rs`); the allowed monitoring document stays `GET /ui/monitoring/namespaces/{bound name}` per `contracts/shell-isolation.md` (partial)
- [X] T070 Omit `X-SpaceStorage-Node` on the `bridge_allowed` refusal in `ui_os_bridge` (`crates/node/src/handler/admin_http.rs`) when the caller’s grant is namespace-scoped, using `with_ui_json_for_grant` instead of `with_ui_json`, per research R12 (partial)
- [X] T071 Require `READ` in `console_query_gate` (`crates/admin-ui/src/console.rs`) only for a read (`SELECT`, `SHOW`, or a container scan); let `WRITE` alone authorize `INSERT`/`UPDATE`/`DELETE`, `CREATE` authorize `CREATE`, `DROP` authorize `DROP`, and `CONFIGURE` authorize `ALTER`, per plan: Browse (contradicts)