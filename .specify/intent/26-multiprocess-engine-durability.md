# Intent 26 — Multi-process ClickHouse, OpenSearch, and vector durability

**Proposed spec:** `037-multiprocess-engine-durability`

## Problem

ClickHouse `replication_startup` is exercised from in-process conformance labs, not from the node daemon. Live SQL still refuses `ReplicatedMergeTree` as not implemented. OpenSearch crash tests kill the conformance process, not a `spacestoraged` fleet. Vector segment integrity uses a non-stable hasher, and there is no three-process vector durability proof. These engines are advertised as complete-product surfaces.

## Outcome

Either each advertised engine has multi-process durability evidence on independent `spacestoraged` processes, or the product documentation stops advertising that engine as a production cluster surface.

## In scope

- ClickHouse: daemon starts replication or the live refusal stays and docs/README stop claiming cluster replication
- OpenSearch: SIGKILL/restart of `spacestoraged` returns acknowledged documents
- Vector: stable checksum, restart durability, three-process acknowledged write/read
- Time-series/Prometheus: acknowledged samples survive `spacestoraged` SIGKILL and restart; three-process survivor read, or docs stop advertising it as a cluster datatype
- Honest capability matrix updates

## Out of scope

- OpenSearch multi-shard create, SLM, scripts, S3 snapshot repos already refused by name
- ClickHouse Keeper protocol beyond the chosen product-native replication design
- Encryption at rest (intent 22)
- Changing `031` listener limits
