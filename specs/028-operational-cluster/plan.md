# Implementation Plan: Operational N-Node Cluster

**Branch**: `028-operational-cluster` | **Date**: 2026-12-12 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/028-operational-cluster/spec.md`. The source design is the accepted operational-cluster plan. Closed ledgers `007` and `009` stay closed.

## Summary

First delivery is a releasable cluster proved by three `spacestoraged` processes. Membership, placement, and quorum are N-node: any odd Raft voter set, and a per-container replica list whose length is the replication factor. Three is the size of the proof.

Milestone 1 wires daemon Raft to internode peers, reloads `openraft_log.json`, and commits an explicit voter set after admit. The three-process test `three_process_namespace_survives_leader_sigkill` already covers bootstrap, admit-before-vote, `SetVoters` of `{A,B,C}`, namespace survival after leader `SIGKILL`, and log reload on restart. Voter-set-unchanged-by-kill is the remaining assertion in that test. Unit guards for sizes 1, 3, and 5, joint 3-to-5, and `replica_drain_required` already live in `crates/controlplane/src/membership.rs`.

Milestone 2 is the leaderless data path. One async coordinator applies `ReplicationPut` / `ReplicationDelete` through DriveWal on the blocking pool, waits for `QuorumLevel` durable acks, orders versions with the existing HLC, and repairs a stale replica on `QUORUM` read without minting a newer stamp. Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB use that coordinator. ClickHouse, OpenSearch, vector, and timeseries do not.

Milestone 3 makes the print-only CLI commands call the node, stores L0, legal hold, CDC, and composition on the cluster Raft log, and signs admin sessions with the on-disk master key so a survivor can validate a token after the issuer is killed.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version = 1.88` (workspace `Cargo.toml`). Tokio async/await. No new language and no new crate.

**Primary Dependencies**: existing workspace crates only — `spacestorage-controlplane` (openraft, `RaftGroup`, `MemLogStore`, `VoterSet`), `spacestorage-membership`, `spacestorage-placement` (`QuorumLevel`), `spacestorage-replication`, `spacestorage-storage` (DriveWal), `spacestorage-clocks` (`DomainClock`, `HlcStamp`), `spacestorage-node`, `spacestoraged`, `spacestorage` CLI. No new dependency.

**Storage**: openraft log and meta JSON under the node's raft directory; DriveWal per drive for persistent client bytes; `{data_dir}/clocks/<domain>.json` raised to `max(file, WAL max)` before ready. L0, legal hold, CDC, and composition move from process-local maps onto `GroupId::Cluster`. Admin sessions become HMAC tokens; the audit log stays in memory. No second consensus log and no namespace Raft group in this delivery.

**Testing**: `cargo test -p spacestoraged --test operational_cluster_raft` is the milestone 1 process proof (already present). Milestone 2 and 3 add further `spacestoraged` process tests plus unit tests of apply, clocks, and membership predicates. In-process labs are not substitutes. The merge gate remains `cargo test -p spacestorage-conformance`. A five-process boot is not part of this delivery.

**Target Platform**: the same `spacestoraged` process as today (Linux primary, macOS for development). One OS process per node. Internode Raft uses the existing internode listener.

**Project Type**: changes inside the existing monolith. Not a second database and not a supervisor that starts several processes from one command.

**Performance Goals**: no new throughput number. Metadata fan-out stays on the small voter set (default 3, optional 5). Data fan-out is the container replica list (proof uses 3). Per-replica dial timeout is shorter than the client timeout. One retry per replica with the same `op_id`.

**Constraints**:

- Tokio async. Fsync runs on the dedicated blocking pool. The coordinator dials outside the catalog lock. The synchronous hook is local apply only.
- Persistent acks wait for the `013` durability contract. Memory-mode acks do not count toward a persistent quorum.
- Client bytes are never a Raft payload. `GroupId::Namespace` stays in the type system and is not written.
- Voters are an odd `BTreeSet`. Admit does not grant a vote. Production code does not call `first_binary_voter_set` or `ExpandToThree` to decide membership.
- Auto-bootstrap on every membership start stays deferred. `/metrics` stays unauthenticated. Replica removal returns `replica_drain_required`.
- Deferred rows in `docs/milestones/009-full-product.md` are not checked off.

