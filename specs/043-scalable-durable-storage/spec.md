# Feature Specification: Scalable Durable Storage

**Feature Branch**: `043-scalable-durable-storage`

**Created**: 2027-01-01

**Status**: Draft

**Input**: Intent `.specify/intent/32-scalable-durable-storage.md`; 2027-01-01 production-readiness review (measured write scaling, memory footprint, and start-time defects on the live commit path).

## Scope Note

The unified commit path honors `013` durability and `030` compare/replay semantics, but its durable layout caps dataset size near RAM and flattens write throughput as clients increase. Measured on 2027-01-01 with a **release build on a macOS laptop**, one `spacestoraged` process, 100-byte values: **105**, **117**, and **119** durable writes per second at **1**, **8**, and **32** concurrent clients. Adding **20 MB** of logical values grew **79 MB** resident memory, **66 MB** version log, and **21 MB** of per-drive durable log bytes. Absolute numbers are hardware-dependent; acceptance uses **ratio targets** below, not those absolutes.

This feature replaces the commit-path durable format so a node can hold data several times larger than its memory budget, scale writes with concurrent clients via shared durability sync, and bound restart work to a **recovery tail** (recent durable history) instead of full history. It MUST land before `032`, `033`, and `041` consume the format they build on. It does not change quorum levels, weaken durability sync, or declare production readiness.

**Builds on**

- Durable ack, per-drive durable logs, hybrid and memory-mode semantics, format version refuse — `013`
- Value and connection limits — `015`
- Unified commit path: `op_id`, idempotency, expected-version compare, migration read semantics — `030`
- Cluster safety and bounded request memory — `031`
- Process correctness fixtures — `028`, `029`

**Delivers**

- Versioned durable commit-path records with checksums and a bounded recovery tail
- Shared durability sync across concurrent durable commits while preserving per-key ordering and compare atomicity
- Configured memory budget for persistent and hybrid commit-path data; uncached values read from disk
- Point reads and ordered scans without loading an entire container into memory
- Request-path work that does not block on locks held across durability calls (constitution II)
- One-way, interruptible upgrade of an existing data directory with old data retained until the new format verifies
- Documented capacity and performance recording method

## User Scenarios & Testing *(mandatory)*

### User Story 1 - Write throughput scales with concurrent clients (Priority: P1)

An operator runs durable writes with durability sync enabled and standard ack semantics. As concurrent clients increase, sustained durable write rate rises materially on the same hardware.

**Why this priority**: Flat throughput under load blocks real deployments.

**Independent Test**: Fixture: 1 vs 32 concurrent clients, same key distribution and value size; compare durable writes per second with durability sync on.

**Acceptance Scenarios**:

1. **Given** durability-sync-enabled durable writes and one client, **When** the baseline rate is measured, **Then** 32 concurrent clients achieve at least the configured multiple of that rate on the same node and hardware (default **8×**, see Assumptions).
2. **Given** shared durability sync across concurrent commits, **When** two clients write different keys concurrently, **Then** each counted ack still means the durable record is synced per `013`.

---

### User Story 2 - Dataset larger than memory budget (Priority: P1)

A persistent or hybrid container holds acknowledged data at least several times the configured commit-path memory budget. Reads, writes, and ordered scans succeed; process memory stays within the budget plus documented overhead.

**Why this priority**: Entire-dataset RAM residency prevents production dataset sizes.

**Independent Test**: Load logical data ≥ configured multiple of budget (default **4×**); read, overwrite, full ordered scan, restart; assert memory ceiling.

**Acceptance Scenarios**:

1. **Given** logical value bytes at least **4×** the configured memory budget (default), **When** a client reads, writes, and scans in key order, **Then** operations succeed and resident commit-path memory stays within budget plus documented overhead.
2. **Given** hybrid and memory-mode containers per `013`, **When** memory-mode uses its declared memory pool and quotas, **Then** behavior matches `013` FR-001 and FR-002; the commit-path memory budget applies to persistent and hybrid data only.

---

### User Story 3 - Recovery tail bounds restart after crash (Priority: P1)

After abrupt process termination (`SIGKILL` fixture), restart replays only a bounded **suffix** of recent durable history (the recovery tail), not the full durable timeline. No acknowledged write is lost. A complete record with a bad checksum is corruption (refuse or named degrade), not a torn tail.

