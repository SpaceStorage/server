# Feature Specification: MongoDB Wire Protocol (Complete Product)

**Feature Branch**: `026-mongodb-protocol`

**Created**: 2026-12-11

**Status**: Draft

**Input**: Add a MongoDB wire protocol as an extra client protocol on the complete product, on its own port. Constitution principle V allows extra protocols beyond the original seven. Unmodified MongoDB drivers and mongosh MUST succeed on a documented MUST command list; anything outside that list returns this protocol's not-supported error and never a silent empty success. This is not a drop-in mongod. The first binary does not include this protocol: configuration that names it on the first binary is refused at validation time with `entrypoint_unknown_handler`, the same fence as other absent handlers. The complete product serves it. Identity: modern message-oriented wire (OP_MSG) only; legacy opcodes refused. Standalone node advertisement only — no replica-set membership, oplog replication, or sharding/mongos. No compression advertised. SCRAM-SHA-256 against the product principal store; SCRAM-SHA-1, X.509, and LDAP refused by name. Database name selects namespace; principal must be allowed; unbound credentials refused at authentication. Collections map to document collections (default) or other product types via documented type option; non-document types use one documented canonical BSON/binary fallback. Write concern maps to product write quorum; journaled concern waits for durability acknowledgement; read concern local/majority map to product read quorum; linearizable and snapshot refused. Server default timeout when maxTimeMS omitted. Closed MUST/MUST NOT command, operator, and aggregation stage lists as specified in authoring input.

## Clarifications

Record of specification decisions encoded during authoring (no open `[NEEDS CLARIFICATION]` markers).

| Topic | Decision |
| --- | --- |
| Product placement | **Extra protocol** on a dedicated port in the complete product only. First binary (`016`) MUST refuse configuration naming this handler **at validation time** with `entrypoint_unknown_handler`, matching other absent handlers. |
| Compatibility promise | **Unmodified MongoDB drivers and mongosh** on the documented MUST command and operator list — not a full mongod replacement. Outside the list → protocol **not-supported** error naming the command or capability; never silent success, never empty success masquerading as completion. |
| Wire surface | **OP_MSG only** for application commands. Legacy opcodes `OP_QUERY`, `OP_INSERT`, `OP_UPDATE`, `OP_DELETE`, `OP_GET_MORE` are **refused** with a protocol error; drivers must use the modern wire. |
| Topology honesty | Advertise a **standalone** node. Commands for replica-set initiation/membership, oplog tailing/replication, sharding, config servers, chunk migration, and mongos routing are **refused by name**. |
| Compression | **Not advertised.** Clients remain uncompressed on this port. |
| Authentication | **SCRAM-SHA-256** against the cluster role/principal store. **SCRAM-SHA-1**, **X.509**, and **LDAP** mechanisms are **refused by name**. MongoDB `users` / `roles` admin commands are refused; authorization stays the product role model. |
| Namespace | **Database name = tenant namespace**, same contract as PostgreSQL database name or Cassandra keyspace. Principal MUST be allowed on that namespace. Credential with **no namespace binding** is refused at authentication. |
| Collections and types | Each collection is one **container** in the namespace. `create` without explicit type → **document collection**. Documented **type option** on create may instantiate any other product type; every protocol sees every container (adapters are not a second type system). Non-document types are read/written through **one canonical fallback** (BSON document or binary value), documented once for all callers. |
| Quorum and durability | **Write concern `w`** maps to product write quorum; unsatisfiable explicit quorum is **rejected**; default quorum is **clamped** and **reported** to the client. **Journaled** (`j: true`) waits for product **durability acknowledgement**. **Read concern** `local` and `majority` map to product read quorum. **`linearizable`** and **`snapshot`** read concerns are **refused by name**. |
| Timeouts | When the client omits **maxTimeMS**, the **server-side default timeout** applies to the operation. |
| GridFS | **No GridFS subsystem and no separate GridFS command set.** `fs.files` and `fs.chunks` are ordinary user collections; clients using them and MUST CRUD succeed. |
| Cross-protocol data | Documents written through this protocol MUST be readable through another product protocol on the same namespace/container, subject to the canonical fallback rules for non-document types. |
| Refusal rule | Every MUST NOT surface MUST produce this protocol's **not-supported** (or equivalent named) error identifying the command, operator, stage, or mechanism; fabricated replica-set metadata, fake transaction success, or silent ignore is a **defect**. |

### Session 2026-12-11

- Q: How must `bulkWrite` behave for ordered vs unordered batches on partial failure? → A: **Ordered** (`ordered: true`, MongoDB default) applies operations in order and stops at the first error, keeping earlier successes in that batch. **Unordered** applies the rest and reports each operation's own error. A failure is never dropped silently, and an unordered batch does not roll back earlier successes.
- Q: What happens when `insert` omits `_id`? → A: The server generates an **ObjectId**, stores it on the document, and returns it in the insert acknowledgement.
- Q: How do comparisons and sorts order BSON values? → A: Per **MongoDB BSON type ordering**: numeric types compare by numeric value; values of different BSON types order by MongoDB's documented type precedence.
- Q: Which database name selects the namespace for a command, and what about handshake commands? → A: Each data command's **database name** (`$db`) selects the namespace for that command; the principal MUST be allowed to use it. A database the principal may not use is an **authorization failure** with no data access. `hello`, `isMaster`, `buildInfo`, and `ping` succeed **without** requiring a user database namespace. Authentication and cluster commands are the exception: `saslStart` / `saslContinue` authorize against the URI **`authSource`** database string, `listDatabases` is **cluster-scoped**, and `renameCollection` is **`admin`-scoped**; for those, authorization derives from **command arguments**, not `$db` (FR-MDB-022).
- Q: When are TTL-expired documents visible, and when are they removed? → A: Documents whose TTL instant is already past are **excluded from `find` and aggregation results immediately**. A background pass deletes them within **60 seconds**. Expiry uses the document's indexed date field and the index's **expireAfterSeconds**.

