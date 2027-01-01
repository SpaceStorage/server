# Intent 21 — Durable snapshot restore

**Proposed spec:** `032-durable-snapshot-restore`

## Problem

`POST /v1/restore` reports `completed` while client reads still return the overwritten value. Boot recovery treats the durable commit log as authority, so a completed restore is also lost on restart. Snapshot capture exports a content store that can diverge from the catalog clients read. Snapshot files are written without fsync. `GET /v1/snapshots` returns `501 not_supported`. PITR resolves WAL positions and then discards them. Restore is node-local, so a three-node cluster can keep serving unre restored replicas. Concurrent writes during restore are unfenced.

This is a recoverability failure. Production cannot treat backup/restore as a recovery path.

## Outcome

An operator snapshot restore publishes the same durable authority that client reads and boot recovery use. After restore, a client read returns the snapshot value immediately, after restart, and after a fresh data-directory boot of that restored media. Snapshot files are durable. Cluster snapshot inventory is honest. PITR applies WAL through the requested position and never past the last durable ack. A completed cluster restore leaves every live replica able to serve the restored value, or the job does not report completed until replica rebuild finishes. A crash during restore leaves either the pre-restore durable state or the restored durable state.

## In scope

- Snapshot capture from the same durable authority clients read after an acknowledged write
- Restore through the durable commit format boot hydrates, including catalog projection
- Immediate client-visible restore, restart, second restart, and fresh-directory boot
- Snapshot file and directory durability before backup reports completed
- Honest snapshot listing or an explicit documented refusal that operators cannot miss
- PITR apply of post-snapshot WAL through the mapped position
- Concurrent-write fence or named refusal while restore is in progress
- Multi-node restore or replica rebuild before the job reports completed
- Crash during restore must not split catalog, content, and durable commit log
- Negative tests: restore onto live content without confirm-drop; missing key ref
- A snapshot destination outside the node's own data directories, and restore from it after those directories are lost. Today snapshots are written under `{data_dir}/snapshots`, so losing the disk loses the backup
- Honest coverage: a backup whose scope includes data it does not capture (ClickHouse, OpenSearch, vector, or time-series content) refuses or names the omission, and does not report a plain success
- Cluster metadata needed to use restored data on a new cluster (namespaces, container definitions, principals, roles, key references) is captured, or the job names what the operator must recreate. Secret key material is never written into a snapshot

## Out of scope

- Continuous WAL shipping
- Cross-drive cluster-wide snapshot instant
- Encryption at rest (intent 22)
- Compaction (intent 30)
- Operator restore runbook text (intent 29), which waits until this feature lands