**Scale/Scope**: acceptance uses three processes, three voters, replication factor 3, write `TWO`, read `ONE`. The code accepts any odd voter set and any replication factor the eligible set can hold. Single-process `ONE` does not dial.

## Constitution Check

*GATE: evaluated before design detail. Re-checked after the milestone design below. No Complexity Tracking row.*

### Pre-design

Evaluated against `.specify/memory/constitution.md` (1.3.0) and the spec’s CC-001–CC-007.

| Principle / constraint | Check at the gate | Verdict |
| --- | --- | --- |
| I. Rust-only | Work stays in existing Rust crates. No new runtime. | **PASS** |
| II. Async Tokio; fsync off the worker | DriveWal `sync_all` stays on the blocking pool. Peer dials stay in the async coordinator, outside the catalog lock (CC-002). | **PASS** |
| III. One process | One `spacestoraged` per host. The harness starts three processes. No multi-process supervisor. | **PASS** |
| IV. Types, not a second engine | No second consensus implementation. Client data stays leaderless replication (CC-001). | **PASS** |
| V. Protocols on their ports | Six catalog protocols share one coordinator. ClickHouse, OpenSearch, vector, and timeseries stay on their engines (CC-007). | **PASS** |
| VI. Any node coordinates | Any replica in the source `quorum_domain` may accept a write. The coordinator may be any admitted node in the pinned list. | **PASS** |
| VII. Placement labels | Replica lists and `quorum_domain` stay the placement model. `planet` stays a label. Anti-affinity and cross-domain followers stay deferred (CC-003). | **PASS** |
| VIII. Quorum | `QuorumLevel` against the pinned replica list. Write `TWO` / read `ONE` remain the multi-replica defaults. Durable acks only (CC-002, CC-003). | **PASS** |
| IX. Namespace is the tenant | Namespace create in the process test is controller metadata. No second tenancy model (CC-005). | **PASS** |
| X. Observability contract | `/metrics` stays unauthenticated (CC-006). | **PASS** |
| XI. Documented configuration | Voter-set size and replication factor stay operator-set odd / replica-list values. No new required config block beyond existing join, internode, and `replication.max_stamp_skew`. | **PASS** |
| XII. Raft metadata, local restore | `GroupId::Cluster` only. Log reload before campaign. Persistent content returns from DriveWal. Memory-mode content is not promised across restart (CC-001, CC-004). | **PASS** |
| XIII. Roles in the controller | Sessions keep `014` expiry and scope. HMAC uses the on-disk master key. No new verb (CC-005). | **PASS** |
| Spec CC-001–CC-007 | Same rows as XII, II, VIII, VI, VII, III, IX, XIII, X, and V. | **PASS** |

No pre-design row failed. Complexity Tracking stays empty.

### Post-design

| Principle / constraint | What the design actually does | Verdict |
| --- | --- | --- |
| I. Rust-only | Edits in `controlplane`, `membership`, `placement`, `replication`, `storage`, `clocks`, `node`, `spacestoraged` tests, and the `spacestorage` CLI. | **PASS** |
| II. Async; CC-002 | Local apply is `spawn_blocking` DriveWal fsync, then catalog update, then ack. The coordinator awaits dials asynchronously. Handlers do not call `fanout_write`. | **PASS** |
| III / IV | Three OS processes in the proof. One Raft group. `PeerRaftRegistry` stays the in-process harness. | **PASS** |
| V / VI / VII | Protocol ports unchanged. Coordinator is any node. Quorum domain and replica list are unchanged concepts; removal of a replica is refused rather than a new placement algorithm. | **PASS** |
| VIII | `required_acks(replica_list.len())`. `TWO` is 2 even when one replica is alive. `QUORUM` is `len/2+1` of the pinned list. No silent downgrade to `ONE`. | **PASS** |
| IX / XIII | Namespace and the new L0, legal, CDC, and composition records are Raft metadata. Session checks stay cluster-admin versus namespace-scoped. | **PASS** |
| X | `/metrics` route stays open on the admin listener. | **PASS** |
| XI | Odd voter size is a safety check in `VoterSet::validate`, not a new config language. | **PASS** |
| XII | `client_write` on `PeerNetwork`. Restart loads `openraft_log.json`. Empty log imports `RaftStore` once. Killed voters stay voters. | **PASS** |
| Architectural contract | The CLI becomes a client of admin HTTP. It does not grow a second metadata store. | **PASS** |