### Session 2026-12-11 — reopened spec (analyze resolutions)

- Q: How is a bare `lsid` treated? → A: A bare `lsid` is **accepted and ignored** (no-op). Only `txnNumber`, `autocommit`, `startTransaction`, `commitTransaction`, `abortTransaction`, `$clusterTime`, and gossip fields are **refused by name** (FR-MDB-093).
- Q: What happens to names under the reserved prefix? → A: `__mdb.` names are server-internal; a user `create` under that prefix is refused with **`InvalidNamespace`** (code 73). `fs.files` / `fs.chunks` are ordinary user collections (FR-MDB-034).
- Q: How do catalog commands treat existing or missing namespaces? → A: `create` on an existing collection → **`NamespaceExists`** (48); `update` / `delete` on a missing collection → success with **zero affected documents**; `drop` on a missing collection → **no-op** success; `createIndexes` on a missing collection → **`NamespaceNotFound`** (26) (FR-MDB-035).
- Q: What size caps apply and how are they reported? → A: One message cap `limits.max_query_text`; `hello` advertises `maxBsonObjectSize = min(limits.max_value, limits.max_query_text)` and `maxMessageSizeBytes = limits.max_query_text`; an over-cap message refuses with `limit_exceeded:query_text`, a single document over `maxBsonObjectSize` with `limit_exceeded:document` (FR-MDB-100, FR-MDB-104).
- Q: What does `getMore` do on an unknown or killed cursor? → A: It fails with **`CursorNotFound`** (code 43) naming the cursor id (FR-MDB-058).
- Q: How are request fields outside the documented refusal list treated? → A: **Accepted and ignored** (tolerance rule, FR-MDB-006). Driver and client metadata such as `$readPreference`, `comment`, `client`, `helloOk`, `apiVersion`, and `apiStrict` is ignored, so unmodified drivers keep working. The **named refusals** still fire: transactions and `txnNumber`-family fields, `$clusterTime` and gossip fields (FR-MDB-093), MongoDB-native create options (FR-MDB-032), and unsupported commands, operators, stages, index options, and mechanisms (FR-MDB-103).
- Q: Is `_id` implicitly unique? → A: **Yes.** `_id` is an **implicit unique `_id_` index** (FR-MDB-101). A duplicate `_id` on `insert`, `bulkWrite`, or an `upsert` that would insert an existing key fails with **`DuplicateKey`** (code 11000) naming the conflicting `_id`, and writes nothing (FR-MDB-055, FR-MDB-101).

## User Scenarios & Testing *(mandatory)*

The first binary does **not** include a MongoDB handler. This feature defines the **complete-product MongoDB dialect**, a **command and capability matrix** with supported / unsupported-by-design / not-yet-implemented statuses, and **conformance plus driver interop** against a live server.

### User Story 1 — Handshake, authentication, and namespace binding (Priority: P1)

A developer points mongosh or an official driver at the MongoDB entrypoint. The client completes `hello` / legacy `isMaster` shaped as standalone, authenticates with SCRAM-SHA-256, and selects a database name that matches a namespace the principal may use.

**Why this priority**: No CRUD is reachable without a valid session on the correct namespace.

**Independent Test**: Conformance scenarios: SCRAM-SHA-256 happy path; wrong password; principal without namespace binding; attempt SCRAM-SHA-1 and assert refusal by mechanism name; legacy opcode on the port refused within one second.

**Acceptance Scenarios**:

1. **Given** a running MongoDB entrypoint, **When** the client sends `hello` or `isMaster`, **Then** the reply advertises a **standalone** deployment and does not claim replica-set or mongos roles.
2. **Given** valid credentials bound to namespace N, **When** the client authenticates with SCRAM-SHA-256 against database N, **Then** authentication succeeds and subsequent commands run in N.
3. **Given** credentials with **no namespace binding**, **When** authentication is attempted, **Then** authentication fails and no data access occurs.
4. **Given** SCRAM-SHA-1, X.509, or LDAP offered by the client, **When** the server negotiates mechanisms, **Then** only SCRAM-SHA-256 is accepted and other mechanisms are **refused by name**.
5. **Given** a raw legacy `OP_QUERY` frame, **When** it arrives on the port, **Then** the connection receives a protocol error in MongoDB form within **one second** and no command executes.

---

### User Story 2 — Document CRUD on a document collection (Priority: P1)

A developer creates a collection (default document type), inserts documents, queries with filters, updates with operators, deletes, and uses `bulkWrite` composed only of insert/update/delete.

**Why this priority**: CRUD is the core driver promise on the MUST list.

