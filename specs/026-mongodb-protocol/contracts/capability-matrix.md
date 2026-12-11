# Contract: command and capability matrix

**Feature**: `026-mongodb-protocol` | FR-MDB-110

Authoritative table for this feature. Machine-readable copy: [`mongodb-capability-table.json`](mongodb-capability-table.json). Status values match the spec profile: `designed` until a conformance test exists, then `implemented`; `unsupported` is a refusal that stays a refusal.

Evidence paths are the tests `/speckit-tasks` is expected to add. They do not exist yet. A row moves to `implemented` only when that test passes.

| Id | Surface | Status | Evidence |
| --- | --- | --- | --- |
| MDB-WIRE-001 | OP_MSG kind-0 and kind-1 | designed | `crates/conformance/tests/mongodb_wire.rs` `op_msg_round_trip` |
| MDB-WIRE-002 | Legacy opcodes refused by name | unsupported | `mongodb_wire.rs` `legacy_opcode_refused` |
| MDB-WIRE-003 | No compression advertised; `OP_COMPRESSED` refused | unsupported | `mongodb_wire.rs` `compression_refused` |
| MDB-WIRE-004 | Wrong protocol refused within 1s in OP_MSG form | designed | `mongodb_wire.rs` `wrong_protocol_one_second` |
| MDB-HS-001 | `hello` / `isMaster` standalone | designed | `mongodb_handshake.rs` `standalone_hello` |
| MDB-HS-002 | `buildInfo`, `ping` without a user database | designed | `mongodb_handshake.rs` `build_info_ping` |
| MDB-AUTH-001 | SCRAM-SHA-256 | designed | `mongodb_auth.rs` `scram_sha256_ok` |
| MDB-AUTH-002 | No namespace binding fails auth | designed | `mongodb_auth.rs` `unbound_principal` |
| MDB-AUTH-003 | SCRAM-SHA-1, X.509, LDAP refused by name | unsupported | `mongodb_auth.rs` `mechanism_refused` |
| MDB-CRUD-001 | insert, find by `_id`, update, delete | designed | `mongodb_crud.rs` `id_round_trip` |
| MDB-CRUD-002 | Generated ObjectId when `_id` is omitted | designed | `mongodb_crud.rs` `generated_object_id` |
| MDB-CRUD-003 | Closed find operators, dotted paths, BSON order | designed | `mongodb_crud.rs` `filter_matrix` |
| MDB-CRUD-004 | Closed update operators, upsert, multi | designed | `mongodb_crud.rs` `update_matrix` |
| MDB-CRUD-005 | `bulkWrite` ordered stops; unordered continues | designed | `mongodb_crud.rs` `bulk_ordered_unordered` |
| MDB-CUR-001 | sort, skip, limit, projection, `getMore`, `killCursors` | designed | `mongodb_cursor.rs` `cursor_walk` |
| MDB-CUR-002 | Omitted `maxTimeMS` uses the server timeout | designed | `mongodb_cursor.rs` `default_timeout` |
| MDB-IDX-001 | single, compound, unique, multikey, TTL | designed | `mongodb_index.rs` `index_kinds` |
| MDB-IDX-002 | Unique duplicate writes nothing | designed | `mongodb_index.rs` `duplicate_key` |
| MDB-IDX-003 | Prefix `IXSCAN` reported by `explain` | designed | `mongodb_index.rs` `explain_prefix` |
| MDB-IDX-004 | TTL hidden immediately; deleted within 60s | designed | `mongodb_index.rs` `ttl_visibility` |
| MDB-IDX-005 | Geospatial, text, hashed, partial, wildcard refused | unsupported | `mongodb_index.rs` `index_kind_refused` |
| MDB-AGG-001 | Closed pipeline, including same-database `$lookup` | designed | `mongodb_agg.rs` `pipeline_fixtures` |
| MDB-AGG-002 | Foreign-database `$lookup` and `$merge` / `$out` / `$facet` refused | unsupported | `mongodb_agg.rs` `stage_refused` |
| MDB-CAT-001 | `listDatabases` is the principal's namespaces | designed | `mongodb_catalog.rs` `list_databases_scoped` |
| MDB-CAT-002 | `listCollections`, `create`, `drop`, `dropDatabase`, `renameCollection` | designed | `mongodb_catalog.rs` `lifecycle` |
| MDB-CAT-003 | `collStats`, `dbStats`, `explain` without shard fields | designed | `mongodb_catalog.rs` `stats_honest` |
| MDB-CON-001 | `w` maps to quorum; explicit unsatisfiable rejected; default clamped and reported | designed | `mongodb_concern.rs` `write_concern` |
| MDB-CON-002 | `j: true` waits for the durability hook | designed | `mongodb_concern.rs` `journaled` |
| MDB-CON-003 | `local` / `majority`; `linearizable` and `snapshot` refused | designed | `mongodb_concern.rs` `read_concern` |
| MDB-X-001 | Document written here is the blob another protocol reads | designed | `mongodb_cross.rs` `redis_get_bson` |
| MDB-X-002 | Non-document `type` uses the canonical fallback | designed | `mongodb_cross.rs` `kv_fallback` |
| MDB-NO-001 | Replica set, sharding, transactions, change streams | unsupported | `mongodb_refuse.rs` `topology_and_txn` |
| MDB-NO-002 | `$where`, users/roles, views, capped, GridFS commands | unsupported | `mongodb_refuse.rs` `admin_and_js` |
| MDB-LIM-001 | Document, command, result, connection caps named, not truncated | designed | `mongodb_limits.rs` `named_caps` |
| MDB-FB-001 | First-binary validate rejects `handler mongodb` | unsupported | `mongodb_profile.rs` `first_binary_unknown_handler` |
| MDB-FB-002 | Complete-product `HANDLER_NAMES` contains `mongodb` | designed | `mongodb_profile.rs` `complete_product_registers` |

`unsupported` rows are unsupported by design. Their evidence is a probe that asserts `not_supported:<name>` (or `entrypoint_unknown_handler` for MDB-FB-001) and zero catalog changes.
