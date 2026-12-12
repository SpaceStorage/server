# Quickstart: Namespace-Scoped Tenant Administration

**Feature**: `specs/027-namespace-tenant-admin` | **Date**: 2026-12-12

Validation guide for the isolation behavior in [`contracts/`](contracts/). It is not the implementation. Commands assume the workspace root `server/`.

## Prerequisites

- Rust toolchain that matches the workspace `rust-version`.
- No external database. Conformance boots in-process nodes the way `crates/conformance/tests/ui_nodes.rs` and `ui_overview.rs` already do (`boot_tenancy_one_node`, admin token `LAB_ADMIN_TOKEN`).
- Two namespaces, `acme` and `beta`, each with one container, created by the cluster admin.
- One namespace principal bound to `acme` only, and one `CLUSTER_ADMIN` session from the admin token.
- For the verb split: a second `acme` principal whose role is `METRICS_READ` without `READ`, and a third whose role is `READ` without `WRITE`, when custom roles are enabled in that test. Where the binary under test has only the implicit tenant grant, assert that grant’s verbs (`READ`, `WRITE`, `CREATE`, `DROP`, `CONFIGURE`) and assert that `METRICS_READ`, `AUDIT_READ`, and map are absent.

## Automated

From `server/`:

```bash
cargo test -p spacestorage-admin-ui
cargo test -p spacestorage-conformance --test ui_namespace_tenant
cargo test -p spacestorage-conformance --test ui_nodes
cargo test -p spacestorage-conformance --test ui_overview
cargo test -p spacestorage-conformance --test ui_monitoring
cargo test -p spacestorage-conformance --test ui_jobs
cargo test -p spacestorage-authz
```

`ui_namespace_tenant` is the new conformance file. The other tests are the regression net. `ui_nodes`’s namespace-admin case must expect **403** and a body with no `node_name`. Its cluster-admin roster case must still expect **200**.

Expected:

- Admin-ui tests: namespace nav fixtures omit Nodes, Cluster map, Jobs, and search links; cluster nav fixtures still contain Nodes and Cluster map.
- `ui_namespace_tenant`: the scenarios below.
- Existing cluster-admin UI tests: same success statuses as before this feature.
- Authz tests: a namespace session’s affordances follow verb bits; `map` is false; `audit_read` is true only with `AUDIT_READ`.

## Scenarios

Each scenario uses the lab HTTP helper pattern already in `ui_nodes.rs` (cookie `ss_session`, `GET`/`POST` to the node port). Assertions are on status and body. A foreign name must not appear as a substring of a refusal body.

### 1. Shell and direct cluster URLs (SC-003, SC-005, SC-008)

Sign in as the `acme` principal.

- `GET /v1/auth/session` → **200**, `scope` `namespace`, `namespaces` `["acme"]`, `affordances.map` false.
- `GET /ui/overview` → **200** HTML. The nav has no `href="/ui/nodes"` and no `href="/ui/map"`.
- `GET /v1/ui/overview` → **200** JSON `scope` `namespace`, `namespace` `acme`. Body has no `members`, `raft`, or `node_name`. `beta` does not occur.
- `GET /ui/nodes`, `GET /v1/ui/nodes`, `GET /ui/map`, `GET /v1/cluster/map`, `GET /v1/jobs`, `GET /v1/config` → **403**, empty `details`, no node name and no `beta`.

### 2. Cross-tenant read and write (SC-001, SC-002)

As `acme` with `READ` and without `WRITE`:

- `GET /v1/ui/namespaces/acme` → **200**, only `acme` containers.
- `GET /v1/ui/namespaces/beta` → **403**. Body does not contain `beta`.
- `POST /v1/console/query` with a read statement for `acme` (`SELECT`, `SHOW`, or a container scan with no SQL) → **200** (CSRF and `Origin` set as `018` requires).
- `POST /v1/console/query` for `beta`, and for a container id that belongs to `beta` → **403**, and `beta`’s container is unchanged.
- `POST /v1/console/query` with `INSERT`, `UPDATE`, or `DELETE` against `acme` → **403** `forbidden` before execute, and `acme` is unchanged.
- `POST /v1/console/containers` against `acme` without `CREATE` → **403** `forbidden`, and no container is created.