**Independent Test**: Insert fixture documents, `find` with each supported filter operator class, `update` with each supported update operator, `delete`, `bulkWrite` mix; verify BSON round-trip and counts.

**Acceptance Scenarios**:

1. **Given** namespace N and authenticated session, **When** the client `insert` documents into a new collection, **Then** documents persist and `find` with `_id` equality returns them unchanged.
2. **Given** inserted documents, **When** the client `find` with supported comparison, logical, element, array, and regex operators on dotted paths, **Then** the result set matches ground truth for the fixture.
3. **Given** a document, **When** the client `update` with replacement or operators `$set`, `$unset`, `$inc`, `$mul`, `$min`, `$max`, `$rename`, `$push`, `$pull`, `$pop`, `$addToSet` with **upsert** and **multi** where applicable, **Then** the stored document reflects the update and `find` agrees.
4. **Given** documents, **When** the client `delete` with a filter, **Then** matching documents are removed and non-matching remain.
5. **Given** a batch of insert/update/delete operations, **When** the client sends `bulkWrite` using only those forms, **Then** each operation's outcome is reported per the protocol and data matches expectations.

---

### User Story 3 — Cursors, limits, and server default timeout (Priority: P1)

A developer runs `find` with sort, skip, limit, and projection (inclusion/exclusion), then walks a cursor with `getMore` and closes it with `killCursors`. Operations without `maxTimeMS` respect the server default timeout.

**Why this priority**: Drivers depend on cursors and projections for all non-trivial reads.

**Independent Test**: Large result set with `limit` smaller than total; `getMore` until exhausted; `killCursors` mid-stream; omit `maxTimeMS` on a slow operation and assert default timeout error when exceeded.

**Acceptance Scenarios**:

1. **Given** many documents, **When** `find` uses `sort`, `skip`, `limit`, and inclusion or exclusion `projection`, **Then** the first batch and subsequent `getMore` batches match the requested order, window, and field mask.
2. **Given** an open cursor, **When** the client `killCursors`, **Then** further `getMore` fails with **`CursorNotFound`** (code 43) naming the cursor id and server resources for the cursor are released.
3. **Given** a long-running operation with **no** `maxTimeMS`, **When** it exceeds the configured server default, **Then** the operation aborts with the protocol's timeout error and does not return partial success silently.

---

### User Story 4 — Indexes and query planning (Priority: P1)

A developer creates single-field, compound, unique, multikey (array element), and TTL indexes; lists and drops them; observes index use via `explain` on `find`.

**Why this priority**: Unique constraints and TTL are common production requirements; planners must use prefix-matching indexes honestly.

**Independent Test**: Create each index type; duplicate insert on unique index → duplicate-key error and no write; TTL-expired documents are hidden from `find` immediately and deleted within **60 seconds**; `explain` shows index use when predicate matches prefix.

**Acceptance Scenarios**:

1. **Given** a collection, **When** `createIndexes` defines supported index kinds, **Then** `listIndexes` reports them and queries whose filter matches an index **prefix** use that index per `explain`.
2. **Given** a unique index, **When** an insert or update would duplicate a key, **Then** the operation fails with the protocol's **duplicate-key** error and **no document is written** for that failing operation.
3. **Given** a TTL index, **When** a document's TTL instant is past, **Then** it is **not** returned by `find` or aggregation **immediately**, and physical deletion occurs within **60 seconds** per `expireAfterSeconds` on the indexed field.
4. **Given** an index, **When** `dropIndexes` runs, **Then** the index is removed from `listIndexes` and subsequent plans reflect its absence.

---

### User Story 5 — Closed aggregation pipeline (Priority: P1)

A developer runs an aggregation with only the supported stages and accumulators, including `$lookup` equi-join to another collection in the **same database**.

**Why this priority**: Analytics-style workloads use aggregation; the closed list is the compatibility contract.

**Independent Test**: Pipeline fixtures for each allowed stage; `$lookup` same-database join; unsupported stage (e.g. `$merge`) refused by name.

**Acceptance Scenarios**:

1. **Given** collections A and B in database D, **When** a pipeline uses `$match`, `$project`, `$addFields`, `$unset`, `$group` with allowed accumulators, `$sort`, `$limit`, `$skip`, `$unwind`, `$lookup`, `$count`, `$sortByCount`, **Then** results match hand-computed expectations.
2. **Given** `$lookup`, **When** the foreign collection is in another database, **Then** the operation is **refused** (outside same-database equi-join scope).
3. **Given** a pipeline containing a **unsupported** stage (e.g. `$facet`, `$graphLookup`, `$out`), **When** submitted, **Then** the server returns **not-supported** naming the stage and executes nothing.

---

### User Story 6 — Catalog, stats, and explain (Priority: P1)

An operator lists databases the principal may use, lists collections, creates/drops collections and databases, renames collections, and reads `collStats`, `dbStats`, and `explain` for find/aggregate.

**Why this priority**: Drivers and mongosh discover schema through catalog commands.

**Independent Test**: Two principals with different namespace sets → `listDatabases` differs; create/drop/rename lifecycle; stats fields present and non-fabricated.

**Acceptance Scenarios**:

