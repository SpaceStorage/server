# Intent 27 — Cluster membership lifecycle

**Proposed spec:** `038-cluster-membership-lifecycle`

## Problem

Join, admit, and voter changes exist. The daemon admin surface has no decommission or replace operation. Failure detection records inbound heartbeats but nothing sends them, and quorum/replace do not consult the detector. Deleting the Raft directory on a single bootstrap member re-bootstraps a singleton leader. That single-node result is not multi-node acceptance: a missing Raft directory MUST NOT form a second cluster while peers still hold the old log.

## Outcome

An operator can drain, decommission, and replace a node through documented admin operations. Failure detection marks unreachable peers. Retired identities cannot rejoin. Last-member decommission is refused. A restart with a missing Raft directory refuses to form a second cluster while peers or prior identity exist. Replace MUST NOT silently drop write quorum.

## In scope

- Admin decommission and replace
- Cluster-visible member drain
- Heartbeat send and failure-detector use for replace eligibility
- Refuse unsafe re-bootstrap when peers or prior identity exist
- Process tests for replace, decommission, last-member refuse, and multi-node Raft-dir loss
- Replace keeps honest quorum arithmetic

## Out of scope

- One-command multi-daemon orchestration
- Catalog restore (intent 21)
- Engine-specific replication (intent 26)
- Replace runbook text (intent 29), which waits until this feature lands