Post-design gate passes. No Complexity Tracking row.

## Design

### N-node architecture

The cluster grows by join and admit. A new process uses the `011` join secret, stays pending until a `CLUSTER_ADMIN` admits it, and then learns committed metadata from the Raft leader. The three-process test is this path with a bootstrap process and two joiners. The harness is `crates/spacestoraged/tests/support/cluster.rs`: it takes a list of `NodePlan`s. The suite passes three. A later five-process test must not require a new harness.

Two sets are independent:

- **Raft voters** decide metadata. `VoterSet.majority` is `voters.len() / 2 + 1`. The production change is an openraft joint membership change to any odd-sized set. Admit does not make a node a voter. `crates/membership/src/view.rs` `recompute_voters` keeps existing voter flags and does not auto-expand to three.
- **Data replicas** are a per-container list whose length is the container's replication factor. Write quorum and read quorum are `QuorumLevel` (`ONE`, `TWO`, `QUORUM`, `ALL`, `ACKS(n)`), computed against that list.

Default topology, with no maximum cluster size:

- One process: one voter, replication factor 1, write `ONE`, read `ONE`.
- Three processes, the first-delivery proof: three voters, replication factor 3, write `TWO`, read `ONE`. `QUORUM` on three replicas is 2.
- Larger clusters, same code: keep 3 Raft voters unless the operator asks for 5. Further hosts are admitted storage members and Raft learners. A container stays at its configured replication factor, default 3. Adding a host adds capacity once a later rebalance places replicas on it. This delivery does not run that rebalance.

Raft sizing for the single cluster metadata group: 3 voters are the default (tolerate one metadata failure); 5 voters tolerate two; 7 or more is accepted when odd and is not the recommendation. Storage hosts do not need to be voters.

One Raft group owns cluster-wide metadata (`GroupId::Cluster`). `GroupId::Namespace` stays in the type system for a later split. Client data is never a Raft payload.

Crash does not edit either set. A killed voter remains a voter. A killed replica remains in the replica set. Removal is an explicit committed change.

Voter removal and replacement use the same joint change. Shrinking must leave an odd size of at least 1. Replacing a voter does not move client bytes. Removing a node from a container's replica set returns `replica_drain_required` (`spacestorage_placement::propose_replica_set_change`). A superset is allowed. The copy that would make a removal safe is deferred.

Safety rules checked before a voter change is proposed: the proposed set is odd, every id is an admitted member, and the change is a joint configuration in which an old majority and a new majority both overlap the joint set (`validate_joint_voter_proposal`). The admin call returns only after the new set is committed. A crash during the joint step recovers to the old set or the new set. Learners catch up the metadata log before they are promoted. The data replica sets are not modified by the voter change. The live 3-to-5 boot is deferred. The 1-to-3 boot in the process test and the unit test of these predicates are the proof in this delivery.

No data structure caps the node count. Voters and members are `BTreeSet<Uuid>`. The odd-size check in `VoterSet::validate` is a safety rule.

Production code does not call `first_binary_voter_set` or `ExpandToThree` to decide membership. Those helpers may remain for older unit tables. `MembershipOp::SetVoters` is the production operation. `Grow` and `Shrink` may stay as pair wrappers. The coordinator uses `QuorumLevel`, not a `Quorum` enum limited to `One` and `Two`.

### Milestone 1 — Daemon Raft

`RaftGroup::open` uses `start_raft_peered_with_secret` with the node's internode address and join secret. `BasicNode.addr` is `host:port` on the internode listener. `PeerRaftRegistry` remains the `inproc://` harness only. `LocalNetworkFactory` remains the solo-voter helper, not the daemon path.

