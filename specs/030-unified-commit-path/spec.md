# Feature Specification: Unified Durable Commit Path

**Feature Branch**: `030-unified-commit-path`

**Created**: 2026-12-14

**Status**: Draft

**Input**: Every persistent write acknowledged to a client, from any protocol and any datatype, is committed through one shared quorum primitive; container definitions and replica placement are cluster metadata; client idempotency is expressible; quorum levels reported to clients are the levels actually applied. See `docs/unified-commit-path-plan.md` and the audit of `3c58b71` (028/029).

## Scope Note

`028` FR-015 and FR-024 already say a client success reply follows a durable quorum, and that no handler keeps a private acknowledgement path. The product has one correct durable primitive — `StorageEngine::commit_version` plus `coordinate_write_pinned` — and almost nothing reaches it: the catalog's primary write path is synchronous under an `RwLock` and can only perform a local fsync, so every non-Redis handler acknowledges after a local WAL append. Redis acknowledges after a real quorum but replicates raw client bytes rather than the encoded entry, and only for three of its commands.

This feature closes that gap. There is exactly one commit primitive for acknowledged persistent writes. A handler translates its wire operation into that primitive and waits for its result; it does not decide durability. Container definitions and per-container replica lists become committed cluster metadata available before the first data write. Quorum levels a client asks for are either satisfied by real acknowledgements or refused by name; a response never reports a level that was not applied.

Acceptance runs independent `spacestoraged` processes — same spawn pattern as `028` (`CARGO_BIN_EXE_spacestoraged`, distinct data directories and ports). In-process labs, `PeerRaftRegistry`, `ClusterLab`, and fixed triples are development tools, not acceptance. A handler unit test that asserts a reply is not evidence that a committed write is reachable on a survivor.

This feature does not reopen the milestone ledgers. Slices 1–11 stay closed, the tip ledger stays `docs/milestones/009-full-product`, and deferred rows there are not checked off.

**Builds on**

- Durable WAL, fsync on a blocking pool, torn-tail replay, single restore entry — `013`
- Internode time, HLC, `quorum_domain`, leaderless source-domain writes — `012`
- Placement, replica sets, `QuorumLevel`, product defaults — `004`
- Join, admit, voter sets, `replica_drain_required` — `011`, `028`, `029`
- Protocol ports, per-protocol refusals, quorum via options — `015`, `016`, `017`, `026`

**Delivers**

- **Milestone 1 — one commit primitive.** A single asynchronous `commit` / point-read contract in a handler-independent crate, implemented by the node coordinator. `op_id`, HLC, tombstone, storage mode, domain, and placement generation are part of the request unit, not of a protocol. The catalog gains a committed-only production write path and a loud uncommitted one.
- **Milestone 2 — cluster-owned definitions and placement.** Container create/drop and the per-container replica list are committed cluster metadata. Replica pinning reads only committed placement. The first-write fallback with a hardcoded `demo/redis` identity is removed; a missing placement row is a named error.
- **Milestone 3 — the six protocol surfaces.** Redis (all encoded-entry writers, not only `SET`/`DEL`), PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB acknowledge only after the commit returns. Point reads with a requested level use the coordinator; scans stay local and are documented as possibly stale. Applied-level reporting reflects counted durable acknowledgements.
- **Milestone 4 — idempotency, conditional write, restore.** An optional idempotency token on the commit request with the same-bytes/same-answer and different-bytes/conflict rule, a protocol mapping where the wire can carry it and a documented refusal where it cannot, `expected` version compare for Cassandra LWT and Redis `NX`/`XX` instead of a local read-modify-write gate, the other conditional wires refused by name, and restore onto a fresh data directory that replays the same committed format.
- **Milestone 5 — anti-regression and observability.** A live process never performs an uncommitted catalog put; the counter is zero in process tests. Quorum failures, per-level failures, and replication lag are observable.

A milestone is done only when its process tests pass. Unit tests of encoding, apply, and options parsing are necessary and are not substitutes.