As `acme` with `WRITE`, that same `INSERT`, `UPDATE`, or `DELETE` against `acme` → success. The `beta` query is still **403** with no mutation. A `DROP` statement on `POST /v1/console/query` is a different call and requires `DROP`. A `CREATE` statement on that route requires `CREATE`. `ALTER` requires `CONFIGURE`. Each of those is **403** before execute when its verb is absent.

### 3. Monitoring (SC-004)

Record a namespace series for `acme` and for `beta`.

- `acme` with `METRICS_READ`: `GET /v1/ui/monitoring/namespaces/acme` → **200**, series labels are `acme` only. A family with no sample is `unavailable`, not `0`.
- `GET /v1/ui/monitoring` → **403**.
- `GET /v1/ui/monitoring/namespaces/beta` → **403**, no `beta` series.
- `GET /metrics` with the `acme` cookie → **403**.
- `GET /metrics` without a cookie → **200** scrape (the `008` path).
- `acme` without `METRICS_READ`: monitoring nav absent, `GET /v1/ui/monitoring/namespaces/acme` → **403**, Browse still follows the data verb.

### 4. Audit (FR-018)

- `acme` without `AUDIT_READ`: `GET /v1/ui/audit` and `audit_list` → **403**, no `entries`.
- `acme` with `AUDIT_READ`: **200**, every entry’s `namespace` is `acme`. A cluster entry (no namespace id) is absent. `?namespace=beta` → **403**. A cursor id that belongs to `beta` → **400** `invalid_cursor` and `entries: []`.
- `CLUSTER_ADMIN` `audit_list` still returns the cluster entry.

### 5. Secondary surfaces (FR-017)

As `acme`:

- `GET /v1/ui/os/_cluster/health` → **403**, body is the named refusal, not cluster health JSON.
- `GET /v1/cassandra/schema` and `GET /v1/cassandra/keyspaces/acme` → **403**.
- `GET /v1/ch/operations/cluster` → **403** (or **404** when the engine is not mounted). No replica name in the body.
- `GET /v1/ch/catalog/databases` with the engine mounted and `READ` → **200**, the list is `acme` only. `?database=beta` → **403** before an unknown-database error.

### 6. Cluster admin regression (SC-006)

With the admin-token session, on the same node:

- Nav HTML includes Nodes and Cluster map.
- `GET /v1/ui/nodes` → **200** and includes the local node.
- `GET /v1/cluster/map` → **200**.
- `GET /v1/ui/overview` → **200** and the body has `members` and `controller`.
- `GET /v1/ui/namespaces` includes both `acme` and `beta`.
- `X-SpaceStorage-Node` is present on that overview response and absent on the `acme` principal’s overview response.

### 7. Forged scope and restart (SC-007, US4)

- Repeat scenario 2 with `?namespace=beta`, a JSON `"namespace": "beta"`, and a path `/ui/namespaces/beta`. All **403**. The session’s `namespaces` is still `["acme"]`.
- Drop the `WRITE` bit (or disable the principal) and repeat the `acme` `INSERT`, `UPDATE`, or `DELETE`. The next request is **403** (or **401** when the principal is disabled). No extra login field is required for the verb change to stick.
- Restart the process, sign in again as `acme` and as cluster admin, and rerun scenarios 1 and 6. Results match. No binding is rewritten by hand.

### 8. What this session does not check

- Wire-protocol SCRAM on PostgreSQL, Redis, or the other client ports. Those stay `014`.
- Visual theme or layout, beyond the nav containing or omitting the links above.
- A multi-namespace switcher. The session view has one name. There is no picker of `beta`.

## Done

The feature is validated when scenarios 1–7 pass and `cargo test -p spacestorage-conformance` is green for the tests this feature adds or changes. Scenario 6 failing means the cluster console regressed and the change is not done.