Production `append_cluster` is openraft `client_write`, which replicates through `PeerNetwork`. The hand-rolled `match_index` path stays in harness tests.

`MemLogStore` loads `openraft_log.json` and `openraft_meta.json` before `Raft::new`. On startup, if that log is empty and `RaftStore` has records, import those records once, then treat the openraft log as the only history. Committed entries apply through `ApplyEngine` (`StateMachineStore::fold_request`). A restart must not campaign with an empty log against peers that have history.

Join and admit stay the `011` path. `start_controlplane` still bootstraps only on the first `cluster.bootstrap` path.

The leader commits a joint membership change when an admin sets the voter set. The three-process test sets voters to those three identities after both joiners are admitted. A newly admitted host is a data member and a Raft learner until that change names it as a voter.

**Already implemented (process test and unit guards):**

- `crates/spacestoraged/tests/operational_cluster_raft.rs` `three_process_namespace_survives_leader_sigkill`: bootstrap admits two joiners without restarting; voters stay the bootstrap singleton through join and `AdmitMember`; `SetVoters` commits the three ids; `namespace create` then `SIGKILL` of the leader; a survivor returns the namespace; restart logs `opening existing raft directory`, does not log `openraft persist reload failed`, serves the namespace, and reports a commit index at least the create index.
- `set_voters_odd_sizes_and_rejections`, `joint_three_to_five_requires_overlap`, and `replica_set_drop_returns_replica_drain_required` in `crates/controlplane/src/membership.rs`.

**Still open in milestone 1:** the process test does not assert that the voter set is unchanged by the kill.

Milestone 1 does not boot five processes. It does not move L0, legal hold, CDC, or composition; that is milestone 3. The namespace create in the existing test is the metadata kill proof.

### Milestone 2 — Leaderless durable quorum

The frame is a typed `ReplicationPut` or `ReplicationDelete`: `op_id`, container id, key, value or tombstone, HLC, storage mode, domain, and the placement generation the coordinator pinned.

The replica applies on the local path: DriveWal fsync on the blocking pool, then catalog and content update, then the durable ack. The synchronous hook is that local apply. Client handlers do not call it directly and do not call `fanout_write`. They call one async coordinator. The coordinator dials replicas, including the local node through the same apply function with no TCP hop to itself.

ClickHouse, OpenSearch, vector, and timeseries keep their own engines. A green Redis test does not cover them.

**Quorum domain.** An eligible replica is admitted, in the container's source `quorum_domain`, and in the pinned replica list. For a persistent container it must also present a drive-backed ack. Memory-mode acks never count. The coordinator copies the replica list and placement generation at the start of the op. Acks from any other node do not count. If the committed generation changes before the op finishes, the op fails with `placement_generation_changed` and the client may retry. Required acks come from `QuorumLevel::required_acks(replica_list.len())`. `TWO` is 2 even when only one replica is alive. `QUORUM` is `len/2+1` of the pinned list. `ONE` is 1. This delivery's three-process containers use replication factor 3, so the selector chooses three identities from the eligible set. With three eligible members and RF 3 the result is all three.

Per-replica dial timeout is shorter than the client timeout. A timeout or a connection reset is a miss. The coordinator retries that replica once with the same `op_id`, HLC, and bytes. A second miss stays a miss. Success is `counted_durable_acks >= required` from eligible persistent replicas. The client response names the level, the acks, and the peers that did not answer. There is no silent downgrade to `ONE`. Single-node `write_quorum ONE`: the eligible list has one local replica, the coordinator performs one local fsync, and it does not dial.

**HLC.** The clock is `DomainClock` and `HlcStamp::compare`. This delivery does not add a second clock. Order inside one domain is physical micros, then logical counter, then `node_id`. `op_id` is only the tie-break when those three are equal. A cross-domain compare does not pick a winner. `tick` takes `max(wall, last.physical)`. If `logical` is at `u32::MAX`, the next tick bumps physical by 1 and sets logical to 0. `observe` of a peer stamp advances the local floor. The next `tick` compares strictly greater than the observed stamp. Skew above `replication.max_stamp_skew` (default 500ms) marks the node degraded and does not change `compare`. Writes still succeed. Two coordinators can both reach `TWO`. The replica and the `QUORUM` read keep the stamp that compares greater. The durable floor is the maximum HLC of that domain in the local WAL. Before `ready`, the process sets the clock to `max(file, WAL max)` and fsyncs the clock file.

