# Intent 25 — Binary-safe key identity

**Proposed spec:** `036-storage-lifecycle-and-binary-keys`

This intent is the key-identity slice of the original storage-lifecycle backlog. Compaction, disk-full, and two-drive honesty move to intent 30 so binary-key policy is not blocked on those items.

## Problem

Catalog projection converts keys with a lossy UTF-8 mapping, so distinct binary keys can collide if any writer stores non-UTF-8 keys. Live Redis currently refuses non-UTF-8 keys with an invalid-UTF-8 error; that refusal is acceptable. Silent collision is not. A “fix” that accepts binary keys MUST keep distinct keys distinct through commit, catalog projection, restart, and restore.

## Outcome

Every protocol that accepts a key either refuses non-UTF-8 keys by name or preserves distinct binary keys through catalog projection, restart, and restore. Distinct accepted keys never return one value.

## In scope

- Binary-safe catalog keys end to end, or a named refusal
- Collision regression with non-UTF-8 keys
- Record the live Redis UTF-8 refusal or store result; silent collision fails
- Restart and restore preserve distinct accepted keys

## Out of scope

- Compaction, disk-full, and two-drive layout (intent 30)
- Encryption (intent 22)
- Snapshot restore format (intent 21)