**Out of scope** (recorded under [What stays deferred](#what-stays-deferred); do not move these to implemented when `030` goes green)

- Downgrading a requested quorum level, tombstone compaction, background anti-entropy, hinted handoff, cross-domain followers.
- ClickHouse, OpenSearch, vector, and timeseries moving onto the commit primitive; only the mount point is prepared.
- Multi-process orchestration from one command, auto-bootstrap of `ControlPlane`, billing, OTLP/Kafka/syslog export, durable audit log, `/metrics` authentication.
- Protocol refusals that stay refusals: PostgreSQL `SERIALIZABLE`, MongoDB transactions and change streams, S3 lifecycle, Redis RESP3, ClickHouse `system.grants` / `KILL QUERY`, OpenSearch scripts, multi-shard create.

## Clarifications

### Session 2026-12-14

- Q: What rule governs concurrent mutation of whole-key mutable collection values? → A: Key-level leadership from the control plane — the lease is committed and checked on the commit path, a non-leader refuses by name until forwarding to the holder ships, and whole-key last-writer-wins remains the documented, lossy interim with an interim marker on the results it commits.
- Q: Must the synchronous catalog durable-put hook still perform a local durable write in production? → A: No — every synchronous persistent write returns `commit_requires_async`; only non-persistent definition-cache writes use the synchronous path, and the refusal is the loud detection mechanism for a missed call site.
- Q: How does a requested level resolve for a container with replication factor 1 or with memory-mode replicas? → A: Arithmetic over the committed replica view with an explicit durable/non-durable split — `QUORUM` of one pinned in-domain replica is the local apply, a memory-mode container resolves levels over its memory replicas and is not crash-durable, and a memory replica in a persistent container counts zero durable acknowledgements and is reported separately.
- Q: Which protocol surfaces wire the `expected`-version compare in this delivery? → A: Only the native conditional wires — Cassandra LWT and Redis `NX`/`XX`; S3/WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, and PostgreSQL conditional forms keep their current behaviour and are refused by name where a compare would be needed.

## User Scenarios & Testing *(mandatory)*

### User Story 1 — An acknowledged write from any of the six protocols is readable on a survivor (Priority: P1)

A client writes through one protocol surface — Redis, a PostgreSQL document row, Cassandra, S3, WebDAV, or MongoDB — on a three-process cluster with replication factor 3, at write level `TWO`. The accepting process is `SIGKILL`ed. A `QUORUM` read of the same bytes through the same protocol on a survivor returns them, and after the killed process restarts, the restarted process returns them too. A memory-mode container is acknowledged without waiting for a quorum and is never described as crash-durable.

**Why this priority**: This is the whole promise of the product. Metadata quorum plus a local fsync is not a durable write, and a client cannot tell the difference from the reply.

**Independent Test**: `crates/spacestoraged/tests/` process test parameterized over the six protocol surfaces: write at `TWO` on A, `SIGKILL` A, read at `QUORUM` on B, restart A, read again. Plus the memory-mode case and the lost-second-ack case.

**Acceptance Scenarios**:

1. **Given** three independent processes, replication factor 3, and write level `TWO`, **When** a write through protocol N succeeds on process A, **Then** process A did not report success before the commit returned, `SIGKILL` of A leaves a `QUORUM` read of the same bytes on B through the same protocol returning that value, and after A restarts its `QUORUM` read returns it too.
2. **Given** the same cluster with two of three replicas `SIGKILL`ed, **When** a new write at `TWO` runs, **Then** it returns a named quorum failure naming the misses, the client is not told success, and previously acknowledged bytes are still readable at `ONE` from the survivor.
3. **Given** a `TWO` write whose second durable acknowledgement never arrives, **When** the commit waits, **Then** it returns an error. There is no silent downgrade to `ONE` and no success reply.
4. **Given** a memory-mode container, **When** a write is acknowledged, **Then** it does not wait for a persistent quorum, does not count toward any persistent quorum, and is not reported as crash-durable; after restart the value is absent unless replication repopulated it.
5. **Given** a container with one datatype, **When** the same key is written through the protocol that owns that container's datatype, **Then** the committed unit is that datatype's canonical encoded value (not a raw wire value), and a point read through the same protocol returns it. Cross-protocol access to one container is promised only where the container's type defines a single encoding (for example a shared key-space/vector/timeseries container); a protocol is not required to decode another protocol's private envelope.

---

### User Story 2 — Quorum levels are honest and retries are idempotent (Priority: P1)

A client asks for a specific write or read level. The system either satisfies it with counted durable acknowledgements or refuses it by name. The level reported in the response is the level actually applied. A client that loses the response and retries with the same idempotency token, while no newer version of the key exists, gets the original acknowledgement and does not create a second version; a different payload under the same token is a named conflict and leaves the stored bytes unchanged.

**Why this priority**: An incorrect quorum claim is worse than no replication: it is a false durability promise in both directions (claiming `QUORUM` when only one replica answered, or refusing `w:2` on three live processes).

**Independent Test**: Retry-with-token, conflicting-token, requested-`QUORUM`-read-with-one-alive, MongoDB `writeConcern` reporting on three processes, S3/WebDAV `Applied-Quorum` against counted acknowledgements, and a Cassandra LWT race on two coordinators.

**Acceptance Scenarios**:

1. **Given** a successful write carrying an idempotency token and no newer version of that key committed since, **When** the same token and the same bytes are committed again, **Then** the reply is the original acknowledgement with the original `op_id`, no second version is appended, and the version count for the key did not grow.
2. **Given** a token that is the current committed version's token for one payload, **When** different bytes arrive with that token, **Then** the result is `idempotency_conflict`, the stored bytes are unchanged, and no version is appended.
3. **Given** three processes and a point read requesting `QUORUM` while only one replica is alive, **When** the read runs through S3, WebDAV, MongoDB, Redis, Cassandra, or PostgreSQL, **Then** it fails with a named quorum error instead of returning local bytes, and `X-SpaceStorage-Applied-Quorum` (where the protocol exposes it) reports the acknowledgements that actually answered.
4. **Given** three processes with replication factor 3, **When** a MongoDB write asks `w:"majority"`, **Then** the reported effective `w` is 2. `w:3` returns `NotEnoughReplicas`. `w:2` with two replicas dead returns the quorum error.
5. **Given** an S3 or WebDAV response, **When** the requested level was `ONE` but three durable acknowledgements answered, **Then** the response reports the applied level and the counted acknowledgements, never merely the parsed option.
6. **Given** two coordinators running a Cassandra `INSERT ... IF NOT EXISTS` for the same key concurrently, **When** both commits complete, **Then** exactly one reports applied and the other reports a named conflict, and neither result depends on a local read-modify-write gate.

---

### User Story 3 — Definitions and placement are visible cluster-wide before the first write (Priority: P2)

An operator creates a container on one process. A second process can describe it and read rows from it. Killing the process that created it does not make the container unknown on a survivor. The container's replica list is committed at creation, so the first write already has a real placement and a real generation; no write invents a placement row from a hardcoded identity.

**Why this priority**: A survivor that holds replicated bytes but not the container definition returns `NotFound`, which makes the durability guarantee unreachable in practice.

**Independent Test**: Process test: create a container on A, wait until B reports the definition, write, `SIGKILL` A, read the definition and the row on B. Separate assertion: with no committed placement, a commit returns `PlacementUnsatisfiable` and writes no fallback row.

**Acceptance Scenarios**:

1. **Given** three processes, **When** a container is created on A and B reports the committed definition, **Then** `SIGKILL` of A still leaves B able to describe the container and read rows written through it.
2. **Given** a newly created container, **When** the first write commits, **Then** the replica list and placement generation were already committed at creation time; the commit pins that generation.
3. **Given** a container identity with no committed placement row, **When** a commit or point read runs, **Then** the result is `PlacementUnsatisfiable` and no placement row is fabricated from a namespace or container default.
4. **Given** a placement generation change while a commit is in flight, **When** that commit finishes, **Then** it fails with `placement_generation_changed` and does not mix acknowledgements from two generations.

---

### User Story 4 — Acknowledged data restores onto a fresh data directory (Priority: P2)

An operator takes a backup of a container's acknowledged writes and restores it into a new process with a new empty data directory. The restored process reads the acknowledged values. Restore is one entry point that consumes the same committed format the write path produced, not a second, purely local format.

**Why this priority**: Durability that cannot be restored is not durability, and two write formats mean one of them is untested.

**Independent Test**: Process test: write at `TWO` through Redis, PostgreSQL, and S3, snapshot, start a new process on a new data directory, restore, read.

**Acceptance Scenarios**:

1. **Given** acknowledged writes from at least three protocol surfaces, **When** a backup is restored into a new process with a new data directory, **Then** every acknowledged value is readable and no unacknowledged value is claimed.
2. **Given** a restore, **When** it runs, **Then** it replays the same committed record format the write path appended; the local-only append path does not produce a second, incompatible format.

---

### User Story 5 — Quorum failures and replication lag are observable (Priority: P3)

An operator can tell from metrics that quorum is failing and by how much replicas trail. Product tests can assert that no uncommitted catalog write happened in a live process.

**Why this priority**: Without a counter, a regression that reintroduces a local acknowledgement is invisible until a kill test.

**Independent Test**: Process test that kills two of three replicas and asserts the quorum-failure counter with its level label; a test that asserts the uncommitted-put counter is zero across the protocol matrix.

**Acceptance Scenarios**:

1. **Given** three processes with two replicas killed, **When** writes at `TWO` fail, **Then** a quorum-failure counter labelled by level increases and the failure names the misses.
2. **Given** a live process serving the protocol matrix, **When** the test ends, **Then** the uncommitted catalog put counter is zero.
3. **Given** a lagging replica, **When** it is inspected, **Then** replication lag is reported as a difference between the applied HLC and the greatest known HLC.

---

### Edge Cases

- A protocol that cannot carry an idempotency token documents that its retries are new operations and refuses the construct that would carry a token (MongoDB `lsid`/`txnNumber`). It does not silently accept and ignore a token, and it does not refuse ordinary writes for lack of one.
- An idempotency record is the current committed version's token; there is no token-history store. While that version is the key's current version, the token replays its original acknowledgement. Once another committed write has superseded the key, the token is no longer recognized: the retry is a new operation with a new `op_id` and a newer HLC under standard last-writer-wins, and it can therefore overwrite the newer value. That is a documented limitation of this delivery, not a replay.
- Scans and range reads may be served locally and may return a stale value. A point read at a requested level may not. The limitation is documented where the protocol exposes a scan.
- Two coordinators writing the same key concurrently both reach quorum. The greater HLC wins; the loser's bytes may exist on a replica that answered first and are repaired by a later `QUORUM` read without minting a newer stamp.
- Two coordinators appending to the same mutable collection key, where the mutation does not reach the key's lease holder, collide at whole-key last-writer-wins and keep one append. Key-level leadership is the shipped rule (FR-026): the lease is committed and checked on the commit path, and a non-leader refuses the mutation by name rather than forwarding it or committing it locally. Whole-key last-writer-wins is the documented interim, its result carries the interim marker, and the lost append MUST NOT be reported as durably committed.
- A memory-mode container: a requested level is resolved over its own memory replicas, never over a persistent quorum, and the result is reported as not crash-durable. A memory-mode container among persistent replicas never contributes an acknowledgement toward a persistent quorum, and a mixed replica set reports durable and non-durable acknowledgements separately.
- A multi-row PostgreSQL `INSERT`/`UPDATE` commits per row and acknowledges after all rows. It does not add cross-row atomicity; a failure on row N returns the partial result and a named error.
- Old data written by the previous local-only path stays readable. The documented old on-disk value decodes as the corresponding canonical value; a Redis raw string decodes as the `Bytes` entry. There is no in-place format rewrite and no silent drop.
- A write to a container whose definition is not yet committed on the accepting node is refused by name; it is not accepted and applied locally.
- A conditional write whose expected version is already superseded returns a named conflict; it does not apply and does not fall back to an unconditional write.
- A `LOCAL_ONE` read in a follower domain may be served from the local applied replica and may be stale. A stronger level forwards to the source domain (`012`). Level arithmetic is over the committed replica view, so `QUORUM` against a single pinned in-domain replica is satisfied by that replica's local apply and is reported as the applied level.
- A lost client response after a quorum commit is not a rollback. The retry either replays the same acknowledgement (same token) or writes a newer version (new token / new operation).
- A commit whose local apply is the only durable acknowledgement on a single-replica container is a legitimate `ONE`; it still goes through the commit primitive and still writes the version log.

## Constitution-Informed Constraints *(mandatory for planning)*

Planning MUST verify these; violations need Complexity Tracking or the change does not proceed.

- **CC-001 — One asynchronous request path (Principle II).** The commit API is asynchronous. Database request work and peer dials MUST NOT run on a worker thread, inside the catalog lock, or inside a synchronous durable hook. A synchronous entry point performs no persistent write in a production process and returns `commit_requires_async` instead of writing locally; only non-persistent definition-cache writes use the synchronous path. Fsync still runs on the dedicated blocking pool.
- **CC-002 — Raft metadata, leaderless data (Principle XII).** Container definitions, drops, and per-container replica lists are committed cluster metadata in `GroupId::Cluster`. Client bytes are never a Raft payload. Any replica in the source `quorum_domain` may coordinate a commit; no second consensus implementation appears for data.
- **CC-003 — Durable ack means WAL made durable (Principles II and VIII, `013`).** A counted acknowledgement for a persistent or hybrid container waits for the durability contract. Memory-mode acknowledgements never count toward a persistent quorum and are never described as crash-durable. There is no downgrade of a requested level.
- **CC-004 — Quorum against the replica list (Principles VI, VII, VIII).** Every node can coordinate. Levels are `QuorumLevel` values against the committed per-container replica list and the pinned generation, never against process count, voter count, or a protocol constant. `planet` stays a placement label and is not a `quorum_domain`.
- **CC-005 — Protocols keep their ports and their refusals (Principle V, architectural contracts).** The six surfaces keep their listeners and shared handlers. The commit unit is the datatype's canonical encoded value; a protocol adapter must not become a second type system or invent a parallel value format. Documented refusals stay refusals.
- **CC-006 — Namespaces and authority (Principle IX, XIII).** A commit is namespace-scoped. Container definitions are authorized operations. This feature adds no tenancy store, no verb, and no billing path.
- **CC-007 — Observability contract (Principle X).** Quorum failure, uncommitted put, and lag series are added without renaming or dropping required series. `/metrics` stays the unauthenticated admin scrape.
- **CC-008 — Restore is part of durability (Principle XII).** On start, definitions and options are restored always, durable content from media through WAL replay, and memory-mode content stays volatile.

## Requirements *(mandatory)*

### Functional Requirements

**One commit path**

- **FR-001**: Every persistent or hybrid write acknowledged to a client, from any supported protocol and any datatype, MUST pass through one shared commit primitive. A handler MUST NOT send a client success reply for a write that did not return success from that primitive. There MUST be exactly one production acknowledgement path; a protocol-private acknowledgement path is a defect, not an optimization.
- **FR-002**: The commit MUST precede the local in-memory projection. The process-wide row projection is updated only from a returned committed version; the client success reply is emitted only after the commit returns success.
- **FR-003**: The commit API MUST be asynchronous end to end. The synchronous catalog durable-put hook and the synchronous query execution entry point MUST NOT perform a persistent write in a production process: every synchronous persistent write attempt MUST return the named error `commit_requires_async` rather than append locally or block a worker. Only non-persistent definition-cache writes MAY run through the synchronous path. That refusal is the loud detection mechanism for a missed call site, and every duplicate-capable synchronous caller MUST move to the async commit.
- **FR-004**: The commit unit MUST be the datatype's canonical encoded value, not raw protocol bytes. It MUST carry the byte key, a single `op_id`, the HLC stamp, the tombstone bit, the storage mode, the `quorum_domain`, and the pinned placement generation. A protocol that stores a different local encoding than it replicates is a defect (for Redis, the encoded entry is the unit, not the client string).
- **FR-005**: The commit primitive MUST return a committed result containing the container identity, key, committed version, counted durable acknowledgements, and required acknowledgements. A handler MUST use that result, not its own count, to build the reply.
- **FR-006**: `op_id` MUST be allocated once per client operation and reused for every replica retry of that operation, including a retry after a lost replica acknowledgement. HLC order and apply rules remain those of `028` FR-019 and FR-020: same `op_id` and same body is success with no append; same `op_id` and different body is `op_id_conflict`; a lesser or equal version with a different `op_id` succeeds with no append.

**Idempotency and conditional write**

- **FR-007**: A commit request MUST accept an optional client idempotency token. The idempotency record is the current committed version's token; this delivery adds no token-history store. While that version is the key's current version, the same token with the same encoded bytes MUST replay the original acknowledgement with the original `op_id` and MUST NOT append a second version, and the same token with different bytes MUST return `idempotency_conflict` and MUST leave the stored bytes unchanged. Once another committed write has superseded the key, the token is no longer recognized: the retry MUST be applied as a new operation with a new `op_id` and a newer HLC, and may overwrite the newer value.
- **FR-008**: A protocol surface MAY expose the idempotency token where the wire can carry it: S3 and WebDAV through `X-SpaceStorage-Idempotency-Key`, PostgreSQL through a session-local setting, Cassandra through a request header outside the LWT path, Redis through a session-local `IDEMPOTENCY` command that sets the token for subsequent writes on that connection, leaving every MUST verb's grammar unchanged. Where the protocol cannot express a token (MongoDB `lsid`/`txnNumber` in this delivery), the surface MUST document that idempotent retry is unavailable and MUST refuse the construct that would carry a token instead of silently ignoring it. Without a token, an ordinary write is still accepted; only its retry is a new operation.
- **FR-009**: A commit request MUST accept an optional expected version. The commit applies only when the current committed version of the key equals it; otherwise it returns a named conflict and leaves the stored bytes unchanged. Conditional protocol semantics (Cassandra LWT, Redis `NX`/`XX`) MUST be expressed as this compare in the commit, not as a local read-then-write gate. In this delivery the compare is wired only for those two native conditional wires; S3 and WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, and PostgreSQL conditional forms keep their current behaviour and are refused by name where they would need a compare.

**Definitions and placement**

- **FR-010**: Container create and drop, and each container's replica list with its replication factor, MUST be committed cluster metadata in the cluster Raft group. They MUST be available on a node before that node's first data write to the container. A survivor MUST be able to describe a container and serve reads of its rows after the creating process is `SIGKILL`ed.
- **FR-011**: The initial replica list MUST be committed when the container is created, not on first write. Replica pinning MUST read only committed placement. The first-write fallback that fabricates a placement row with a hardcoded namespace and container identity MUST be removed. A missing placement row MUST return `PlacementUnsatisfiable`.
- **FR-012**: A container definition cache on local disk MAY remain as a fast-start aid, but it MUST NOT be the authority. A definition present only in the local cache and not in committed cluster metadata MUST NOT be treated as created.

**Read levels and honest reporting**

- **FR-013**: A point read MAY request a read level. A requested level MUST be satisfied by real acknowledgements from the committed replica list or fail with a named error naming the misses. It MUST NOT be satisfied by serving local bytes while reporting the requested level. Level arithmetic is over the committed replica view: `QUORUM` against one pinned in-domain replica is satisfied by that replica's local apply, is reported as the applied level, and requires no peer dial. For a persistent or hybrid container, level counts are computed over the pinned in-domain replica count, durable plus memory; a level is satisfiable only when its required count does not exceed the durable-eligible count, and a memory replica never satisfies a durable count. A memory-mode container resolves a requested level over its memory replicas as FR-017 states and never reports that level as durable.
- **FR-014**: Scans and range reads MAY be served locally and are documented as possibly stale. The documentation MUST state the limitation per protocol surface; a scan MUST NOT claim a read level it did not satisfy.
- **FR-015**: The applied level and acknowledgement counts reported to a client MUST reflect what the commit or read actually counted. This covers `X-SpaceStorage-Applied-Quorum` for S3 and WebDAV, `writeConcern`/`effective w` for MongoDB, and Cassandra consistency reporting. A compiled-in live-replica constant MUST NOT be the basis of a reported level. A mixed replica set MUST report durable and non-durable acknowledgements separately.
- **FR-016**: A quorum failure MUST be a named protocol error stating the level, the counted acknowledgements, and the peers that did not answer. No request may silently downgrade, retry at a lower level, or return stale bytes as success.

**Storage modes**

- **FR-017**: A memory-mode container MUST NOT wait for a persistent quorum and MUST NOT be claimed crash-durable. A requested level on a memory-mode container is resolved over its own memory replicas and the result is reported as not crash-durable. Its acknowledgements MUST NOT count toward a persistent quorum. A memory replica inside an otherwise persistent container counts zero toward the required durable acknowledgements, and its acknowledgements are reported separately from the durable ones. An `ALL` requirement on a mixed persistent set that contains a memory replica is therefore unsatisfiable when the durable-eligible count is below the required count — required 3 with durable-eligible 2 is refused, not satisfied by counting the memory acknowledgement. A mixed replica set MUST report which acknowledgements were durable.

**Handlers, background writers, and engines**

- **FR-018**: The six protocol surfaces in this delivery — Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, MongoDB — MUST acknowledge persistent writes only after the commit returns. Redis MUST route every encoded-entry writer through the commit, not only `SET` and `DEL`. No handler keeps a private durable hook, fan-out, or in-process replica set.
- **FR-019**: Background and batch writers (ingest, syslog, job driver, dual-write) MUST use the commit primitive for acknowledged writes. A row materialization path used for hydration or replay MUST be explicitly marked non-acknowledging and MUST NOT be reachable from a live request. A dual-write MUST commit the target before projecting the source.
- **FR-020**: ClickHouse, OpenSearch, vector, and timeseries keep their own engines in this delivery. The commit contract MUST be mountable under them without changing its request or result shape. They are not acceptance surfaces for this feature.

**Migration, restore, and anti-regression**

- **FR-021**: Data written by the previous local-only path MUST remain readable after the change, under a documented format. The migration MUST be a read-time interpretation, not an in-place rewrite: old values decode into the canonical unit, and no acknowledged old row is dropped. Durable files keep their format version and a node refuses an unknown major version.
- **FR-022**: Restore MUST consume the same committed record format the write path produced, and MUST place acknowledged content onto a fresh data directory. Replaying a WAL into the version log and content store is the single restore entry; a second, purely local append format MUST NOT remain as a production writer.
- **FR-023**: A live production process MUST refuse an uncommitted catalog put with the named error `commit_requires_async`. The refusal MUST be active in production configuration and the process MUST record an observable counter for attempted uncommitted puts, which MUST be zero in the acceptance matrix.
- **FR-024**: The system MUST expose, at minimum: a counter of uncommitted catalog put attempts, a quorum-failure counter labelled by level, replication lag as a difference between the applied HLC and the greatest known HLC, and existing fsync timing. Metric names follow Prometheus conventions and MUST NOT rename or drop series required by the observability contract.
- **FR-025**: A protocol surface whose write path is not converted in this delivery MUST keep its current acknowledgement behaviour explicit and documented as not quorum-backed; it MUST NOT report a quorum level it did not apply. In this delivery that set is empty for the six surfaces and limited to the explicitly deferred engines.
- **FR-026**: Mutable collection values (list, hash, sorted set, stream, bitmap, HLL) MUST be mutated only by the node holding key-level leadership for that key, obtained from the control plane. The committed key lease, the read of that lease on the commit path, and the non-leader refusal ship in this delivery. Forwarding a mutation to the lease holder's address is deferred; until it ships, a non-leader MUST refuse the mutation by name and MUST NOT forward it or commit it locally under the same key. A mutation for a mutable-type container MUST carry that lease term or be refused. Key-level leadership is committed cluster metadata, not a per-replica opinion. Until forwarding is live, whole-key last-writer-wins remains the interim rule for mutations that do reach the holder; that interim MUST be documented as lossy for concurrent writers, and a result committed under the interim rule MUST carry an interim marker that reporting surfaces render, so a lost append is never reported as durably committed.

### Key Entities

- **Commit request**: Namespace, container name, byte key, mutation (put of the canonical encoded value or delete), optional requested level, optional idempotency token, optional expected version, and, for a mutable-type container, the key-lease term. A commit for a mutable-type key without a valid key lease is refused by name and is never committed locally; forwarding it to the lease holder is not part of this delivery.
- **Committed version**: Container identity, byte key, `op_id`, HLC stamp, tombstone bit, encoded value, storage mode, domain, placement generation, counted durable acknowledgements, required acknowledgements.
- **Replica view**: The committed pinned replica targets for a container, the pinned replica count in the source `quorum_domain`, the durable-eligible and memory (non-durable) counts within that pin, and the placement generation. For a persistent or hybrid container, a requested level's required count is computed over the pinned in-domain count and is satisfiable only when that required count does not exceed the durable-eligible count. The single source of truth for level arithmetic and for what a response may report.
- **Container definition record**: Namespace, name, container identity, type/model, storage mode, schema, multi-active flag, encryption scope. Committed cluster metadata; the local cache is a projection.
- **Placement record**: Container identity, namespace and container names, `quorum_domain`, replication factor, replica identities, generation. Committed at container creation and changed only by committed operations.
- **Idempotency record**: The current committed version's token, scoped to a container and key, together with the encoded bytes it acknowledged and the original `op_id`/HLC. It is recognized only while that version remains the key's current version; there is no token history.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A process test parameterized over Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB writes at `TWO`, `SIGKILL`s the accepting process, and reads the same bytes at `QUORUM` on a survivor through the same protocol, before and after the killed process restarts.
- **SC-002**: With two of three replicas dead, a `TWO` write returns a named quorum error and no success reply; with one of three alive, a requested `QUORUM` point read returns a named error instead of local bytes.
- **SC-003**: While no newer version of the key exists, a retry with the same idempotency token and the same bytes returns the original `op_id` and does not increase the version count for the key; the same token with different bytes returns `idempotency_conflict` and leaves the stored bytes unchanged. After another committed write supersedes the key, the token is not recognized and the retry is a new operation.
- **SC-004**: On three processes with replication factor 3, MongoDB `majority` reports effective `w: 2`, `w: 3` returns `NotEnoughReplicas`, and `w: 2` with two dead returns the quorum error; S3 and WebDAV `Applied-Quorum` equals the counted acknowledgements.
- **SC-005**: A container created on one process is described and read on a survivor after that process is `SIGKILL`ed; a commit with no committed placement returns `PlacementUnsatisfiable` and writes no fallback row.
- **SC-006**: Acknowledged writes from at least three protocol surfaces restore onto a fresh process with a new data directory and are readable, with no unacknowledged value claimed.
- **SC-007**: The uncommitted catalog put counter is zero across the acceptance matrix, and every synchronous persistent write through the synchronous entry point returns `commit_requires_async` without touching a durable hook.
- **SC-008**: `cargo test -p spacestorage-conformance` and the `complete-product` conformance profile are green (the stale `os_regression_fence_suites_are_unchanged` pin for `ts_matrix_audit.rs` is repaired to the committed suite bytes as a gate repair, not a behaviour change), and the first-binary profile and `CLIENT_RELEASE` behaviour are unchanged.
- **SC-009**: Items in [What stays deferred](#what-stays-deferred) remain deferred when SC-001–SC-008 are green; closed ledgers `007` and `009` stay closed.

## What this delivery ships

- One commit primitive used by every acknowledged persistent write from Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB.
- A committed canonical value, not raw protocol bytes, with one `op_id` per client operation, HLC, tombstone, storage mode, domain, and placement generation.
- Key-level leadership from the control plane as the rule for mutating whole-key mutable collection values: the committed key lease, the commit-path lease check, the non-leader refusal, and an interim marker on results committed under whole-key last-writer-wins; forwarding to the lease holder is deferred.
- Container definitions and per-container replica lists as committed cluster metadata, with no first-write placement fabrication.
- Client idempotency where the wire can carry it, a documented no-token limitation where it cannot, and `expected`-version compare for Cassandra LWT and Redis `NX`/`XX`; S3/WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, and PostgreSQL conditional forms are refused by name.
- Honest applied-level reporting; requested levels are met or refused by name.
- A loud production refusal of uncommitted catalog writes, a zero counter in process tests, and metrics for quorum failure and replication lag.
- Restore of acknowledged writes onto a fresh data directory through the same committed format.

## What stays deferred

Record these as still deferred. Do not move them to implemented when `030` goes green.

- Downgrading a requested quorum level, and any "best effort" read that reports the requested level.
- An idempotency token history that survives supersession. Until it exists, a retry that arrives after an intervening committed write is a new operation and can overwrite the newer value.
- Conditional writes beyond the two native wires: S3 and WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, and PostgreSQL conditional forms keep their current behaviour and stay refused by name where they would need an `expected`-version compare.
- Element-granular commit keys for mutable collections, and key-lease forwarding/routing. The committed lease, the commit-path lease check, the non-leader refusal, and the interim marker ship in this delivery; only forwarding a mutation to the lease holder's address remains deferred, and whole-key last-writer-wins stays the documented, lossy interim until it ships.
- Tombstone compaction, including the HLC retention window for maximum replica lag.
- Background anti-entropy beyond repair attached to a `QUORUM` read; hinted handoff; cross-domain followers and promote; anti-affinity placement.
- ClickHouse, OpenSearch, vector, and timeseries on the commit primitive. Their internal WAL, token ring, and in-process fan-out remain their own until a later slice mounts the contract.
- Multi-process orchestration from one command; auto-bootstrap of `ControlPlane` on every membership start.
- Billing and invoicing; OTLP, Kafka, and syslog export; durable audit log on the local WAL; optional `/metrics` authentication; browser coverage of `/ui`.
- MongoDB transactions, change streams, and server sessions; PostgreSQL `SERIALIZABLE`; S3 lifecycle; Redis RESP3; ClickHouse `system.grants` and `KILL QUERY`; OpenSearch scripts and multi-shard create.
- Stock ClickHouse and OpenSearch parity, native compression, and differential test matrices.
- A five-process or larger proof. Three-process proofs remain the acceptance size for this feature.

## Assumptions

- `028` and `029` milestones are the baseline. This feature does not weaken `028` invariants: admit-before-vote, odd voter sets, `replica_drain_required`, HLC/tombstone/`op_id` rules, durable write quorum, `placement_generation_changed`.
- Existing WAL, version-log, and content-store formats keep their major versions. The committed unit reuses `StorageEngine::commit_version` and the version log; compatibility is a read-time interpretation of the old value format, not a new file format.
- The first-binary profile and `CLIENT_RELEASE` do not change. The new path is active under the complete-product configuration; a single-process `ONE` write still commits through the primitive and performs one local fsync without dialing.
- In a production process the synchronous catalog durable-put hook performs no persistent write and returns `commit_requires_async`; only the non-persistent definition cache uses the synchronous path. The asynchronous commit performs the single local fsync for `ONE`.
- Background jobs and ingest adopt the commit path in this delivery only where they acknowledge a write; their scheduler semantics are unchanged.
- Scans, range reads, and secondary indexes may serve local, possibly stale data; only point reads honour a requested level.
- Idempotency is effective only while the acknowledged version remains the key's current version; there is no token-history store. A token that has been superseded by an intervening committed write is treated as a new operation with a new `op_id` and a newer HLC, so a late retry can overwrite that newer value under last-writer-wins. This limitation is deliberate for this delivery.
- `LOCAL_*` continues to name the coordinator's `quorum_domain`. `EACH_QUORUM` on an asynchronous remote stays refused.
- The seven documented protocol refusals stay refusals; converting one is a separate capability, not a side effect of this feature.
- Process tests spawn independent daemons with distinct data directories and ports. Handler unit tests, `PeerRaftRegistry`, `ClusterLab`, and fixed triples are harnesses, not acceptance.
- Exact test names, the commit crate's module layout, and CLI or admin command names are decided in `/speckit-plan`, not fixed here.
