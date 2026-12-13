# Intent 18 — Replica drain, rebalance, and five-process proof

First Option 2 production-cluster workstream after `specs/028-operational-cluster`.

This is **missing functionality** recorded under 028 "What stays deferred" (scaling proof and data movement). It does **not** reopen closed ledgers `007` / `009`, invent new unpaid slice DoD, or check off 009 Deferred non-goals.

## Problem

028 proved three `spacestoraged` processes: odd voter sets in unit tests, joint 3-to-5 *predicates*, replica-set *superset* adds, and `replica_drain_required` when a replica is dropped. Operators still cannot:

- Drain a replica so removal can succeed (removal stays `replica_drain_required`).
- Place a container's configured replication factor onto a **subset** of a larger cluster and copy bytes onto a new host (rebalance).
- Boot five independent processes in CI and raise the voter set from 3 to 5 on that live cluster.

Until those exist, N>3 capacity is blocked: extra hosts can be admitted as storage members / Raft learners, but data cannot move off a host that must leave.

## In scope (this feature only)

1. **Replica drain then remove.** An operator marks a replica (or host) draining. It accepts no new tenant placements, finishes in-flight work (timeout owned by `01` / `011`), remaining replicas keep serving. After drain completes, a replica-set change that drops that member **succeeds**. A drop **without** drain still returns `replica_drain_required`. After removal, a `QUORUM` read of data that had been acknowledged at the previous RF still succeeds (no lost acknowledged writes).

2. **Rebalance onto a larger cluster.** With more members than the container's replication factor (default RF 3 on a five-process cluster), the operator (or control plane) places RF replicas onto a subset, copies durable client bytes onto a newly chosen host, and retires copies that are no longer in the target set **only after** the new set can serve `QUORUM`. A `QUORUM` read during and after the move still returns the latest acknowledged version.

3. **Five-process live proof.** CI boots five independent `spacestoraged` processes (same spawn pattern as 028: `CARGO_BIN_EXE_spacestoraged`, distinct data directories and ports — not in-process labs). Proofs:
   - Admit two further members as data members and Raft **learners**; voter set stays 3 until a voter-set change names them.
   - Live joint change of voters from 3 to 5 using the joint-overlap rules 028 already specified; crash during the joint step recovers to the old set or the new set; data replica sets are not modified by the voter change alone.
   - Add learner / move replica / remove drained host without losing `QUORUM` read.

Default topology reminder from 028 (do not change): larger clusters keep 3 voters unless the operator asks for 5; further hosts are storage members and Raft learners; a container stays at its configured replication factor (default 3).

## Out of scope (stay deferred or parent-owned)

Do **not** specify or implement these here:

- Placement anti-affinity, repair streams, hinted handoff, cross-domain source-log apply (`004` / `012`; Option 2 item 10).
- Client-visible protocol idempotency tokens; tombstone compaction that retains HLC for max replica lag (028 deferred; separate later spec).
- Extra Raft groups per namespace (`GroupId::Namespace`).
- Background anti-entropy beyond repair already attached to a `QUORUM` read in 028.
- ClickHouse / OpenSearch across processes; vector / timeseries on the write coordinator; backup restore to a fresh daemon; billing; OTLP; durable audit; `/metrics` auth.
- One-command multi-daemon orchestration; ControlPlane auto-bootstrap on every membership start.
- Protocol refusals (SERIALIZABLE, MongoDB txns/change streams, Cassandra LWT, S3 lifecycle, Redis RESP3, CH ZK / grants / KILL QUERY, OS scripts / multi-shard create).
- Checking off `docs/milestones/009-full-product.md` Deferred rows.

## Parents

- `specs/028-operational-cluster` — N-node model, three-process proof, `replica_drain_required`, joint 3-to-5 predicates, leaderless Redis (and catalog-path) quorum.
- `specs/011-identity-membership` — drain / undrain / decommission of a **member**.
- `specs/004-distribution-placement` — replica sets, RF, rebalance *semantics* (this feature proves process-level drain/move/remove; it does not implement anti-affinity or repair streams).
- `specs/006-control-plane` — voter vs data member; exclusive-data option remains off by default.
- Constitution XII — Raft for membership/catalogs; leaderless client bytes in the source `quorum_domain`.

## Acceptance

A milestone is done only when its **process** tests pass. Unit tests of drain predicates and joint voter changes are necessary and are not substitutes.

Acceptance MUST spawn independent `spacestoraged` processes. In-process labs (`PeerRaftRegistry`, `ClusterLab`, `boot_three_node`) are harnesses, not acceptance.

Do not silently drop 028 invariants: admit-before-vote; odd voter sets; replica-set drop without drain remains `replica_drain_required`; durable write quorum; `QUORUM` read returns the latest acknowledged version.

## Product language

- Operators and cluster administrators are the actors.
- "Replica drain" is data-copy drain of a replica from a container's replica list, related to but not identical to member `draining` in `011`.
- "Rebalance" here means placing RF onto a subset of a larger membership and copying bytes; not automatic anti-affinity repair.