1. **Given** principal P allowed on namespaces {N1, N2} only, **When** cluster-scoped `listDatabases` runs, **Then** only N1 and N2 appear — not every cluster namespace.
2. **Given** database D, **When** `listCollections`, `create`, `drop`, `dropDatabase`, and `admin`-scoped `renameCollection` run within authorization, **Then** catalog state matches mongosh expectations for supported cases.
3. **Given** data in a collection, **When** `collStats`, `dbStats`, and `explain` on `find` or `aggregate` run, **Then** responses are structurally valid and reflect real container stats/plan choice without fabricated replica or shard fields.

---

### User Story 7 — Write/read concern and cross-protocol visibility (Priority: P1)

A developer sets write concern with explicit `w` and journaled concern; sets read concern `local` or `majority`. Data written via MongoDB is read back via another product protocol on the same container.

**Why this priority**: Quorum mapping is constitution-adjacent; cross-protocol visibility proves the adapter is not a silo.

**Independent Test**: Write with journaled concern → durable before ack; unsatisfiable `w` rejected; read after write through a second protocol adapter on same namespace/container.

**Acceptance Scenarios**:

1. **Given** an explicit unsatisfiable write quorum, **When** a write is attempted, **Then** it is **rejected** and no partial commit is reported as success.
2. **Given** journaled write concern, **When** the write succeeds, **Then** the acknowledgement occurs only after product durability acknowledgement.
3. **Given** documents inserted via MongoDB, **When** the same container is read through another supported product protocol with equivalent credentials, **Then** the same logical content is visible (BSON document form for document collections).

---

### User Story 8 — Honest refusals for out-of-scope MongoDB features (Priority: P1)

A developer or driver probes replica set, transactions, change streams, geospatial, and admin user commands. Each MUST fail with **not-supported** naming the command or feature.

**Why this priority**: Silent success on unsupported features is the worst failure mode for protocol adapters.

**Independent Test**: Negative suite: `rs.initiate`, `commitTransaction`, `watch`, `$where`, geospatial index create, `createUser`, each asserts named refusal and zero side effects.

**Acceptance Scenarios**:

1. **Given** a connected session, **When** `rs.initiate` or sharding/chunk commands run, **Then** **not-supported** names the command and replica-set/shard state is unchanged.
2. **Given** a session, **When** `startTransaction` / `commitTransaction` / `abortTransaction` run, **Then** **not-supported** is returned and no transaction state is created.
3. **Given** a collection, **When** change stream `watch` or tailable cursor is requested, **Then** **not-supported** names the capability.
4. **Given** a query using `$where`, `$expr`, `$jsonSchema`, or server-side JavaScript stages, **When** executed, **Then** **not-supported** names the operator or stage.

---

### User Story 9 — Size limits and wrong-protocol guard (Priority: P2)

An operator configures a single message size cap, the document cap advertised in the handshake, and a connection cap. Clients exceeding limits receive named limit errors without truncation.

**Why this priority**: Silent truncation corrupts data and breaks driver contracts.

**Independent Test**: Oversized document insert; oversized command; non-MongoDB first bytes on the port within one second.

**Acceptance Scenarios**:

1. **Given** a document larger than the advertised `maxBsonObjectSize`, **When** insert is attempted, **Then** `limit_exceeded:document` is returned and nothing is stored.
2. **Given** a non-MongoDB client speaking first on the port, **When** bytes arrive, **Then** within **one second** the peer receives an error in **this protocol's form** and the connection does not proceed as another protocol.

---

### Edge Cases

- `find` filter uses an operator **outside** the closed list (e.g. `$expr`, `$geoWithin`) → not-supported naming the operator; no rows returned as if matched.
- `update` combines supported operators with an unsupported one → entire update refused; document unchanged.
- `bulkWrite` includes an unsupported operation type → refused; no subset of the batch applied silently.
- `bulkWrite` with `ordered: true` (default) → operations run in order; first error stops the batch; earlier successes remain. `ordered: false` → remaining operations still run; each error is reported; earlier successes are not rolled back; no failure is dropped silently.
- `renameCollection` across namespaces or unauthorized target → authorization or not-supported error; no partial rename. The command is `admin`-scoped and both source and target namespaces must authorize.
- Creating a collection with type option for a non-document type, then reading via MongoDB → canonical fallback shape is stable and documented.
- Database or collection name under the reserved `__mdb.` prefix → `InvalidNamespace` (code 73); `fs.files` and `fs.chunks` are ordinary user collections.
- `create` on an existing collection → `NamespaceExists` (48); `update` or `delete` on a missing collection → success with zero affected documents; `drop` on a missing collection → no-op success; `createIndexes` on a missing collection → `NamespaceNotFound` (26).
- Bare `lsid` in a command → accepted and ignored; transaction fields (`txnNumber`, `autocommit`, `startTransaction`, `commitTransaction`, `abortTransaction`) and `$clusterTime` / gossip fields → refused by name.
- A handshake or command carries driver metadata outside the documented refusal list (`client`, `helloOk`, `$readPreference`, `comment`, `apiVersion`, `apiStrict`) → **accepted and ignored** and the command runs normally; any field on a named refusal list in the same message still produces its named refusal (FR-MDB-006).
- Duplicate key on unique index in a multi-document `bulkWrite` → failing operations error with duplicate-key; successful operations in the same batch behave per documented bulk semantics without corrupting unrelated documents.
- `insert`, `bulkWrite`, or `upsert` supplies an `_id` that already exists → **`DuplicateKey`** (code 11000) naming the conflicting `_id`; the existing document and its indexes are unchanged (implicit `_id_` unique index, FR-MDB-055).
- Connection limit reached → named limit error; existing connections unaffected.
- `linearizable` or `snapshot` read concern in command → refused by name before execution.
- Principal authorized for namespace N attempts operations on database name M → authorization failure; no cross-tenant leakage.

