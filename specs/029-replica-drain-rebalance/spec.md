# Feature Specification: Replica Drain, Rebalance, and Five-Process Cluster Proof

**Feature Branch**: `029-replica-drain-rebalance`

**Created**: 2026-12-13

**Status**: Draft

**Input**: First Option 2 production-cluster workstream after `specs/028-operational-cluster`: replica drain so removal can succeed, rebalance that places a container's replication factor onto a subset of a larger cluster and copies durable client bytes, and a five-process CI proof (admit learners, live joint voters 3→5, move replica, remove drained host) without losing a `QUORUM` read of the latest acknowledged version. See `.specify/intent/18-replica-drain-rebalance.md`.

## Scope Note

This feature closes the scaling-proof and data-movement gaps left deferred in `028`. Acceptance runs **five** independent `spacestoraged` processes in CI — same spawn pattern as `028` (`CARGO_BIN_EXE_spacestoraged`, distinct data directories and ports — not in-process labs). Three-process proofs from `028` remain valid; they are not sufficient for this milestone.

Operators and cluster administrators are the actors. **Replica drain** copies data off a member of a container's replica list so that member may be dropped; it is related to but not the same as operator **member drain** in `011` (no new tenant connections and no new placements cluster-wide). A host may be both member-draining and carrying replicas that must be replica-drained per container before removal from that container's list.

Raft still owns membership, namespaces, and cluster catalogs. Client bytes stay on the leaderless replication path in Constitution XII. Nothing in this delivery is accepted because an in-process lab passed. `PeerRaftRegistry`, `ClusterLab`, and fixed triple harnesses are development tools, not acceptance.

Closed ledgers `007` and `009` stay closed. Deferred rows in `docs/milestones/009-full-product.md` are not checked off by this feature.

## Clarifications

### Session 2026-12-13

Locked defaults applied in non-interactive clarify (no separate Q&A):

- **Replica drain vs member drain (`011`)** → Keep both. This feature owns per-container replica drain and byte copy. `011` still owns member draining (no new tenant connections and no new placements cluster-wide). Decommission may require both; replica drain state and member `draining` state MUST NOT be merged into one operator concept.
- **Replica undrain** → Allowed only while the replica is still in the committed replica list and removal has not committed. After drop, re-adding the member is a superset replica-set change. Mirror `011` member undrain semantics (return to candidacy for new placements) but operator-visible naming MUST distinguish replica undrain from member undrain.
- **Concurrent drain and rebalance on one container** → Refuse the second operation with a named conflict error; do not interleave two plans on the same container. The operator must wait or cancel the blocking plan. Client operations remain subject to `placement_generation_changed`; one op MUST NOT mix acknowledgment generations.
- **Drain completion and quorum during drain** → Completion means every key that had a durable version on the draining replica is durably present on each replica that will remain after the pending removal (FR-003). Writes during drain MUST achieve the container's write quorum against the still-committed replica list, including the draining replica until removal commits. Drain MUST NOT silently lower replication factor or effective quorum levels.
- **Acceptance path and CI spawn** → First byte-quorum acceptance remains Redis on the shared coordinator as in `028`. Five-process CI MUST use independent `spacestoraged` processes via `CARGO_BIN_EXE_spacestoraged` with distinct data directories and ports, same as `028`. CLI and admin HTTP command names stay deferred to `/speckit-plan`.

**Builds on**

- N-node model, three-process proof, `replica_drain_required`, joint 3-to-5 predicates, leaderless Redis (and catalog-path) quorum — `028`
- Operator drain / undrain / decommission of a **member**; pending join and admit — `011`
- Replica sets, replication factor, quorum levels, rebalance *semantics* (anti-affinity and repair streams stay parent-owned) — `004`
- Voter vs data member; exclusive-data option off by default — `006`
- Durable WAL, fsync on a blocking pool, torn-tail replay — `013`
- Internode time, HLC, `quorum_domain` — `012`

**Delivers**

