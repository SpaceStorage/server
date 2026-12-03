# Admin API and console

## JSON API

All routes are on the admin HTTP port, require an authenticated console session
(`ss_session` cookie or bearer token), and are refused for a namespace-scoped
principal because Cassandra state is cluster-wide. Mutating routes additionally
require `cluster_admin` and the console CSRF header (`X-SpaceStorage-CSRF`) when
the caller uses a cookie session.

| Method | Path | Purpose |
|--------|------|---------|
| GET | `/v1/cassandra/status` | cluster status: nodes, keyspaces, tables, stats, hints, repairs |
| GET | `/v1/cassandra/schema` | every keyspace with tables, columns, UDTs, indexes, views, options |
| GET | `/v1/cassandra/keyspaces/{keyspace}` | one keyspace |
| GET | `/v1/cassandra/keyspaces/{keyspace}/tables/{table}` | table schema, DDL text and storage stats |
| GET | `/v1/cassandra/diagnostics` | host, uptime, schema version, prepared count, read repairs, hint backlog, ring |
| GET | `/v1/cassandra/hints` | pending hint count and per-replica backlog |
| POST | `/v1/cassandra/hints/replay` | replay every hint, return how many were replayed |
| POST | `/v1/cassandra/query` | workbench/data explorer: CQL + bind literals + paging |
| POST | `/v1/cassandra/flush` | flush one table's memtable |
| POST | `/v1/cassandra/compact` | compact one table's SSTables |
| POST | `/v1/cassandra/truncate` | truncate one table |

### `POST /v1/cassandra/query`

```json
{
  "keyspace": "app",
  "query": "SELECT id, name FROM events WHERE id = ?",
  "values": ["1"],
  "consistency": "LOCAL_QUORUM",
  "page_size": 100,
  "limit": 100,
  "paging_state": null
}
```

- `values` are **CQL literals**, one per bind marker (`"1"`,
  `"'alice'"`, `"null"`). They are parsed against the prepared statement's bind
  column types, so the engine gets correctly typed bytes; a literal that does
  not fit its marker is a `400`.
- `paging_state` is the hexadecimal form of the opaque engine state returned as
  `paging_state` in a previous page.
- The response is one of:

```json
{ "kind": "rows", "columns": [{"name":"id","type":"int", ...}],
  "rows": [{"id":1,"name":"alpha"}], "row_count": 1,
  "paging_state": null, "keyspace": "app", "consistency": "ONE" }
{ "kind": "schema_change", "changes": [{"change":"created","target":"table",
  "keyspace":"app","object":"events"}] }
{ "kind": "void" }
{ "kind": "set_keyspace", "keyspace": "app" }
```

DDL is accepted through the same endpoint, which is how the Schema and
Workbench tabs create objects.

`flush`/`compact`/`truncate` take `{ "keyspace": "...", "table": "..." }`.

## Console

`/ui/cassandra` is a normal shell section (`ShellSection::Cassandra`), so it gets
the shared login panel, session probe, nav, breadcrumbs, security headers and
the same navigation model as the rest of the product. It is visible to cluster
sessions and refused for namespace-scoped sessions by
`section_allowed_for_scope`.

The page mounts `cassandra-ui.js` and `cassandra-ui.css` from
`/ui/assets/cassandra-ui.{js,css}`. The script waits for the shared session to
appear and then talks to the JSON API with `credentials: same-origin`; for
mutations it reuses `window.SS_SHELL.cookieMutationHeaders()` so it sends exactly
the CSRF headers the product session layer expects.

### Tabs

| Tab | Data | What it does |
|-----|------|--------------|
| Overview | `/v1/cassandra/status` | cluster/node cards, keyspaces, per-table partitions, SSTables, memtable and disk |
| Nodes | status + diagnostics + hints | known nodes, live token ring, hint backlog, replay button |
| Schema | `/v1/cassandra/schema` | keyspace/table picker, columns and roles, table options, views, indexes, UDTs, generated `CREATE TABLE` |
| Data | `/v1/cassandra/query` | `SELECT *` first page, opaque next-page paging, page size |
| Workbench | `/v1/cassandra/query` | CQL editor, bind literals, consistency picker, page size, schema-change detection, recent statements |
| Ops | flush/compact/truncate + hints | per-table maintenance with a confirm on truncate, hint replay, read-repair counter |
| Diagnostics | `/v1/cassandra/diagnostics` | engine state as key/value rows plus the raw status document |

The console is intentionally read-friendly and operationally honest: it shows
the engine's own numbers and error messages instead of inventing summaries, and
a `503` means the node has no open Cassandra engine rather than a fake empty
cluster.

## Tests

`crates/conformance/tests/cassandra_admin.rs` boots one node and checks:

- cluster status, schema, table detail and diagnostics shapes,
- CQL create/insert/select through the API with real decoded values,
- flush, compact and truncate,
- unauthenticated `401` and namespace-scoped `403`,
- `/ui/cassandra` shell HTML, the JS asset route and its content type.