## Requirements *(mandatory)*

### Functional Requirements — deployment and wire

- **FR-MDB-001**: The complete product MUST expose a MongoDB wire entrypoint on a **dedicated port** distinct from other protocol ports.
- **FR-MDB-002**: Configuration that names this handler on the first binary MUST be refused **at validation time** with `entrypoint_unknown_handler`, evaluated against the first-binary handler name set; the fence is a validation-time rejection, not a runtime one.
- **FR-MDB-003**: Application commands MUST use **OP_MSG** framing. Legacy opcodes `OP_QUERY`, `OP_INSERT`, `OP_UPDATE`, `OP_DELETE`, `OP_GET_MORE` MUST be **refused** with a protocol error.
- **FR-MDB-004**: The server MUST NOT advertise wire **compression**; negotiated compression MUST NOT be offered on this entrypoint.
- **FR-MDB-005**: A peer that does not speak MongoDB wire on this port MUST be refused within **one second** with an error in **MongoDB protocol form**.
- **FR-MDB-006**: A request field, command argument, or handshake metadata field that is **not on the documented refusal list** MUST be **accepted and ignored**, not refused — for example `$readPreference`, `comment`, `client`, `helloOk`, `apiVersion`, and `apiStrict`. Tolerance MUST NOT weaken the named refusals: `txnNumber` and the transaction fields, `$clusterTime` and gossip fields (FR-MDB-093), MongoDB-native create options (FR-MDB-032), and unsupported commands, operators, stages, index options, and mechanisms (FR-MDB-103) MUST still be **refused by name**. Closure is defined by the named refusal lists, not by rejecting unrecognized keys.

### Functional Requirements — topology and handshake

- **FR-MDB-010**: `hello` and legacy `isMaster` MUST describe a **standalone** deployment and MUST NOT claim replica-set membership, mongos, or sharding router role.
- **FR-MDB-011**: `buildInfo` and `ping` MUST succeed and return structurally valid replies without fabricating replica-set or shard metadata. `hello`, `isMaster`, `buildInfo`, and `ping` MUST NOT require authorization against a user database namespace.
- **FR-MDB-012**: The replica-set administration, oplog replication, sharding, config server, chunk migration, and mongos routing commands listed in **FR-MDB-090** MUST be **refused by name** with not-supported.

### Functional Requirements — authentication and authorization

- **FR-MDB-020**: Authentication MUST support **SCRAM-SHA-256** against the product principal store.
- **FR-MDB-021**: SCRAM-SHA-1, X.509, and LDAP authentication MUST be **refused by name**. The refusal names the **mechanism string the client sent**; an LDAP client negotiates **`PLAIN`**, so `PLAIN`, `MONGODB-X509`, `SCRAM-SHA-1`, and `GSSAPI` are the echoed names and no `LDAP` string is fabricated.
- **FR-MDB-022**: The **database name on each command** (`$db`) MUST select the **namespace** for that data command; the principal MUST be authorized for that namespace. Use of a database the principal may not access MUST be an **authorization failure** with **no data access**.
  - `saslStart` / `saslContinue` MUST authorize against the URI **`authSource`** database string, not the tenant data namespace.
  - Authorization for **authentication and cluster-scoped commands** MUST derive from **command arguments**, not from `$db`.
  - `listDatabases` MUST be **cluster-scoped** (FR-MDB-080); `renameCollection` MUST be **`admin`-scoped** (FR-MDB-081).
  - The principal's **namespace binding** MUST still gate every data command, whatever `$db` or `authSource` was used to authenticate.
- **FR-MDB-023**: A credential with **no namespace binding** MUST be refused at authentication, including the product **admin** principal. A principal allowed on one or more namespaces authenticates and MAY use only those namespaces. `hello`, `isMaster`, `buildInfo`, and `ping` still succeed before authentication without a user database.
- **FR-MDB-024**: MongoDB `users` and `roles` administration commands MUST be refused; authorization MUST use the product role model only.

### Functional Requirements — namespaces, collections, and types

- **FR-MDB-030**: Each collection name MUST map to one **container** in the selected namespace.
- **FR-MDB-031**: `create` without explicit type option MUST create a **document collection**.
- **FR-MDB-032**: A documented **type option** on create MUST allow creating any other product container type (`L3Model` machine name, including `timeseries` and `search_index`); all types MUST remain visible across protocols per product rule. This **`type` string** is separate from MongoDB-native create option keys (`timeseries` object, `capped`, `viewOn`, `clusteredIndex`, `validator`, `validationLevel`, `validationAction`), which MUST be refused by name before create.
- **FR-MDB-033**: Non-document container types MUST be read and written through **one canonical BSON document or binary fallback**, documented once.
- **FR-MDB-034**: Database or collection names beginning with the reserved prefix `__mdb.` MUST be **server-internal**. A user `create` whose database or collection name carries that prefix MUST be refused with MongoDB **`InvalidNamespace`** (code 73). `fs.files` and `fs.chunks` MUST be **ordinary user collections** with no GridFS command surface.
- **FR-MDB-035**: Catalog existence semantics MUST be: `create` on an existing collection fails with **`NamespaceExists`** (code 48); `update` or `delete` on a missing collection succeeds with **zero affected documents**; `drop` on a missing collection succeeds as a **no-op**; `createIndexes` on a missing collection fails with **`NamespaceNotFound`** (code 26).

