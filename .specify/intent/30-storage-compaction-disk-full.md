# Intent 30 — Compaction, disk-full, and two-drive honesty

**Proposed spec:** `041-storage-compaction-disk-full`

Split from intent 25 so key-identity policy can land independently.

## Problem

Compaction is a stub. WAL, version log, and tombstones are not compacted, so disk use grows without bound. There is no `disk_full` process test. Two-drive layout exists as an example and is not an operational durability path.

## Outcome

Durable media stay bounded under delete/overwrite load. Compaction drops tombstones only after `013` grace and replica catch-up rules. Disk-full refuses new durable writes without dropping previously acknowledged data. Multi-drive behavior matches the documented durability model or is explicitly refused.

## In scope

- Compaction of WAL/version-log/tombstones under `gc_grace` rules from `013`
- Disk-full process test and degraded-state behavior
- Honest two-drive documentation or implementation
- Compaction MUST NOT resurrect deleted keys

## Out of scope

- Binary-safe key identity (intent 25)
- Hybrid hot-set policy beyond what compaction requires
- Encryption (intent 22)
- Snapshot restore format (intent 21)
