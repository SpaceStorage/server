# Contract: command and capability matrix

**Feature**: `026-mongodb-protocol` | FR-MDB-110

Authoritative table for this feature. Machine-readable copy: [`mongodb-capability-table.json`](mongodb-capability-table.json). Status uses exactly one vocabulary across this feature: `designed` (specified, no passing conformance test yet), `implemented` (its evidence test passes), `unsupported` (a by-design refusal that stays a refusal). No other status value appears in this feature's contracts.

Evidence paths name the conformance tests that own each row. A row is `implemented` only when that test passes.

| Id | Surface | Status | Evidence |
| --- | --- | --- | --- |
| MDB-WIRE-001 | OP_MSG kind-0 and kind-1 | implemented | `crates/conformance/tests/mongodb_wire.rs` `op_msg_round_trip` |
| MDB-WIRE-002 | Legacy opcodes refused by name | unsupported | `mongodb_wire.rs` `legacy_opcode_refused` |
| MDB-WIRE-003 | No compression advertised; `OP_COMPRESSED` refused | unsupported | `mongodb_wire.rs` `compression_refused` |
| MDB-WIRE-004 | Wrong protocol refused within 1s in OP_MSG form | implemented | `mongodb_wire.rs` `wrong_protocol_one_second` |
| MDB-HS-001 | `hello` / `isMaster` standalone | implemented | `mongodb_handshake.rs` `standalone_hello` |
| MDB-HS-002 | `buildInfo`, `ping` without a user database | implemented | `mongodb_handshake.rs` `build_info_ping` |
| MDB-AUTH-001 | SCRAM-SHA-256 | implemented | `mongodb_auth.rs` `scram_sha256_ok` |
| MDB-AUTH-002 | No namespace binding fails auth | implemented | `mongodb_auth.rs` `unbound_principal` |
| MDB-AUTH-003 | SCRAM-SHA-1, X.509, LDAP refused by name | unsupported | `mongodb_auth.rs` `mechanism_refused` |
| MDB-CRUD-001 | insert, find by `_id`, update, delete | implemented | `mongodb_crud.rs` `id_round_trip` |
| MDB-CRUD-002 | Generated ObjectId when `_id` is omitted | implemented | `mongodb_crud.rs` `generated_object_id` |
| MDB-CRUD-003 | Closed find operators, dotted paths, BSON order | implemented | `mongodb_crud.rs` `filter_matrix` |
| MDB-CRUD-004 | Closed update operators, upsert, multi | implemented | `mongodb_crud.rs` `update_matrix` |
| MDB-CRUD-005 | `bulkWrite` ordered stops; unordered continues | implemented | `mongodb_crud.rs` `bulk_ordered_unordered` |
| MDB-CRUD-006 | `fs.files` / `fs.chunks` are ordinary collections; CRUD succeeds, no GridFS command set | implemented | `mongodb_crud.rs` `unsupported_operator_refused_and_fs_collections_ordinary` |
| MDB-CRUD-007 | Implicit `_id_` unique index; duplicate `_id` is 11000 and writes nothing | implemented | `mongodb_crud.rs` `implicit_id_unique` |
| MDB-CUR-001 | sort, skip, limit, projection, `getMore`, `killCursors` | implemented | `mongodb_cursor.rs` `cursor_walk` |
| MDB-CUR-002 | Omitted `maxTimeMS` uses the server timeout | implemented | `mongodb_cursor.rs` `default_timeout` |
| MDB-IDX-001 | single, compound, unique, multikey, TTL | implemented | `mongodb_index.rs` `index_kinds` |
| MDB-IDX-002 | Unique duplicate writes nothing | implemented | `mongodb_index.rs` `duplicate_key` |
| MDB-IDX-003 | Prefix `IXSCAN` reported by `explain` | implemented | `mongodb_index.rs` `explain_prefix` |
| MDB-IDX-004 | TTL hidden immediately; deleted within 60s | implemented | `mongodb_index.rs` `ttl_visibility` |
| MDB-IDX-005 | Geospatial, text, hashed, partial, wildcard refused | unsupported | `mongodb_index.rs` `index_kind_refused` |
| MDB-AGG-001 | Closed pipeline, including same-database `$lookup` | implemented | `mongodb_agg.rs` `pipeline_fixtures` |
| MDB-AGG-002 | Foreign-database `$lookup` and `$merge` / `$out` / `$facet` refused | unsupported | `mongodb_agg.rs` `stage_refused` |
| MDB-CAT-001 | `listDatabases` is the principal's namespaces | implemented | `mongodb_catalog.rs` `list_databases_scoped` |
| MDB-CAT-002 | `listCollections`, `create`, `drop`, `dropDatabase`, `renameCollection` | implemented | `mongodb_catalog.rs` `lifecycle` |
| MDB-CAT-003 | `collStats`, `dbStats`, `explain` without shard fields | implemented | `mongodb_catalog.rs` `stats_honest` |
| MDB-CAT-004 | Catalog existence semantics: existing `create`, missing `update`/`delete`/`drop`, missing `listIndexes` / `collStats` / `dbStats` | implemented | `mongodb_catalog.rs` `existence_semantics` |
| MDB-CON-001 | `w` maps to quorum; explicit unsatisfiable rejected; default clamped and reported | implemented | `mongodb_concern.rs` `write_concern` |
| MDB-CON-002 | `j: true` waits for the durability hook | implemented | `mongodb_concern.rs` `journaled` |
| MDB-CON-003 | `local` / `majority`; `linearizable`, `snapshot`, and `available` refused | implemented | `mongodb_concern.rs` `read_concern` |
| MDB-X-001 | Document written here is the blob another protocol reads | implemented | `mongodb_cross.rs` `redis_get_bson` |
| MDB-X-002 | Non-document `type` uses the canonical fallback | implemented | `mongodb_cross.rs` `kv_fallback` |
| MDB-NO-001 | Replica set, sharding, transactions, change streams | unsupported | `mongodb_refuse.rs` `topology_and_txn` |
| MDB-NO-002 | `$where`, users/roles, views, capped collections | unsupported | `mongodb_refuse.rs` `admin_and_js` |
| MDB-LIM-001 | Document, command, result, connection caps named, not truncated | implemented | `mongodb_limits.rs` `named_caps` |
| MDB-FB-001 | First-binary validate rejects `handler mongodb` (validation-time fence, positive assertion) | implemented | `mongodb_profile.rs` `first_binary_unknown_handler` |
| MDB-FB-002 | Complete-product `HANDLER_NAMES` contains `mongodb` | implemented | `mongodb_profile.rs` `complete_product_registers` |

`unsupported` rows are unsupported by design. Their evidence is a probe that asserts `not_supported:<name>` and zero catalog changes. MDB-FB-001 is the one positive fence: it asserts `entrypoint_unknown_handler` at validation time, which is a check that must **fire**, so its status is `implemented`, not `unsupported`.