### Functional Requirements — quorum, durability, read concern, timeout

- **FR-MDB-040**: Write concern **`w`** MUST map to the product **write quorum**; an explicitly **unsatisfiable** quorum MUST be **rejected**.
- **FR-MDB-041**: When the client omits write concern or requests the default, the effective quorum MUST be **clamped** to what the deployment can satisfy and **reported** in the reply **`writeConcern`** field where the protocol provides acknowledgment details.
- **FR-MDB-042**: Journaled write concern (`j: true`) MUST wait for the product **durability acknowledgement** before success.
- **FR-MDB-043**: Read concern **`local`** and **`majority`** MUST map to the product **read quorum** semantics.
- **FR-MDB-044**: Read concern **`linearizable`**, **`snapshot`**, and **`available`** MUST be **refused by name**.
- **FR-MDB-045**: When the client sends **maxTimeMS**, that value MUST be the operation deadline and expiry MUST return code **50** (`MaxTimeMSExpired`). When **maxTimeMS** is omitted, the **server-side default timeout** (30 seconds) MUST apply to the operation.

### Functional Requirements — CRUD and bulk

- **FR-MDB-050**: MUST support commands: `insert`, `find`, `update`, `delete`, `getMore`, `killCursors`, `bulkWrite` limited to insert/update/delete forms in the closed list, and `aggregate` limited to the closed stage list in **FR-MDB-070**.
- **FR-MDB-051**: `find` filters MUST support only: equality and `$eq`, `$gt`, `$gte`, `$lt`, `$lte`, `$ne`, `$in`, `$nin`, `$and`, `$or`, `$nor`, `$not`, `$exists`, `$type`, `$regex`, `$size`, `$elemMatch` (**one level**), including **dotted field paths**.
- **FR-MDB-052**: `find` MUST support **sort**, **skip**, **limit**, and **projection** (inclusion and exclusion).
- **FR-MDB-053**: `update` MUST support replacement documents and operators `$set`, `$unset`, `$inc`, `$mul`, `$min`, `$max`, `$rename`, `$push`, `$pull`, `$pop`, `$addToSet`, with **upsert** and **multi-update** supported.
- **FR-MDB-054**: Filters or updates using operators **outside** the closed lists MUST follow the naming rule in **FR-MDB-103**; this requirement adds no separate refusal rule of its own.
- **FR-MDB-055**: An `insert` that omits `_id` MUST generate an **ObjectId**, persist it on the stored document, and return it in the insert acknowledgement.
  - `_id` MUST be an **implicit unique index** (`_id_`) in every document collection, without requiring an explicit `createIndexes` call.
  - A duplicate `_id` on `insert`, `bulkWrite`, or an `upsert` that would insert an existing key MUST fail with **`DuplicateKey`** (code 11000) naming the conflicting `_id`, and MUST NOT overwrite or otherwise modify the stored document.
- **FR-MDB-056**: Filter comparisons and `find` / aggregation **`$sort`** ordering MUST follow **MongoDB BSON type ordering**: numeric types compare by numeric value; values of different BSON types order by MongoDB's documented type precedence.
- **FR-MDB-057**: `bulkWrite` with **`ordered: true`** (MongoDB default) MUST apply operations in order and stop at the first error, **keeping earlier successes** in that batch. **`ordered: false`** MUST apply remaining operations and report **each** operation's error; failures MUST NOT be dropped silently, and earlier successes in an unordered batch MUST NOT be rolled back.
- **FR-MDB-058**: `getMore` on an **unknown or killed cursor** MUST fail with **`CursorNotFound`** (code 43) naming the cursor id.

### Functional Requirements — indexes

- **FR-MDB-060**: MUST support `createIndexes`, `dropIndexes`, and `listIndexes` for **single-field**, **compound**, **unique**, **multikey** (array element), and **TTL** indexes.
- **FR-MDB-061**: The query planner MUST use an index when the predicate matches an index **prefix**; `explain` on `find` MUST reflect that choice honestly.
- **FR-MDB-062**: Geospatial, text, hashed, partial, wildcard, and collation index options MUST be **refused by name at `createIndexes`** when requested.

### Functional Requirements — aggregation

- **FR-MDB-070**: Aggregation MUST support only stages: `$match`, `$project`, `$addFields`, `$unset`, `$group`, `$sort`, `$limit`, `$skip`, `$unwind`, `$lookup`, `$count`, `$sortByCount`.
- **FR-MDB-071**: `$group` accumulators MUST be only: `$sum`, `$avg`, `$min`, `$max`, `$first`, `$last`, `$push`, `$addToSet`.
- **FR-MDB-072**: `$lookup` MUST support **equi-join** only when the foreign `from` collection is a **`document_store` container in the same database**. Another database, or a collection of any other type, MUST be refused by name and execute nothing.
- **FR-MDB-073**: Unsupported pipeline stages MUST be refused by name.