**Why this priority**: Start time and peak memory must not grow unbounded with historical volume.

**Independent Test**: Ack many writes; kill process; restart; verify acks and tail-bounded replay; inject bad checksum on a complete record.

**Acceptance Scenarios**:

1. **Given** acknowledged writes and a fixed recovery-tail policy, **When** the process is killed and restarted, **Then** every prior ack remains readable and replay work is bounded by the recent tail, not total historical bytes.
2. **Given** total durable live data grows **4×** while the recovery tail size is held fixed, **When** the process restarts, **Then** restart duration changes by no more than **25%** (default, see Assumptions).
3. **Given** a complete durable record with invalid checksum, **When** boot validates media, **Then** the node refuses or degrades with a named corruption error; it MUST NOT treat it as a torn tail to truncate silently.

---

### User Story 4 - Safe upgrade from existing data directory (Priority: P1)

An operator upgrades a node in place. The job may stop at any point. Prior on-disk data remains until the new format is verified. Unknown major format versions refuse start by name. Downgrade limits are documented.

**Why this priority**: Format change without safe migration risks data loss.

**Independent Test**: Start upgrade; interrupt mid-job; resume; verify reads; attempt boot with unknown major; document downgrade boundary.

**Acceptance Scenarios**:

1. **Given** an existing data directory on the prior commit-path format, **When** upgrade runs and is interrupted, **Then** resuming completes verification before old files are discarded and acknowledged values remain readable throughout.
2. **Given** media stamped with an unknown major format version, **When** the process starts, **Then** it refuses by name per `013` FR-008.
3. **Given** a mixed-version cluster during rolling upgrade, **When** replicas use old and new local formats, **Then** internode replication and client protocols interoperate on the wire because durable format is node-local.

---

### User Story 5 - Recorded capacity and performance method (Priority: P2)

Maintainers can reproduce capacity and throughput evidence: dataset size, memory, write and read rates, start time, client count, durability-sync policy, and hardware description.

**Independent Test**: Run the documented benchmark harness; artifact lists fields and ratio results.

**Acceptance Scenarios**:

1. **Given** the ratio acceptance fixtures, **When** a maintainer runs the recorded method, **Then** outputs include hardware notes, client counts, and measured ratios against the configured defaults.

### Edge Cases

- A failed shared durability sync MUST fail every durable write that depended on it and MUST acknowledge none of them.
- Expected-version compare MUST remain atomic with append; `op_id` and idempotency-token replay per `030` FR-006 and FR-007; tombstones and placement-generation fencing unchanged.
- Torn-tail handling MUST distinguish incomplete tail records from checksum failure on complete records.
- Reads of keys already durable MUST keep progressing while a durability sync is slow or stalled (slow-fsync injection fixture).
- Request-path work MUST NOT wait on a lock held across a durability or fsync call (constitution II).
- This feature MUST NOT drop a tombstone; `041` owns when obsolete data and tombstones may be reclaimed.
- Process tests for `028`, `029`, `030`, and `031` MUST remain green and unweakened.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Durable commit-path records MUST use a documented major/minor format version, per-record checksums, and a bounded recovery tail (recent durable suffix). Unknown major MUST refuse start by name (`013` FR-008).
- **FR-002**: Concurrent durable commits MUST share durability sync across commits in the same round while preserving per-key ordering, HLC order, and expected-version compare atomic with append (`030` FR-009).
- **FR-003**: Counted write acks for persistent and hybrid containers MUST still meet the durability contract per `013` FR-001; memory-mode acks MUST remain memory-only per `013` FR-002.
- **FR-004**: A configured memory budget MUST cap persistent and hybrid commit-path resident data; values not cached MUST be read from disk without loading an entire container for one key or scan page.
- **FR-005**: Ordered scans MUST progress in key order without requiring the full dataset in memory.
- **FR-006**: `op_id`, idempotency-token replay, tombstones, and placement-generation fence semantics from `030` and `028` MUST be preserved on the new format.
- **FR-007**: Upgrade from the prior commit-path layout MUST be interruptible, MUST retain old data until the new format verifies, and MUST document the downgrade limit.
- **FR-008**: The format MUST store exact key bytes for binary-safe identity (`036` policy); key encoding MUST NOT be lossy.
- **FR-009**: The format MUST leave room for encrypted payloads and key references required by `033`; encryption behavior is not defined here.
- **FR-010**: The format MUST allow `041` to reclaim obsolete durable bytes later; this feature MUST NOT drop tombstones or resurrect deleted keys.
- **FR-011**: Mixed-format replicas in one cluster MUST interoperate on replication and client wires during rolling upgrade.
- **FR-012**: Maintainers MUST have a documented method to record dataset size, memory, read/write rates, start time, and hardware for ratio fixtures.
- **FR-013**: Request-path work (reads, scans, and other client-driven operations on the async executor) MUST NOT block waiting on a lock or mutex held across a durability or fsync call (constitution II).

