# Feature Specification: Operational N-Node Cluster

**Feature Branch**: `028-operational-cluster`

**Created**: 2026-12-12

**Status**: Draft

**Input**: First delivery is a three-process proof of an N-node cluster: Raft metadata with an odd voter set of any size, leaderless replication whose replica count and quorum are independent of cluster size, and read, idempotency, and tombstone rules that keep a successful quorum write readable after a node dies. Five-node operation, rebalance, and the rest of the audit stay on the roadmap.

## Scope Note

This feature makes a releasable cluster whose acceptance suite runs three `spacestoraged` processes. The implementation is an N-node design. Three is the size of the proof, not a constant in membership, placement, or quorum.

Raft owns membership, namespaces, and the other cluster catalogs. Client bytes stay on the leaderless replication path in Constitution XII: any replica in the source `quorum_domain` may accept a write, the coordinator waits for durable acks, and a follower domain does not acknowledge from its own WAL. Nothing in this delivery is accepted because an in-process lab passed. Process tests spawn `CARGO_BIN_EXE_spacestoraged` with distinct data directories and ports.

Closed ledgers `007` and `009` stay closed. Deferred rows in `docs/milestones/009-full-product.md` are not checked off by this feature. Deliberate non-goals (invoicing, stock-client parity, multi-process orchestration from one command) are not built here.

**Builds on**

- Join secret, pending join, and `CLUSTER_ADMIN` admit — `011`
- Internode time, `quorum_domain`, and HLC — `012`
- Placement, replica sets, and quorum levels — `004`
- Durable WAL, fsync on a blocking pool, torn-tail replay — `013`
- Protocol ports and default write `TWO` / read `ONE` — `015`, `016`

**Delivers**

- **N-node architecture.** Cluster growth is join and admit. Raft voters and data replicas are independent sets. Voter count is any odd size. Replication factor and `QuorumLevel` are computed against the container's replica list.
- **Milestone 1 — daemon Raft.** Peered transport, openraft log reload, joint voter changes of any odd size, and a three-process metadata kill test. It includes the admit-before-vote assertion and the unit tests for voter sets of 1, 3, and 5 and for a joint 3-to-5 proposal. It does not boot five processes.
- **Milestone 2 — leaderless durable quorum.** One coordinator for Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB: HLC order, idempotent apply, tombstones, quorum reads, and repair that cannot overwrite a newer version. It includes the three-process read-after-kill, stale `ONE`, lost-ack, and overlapping-write tests, plus the single-process torn WAL and the clock-floor restart. It does not cover ClickHouse, OpenSearch, vector, or timeseries.
- **Milestone 3 — CLI and admin sessions.** The listed CLI commands call the node. L0, legal hold, CDC, and composition persist on the cluster Raft log. Admin sessions are HMAC tokens any living process can validate. Billing remains a calculator. Replica removal stays a refusal.

A milestone is done only when its process tests pass. Unit tests of clocks, apply, and membership predicates are necessary and are not substitutes for the process tests.

