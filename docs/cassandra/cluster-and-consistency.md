# Cluster, replication and consistency

## Tokens

`keys::murmur3_x64_128` implements the Murmur3 x64 128-bit hash from scratch.
`cassandra_partition_bytes` serializes a partition key the way Cassandra does
(2-byte length prefixes for composite keys), so `partition_token` matches a real
Cassandra `token(pk)`. Internally, storage keys use the order-preserving
`encode_partition_key`; the two encodings are deliberately separate.

`TokenRing` is built from the node's own token(s) plus configured peers and
in-process peers, and dedupes by `host_id` so a peer attached in both directions
appears once. `TokenRing::primary` and `TokenRing::replicas` walk the ring
clockwise.

## Replication strategies

- `SimpleStrategy { replication_factor }` — the next `rf` distinct hosts.
- `NetworkTopologyStrategy { datacenters }` — replicas per datacenter.
- `LocalStrategy` — local only.

A strategy whose class the engine does not implement is stored as `Unsupported`
and refused when it has to drive placement.

`keyspace.replication.describe()` is the human/wire form used by
`system_schema.keyspaces` and the admin schema browser.

## Write path and fan-out

The coordinator writes the mutation to its own WAL and memtable, then sends the
same `Mutation` to each replica that owns the token. Replicas are in-process
peers (`CassandraEngine::attach_peer`); there is no cross-daemon transport yet.

For a replica with no attached engine, the mutation is appended to
`hints.jsonl` as a `HintRecord`. Hint replay happens when a peer is attached
(`replay_hints`) or on demand (`replay_all_hints`, exposed as
`POST /v1/cassandra/hints/replay`). Replay is idempotent because mutations carry
write timestamps.

## Consistency levels

`Consistency::{ANY, ONE, TWO, THREE, QUORUM, LOCAL_QUORUM, EACH_QUORUM,
LOCAL_ONE, ALL, SERIAL, LOCAL_SERIAL}` parse from the protocol's names.

`required(replication_factor)` maps a level to the acknowledgement count:
`ANY`/`ONE`/`LOCAL_ONE` = 1, `TWO` = 2, `THREE` = 3, `QUORUM`/`LOCAL_QUORUM` =
`rf/2 + 1`, `ALL` = `rf`, serial levels use quorum.

- **Writes** count the coordinator plus reachable replicas. If the count is below
  the requirement the write returns `UNAVAILABLE` with the real `required` and
  `alive` numbers. There is no request timeout budget yet, so the engine does not
  currently emit `WRITE_TIMEOUT`; the codec can encode it, and the type exists for
  the storage layer to use when a write times out.
- **Reads** are enforced in `TableAccess::on_partition_read`: a point read that
  cannot reach the required number of replicas returns `UNAVAILABLE`. A full
  scan (`store.scan`) does not enforce a read consistency level — see
  [limitations.md](limitations.md).

## Read repair

After a point read, the coordinator computes a digest of its partition. If a
replica's digest for the same key differs, the coordinator pushes its copy to
the stale replica asynchronously (`tokio::spawn`, only when a runtime handle is
available) and increments `read_repairs`. The admin diagnostics endpoint reports
the counter.

## Repair

`repair_partition_on(peer, keyspace, table, key, local)` compares one partition
with a named peer, pushes the local copy when the digests differ, and returns
whether it repaired anything. It is a targeted partition-level primitive, not a
full anti-entropy repair with Merkle trees; `system_distributed` repair tables
are empty.

## Cluster status

`CassandraEngine::cluster_status()` returns the local node plus configured and
attached peers, their tokens and liveness, per-keyspace replication, per-table
partition/SSTable/memtable/disk numbers, hint backlog, read-repair count,
prepared-statement count and the partitioner name. The admin API serves it at
`GET /v1/cassandra/status` and the console Overview/Nodes tabs render it.

## What a multi-node test does

`crates/handler-cassandra/tests/cluster.rs` creates two engines in one process,
attaches them, creates the same keyspace and table on both (schema is **not**
replicated), writes through one coordinator and reads the replica directly. The
ring test uses token `0` on node A and `i64::MIN` on node B with
`SimpleStrategy replication_factor: 2`, and asserts both replicas receive the
mutation.