**Idempotency.** The coordinator allocates `op_id` once per client operation and reuses it for every replica retry, including the one retry after a lost replica ack. Apply is a pure function of `(stored version, incoming record)`:

- Same `op_id` and same body: success, no append.
- Same `op_id` and different type, key, or body: `op_id_conflict`, no append.
- Incoming version compares less than or equal to the stored version, and the `op_id` differs: success with no append.
- Incoming version compares greater: append, fsync, then replace the stored version.

One replica counts once toward quorum even if it acks twice. The dedup record that survives restart, WAL replay, and compaction of older records is the current version of the key (`op_id`, HLC, tombstone bit, and value) in the WAL and the catalog row. Superseded `op_id`s do not need a separate cache. Replay folds the log with the same function. File order does not override a greater version that appears earlier.

**Client retries.** A replica retry resends the same `op_id`, HLC, and body. A client retry allocates a new `op_id` and a newer HLC. None of the six catalog protocols pass a client idempotency key in this delivery. A lost success response is a dropped connection or a timeout, not success. The retry is a new operation. Accepting a protocol idempotency token and mapping it to a stable `op_id` is deferred. The coordinator's optional key field can exist so that mapping does not require a new apply rule. This delivery does not parse those protocol fields.

**Tombstones.** A delete is a tombstone with its own version. The greater version wins between a put and a delete. Tombstones stay for this delivery. Compaction that deletes a tombstone and leaves the key absent is deferred.

**Reads.** The replica list is the one committed in cluster metadata. Read `ONE` (the product default) contacts one replica, preferring the coordinator when it is in the list, and returns that version. Read `QUORUM` contacts a majority of the pinned list and returns the greatest version, or fails and names the misses. It does not return the one stale answer it did receive. After the response is decided, the coordinator sends that observed winner back to contacted replicas that answered older, reusing the winner's `op_id` and HLC. Repair does not call `tick`. A failed repair does not fail the read. A version that compares less than the version stored at the moment of apply is not written. On RF 3, a successful write at `TWO` and a later read at `QUORUM` see intersecting replica sets.

**Protocols.** Every persistent catalog write from Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB goes through the coordinator. The handler sends client success only after the coordinator returns success. A quorum failure is a protocol error. Spec `004` already allows a later `ONE` read to observe a partial copy. No handler keeps a private ack path. A unit scan of those handlers plus one Redis test with the second ack forced to fail is the guard.

**N-node rules that must not weaken durability.** Admitting a storage member and changing the Raft voter set are different operations. A replica-set superset is legal. A removal returns `replica_drain_required`. Growing voters from 3 to 5 uses the same joint change as growing from 1 to 3 and does not modify data replica sets. The live 3-to-5 boot is deferred.

**Local log.** One process, failpoint inside DriveWal `sync_all`, `SIGKILL`, restart: an acknowledged prefix is readable and a torn tail is absent. This is the mid-fsync half of the `009` residual. The multi-drive half stays deferred.

### Milestone 3 — CLI and admin that talk to the nodes

`crates/spacestorage/src/main.rs` today prints a URL and exits 0 for `l0`, `legal`, `cdc`, `composition`, `billing`, `kms`, `controllers`, and `raft-status`. `admin_client::run_admin_op` is the pattern that already performs an HTTP call.

