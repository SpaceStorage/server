# SpaceStorage speckit intent blocks

Source of truth: [`../../start`](../../start) (original unstructured product intent).

These files split that intent into **one Spec Kit command per file**. Do not paste `start` into a single `/speckit.specify` run. Spec Kit reads **one feature per specify invocation**; constitution is separate from feature specs.

## How to use

1. Initialize Spec Kit in `spacestorage/server` if `.specify/memory/` and skills are not present yet:

   ```bash
   specify init --here --force --non-interactive --integration cursor-agent --ignore-agent-tools
   ```

   Keep this `intent/` directory. It is input, not generated output.

2. Constitution first (non-negotiable rules):

   ```text
   /speckit.constitution Read .specify/intent/00-constitution.md and apply it as the SpaceStorage constitution.
   ```

3. Then one specify per remaining file, in numeric order. Always attach the file:

   ```text
   /speckit.specify Read .specify/intent/01-runtime-cli-api.md and specify this feature.
   ```

   Repeat for `02` … `16`.

4. After each spec: `/speckit.clarify` if needed, then `/speckit.plan`, `/speckit.tasks`, `/speckit.implement`.

   Do not start `05`–`10` specify until `11`–`16` exist (identity, internode/clocks, durability, authz/keys, compatibility, MVP). Implement against the MVP slice in `16`, not the entire surface at once.

## File map

| File | Spec Kit command | Suggested feature slug | What it covers |
|------|------------------|------------------------|----------------|
| `00-constitution.md` | `/speckit.constitution` | — | Rust/Tokio/monolith, type-driven multiparadigm, protocol-per-port, quorum defaults, observability methodology, governance |
| `01-runtime-cli-api.md` | `/speckit.specify` | `runtime-cli-api` | Process model, thread config, CLI + HTTP/TCP admin surfaces |
| `02-protocols-drivers.md` | `/speckit.specify` | `protocol-drivers` | PostgreSQL, Cassandra, Redis, Elasticsearch, ClickHouse, S3, WebDAV; drivers over abstract types |
| `03-type-system.md` | `/speckit.specify` | `type-system` | L0–L4 primitives, encodings, compression, encryption, expandable lists |
| `04-distribution-placement.md` | `/speckit.specify` | `distribution-placement` | L1 shared: topology ladder, labels, disks, memory, quorum, sync/async replication, anti-affinity |
| `05-query-execution.md` | `/speckit.specify` | `query-execution` | Parser/planner/scheduler/executor, MapReduce, transactions, timeouts, fault tolerance |
| `06-control-plane.md` | `/speckit.specify` | `control-plane` | Cluster/namespace/datatype/node primaries, Raft, restore on boot |
| `07-tenancy-security.md` | `/speckit.specify` | `tenancy-security` | Namespaces, quotas, access policies, RBAC, at-rest encryption |
| `08-observability.md` | `/speckit.specify` | `observability` | Prometheus/OTel metrics catalog, Four Golden Signals, per-namespace metrics/logs, billing |
| `09-admin-ui-ingest.md` | `/speckit.specify` | `admin-ui-ingest` | Cerebro-like and Kibana-like UIs; Kafka/syslog ingest |
| `10-migration-transforms.md` | `/speckit.specify` | `migration-transforms` | Cross-node/namespace migration; datatype/storage-model transforms |
| `11-identity-membership.md` | `/speckit.specify` | `identity-membership` | Cluster/node IDs, seeds, bootstrap, join, drain, decommission, replace |
| `12-internode-and-time.md` | `/speckit.specify` | `internode-and-time` | `internode`/`replication`, `quorum_domain`, source vs log-follower, HLC in-domain, LWW |
| `13-durability-and-recovery.md` | `/speckit.specify` | `durability-and-recovery` | WAL/fsync acks, restore, `gc_grace`/TTL/compaction, snapshot/PITR |
| `14-authz-keys.md` | `/speckit.specify` | `authz-keys` | AuthN, permission vocabulary, explicit TLS/plaintext, master key / KEKs, audit |
| `15-compatibility-and-limits.md` | `/speckit.specify` | `compatibility-and-limits` | Complete-product MUST/MUST NOT, isolation (no SERIALIZABLE), size limits, N/N+1 upgrade |
| `16-mvp-and-nongoals.md` | `/speckit.specify` | `mvp-and-nongoals` | Build slices, first shippable binary (1–5), product non-goals |
| `21-durable-snapshot-restore.md` | `/speckit.specify` | `durable-snapshot-restore` | Snapshot restore through durable commit authority; PITR; cluster restore |
| `22-commit-path-encryption-at-rest.md` | `/speckit.specify` | `commit-path-encryption-at-rest` | Encrypt declared containers on the live commit path |
| `23-tenant-authorization-completeness.md` | `/speckit.specify` | `tenant-authorization-completeness` | ClickHouse tenant roles, fail-closed role checks, custom role admin |
| `24-production-clients-and-operations.md` | `/speckit.specify` | `production-clients-and-operations` | Stock `psql`, TLS PostgreSQL, packaging, CLI validate, quorum defaults |
| `25-storage-lifecycle-and-binary-keys.md` | `/speckit.specify` | `binary-safe-keys` | Named refusal or distinct storage of non-UTF-8 keys |
| `26-multiprocess-engine-durability.md` | `/speckit.specify` | `multiprocess-engine-durability` | ClickHouse/OpenSearch/vector process durability or withdrawn claims |
| `27-cluster-membership-lifecycle.md` | `/speckit.specify` | `cluster-membership-lifecycle` | Decommission, replace, heartbeats, Raft-dir split-brain refuse |
| `28-operator-security-hardening.md` | `/speckit.specify` | `operator-security-hardening` | `/metrics` auth, secret-file mode, static admin retirement, syslog, audit |
| `29-operator-recovery-runbooks.md` | `/speckit.specify` | `operator-recovery-runbooks` | Operator runbooks, README inventory, toolchain docs |
| `30-storage-compaction-disk-full.md` | `/speckit.specify` | `storage-compaction-disk-full` | Compaction, disk-full refusal, two-drive honesty |
| `31-data-path-correctness.md` | `/speckit.specify` | `data-path-correctness` | Same answer from any member, atomic updates, all-or-nothing transactions, replica catch-up |
| `32-scalable-durable-storage.md` | `/speckit.specify` | `scalable-durable-storage` | Shared fsync, memory budget, bounded recovery, durable format |
| `33-production-release-gate.md` | `/speckit.specify` | `production-release-gate` | CI, support tiers, upgrade, soak, stock clients, go/no-go |

Intents `21`–`30` are the 2026-12-31 production-readiness remediation backlog (`specs/032`–`041`). They do not reopen `001`–`031` and do not declare PRODUCTION READY.

Intents `31`–`33` (`specs/042`–`044`) come from the 2027-01-01 review. They cover defects `032`–`041` do not own. Suggested order: `042`, `043`, then `032`, `034`, `035`, `039`, `038`, `033`, `036`, `041`, `037`, `040`, with the CI slice of `044` first and its sign-off last. Only `044` may change the production-readiness verdict.

## Reading rules for Spec Kit

- Treat each file as the **full `$ARGUMENTS`** for that command.
- Preserve MUST-level requirements. Do not drop lists (types, metrics, labels).
- Constitution content stays in `00`. Specify files may repeat a constraint only when the feature cannot be understood without it.
- Metric names, protocol names, and datatype names in these files **are product requirements**, not accidental implementation detail.
- `start` remains the original dump. If a later edit conflicts, prefer the numbered intent file for that domain, then reconcile `start`.