- **Milestone 1 — Replica drain then remove.** An operator marks a replica (or all replicas on a host) draining for a container. That replica accepts no new placements for that container, finishes in-flight tenant work (request timeout owned by `001` / `011`), and remaining replicas keep serving reads and writes at the container's declared quorum levels. After drain completes, a replica-set change that drops that member succeeds. A drop without completed drain still returns `replica_drain_required`. After removal, a `QUORUM` read of keys that were durably acknowledged at the previous replication factor still returns the latest acknowledged version.
- **Milestone 2 — Rebalance onto a larger cluster.** On a cluster with more storage members than a container's replication factor (default RF 3 on a five-process cluster), the operator or control plane selects a target subset, copies durable client bytes onto a newly chosen host, and retires copies on hosts no longer in the target set only after the target set can satisfy `QUORUM` reads. A `QUORUM` read during and after the move returns the latest acknowledged version (never an older version than quorum would have returned before the move started).
- **Milestone 3 — Five-process live proof.** CI boots five independent processes. Proofs admit two further members as data members and Raft learners with voter set still 3 until an explicit voter change; perform a live joint change of voters from 3 to 5 using the overlap rules already specified in `028`; demonstrate add-learner, move replica, and remove a drained host in one coordinated scenario without losing `QUORUM` read of acknowledged data. Crash during the joint voter step recovers to the old set or the new set; the data replica sets are not modified by the voter change alone.

A milestone is done only when its **process** tests pass. Unit tests of drain predicates and joint voter changes from `028` are necessary and are not substitutes.

Default topology from `028` **FR-004** is unchanged: larger clusters keep 3 voters unless the operator sets 5; further hosts are storage members and Raft learners; a container stays at its configured replication factor (default 3). This delivery **does** rebalance and drain; it does not change those defaults.