- Those commands send the request and exit non-zero when the node is down or returns an error. A unit test points them at a closed port and at a live daemon.
- `controllers` submits a voter-set change of any odd size. The three-process test uses size 3.
- L0, legal hold, CDC, and composition catalogs move from process-local maps onto the cluster Raft log. Creating one through the CLI, killing the leader, and reading it from a survivor is part of this milestone.
- `billing` POSTs `/v1/billing/estimate` and prints the node's JSON. It stays a calculator over the numbers the caller sends. It does not read `tenancy.usage`.
- `kms` GETs `/v1/kms/status`. No Vault conversation is added.
- Admin sessions become HMAC tokens signed with key material already on disk (master key), with the same expiry and the same cluster-admin versus namespace-scoped checks. Any living process can validate a token after the process that issued it is killed. The audit log stays in memory.

`/metrics` stays unauthenticated on the admin listener.

### Milestone boundaries

- Milestone 1 is the daemon Raft path: peered transport, log reload, joint voter changes of any odd size, and the three-process metadata kill test. It includes the admit-before-vote assertion and the unit tests for voter sets of 1, 3, and 5 and for a joint 3-to-5 proposal. It does not boot five processes.
- Milestone 2 is the catalog data path for Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB. It includes the three-process read-after-kill, stale `ONE`, lost-ack, and overlapping-write tests, plus the single-process torn WAL and the clock-floor restart.
- Milestone 3 is the CLI and admin sessions, and Raft persistence for L0, legal hold, CDC, and composition. Billing remains a calculator. Replica removal stays a refusal.

A milestone is done only when its process tests pass. Unit tests of clocks, apply, and membership predicates are necessary and are not substitutes for the process tests.

## Project Structure

### Documentation (this feature)

```text
specs/028-operational-cluster/
├── plan.md
├── spec.md
└── tasks.md
```

Design that other features keep in `research.md`, `data-model.md`, and `contracts/` is in this plan and in `spec.md`. Deferred work is the spec section "What stays deferred". It is not a task phase.

### Source Code (repository root)

```text
crates/controlplane/src/
├── lib.rs                   # RaftGroup::open, append_cluster client_write, bootstrap once
├── membership.rs            # VoterSet, SetVoters, joint proposal, replica_drain_required
├── openraft_adapter.rs      # start_raft_peered_with_secret
└── openraft_store.rs        # MemLogStore load, StateMachineStore::fold_request

crates/membership/src/view.rs    # recompute_voters does not auto-expand to three
crates/placement/src/quorum.rs   # QuorumLevel::required_acks
crates/placement/src/replica.rs  # propose_replica_set_change
crates/replication/src/          # coordinator, apply, idempotency
crates/storage/src/              # DriveWal fsync on the blocking pool
crates/clocks/src/               # DomainClock tick, observe, durable floor
crates/node/src/                 # protocol handlers call the coordinator; session HMAC
crates/spacestorage/src/         # CLI commands call the node
crates/spacestoraged/tests/
├── operational_cluster_raft.rs  # milestone 1 three-process proof (present)
└── support/cluster.rs           # NodePlan list harness
```

**Structure Decision**: this is the existing single Cargo workspace. The feature edits the control plane, placement, replication, storage, clocks, node handlers, and the CLI. It does not add a crate, a Raft implementation, or a process supervisor.

## Complexity Tracking

No constitution violations. This section is intentionally empty.

## Deferred (not in this plan's implementation)

Do not move these to implemented when `028` goes green. Do not check off deferred rows in `docs/milestones/009-full-product.md`.

- Five-process or larger boot, live 3-to-5 voter proof, rebalance, replica drain (removal stays `replica_drain_required`).
- Protocol idempotency tokens, tombstone compaction, `GroupId::Namespace` writes, background anti-entropy.
- Invoicing and billing export. ClickHouse and OpenSearch across processes. Vector and timeseries fan-out. Backup / `CBAK` restore. Multi-drive snapshots. OTLP, Kafka, and syslog sinks. Durable audit log. Optional `/metrics` authentication. Browser coverage of `/ui`. Cross-domain followers, hinted handoff, anti-affinity. Auto-bootstrap on every membership start. One command that starts several OS processes.
- Protocol refusals that stay refusals: PostgreSQL `SERIALIZABLE`, MongoDB transactions and change streams, Cassandra LWT, S3 lifecycle, ClickHouse `system.grants` and `KILL QUERY`, OpenSearch scripts.