### Non-Functional Requirements

- **NFR-001**: With durability sync enabled and default ratio targets (Assumptions), **32** concurrent clients MUST achieve at least **8×** the single-client durable write rate on the same hardware.
- **NFR-002**: A dataset at least **4×** the configured memory budget MUST pass read, write, ordered-scan, and restart fixtures within budget plus documented overhead.
- **NFR-003**: For a fixed recovery tail, restart time MUST change by no more than **25%** when total live durable data grows **4×**.
- **NFR-004**: Durable bytes for a freshly written incompressible dataset, excluding obsolete versions, MUST be at most **2.5×** logical value bytes.
- **NFR-005**: While a durability sync is slow or stalled, reads of already-durable keys MUST complete without blocking behind the stall; a slow-fsync injection fixture MUST demonstrate progress.

### Key Entities

- **Durable commit record**: Versioned, checksummed unit of acknowledged persistent/hybrid state in the new layout.
- **Recovery tail**: Bounded suffix of the most recent durable history replayed on start; boot work is capped by this tail, not by total bytes retained on media or by the oldest records in the timeline.
- **Commit-path memory budget**: Operator-configured cap on resident persistent/hybrid commit-path data for a node.
- **Format upgrade job**: Node-local migration retaining prior files until verification succeeds.

## Success Criteria *(mandatory)*

- **SC-001**: Write-scaling fixture: 32 clients ≥ configured multiple of 1-client durable write rate with durability sync on.
- **SC-002**: Oversize-dataset fixture: ≥ **4×** budget passes read, write, scan, restart within memory ceiling.
- **SC-003**: Recovery fixture after abrupt kill (`SIGKILL`): all prior acks readable; replay bounded by recovery-tail policy (recent suffix, not full history).
- **SC-004**: Restart-scaling fixture: ≤ **25%** restart-time growth when live data grows **4×** at fixed tail.
- **SC-005**: Space-efficiency fixture: durable bytes ≤ **2.5×** logical value bytes for incompressible fresh writes.
- **SC-006**: Slow-fsync fixture: durable-key reads complete while durability sync is stalled.
- **SC-007**: Upgrade fixture: interrupt, resume, verify; unknown major refuses by name.
- **SC-008**: `028`, `029`, `030`, and `031` process suites remain fully passing without weakened assertions.
- **SC-009**: Mixed-replica rolling-upgrade fixture: wire interop with node-local format difference.
- **SC-010**: Request-path concurrency fixture during slow durability sync: concurrent reads and scans of already-durable keys complete without blocking on a lock held across the sync (constitution II).

## Assumptions

- Ratio defaults (maintainers MAY change): write-scale multiple **8×** at 32 clients; memory budget dataset multiple **4×**; restart-time growth cap **25%** when data grows **4×**; durable-space cap **2.5×** logical bytes.
- Measured 2027-01-01 laptop baseline is diagnostic only, not a pass/fail absolute.
- Snapshot capture semantics stay `032`; encryption at rest stays `033`; compaction timing and disk-full stay `041`; data-path correctness fixtures stay `042` and are not blocked by this feature.
- Pure Rust dependencies only (constitution I).

## Out of Scope

- When compaction may drop tombstones and disk-full policy (`041`)
- Encrypting payloads and snapshot byte layout (`033`, `032`)
- ClickHouse, OpenSearch, vector, and time-series engine internals
- Weakening durability sync or quorum to gain speed (`013`, constitution VIII)
- Matching emulated database throughput
- Declaring PRODUCTION READY