**Out of scope** (recorded under [What stays deferred](#what-stays-deferred); do not move these to implemented when `029` goes green)

- Placement anti-affinity, repair streams, hinted handoff, cross-domain source-log apply (`004` / `012`; Option 2 item 10).
- Client-visible protocol idempotency tokens; tombstone compaction that retains HLC for maximum replica lag (`028` deferred; separate later spec).
- Extra Raft groups per namespace (`GroupId::Namespace`).
- Background anti-entropy beyond repair attached to a `QUORUM` read in `028`.
- ClickHouse / OpenSearch across processes; vector / timeseries on the write coordinator; backup restore to a fresh daemon; billing; OTLP; durable audit; `/metrics` authentication.
- One-command multi-daemon orchestration; ControlPlane auto-bootstrap on every membership start.
- Protocol refusals (SERIALIZABLE, MongoDB transactions / change streams, Cassandra LWT, S3 lifecycle, Redis RESP3, ClickHouse `system.grants` / `KILL QUERY`, OpenSearch scripts, multi-shard create).
- Checking off `docs/milestones/009-full-product.md` Deferred rows.

## User Scenarios & Testing *(mandatory)*

### User Story 1 — Drain a replica and remove it from the replica set (Priority: P1)

An operator has a container at replication factor 3 on three voters. They mark one replica draining, wait until drain reports complete for that container, then commit a replica-set change that drops that member. The change succeeds. If they skip drain, the same drop still returns `replica_drain_required`. After removal, a client `QUORUM` read through Redis (same coordinator as `028`) still returns values that were durably acknowledged before drain began. Remaining replicas served writes and reads throughout drain except the draining replica is not chosen for new placements on that container.

**Why this priority**: `028` already refuses removal; without drain, operators cannot shrink replica sets or evacuate a host's data copies.

**Independent Test**: Three-process suite extended or parallel test: write at `TWO`, mark replica draining on coordinator host, complete drain, drop member from replica set, `QUORUM` `GET` on survivors. Separate case: propose drop without drain → `replica_drain_required`.

**Acceptance Scenarios**:

1. **Given** a container with replication factor 3 and three in-sync replicas, **When** the operator marks replica R draining for that container, **Then** R is not chosen for new placements on that container, in-flight tenant work on R completes within the `001` / `011` timeout, and other replicas continue to accept writes at the container's write quorum and reads at any declared read level.
2. **Given** R draining and not yet complete, **When** a replica-set change that drops R is proposed, **Then** the result is still `replica_drain_required`.
3. **Given** drain complete for R on that container, **When** a replica-set change drops R, **Then** the change commits and the committed replica list no longer contains R.
4. **Given** keys durably acknowledged at write quorum before drain began, **When** a `QUORUM` read runs after R is removed, **Then** each key returns the latest acknowledged version; no acknowledged write is lost.
5. **Given** a superset replica-set change that only adds members, **When** it is proposed during or after drain on another member, **Then** it is still accepted (`028` rule preserved).

---

### User Story 2 — Rebalance replication factor onto a subset of a larger cluster (Priority: P1)

An operator runs five storage members with three Raft voters (default). A container keeps RF 3. They rebalance so the three replicas occupy a chosen subset of the five hosts (for example after adding two learners). The system copies durable bytes onto a new host, keeps the target trio able to serve `QUORUM`, and only then removes redundant copies from hosts leaving the target set. Concurrent writes during rebalance remain durable at the container's write quorum; `QUORUM` reads never return a version older than the greatest version a quorum could have observed at the start of the read.

**Why this priority**: Extra hosts in `028` are learners without data movement; N>3 capacity requires placing RF onto a subset and copying bytes.

**Independent Test**: Five-process test with RF 3 container, admitted learners, rebalance target subset that swaps one host for a learner, interleaved `SET` at `TWO` and `QUORUM` `GET` during move; after completion, describe replica set matches target and stale copy on retired host is not consulted for quorum.

**Acceptance Scenarios**:

1. **Given** five admitted storage members, three voters, and a container at RF 3 whose replicas initially sit on hosts {A,B,C}, **When** the operator starts rebalance to target {A,B,D} where D was a learner with no copy, **Then** the system copies the latest acknowledged versions for all keys onto D before D joins the committed replica list for that container.
2. **Given** rebalance in progress, **When** a write commits at the container's write quorum, **Then** the post-rebalance target set holds a version at least as new as that write (either during copy or via subsequent repair), and a `QUORUM` read after rebalance completes returns that value.
3. **Given** the target trio can serve `QUORUM` for the container, **When** redundant copies on hosts no longer in the target set are retired, **Then** `QUORUM` reads do not contact retired copies, and reads still return the latest acknowledged version.
4. **Given** rebalance interrupted by a process `SIGKILL`, **When** the cluster recovers, **Then** rebalance resumes or completes without duplicating logical versions (same `op_id` / HLC rules as `028`) and without losing an acknowledged prefix.
5. **Given** a placement generation change mid-rebalance for an in-flight client op, **When** that op runs, **Then** it fails with `placement_generation_changed` and may be retried; rebalance does not mix acks across generations on one client operation.

---

### User Story 3 — Five-process cluster: learners, voters 3→5, drain, move, remove (Priority: P1)

An operator boots five independent processes, admits two joiners as learners while voters remain three, writes data at RF 3, optionally grows voters to five with a live joint change, adds a learner to a container's replica set via rebalance, drains and removes a host's replica, and verifies `QUORUM` read throughout. Killing a voter during the joint 3→5 step recovers to either the old or new voter set per `028` **FR-009**; container replica sets are unchanged by the voter change alone.

**Why this priority**: Option 2 item 1 acceptance is explicitly five-process add learner / move replica / remove drained host without losing `QUORUM` read.

**Independent Test**: `cargo test -p spacestoraged` five-process integration test (new file under `crates/spacestoraged/tests/`, name chosen in plan) — full scenario below as one or more named tests.

**Acceptance Scenarios**:

1. **Given** a bootstrap process and four joiners admitted over the `011` path on five independent processes, **When** only three identities are voters, **Then** the two additional admitted members are data members and Raft learners and are not voters until `SetVoters` names them.
2. **Given** committed voters `{A,B,C}` and acknowledged writes on an RF 3 container, **When** the operator runs a joint voter change to `{A,B,C,D,E}`, **Then** the new set commits with overlap safety, and the container's replica list is unchanged by that voter change alone.
3. **Given** joint 3→5 in flight, **When** a voter process is `SIGKILL`ed during the joint step, **Then** after restart the cluster recovers to the old three-voter set or the new five-voter set; metadata and client-byte quorums remain coherent.
4. **Given** five members and an RF 3 container, **When** the operator rebalance-moves a replica onto a learner, drains the source replica, removes it from the replica set, and issues `QUORUM` reads throughout, **Then** every read returns the latest acknowledged version at that point in time; the final replica set has three members on the intended hosts.
5. **Given** the five-process proof, **When** membership validation runs in unit tests without extra processes, **Then** `028` **SC-003** predicates still pass (odd sizes, joint overlap, superset vs `replica_drain_required` on undrained drop).

---

### Edge Cases

- **Member drain vs replica drain**: Operator member drain (`011`) stops new tenant connections and new placements cluster-wide; replica drain is per-container and copies bytes off a specific replica. Decommission may require both; this feature owns replica drain and rebalance, not replacing `011` decommission semantics.
- **Drain of last replica on a host**: Removing all of a host's copies for a container requires each departing replica to complete drain; the host may remain a storage member and learner.
- **Replica undrain** (distinct from member undrain in `011`): Operator replica-undrain MAY return a draining replica to candidacy for new placements only while it remains in the committed replica list and removal has not committed. Once removed from the committed set, re-adding is a superset replica-set change only. UI and CLI labels MUST not conflate replica undrain with member undrain.
- **Voter change during rebalance**: Growing or shrinking voters does not by itself add or remove data replicas; concurrent rebalance continues against the container replica list.
- **Single surviving replica during drain**: Write quorum at `TWO` still fails closed when fewer than required durable replicas exist (`028`); drain does not silently lower quorum.
- **Stale copy on retired host**: After retirement, that host must not be counted toward read or write quorum for the container; a `QUORUM` read must not prefer a stale retired copy over the target set.
- **Concurrent drain and rebalance** on the same container: Starting the second operation while the first is in progress MUST fail with a named conflict error; the system MUST NOT interleave two plans on one container. The operator must wait for completion or cancel the blocking plan. No duplicate logical versions from overlapping moves; no mixed placement generations on one client operation (`placement_generation_changed`).
- **QUORUM read repair during drain**: Repair toward a draining replica may complete until removal; after removal, repair targets only committed replicas.

## Constitution-Informed Constraints *(mandatory for planning)*

Planning MUST verify these; violations need Complexity Tracking or the change does not proceed.

- **CC-001 — Raft metadata, leaderless data (Principle XII).** Client bytes are never a Raft payload. Drain and rebalance copy through the existing replication coordinator and internode replication frames; they do not introduce a second consensus implementation for data.
- **CC-002 — Durable quorum on a blocking pool (Principles II and VIII).** Copies and acks during drain/rebalance use the same durability contract as `028` / `013`. Fsync runs on the blocking pool; success is not returned before durable quorum where required.
- **CC-003 — Quorum against the replica list (Principles VI, VII, and VIII).** Write and read levels stay `QuorumLevel` against the pinned replica list for each op. Rebalance plans target lists; quorum is not computed from process count or voter count.
- **CC-004 — Odd voter sets, explicit membership (Principles III and XII).** Live 3→5 uses joint change with overlap; admit does not grant a vote. Five-process proof does not mandate 5 voters by default — only that 3→5 is proven when requested.
- **CC-005 — Namespace and roles stay controller-owned (Principles IX and XIII).** Replica-set and drain/rebalance mutations are authorized operations on the control plane / placement surfaces; this feature does not add tenancy stores or invoicing.
- **CC-006 — Observability contract unchanged (Principle X).** `/metrics` stays unauthenticated. New counters for rebalance progress are allowed; locking metrics is out of scope.
- **CC-007 — Protocols keep their ports (Principle V).** Acceptance uses Redis for the byte-quorum proof path as in `028`; other catalog protocols share the coordinator but are not the first five-process kill/drain proof unless plan adds a thin second assertion.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: The system MUST let an operator mark a specific replica (member identity plus container scope) as draining. While draining, that replica MUST NOT be chosen for new placements on that container. In-flight tenant work on that replica MUST complete within the request timeout owned by `001` / `011`.
- **FR-002**: Remaining replicas on the container MUST continue serving reads and writes at the container's declared quorum levels while one replica drains. Writes during drain MUST achieve the container's write quorum against the full still-committed replica list, including the draining replica until removal commits. Drain MUST NOT silently lower replication factor or effective quorum levels. Drain MUST NOT pause the whole cluster.
- **FR-003**: The system MUST report drain progress and completion per container and replica (for example keys copied, bytes remaining, or explicit `complete`). Completion MUST mean every key that had a durable version on the draining replica is durably present on each replica that will remain in the set after the pending removal.
- **FR-004**: A replica-set change that removes or replaces a member MUST return `replica_drain_required` until drain for that member on that container is complete. A superset change MUST remain allowed. Rules from `028` **FR-008** MUST NOT weaken.
- **FR-005**: After drain completes, a replica-set change that drops the drained member MUST succeed and commit. After commit, `QUORUM` reads MUST use only the committed replica list.
- **FR-006**: After removal, a `QUORUM` read of any key that was durably acknowledged at the container's write quorum before drain began MUST return a version at least as new as that acknowledged write (same HLC / tombstone rules as `028`).
- **FR-007**: The system MUST support rebalance that, given a target replica set of size equal to the container's replication factor, copies durable client bytes onto hosts that enter the set and retires copies on hosts that leave the set only after the target set can satisfy `QUORUM` reads for the container.
- **FR-008**: During rebalance, writes that achieve the container's write quorum MUST remain readable at `QUORUM` after rebalance completes. `QUORUM` reads during rebalance MUST NOT return a version older than the greatest version a quorum of the committed replica list could return at read time (subject to `placement_generation_changed` on pinned ops).
- **FR-009**: Rebalance MUST be interruptible by process crash. After recovery, the plan MUST resume or complete without losing acknowledged prefixes and without creating a second logical version for the same client operation (`op_id` dedup as `028`).
- **FR-010**: CI acceptance MUST boot five independent `spacestoraged` processes with distinct data directories and ports, using the same spawn conventions as `028`. In-process labs MUST NOT substitute for this proof.
- **FR-011**: On the five-process cluster, admitting two further members MUST leave them as data members and Raft learners until a voter-set change; the voter set MUST stay at three until an explicit odd-sized `SetVoters` names additional voters (`028` admit-before-vote).
- **FR-012**: The five-process suite MUST include a live joint voter change from 3 to 5 that satisfies overlap safety (`028` **FR-009**). Crash during the joint step MUST recover to the old or new set. Container replica sets MUST NOT change solely because voters changed.
- **FR-013**: The five-process suite MUST demonstrate, in one coordinated scenario: add a learner as a data replica via rebalance, drain a replica on a host slated for removal, remove that replica from the set, and assert `QUORUM` reads return the latest acknowledged version after each phase.
- **FR-014**: Default topology rules from `028` **FR-004** MUST remain: RF default 3 on multi-host clusters, three voters unless operator sets five, learners for non-voter hosts. This feature adds drain and rebalance without changing those defaults.
- **FR-015**: Operator-visible errors MUST preserve existing codes where applicable: `replica_drain_required`, `placement_generation_changed`, `op_id_conflict`, and quorum failures naming misses (`028`).
- **FR-016**: Replica drain MUST be describable separately from member drain (`011`): operators can see which replicas are draining, per container, without conflating cluster membership `draining` state with data-copy drain state.
- **FR-017**: Retiring a redundant copy after rebalance MUST NOT delete the only durable copy of a key until the target set holds that version durably.
- **FR-018**: Unit tests from `028` **SC-003** (odd voter sets, joint 3-to-5 overlap, superset vs undrained drop) MUST remain passing; this feature does not regress membership predicates.
- **FR-019**: The system MUST support **replica-undrain** (operator naming distinct from member undrain in `011`) only while the replica remains in the committed list and removal has not committed; after drop, re-adding the member MUST use a superset replica-set change.
- **FR-020**: Starting replica drain or rebalance on a container that already has the other operation in progress MUST fail with a named conflict error; the system MUST NOT run two plans concurrently on the same container.

### Key Entities

- **Draining replica**: A replica row (container + member identity) in a draining state: no new placements, copy in progress or complete, still readable until removal if not stale per HLC rules.
- **Drain completion**: Per-container signal that all keys on the draining replica are durably held on the post-removal replica set.
- **Rebalance plan**: Target replica set for a container, source and destination hosts, generation pin, and progress state resumable after crash.
- **Target replica subset**: Size equals container replication factor; chosen from admitted storage members in the source `quorum_domain`.
- **Retired copy**: Bytes on a host no longer in the committed replica list; excluded from quorum computation.
- **Committed replica list**: Per-container set used for `QuorumLevel` math; distinct from the Raft voter set.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: A three-process test marks one RF 3 replica draining, completes drain, removes it from the replica set, and `QUORUM` `GET` on survivors returns pre-drain acknowledged values; an undrained drop in the same harness still returns `replica_drain_required`.
- **SC-002**: A five-process test places RF 3 on a chosen subset of five hosts via rebalance, completes with the committed replica list matching the target, and `QUORUM` reads during and after rebalance return versions at least as new as concurrent `TWO` writes issued during the move.
- **SC-003**: A five-process test admits two learners while voters remain three, commits a joint 3→5 voter change, and survives `SIGKILL` of a voter during the joint step with recovery to a valid odd voter set and unchanged container replica list from the voter change alone.
- **SC-004**: A five-process test performs add-learner (via rebalance), drain, and remove on one replica without any `QUORUM` read returning a version older than the latest acknowledged version at the time of the read.
- **SC-005**: `028` **SC-003** unit tests continue to pass without modification to their acceptance predicates.
- **SC-006**: Items listed in [What stays deferred](#what-stays-deferred) remain deferred when SC-001–SC-005 are green. Closed ledgers `007` and `009` stay closed.

## What this delivery ships

- Operators can drain a replica, remove it from a container's replica set, and keep `QUORUM` reads of previously acknowledged writes correct.
- Operators can rebalance a container's RF onto a subset of a larger cluster with byte copy and safe retirement of redundant copies.
- CI proves five independent processes: learners, optional live 3→5 voters, rebalance, drain, remove, and `QUORUM` read safety in one production-shaped scenario.
- `028` invariants hold: admit-before-vote, odd voters, `replica_drain_required` without drain, durable write quorum, HLC/tombstone/`op_id` behavior on copies.

## What stays deferred

Record these as still deferred. Do not move them to implemented when `029` goes green.

From `028` and Option 2, **not** in this workstream:

- Client-visible protocol idempotency tokens; tombstone compaction with HLC retention for max replica lag.
- Extra Raft groups per namespace; background anti-entropy beyond `QUORUM`-read repair.
- Placement anti-affinity, repair streams, hinted handoff, cross-domain followers (`004` / `012`; Option 2 #10).
- ClickHouse and OpenSearch across processes; vector and timeseries coordinator mount; backup / `CBAK` restore to fresh data dir; billing; OTLP; durable audit; `/metrics` auth.
- One-command multi-process orchestration; auto-bootstrap on every membership start.
- Protocol refusals and deliberate non-goals listed in `028` and `016`.
- Invoicing, UI polish, stock-client parity workstreams (Option 2 #3–#9 and hardening items).

Later Option 2 items (coordinator under vector/ts, CH/OS process proofs, backup DR, observability wiring) remain separate specs.

## Assumptions

- `028` milestones 1–3 (three-process raft, Redis quorum, CLI/sessions) are the baseline; this spec extends rather than rewrites them.
- The first byte-quorum acceptance path remains Redis on the shared coordinator, as in `028` User Story 3; extending the same proof to a second protocol is optional hardening, not a gate for SC-001–SC-004.
- Member decommission copy semantics in `011` remain authoritative for membership removal; this feature supplies the replica-list drain/rebalance mechanics `004`/`028` deferred.
- Control plane surfaces expose drain/rebalance status to operators (CLI or admin HTTP); exact command names are planned in `/speckit-plan`, not fixed here.
- Containers under test use persistent storage and the default RF 3 / write `TWO` / read `ONE` product defaults on multi-node clusters unless a scenario explicitly tests another eligible combination.