### Functional Requirements — catalog and stats

- **FR-MDB-080**: `listDatabases` MUST be **cluster-scoped** — its authorization derives from **command arguments**, not `$db` — and MUST list only namespaces the principal **may use**.
- **FR-MDB-081**: MUST support `listCollections`, `create`, `drop`, `dropDatabase`, `renameCollection`, `collStats`, `dbStats`, and `explain` on **find** and **aggregate**. `renameCollection` MUST be sent to the **`admin`** database and MUST authorize **both** the source and target namespaces before any rename occurs.

### Functional Requirements — explicit MUST NOT (refused by name)

- **FR-MDB-090**: MUST NOT implement replica-set commands, oplog access, sharding/config/chunk commands, or any command that would present this process as a replica-set member or mongos.
- **FR-MDB-091**: MUST NOT implement server-side JavaScript: `$where`, `mapReduce`, `$function`, `$accumulator`, `eval`.
- **FR-MDB-092**: MUST NOT implement change streams, tailable cursors, or capped collections.
- **FR-MDB-093**: MUST NOT implement multi-document transactions or retryable writes that require a transaction number; `startTransaction`, `commitTransaction`, and `abortTransaction` MUST be **refused by name**. A bare **`lsid`** field MUST be **accepted and ignored** (a no-op). Only `txnNumber`, `autocommit`, `startTransaction`, `commitTransaction`, `abortTransaction`, `$clusterTime`, and gossip fields MUST be **refused by name**. Ordinary non-transactional writes MUST still succeed.
- **FR-MDB-094**: MUST NOT implement views, on-demand materialized views, MongoDB-native time-series **create options**, clustered collections, client-side field-level encryption, CSE, or schema validation **commands**; the MongoDB-native create options refused for this reason are the list in **FR-MDB-032**. Creating a product `timeseries` or other model via the documented **`type`** field (FR-MDB-032) remains in scope when the model and schema rules are satisfied.
- **FR-MDB-095**: There is **no separate GridFS command set**; `fs.files` and `fs.chunks` MUST work as ordinary user collections (FR-MDB-034), and ordinary collection CRUD remains in scope.

### Functional Requirements — limits and errors

- **FR-MDB-100**: A **single message cap** `limits.max_query_text` MUST bound this entrypoint's messages; exceeding it MUST refuse with **`limit_exceeded:query_text`**, a single document larger than the advertised `maxBsonObjectSize` MUST refuse with **`limit_exceeded:document`**, and exceeding the configured connection limit MUST return a **named limit error**. Nothing is truncated silently.
- **FR-MDB-101**: Unique index violation MUST return the protocol **duplicate-key** error and MUST NOT persist the conflicting document for that operation.
  - The implicit `_id_` index (FR-MDB-055) is subject to this rule: `_id` collision is a duplicate-key error, not an overwrite, and `listIndexes` MUST report `_id_` as an existing unique index.
