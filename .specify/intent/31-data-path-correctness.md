# Intent 31 — Data-path correctness

**Proposed spec:** `042-data-path-correctness`

## Problem

Live probes on 2027-01-01 against unmodified `spacestoraged` processes returned wrong answers and lost acknowledged data. Nothing in `032`–`041` owns these defects.

1. **A node without a replica answers from its own empty copy.** Five processes, replication factor 3, read level `ONE` (the product default). On a member outside the replica list, Redis `GET` of an existing key returned nil, `EXISTS` returned 0, and `SCAN` returned 0 of 10 keys. The same key at `QUORUM` on that node returned the value. `INCR` of a key holding `100`, sent to a non-replica, returned `1`, and the replicas then returned `1`: the acknowledged value was overwritten. `004` FR-045/FR-046 and constitution VI require any member to coordinate with the same result. The probe used Redis; the other catalog-backed protocols share the same local-read default and have not been probed.
2. **Read-modify-write commands lose acknowledged updates.** One process, 8 clients, 400 acknowledged `INCR`: final value 51. Two replicas, 2 clients, 100 acknowledged `INCR`: final value 50. The commands load, compute, and store with no version compare. `EXEC` checks `WATCH` once and then runs the queue with no protection against other sessions (source only, not probed).
3. **A failed PostgreSQL `COMMIT` leaves part of the transaction behind.** `BEGIN`, insert a valid row, insert into a missing table, `COMMIT` returned an error, and the first row stayed readable. `COMMIT` replays buffered statements one at a time and stops at the first error. `005` FR-018 and FR-020 forbid a visible partial commit.
4. **A replica that missed writes is not caught up.** Repair happens only on a `QUORUM` read of that key. Reads default to `ONE`, and scans are local, so a returned replica can serve old data indefinitely. `004` FR-059–FR-062 and `012` FR-017 require catch-up and background repair; `028`–`031` deferred it. `041` needs to know a replica has caught up before it drops tombstones.

## Outcome

Any member gives the same answer for the same request, or refuses by name. An acknowledged update is never silently lost to another acknowledged update. A transaction either applies completely or leaves nothing visible. A replica that missed writes converges without a client having to read each key.

## In scope

- Point reads, existence checks, scans, listings, and counts on a member that holds no replica, on every protocol surface using the shared commit path: Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, MongoDB
- Read-modify-write on any member, including one that holds no replica
- Atomic single-key updates: counters, appends, conditional sets, and mutable collections, on one node and across coordinators
- Redis `MULTI`/`EXEC`/`WATCH` isolation as promised by `017`
- All-or-nothing PostgreSQL `COMMIT`, including failure of a later statement, quorum failure, and coordinator crash
- Catch-up of a returned replica and throttled background repair, with visible progress
- Process tests with more members than the replication factor for every surface above

## Out of scope

- PostgreSQL `SERIALIZABLE`, MongoDB transactions, and every other named refusal
- Changing the default read level from `ONE`. A stale answer from a real replica stays allowed and documented; an answer from a member holding no replica does not
- ClickHouse, OpenSearch, vector, and time-series engine replication (intent 26)
- On-disk format and write throughput (intent 32); tombstone removal policy (intent 30)
- Cross-domain followers and placement anti-affinity