**Out of scope** (recorded under [What stays deferred](#what-stays-deferred); do not move these to implemented when `028` goes green)

- Five-process or larger boot, live 3-to-5 voter proof, rebalance, and replica drain.
- Protocol idempotency tokens, tombstone compaction, extra Raft groups, background anti-entropy.
- The rest of the `009` audit: invoicing, ClickHouse and OpenSearch across processes, vector and timeseries fan-out, backup restore, OTLP and log sinks, durable audit, `/metrics` authentication, browser coverage of `/ui`, cross-domain followers, auto-bootstrap on every membership start, and one command that starts several OS processes.

## User Scenarios & Testing *(mandatory)*

### User Story 1 — Metadata survives leader loss on a live three-process cluster (Priority: P1)

An operator bootstraps one `spacestoraged`, admits two joiners without restarting the bootstrap process, and then commits a voter set of those three identities. Creating a namespace on the leader, killing the leader, and reading the namespace from a survivor succeeds. Restarting the killed process reloads `openraft_log.json` and still serves that namespace. Admit alone does not make a node a voter.

**Why this priority**: Cluster metadata is the controller. A write that exists only on the leader is not a cluster.

**Independent Test**: `cargo test -p spacestoraged --test operational_cluster_raft` — `three_process_namespace_survives_leader_sigkill`.

**Acceptance Scenarios**:

1. **Given** a bootstrap process and two joiners admitted over the `011` join path, **When** the bootstrap process has not restarted, **Then** both joiners are ready members and the committed voters are still the bootstrap singleton.
   **Status**: Implemented by `crates/spacestoraged/tests/operational_cluster_raft.rs` (`three_process_namespace_survives_leader_sigkill`).
2. **Given** those three admitted members, **When** an admin commits a voter-set change naming all three, **Then** the committed voters are `{A,B,C}`.
   **Status**: Implemented by the same test (`set_voters` after both `admit_member` calls).
3. **Given** a namespace created on the leader, **When** that leader is `SIGKILL`ed, **Then** a survivor returns the namespace. **When** the killed process restarts, **Then** it loads `openraft_log.json`, serves the namespace, and its commit index is at least the index of that create. The voter set is unchanged by the kill.
   **Status**: Implemented for namespace survival, log reload, and commit index by the same test. The voter-set-unchanged assertion is still open.
4. **Given** proposed voter sets of size 1, 3, and 5, and a proposal of size 4, **When** membership validation runs with no extra processes, **Then** sizes 1, 3, and 5 are accepted with majorities 1, 2, and 3, and size 4 is rejected. Production membership uses an explicit odd set (`SetVoters`), not `ExpandToThree`.
   **Status**: Implemented by `set_voters_odd_sizes_and_rejections` in `crates/controlplane/src/membership.rs`. Daemon admit keeps existing voter flags (`crates/membership/src/view.rs` `recompute_voters`); the admin voter change is `MembershipOp::SetVoters`.

---

### User Story 2 — Voter count and replication factor stay independent (Priority: P1)

An operator grows the cluster by admitting storage members. Metadata majority stays on a small odd voter set (default 3, optional 5). A container's replica list length is its replication factor. Write and read quorum are `QuorumLevel` values against that list. Adding a host does not change either set until an explicit committed change. Removing a replica is refused until a drain exists. Replacing or growing voters uses one joint change whose old and new majorities both overlap the joint set.

**Why this priority**: Hardcoded three-node membership would make the three-process proof a product limit.

**Independent Test**: Unit tests with no extra processes for voter sizes, joint 3-to-5 predicates, and replica-set superset versus removal. The three-process suite is the live proof of admit-then-vote. A five-process boot is not part of this delivery.

**Acceptance Scenarios**:

1. **Given** admitted members and a committed singleton voter set, **When** two further members are admitted, **Then** they are data members and Raft learners, and the voter set is still the singleton until a voter-set change names them.
   **Status**: Implemented by `operational_cluster_raft.rs` (voters asserted after join and again after `AdmitMember`, before `SetVoters`).
2. **Given** a replica-set change that only adds members, **When** it is proposed, **Then** it is accepted because every previous replica remains. **Given** a change that drops or replaces a member, **When** it is proposed, **Then** the result is `replica_drain_required`.
   **Status**: Implemented by `replica_set_drop_returns_replica_drain_required` in `crates/controlplane/src/membership.rs`.
3. **Given** a joint proposal from 3 voters to 5 whose old and new majorities overlap the joint set, **When** it is checked, **Then** it is accepted. An even set, a non-member, and a replacement whose old and new sets are disjoint are rejected.
   **Status**: Implemented by `joint_three_to_five_requires_overlap` in `crates/controlplane/src/membership.rs`. The live 3-to-5 process boot stays deferred.
4. **Given** one process, **Then** the default topology is one voter, replication factor 1, write `ONE`, read `ONE`. **Given** three processes in the first-delivery proof, **Then** the defaults are three voters, replication factor 3, write `TWO`, read `ONE`, and `QUORUM` on three replicas is 2. Larger clusters keep 3 voters unless the operator asks for 5; further hosts are storage members and Raft learners; a container stays at its configured replication factor, default 3.

---

### User Story 3 — A successful quorum write stays readable after one node dies (Priority: P1)

A client writes a persistent key through Redis (and the same coordinator serves PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB). The coordinator pins the replica list and placement generation, fsyncs through DriveWal on the blocking pool, and returns success only after the required durable acks. Killing the coordinator leaves a `QUORUM` read on a survivor returning that value. A `ONE` read may still see a stale replica; a `QUORUM` read repairs that replica without minting a newer stamp. A lost ack fails the client response. The same `op_id` applied twice does not append. A higher HLC wins between concurrent puts and between a put and a tombstone. A torn DriveWal tail is absent after restart.

**Why this priority**: Metadata quorum does not make client bytes durable. Constitution VIII and XII require a durable data quorum that is not Raft.

**Independent Test**: Three-process Redis `SET` at write `TWO`, `SIGKILL` the coordinator, `QUORUM` `GET` on a survivor; stale `ONE` versus `QUORUM`; forced second-ack failure; overlapping writes; tombstone replay; single-process `ONE` with no dial; clock-floor restart; DriveWal `sync_all` failpoint torn tail. ClickHouse, OpenSearch, vector, and timeseries are outside this story.

**Acceptance Scenarios**:

1. **Given** one process and `write_quorum ONE`, **When** a persistent Redis `SET` commits, **Then** it fsyncs locally, does not dial, and survives restart. A memory-mode key does not survive restart.
2. **Given** three processes, replication factor 3, and write `TWO`, **When** `SET` succeeds and the coordinator is `SIGKILL`ed, **Then** `QUORUM` `GET` on a survivor returns the value, and after the coordinator restarts `QUORUM` `GET` there returns it too.
3. **Given** one process left and write `TWO`, **When** `SET` runs, **Then** it fails, the client is not told success, and a failed `SET` of a new key does not become a successful ack. A following `SET` at `ONE` does succeed.
4. **Given** a second durable ack that never arrives, **When** Redis waits for write `TWO`, **Then** Redis returns an error. There is no silent downgrade to `ONE`.
5. **Given** write `TWO` whose counted acks are from A and B, **When** `GET` at `ONE` is pinned to C, **Then** it returns the previous version. **When** `GET` at `QUORUM` runs, **Then** it returns the new version, then repairs C by reusing the winning `op_id` and HLC. A later `GET` at `ONE` on C returns the new version, and the repair does not append a second logical version.
6. **Given** two overlapping `SET`s of different values that both reach `TWO`, **When** a `QUORUM` read runs, **Then** it returns the stamp that compares greater (physical, then logical, then `node_id`). After all three processes restart, the read still returns that value.
7. **Given** a `DELETE` with a higher HLC, **When** all three processes restart, **Then** `GET` does not return the old value. A delayed put carrying the pre-delete HLC does not bring it back.
8. **Given** the same `ReplicationPut` delivered twice, a process restart, and a third delivery, **Then** the WAL still has one record for that `op_id`. A second delivery of an older `op_id` after a newer version has been folded does not change the catalog.
9. **Given** stored version v3, **When** a repair carrying v2's `op_id` and HLC is applied, **Then** the stored version stays v3 and the WAL does not gain a v2 record. Applying the winning `op_id` twice appends nothing on the second call.
10. **Given** a Redis client that loses the connection after the server has quorum and then `SET`s a different value, **When** a `QUORUM` read runs, **Then** it observes the new value. The first `op_id` is not reused.
11. **Given** one process and a failpoint inside DriveWal `sync_all`, **When** the process is `SIGKILL`ed and restarted, **Then** an acknowledged prefix is readable and a torn tail is absent.
12. **Given** a wall clock that moves backwards, or `logical` at `u32::MAX`, **When** `tick` runs, **Then** the next stamp still compares greater. `observe` of a peer stamp, then `tick`, compares greater than that peer. A stamp from another domain does not compare.
13. **Given** a persistent key fsynced and the process `SIGKILL`ed, **When** it restarts with a clock file older than the WAL, **Then** the next `SET` survives, a local or `QUORUM` read returns the new value, and the restarted stamp compares greater than the stamp stored in the WAL.

---

### User Story 4 — CLI and admin sessions follow the cluster (Priority: P2)

An operator runs `raft-status`, `controllers`, `l0`, `legal`, `cdc`, `composition`, `billing`, and `kms` against a node. Each command performs the HTTP call and exits non-zero when the node is down or returns an error. `controllers` submits a voter-set change of any odd size. L0, legal hold, CDC, and composition created through the CLI survive leader `SIGKILL`. A session minted on the leader still authorizes a survivor. Billing stays a calculator. KMS status does not open a Vault conversation. `/metrics` stays unauthenticated.

**Why this priority**: Operators cannot treat a cluster as real while the CLI prints a URL and sessions die with the process that minted them.

**Independent Test**: Point each command at a closed port and at a live daemon. Create an L0 or legal-hold record, `SIGKILL` the leader, read it from a survivor. Mint a session on the leader and use it on a survivor after the kill.

**Acceptance Scenarios**:

1. **Given** a closed port, **When** `raft-status`, `controllers`, `l0`, `legal`, `cdc`, `composition`, `billing`, or `kms` runs, **Then** the process exits non-zero. **Given** a live daemon, **When** the same commands run, **Then** they perform the HTTP call.
2. **Given** three processes, **When** `controllers` submits a voter set of size 3, **Then** that set commits. The command accepts any odd size; this delivery's process proof uses size 3.
3. **Given** an L0 or legal-hold record created through the CLI, **When** the leader is `SIGKILL`ed, **Then** a survivor returns that record. CDC and composition catalogs follow the same Raft persistence.
4. **Given** an admin session minted on the leader, **When** the leader is killed, **Then** a survivor still accepts that token. Expiry and cluster-admin versus namespace-scoped checks stay as they are. The audit log stays in memory.
5. **Given** `billing`, **When** it runs, **Then** it POSTs `/v1/billing/estimate` and prints the node's JSON for the numbers the caller sends. **Given** `kms`, **When** it runs, **Then** it GETs `/v1/kms/status` and does not start a Vault conversation.
6. **Given** a replica-set removal, **When** an operator requests it, **Then** the result is `replica_drain_required`.

---

### Edge Cases

- Crash does not edit either set. A killed voter remains a voter. A killed replica remains in the replica set so a restart replays into the same identity. Removal is an explicit committed change.
- Shrinking the voter set must leave an odd size of at least 1. Replacing a voter does not move client bytes.
- A placement generation change before an op finishes fails that op with `placement_generation_changed`. The client may retry. The op does not mix acks from two generations.
- `TWO` requires 2 acks even when only one replica is alive. `QUORUM` is `len/2+1` of the pinned replica list, not of the cluster and not of the voter set.
- Memory-mode acks never count toward a persistent quorum. A single-node `ONE` write performs one local fsync and does not dial.
- Per-replica dial timeout is shorter than the client timeout. A timeout or a connection reset is a miss. The coordinator retries that replica once with the same `op_id`, HLC, and bytes. A second miss stays a miss. One replica counts once toward quorum even if it acks twice.
- Same `op_id` and a different type, key, or body is `op_id_conflict` and does not append. An incoming version that compares less than or equal to the stored version, with a different `op_id`, succeeds with no append.
- A client retry allocates a new `op_id` and a newer HLC. None of the six catalog protocols pass a client idempotency key in this delivery. A lost success response is not success; the retry does not roll a fsynced version backwards.
- A `QUORUM` read that hears fewer than a majority before the timeout fails and names the misses. It does not return the one stale answer it did receive. A failed repair does not fail the read.
- On RF 3, a successful write at `TWO` and a later read at `QUORUM` see intersecting replica sets, so the read returns that write or a newer one. Read `ONE` has no such intersection.
- Skew above `replication.max_stamp_skew` (default 500ms) marks the node degraded and does not change HLC `compare`. Writes still succeed.
- A wall-clock step backward does not decrease the stamp. If `logical` is at `u32::MAX`, the next tick bumps physical by 1 and sets logical to 0.
- Compaction that would delete a tombstone and leave the key absent is not part of this delivery. Absence would look like version zero.
- Growing voters from 3 to 5 uses the same joint rules as growing from 1 to 3. A crash during the joint step recovers to the old set or the new set. The data replica sets are not modified by the voter change. The live 3-to-5 boot is deferred.
- Auto-bootstrap of `ControlPlane` on every membership start stays deferred. Bootstrap still happens only on the first `cluster.bootstrap` path.
- `/metrics` stays unauthenticated on the admin listener.

## Constitution-Informed Constraints *(mandatory for planning)*

Planning MUST verify these; violations need Complexity Tracking or the change does not proceed.

- **CC-001 — Raft metadata, leaderless data (Principle XII).** One Raft group (`GroupId::Cluster`) owns cluster metadata. Client bytes are never a Raft payload. Any replica in the source `quorum_domain` may accept a write. The coordinator waits for durable acks. There is no second consensus implementation. `GroupId::Namespace` stays in the type system and is not written in this delivery.
- **CC-002 — Durable quorum on a blocking pool (Principles II and VIII).** DriveWal fsync runs on the dedicated blocking pool. A peer dial MUST NOT run inside the catalog lock or on a worker thread. Persistent or hybrid acks wait for the `013` durability contract. Memory-mode acks do not count toward a persistent quorum. Success is returned only after `counted_durable_acks >= required`. There is no silent downgrade.
- **CC-003 — Quorum against the replica list (Principles VI, VII, and VIII).** Every node can coordinate. Write and read levels are `QuorumLevel` against the pinned replica list. They are not computed from process count or voter count. `planet` stays a placement label. This delivery does not add anti-affinity, hinted handoff, or cross-domain followers.
- **CC-004 — Odd voter sets, explicit membership (Principles III and XII).** The product remains one process per host. Cluster scale-out is more processes, not a second daemon inside one process. `VoterSet` is a `BTreeSet` with an odd-size safety check, not a cap of three. Admit does not grant a vote. Auto-bootstrap on every start stays deferred.
- **CC-005 — Namespace and roles stay controller-owned (Principles IX and XIII).** Namespace create in the process test is a controller catalog entry. Admin sessions keep the existing expiry and cluster-admin versus namespace-scoped checks. This feature does not add a verb, a tenancy store, or invoicing. The audit log stays in memory.
- **CC-006 — Observability contract unchanged (Principle X).** `/metrics` stays the unauthenticated admin scrape. Locking it is a roadmap item, not this feature.
- **CC-007 — Protocols keep their ports (Principle V).** Redis, PostgreSQL, Cassandra, S3, WebDAV, and MongoDB keep their listeners. They share one coordinator. ClickHouse, OpenSearch, vector, and timeseries keep their own engines in this delivery. Documented protocol refusals stay refusals.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The cluster MUST grow by join and admit without a full restart. A new process uses the `011` join secret, stays pending until a `CLUSTER_ADMIN` admits it, and then learns committed metadata from the Raft leader.
- **FR-002**: Raft voters and data replicas MUST be independent. `VoterSet.majority` is `voters.len() / 2 + 1`. A voter-set change is an openraft joint membership change to an explicit odd-sized set. Admit MUST NOT make a node a voter.
- **FR-003**: Data replicas MUST be the container's replica list. Write quorum and read quorum MUST be `QuorumLevel` (`ONE`, `TWO`, `QUORUM`, `ALL`, `ACKS(n)`) computed with `required_acks(replica_list.len())`. They MUST NOT be computed from the number of processes or the number of Raft voters.
- **FR-004**: Default topology MUST be: one process → one voter, replication factor 1, write `ONE`, read `ONE`; three processes in the proof → three voters, replication factor 3, write `TWO`, read `ONE`. Larger clusters keep 3 voters unless the operator sets 5. Further hosts are admitted storage members and Raft learners. A container stays at its configured replication factor (default 3). This delivery does not rebalance.
- **FR-005**: Raft sizing guidance is part of the product rule: 3 voters tolerate one metadata failure and are the default; 5 voters tolerate two metadata failures; 7 or more is accepted when odd and is not the recommendation. Storage hosts do not need to be voters.
- **FR-006**: One Raft group (`GroupId::Cluster`) MUST own cluster-wide metadata in this delivery. Client data MUST NOT be a Raft payload. `GroupId::Namespace` stays unused for writes.
- **FR-007**: A killed voter MUST remain a voter. A killed replica MUST remain in the replica set. Removal MUST be an explicit committed change.
- **FR-008**: Voter removal and replacement MUST use the same joint change. Shrinking MUST leave an odd size of at least 1. A replica-set change that removes or replaces a member MUST return `replica_drain_required`. A replica-set change that only adds members (a superset) MUST be allowed. New members count toward quorum only after they are in the committed set.
- **FR-009**: Joint voter safety, checked before the change is proposed, MUST require an odd proposed set, every id an admitted member, and a joint configuration in which an old majority and a new majority both overlap the joint set. The admin call returns only after the new set is committed. A crash during the joint step recovers to the old set or the new set. Learners catch up the metadata log before they are promoted. The data replica sets are not modified by the voter change.
- **FR-010**: Production membership MUST NOT decide voters by `first_binary_voter_set`, `should_expand_to_three`, or `MembershipOp::ExpandToThree`. The production operation is a joint change to an explicit odd set of any size. Pair `Grow` / `Shrink` helpers MAY remain as wrappers. The process harness MUST take a list of node configs. The acceptance suite passes three. `Quorum` limited to `One` and `Two` MUST NOT be what the coordinator uses; the coordinator uses `QuorumLevel`.
- **FR-011**: `RaftGroup::open` MUST use peered Raft (`start_raft_peered_with_secret`) with the node's internode address and join secret. `BasicNode.addr` is `host:port` on the internode listener. The in-process `PeerRaftRegistry` remains the `inproc://` harness only.
- **FR-012**: Production metadata append MUST be openraft `client_write` through `PeerNetwork`. The hand-rolled `match_index` path stays in harness tests.
- **FR-013**: `MemLogStore` MUST load `openraft_log.json` and `openraft_meta.json` before `Raft::new`. If that log is empty and `RaftStore` has records, those records are imported once, and the openraft log is then the only history. Committed entries apply through `ApplyEngine`. A restart MUST NOT campaign with an empty log against peers that have history.
- **FR-014**: `start_controlplane` MUST bootstrap only on the first `cluster.bootstrap` path. Auto-bootstrap on every start stays deferred.
- **FR-015**: The synchronous replication hook MUST be local apply only: DriveWal fsync on the blocking pool, then catalog and content update, then the durable ack. Client handlers MUST NOT call that hook directly and MUST NOT call `fanout_write`. They call one async coordinator. The coordinator dials replicas and applies on the local node through the same function with no TCP hop to itself. A peer dial inside the catalog-lock hook is forbidden.
- **FR-016**: A replication frame MUST be a typed `ReplicationPut` or `ReplicationDelete` carrying `op_id`, container id, key, value or tombstone, HLC, storage mode, domain, and the placement generation the coordinator pinned.
- **FR-017**: An eligible replica MUST be admitted, in the container's source `quorum_domain`, and in the container's pinned replica list. A persistent container MUST also present a drive-backed ack. Acks from any other node do not count. If the committed generation changes before the op finishes, the op fails with `placement_generation_changed`.
- **FR-018**: The client success response MUST name the level, the acks, and the peers that did not answer. A quorum failure is a protocol error. Bytes may already be on replicas that fsynced; the client is not told the write succeeded.
- **FR-019**: HLC order MUST use the existing `DomainClock` and `HlcStamp::compare`. Order inside one domain is physical micros, then logical counter, then `node_id`. `op_id` is the tie-break only when those three are equal. A cross-domain compare does not pick a winner. `tick` uses `max(wall, last.physical)`. `observe` advances the local floor. The next `tick` compares strictly greater than the observed stamp. The durable floor is `max(clock file, WAL max HLC)` for that domain, fsynced before `ready`.
- **FR-020**: The coordinator MUST allocate `op_id` once per client operation and reuse it for every replica retry of that operation, including one retry after a lost replica ack. Apply is a pure function of `(stored version, incoming record)`: same `op_id` and same body is success with no append; same `op_id` and different body is `op_id_conflict`; lesser or equal version with a different `op_id` is success with no append; a greater version appends, fsyncs, then replaces the stored version. The dedup record that survives restart, replay, and compaction of older records is the current version of the key (`op_id`, HLC, tombstone bit, and value) in the WAL and the catalog row. Replay folds the log with the same function. File order does not override a greater version that appears earlier.
- **FR-021**: A client retry MUST allocate a new `op_id` and a newer HLC. This delivery does not parse protocol idempotency tokens. The coordinator MAY keep an optional key field so a later mapping does not need a new apply rule. This delivery does not read that field from Redis, PostgreSQL, Cassandra, S3, WebDAV, or MongoDB.
- **FR-022**: A delete MUST be a tombstone with its own version. The greater version wins between a put and a delete. Tombstones stay for this delivery. There is no retention window. Compaction that deletes a tombstone and leaves the key absent is deferred.
- **FR-023**: Read `ONE` MUST contact one replica, preferring the coordinator when it is in the list, and return that replica's version. Read `QUORUM` MUST contact a majority of the pinned list and return the greatest version among the responses, or fail and name the misses. After the response is decided, the coordinator sends the observed winner back to contacted replicas that answered older, reusing the winner's `op_id` and HLC. Repair does not call `tick`. A version that compares less than the version stored at apply time is not written. Background anti-entropy stays deferred.
- **FR-024**: Every persistent catalog write from Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB MUST go through the coordinator. The handler sends client success only after the coordinator returns success. No handler keeps a private ack path.
- **FR-025**: The CLI commands `l0`, `legal`, `cdc`, `composition`, `billing`, `kms`, `controllers`, and `raft-status` MUST send the request and exit non-zero when the node is down or returns an error. `controllers` submits a voter-set change of any odd size. `billing` POSTs `/v1/billing/estimate` and prints the node's JSON. `kms` GETs `/v1/kms/status`.
- **FR-026**: L0, legal hold, CDC, and composition catalogs MUST move from process-local maps onto the cluster Raft log. Creating one through the CLI, killing the leader, and reading it from a survivor is required.
- **FR-027**: Admin sessions MUST be HMAC tokens signed with key material already on disk (master key), with the same expiry and the same cluster-admin versus namespace-scoped checks. Any living process MUST be able to validate a token after the process that issued it is killed. The audit log stays in memory.
- **FR-028**: `/metrics` MUST stay unauthenticated on the admin listener.

### Key Entities

- **Raft voter set**: Odd-sized `BTreeSet` of member ids for `GroupId::Cluster`. Majority is `len/2+1`. Independent of replica lists.
- **Data replica list**: Per-container identities whose length is the replication factor. Quorum is computed against this list and the placement generation pinned at the start of an op.
- **Replication record**: `ReplicationPut` or `ReplicationDelete` with `op_id`, container, key, value or tombstone, HLC, storage mode, domain, and placement generation.
- **Current key version**: The dedup record that survives restart: `op_id`, HLC, tombstone bit, and value, stored in the WAL and the catalog row.
- **Quorum result**: Level, counted durable acks, and the peers that did not answer.
- **Admin session token**: HMAC over the existing master key, with the existing expiry and scope checks, valid on any living process.
- **Cluster catalogs on Raft**: Namespaces (milestone 1 process proof), plus L0, legal hold, CDC, and composition (milestone 3).

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A three-process test admits two joiners without restarting the bootstrap process, leaves voters as the bootstrap singleton until `SetVoters`, then commits `{A,B,C}`.
  **Status**: Implemented — `crates/spacestoraged/tests/operational_cluster_raft.rs`.
- **SC-002**: In that test, `namespace create` on the leader, `SIGKILL` of the leader, and a read on a survivor return the namespace. Restart loads `openraft_log.json`, serves the namespace, and reports a commit index at least the create index.
  **Status**: Implemented — same test.
- **SC-003**: A unit test accepts voter sets of size 1, 3, and 5 and rejects size 4. A unit test accepts a joint 3-to-5 proposal whose majorities overlap and rejects an even set, a non-member, and a disjoint replacement. A unit test accepts a superset replica-set change and returns `replica_drain_required` when a member is dropped.
  **Status**: Implemented — `set_voters_odd_sizes_and_rejections`, `joint_three_to_five_requires_overlap`, and `replica_set_drop_returns_replica_drain_required` in `crates/controlplane/src/membership.rs`.
- **SC-004**: Three-process Redis write `TWO` remains readable with `QUORUM` after the coordinator is `SIGKILL`ed, including after that process restarts. One-process write `TWO` with a single replica does not ack. A forced missing second ack makes Redis return an error.
- **SC-005**: Write `TWO` acked by A and B is stale on `ONE` pinned to C and current on `QUORUM`. The `QUORUM` read repairs C without a second logical version.
- **SC-006**: Overlapping writes, tombstones, same-`op_id` replay, lost client responses, clock regression, `u32::MAX` logical, and a clock file behind the WAL all keep the greatest HLC and do not resurrect an older value.
- **SC-007**: One-process DriveWal `sync_all` failpoint plus `SIGKILL` leaves an acknowledged prefix readable and a torn tail absent.
- **SC-008**: The eight CLI commands exit non-zero against a closed port and perform HTTP against a live daemon. An L0 or legal-hold record and an admin session minted on the leader still work on a survivor after `SIGKILL`.
- **SC-009**: Deferred items in [What stays deferred](#what-stays-deferred) remain deferred when SC-001–SC-008 are green. Closed ledgers `007` and `009` stay closed.

## What this delivery ships

- An N-node membership and placement model, proved by three processes joining a live cluster, electing after `SIGKILL`, and reloading the openraft log.
- Voter count and replication factor are separate. The proof uses 3 voters and replication factor 3. The code accepts any odd voter set and any replication factor the eligible set can hold.
- A persistent write acks only after durable quorum. `ONE` on a single node does not dial. `TWO` fails closed with one replica.
- `QUORUM` read returns the latest acknowledged version after one node dies. `ONE` may be stale, and a `QUORUM` read repairs the stale replica it contacted.
- Retried replication with the same `op_id` is a no-op. HLC order and tombstones survive replay.
- The listed CLI commands call the node. L0, legal hold, CDC, and composition survive leader loss. Admin sessions validate on a survivor.

## What stays deferred

Record these as still deferred. Do not move them to implemented when `028` goes green.

Scaling proof and data movement:

- A five-process or larger boot in CI.
- Rebalance that places a container's replication-factor replicas onto a subset of a larger cluster and copies bytes onto a new host.
- Draining a replica so removal can succeed. Until that exists, removal stays `replica_drain_required`.
- Raising the voter set from 3 to 5 on a live cluster in CI. The joint-change rules are in this delivery; the five-process proof is not.
- Protocol idempotency tokens. A client retry of Redis, PostgreSQL, Cassandra, S3, WebDAV, or MongoDB is a new `op_id`.
- Tombstone compaction. Until a compacted tombstone retains its HLC for the maximum replica lag, absence of a key must not be treated as version zero.
- Extra Raft groups per namespace. The `GroupId::Namespace` type stays. This delivery writes metadata to the cluster group.
- Background anti-entropy beyond the repair attached to a `QUORUM` read.

Rest of the audit:

- Invoicing, billing export, tax, and a usage ledger. The estimate API does not read `tenancy.usage`.
- ClickHouse and OpenSearch across processes, stock `clickhouse-client`, native compression, OpenSearch multi-shard create, SLM, S3 snapshot repositories, scripts, and differential parity.
- Vector and timeseries fan-out, which still call in-process `ClusterNode` engines.
- Backup or `CBAK` restore onto a fresh data directory. Multi-drive snapshots. Live migration with real codecs.
- OTLP push, Kafka and syslog log sinks, ingest against a real broker.
- Durable audit log. Optional `/metrics` authentication. Browser coverage of `/ui`.
- Cross-domain followers, promote, hinted handoff, anti-affinity placement.
- Auto-bootstrap of `ControlPlane` on every membership start.
- One command that starts several OS processes.

Roadmap order after this delivery, each item missing functionality unless it is a deliberate refusal: replica drain and rebalance, then a five-process learner test; the same coordinator under vector and timeseries; ClickHouse `ReplicatedMergeTree` / `Distributed` between two processes; OpenSearch crash matrix in CI; stock ClickHouse compression and Query-frame decisions; snapshot and `CBAK` restore, then `two-drive.conf`; billing estimate filled from `tenancy.usage`; OTLP, Kafka, and syslog when configured; audit log on the local WAL and an optional `/metrics` credential; placement constraints from `004` and `012`.

Protocol refusals that stay refusals: PostgreSQL `SERIALIZABLE`, MongoDB transactions and change streams, Cassandra LWT, S3 lifecycle, ClickHouse `system.grants` and `KILL QUERY`, OpenSearch scripts. Thin isolation tests (PostgreSQL and Cassandra cross-namespace checks that call the function rather than two wire connections) are test-gap follow-ups, not new authz rules.

## Assumptions

- Specs `001`–`016` and closed milestone ledgers `007` and `009` stay the owners of behavior this feature does not change. `016` does not replace `001`–`015`.
- The three-process suite is allowed to keep names that mention three. The daemon must not call those helpers to decide membership.
- ClickHouse, OpenSearch, vector, and timeseries keep their own engines until a later spec mounts this coordinator under them.
- Admin HTTP remains the `001` listener. Session vocabulary remains `014`. This feature changes how the token is signed and where L0, legal hold, CDC, and composition are stored.
- The mid-fsync half of the `009` residual `wal-kill-reboot-sigkill-mid-fsync-and-multidrive` is in milestone 2. The multi-drive half stays deferred.
- In-process labs (`PeerRaftRegistry`, `ClusterLab`, `boot_three_node` as a fixed triple) are harnesses. They are not acceptance.