- **FR-MDB-102**: TTL expiry MUST use the document's **indexed date field** and the index's **expireAfterSeconds**. Documents whose TTL instant is already past MUST be **excluded immediately** from `find` and **aggregation** results. A background pass MUST delete them within **60 seconds** of expiry.
- **FR-MDB-103**: Unsupported commands, operators, stages, and mechanisms MUST return **not-supported** (or the protocol's equivalent) **naming** the offending item; this naming rule also covers operators refused per FR-MDB-051, FR-MDB-053, FR-MDB-054 and create options refused per FR-MDB-032. Silent empty success is forbidden.
- **FR-MDB-104**: `hello` MUST advertise `maxBsonObjectSize = min(limits.max_value, limits.max_query_text)` and `maxMessageSizeBytes = limits.max_query_text`, consistent with the single message cap in FR-MDB-100.

### Functional Requirements — honesty and testing

- **FR-MDB-110**: A published **command and capability matrix** MUST list MUST commands, refused surfaces, and evidence links for each row.
- **FR-MDB-111**: Conformance tests MUST cover positive MUST paths, negative refusals, limit boundaries, and cross-protocol read-back for document collections.
- **FR-MDB-112**: Driver interop MUST demonstrate mongosh and at least one official driver path through authenticate → create → insert → find → update → delete → unique index → closed aggregation on a live server.

### Capability profile *(mandatory for this feature)*

| Capability | Status | Evidence |
| --- | --- | --- |
| OP_MSG command path | Designed | Conformance suite (planned) |
| Legacy opcode refusal | Designed | Negative wire tests (planned) |
| SCRAM-SHA-256 | Designed | Auth scenarios (planned) |
| Standalone hello/isMaster | Designed | Handshake scenarios (planned) |
| Unrecognized request fields ignored (FR-MDB-006) | Designed | Driver-metadata handshake/command tests (planned) |
| CRUD + bulkWrite (closed) | Designed | US-2 suite (planned) |
| Closed find operators | Designed | Filter matrix (planned) |
| Closed update operators | Designed | Update matrix (planned) |
| Indexes (single/compound/unique/multikey/TTL) | Designed | Index scenarios (planned) |
| Implicit `_id_` unique index (FR-MDB-055) | Designed | Duplicate-`_id` tests (planned) |
| Closed aggregation | Designed | Pipeline fixtures (planned) |
| Catalog + stats + explain | Designed | US-6 scenarios (planned) |
| Write/read concern mapping | Designed | Quorum scenarios (planned) |
| Replica set / sharding / transactions | Unsupported by design | Refusal probes (planned) |
| Change streams / tailable / capped | Unsupported by design | Refusal probes (planned) |
| Geospatial / text / partial / wildcard / collation indexes | Unsupported by design | Refusal probes (planned) |
| SCRAM-SHA-1 / X.509 / LDAP | Unsupported by design | Refusal probes (planned) |
| GridFS command set | Not applicable — `fs.files` / `fs.chunks` are ordinary collections | Ordinary CRUD (planned) |
| Reserved `__mdb.` prefix + catalog existence codes | Designed | Negative name/existence tests (planned) |
| Size caps advertised in `hello` (`maxBsonObjectSize`, `maxMessageSizeBytes`) | Designed | Handshake and limit tests (planned) |
| First binary handler | Unsupported by design | Validation fence (planned) |

### Definition of Done (feature complete)

1. mongosh and an official driver complete the Success Criteria flows on a live complete-product deployment without patches.
2. Every row in the capability profile is **Implemented** with a named passing test or **Unsupported by design** with a refusal probe; no silent success on refused rows.
3. Cross-protocol read-back succeeds for document collections written via MongoDB.
4. `rs.initiate` and `commitTransaction` fail with not-supported naming the command.
5. The first-binary validation fence rejects configuration naming this handler with `entrypoint_unknown_handler`.
6. The MongoDB conformance profile in the product merge gate passes without regressing existing profiles.

### Key Entities *(include if feature involves data)*

- **MongoDB session**: Authenticated principal and its allowed-namespace binding, plus wire conversation state. `$db` is per command and read/write concerns are per command; no connection-level concern defaults are stored.
- **Collection container**: Named container in a namespace; default document collection or another product type with optional type options on create.
- **Document**: BSON-encoded record in a document collection; subject to size limits and index keys.
- **Index definition**: Single or compound key specification with optional uniqueness, multikey array paths, or TTL expiry field.
- **Cursor**: Server-side iterator over a find or aggregation result with batching via `getMore` until exhausted or killed.
- **Canonical non-document fallback**: The single documented encoding for reading/writing non-document container types through MongoDB commands.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-MDB-001**: In acceptance testing, **100%** of documented MUST commands in the closed list complete successfully with mongosh or an official driver on a live server (authenticate, create collection, insert, find with filter, update, delete, unique index, closed aggregation).
- **SC-MDB-002**: In the refusal probe suite, **100%** of MUST NOT commands and mechanisms (`rs.initiate`, `commitTransaction`, change streams, `$where`, geospatial index create, SCRAM-SHA-1, legacy opcodes) return **not-supported** or protocol error **naming** the item, with **zero** silent empty successes.
- **SC-MDB-003**: **100%** of cross-protocol checks show documents written via MongoDB are readable through another product protocol on the same namespace and container within the same test run.
- **SC-MDB-004**: Duplicate-key attempts on a unique index fail with duplicate-key error in **100%** of trials and leave the conflicting document absent.
- **SC-MDB-005**: Wrong-protocol first bytes on the MongoDB port receive a MongoDB-form error within **one second** in **100%** of trials.
- **SC-MDB-006**: TTL-expired documents are absent from `find` and aggregation results **immediately** when the TTL instant is past, and physical deletion completes within **60 seconds** in **100%** of trials (expiry computed from indexed date + `expireAfterSeconds`).

## Assumptions

- Wire traffic on this port is **uncompressed**; drivers do not negotiate compression here.
- Unmodified drivers attach metadata the product does not model (`client`, `helloOk`, `$readPreference`, `comment`, `apiVersion`, `apiStrict`). The server ignores every field outside the documented refusal list, so protocol closure is defined by the named refusal lists rather than by rejecting unknown keys (FR-MDB-006).
- Only **SCRAM-SHA-256** is in scope for authentication; enterprises requiring LDAP or X.509 for MongoDB clients use another entrypoint or a gateway.
- A principal MUST have been **(re)initialised via `set_password` after the SCRAM verifier exists** in the principal store. Principals carrying only the legacy basic verifier cannot authenticate over MongoDB, and there is **no silent backfill**; the remedy is an explicit `set_password`.
- The server always presents as **standalone**; clients must not expect replica-set failover or sharding routing from this process.
- **Transactions**, **change streams**, and **retryable write transaction numbers** are out of scope; applications requiring them must use a full MongoDB deployment or another product protocol.
- **Operator and aggregation stage lists** are **closed** as specified; expanding them is a follow-on feature, not an implicit upgrade.
- The **first binary** deliberately excludes this handler; complete-product configuration is required to enable it.
- Document and message **size limits** follow the single message cap `limits.max_query_text` plus `limits.max_value` (advertised as `maxBsonObjectSize` / `maxMessageSizeBytes`) unless overridden in documented configuration, and are enforced without silent truncation.
- **GridFS** is not special-cased: no GridFS command set exists, and applications storing large blobs as multiple documents in `fs.files` / `fs.chunks` or any other ordinary collection remain supported via MUST CRUD only.