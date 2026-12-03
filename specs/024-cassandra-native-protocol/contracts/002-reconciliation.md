# Contract note: reconciling two stale claims in the 002 Cassandra contract

**Feature**: `specs/024-cassandra-native-protocol` | **Reads only**:
`specs/002-protocol-drivers/contracts/protocols/cassandra.md` (not edited by
this feature — out of `/speckit-plan` scope)

The 024 specification checklist flags two rows in the 002 protocol contract
that the shipped 024 behaviour contradicts. This note is the recorded
reconciliation: **002 is historical, 024's contracts describe the shipped
behaviour, and amending 002 is a follow-up change for its owners.** The
honesty files (`docs/cassandra/native-protocol.md`,
`docs/cassandra/limitations.md`) already describe the shipped behaviour, so
no live documentation lags the code (FR-CNP-082).

## Claim 1 — custom payload keys

- **002 says** (Options row): custom payload keys `spacestorage.quorum`,
  `spacestorage.timeout` are honoured (per frame = per query; on
  `STARTUP`/`REGISTER` = session), inspectable via
  `SELECT * FROM system.spacestorage_options`.
- **Shipped behaviour** (FR-CNP-055; `native.rs` decoders): custom payloads
  are parsed as a real `[bytes map]` on `QUERY`/`PREPARE`/`EXECUTE`/`BATCH`
  so the message stays in sync, and then **dropped**. No keys are honoured —
  including `spacestorage.*` keys — nothing is echoed, and no
  custom-payload hook exists. The drop is a documented limitation.
- **Reconciliation**: 002's Options row is stale for the current build; the
  authoritative statement of behaviour is the 024 spec (clarification
  "Custom payloads") and `contracts/header-flags-query-options.md`. If the
  `spacestorage.quorum`/`spacestorage.timeout` options surface is still
  wanted, it is new engine work that belongs to a future feature, not a
  protocol-fidelity pass.

## Claim 2 — topology/status events

- **002 says** (Statements row): `REGISTER` accepted; `SCHEMA_CHANGE` events
  emitted to registered connections, `TOPOLOGY_CHANGE/STATUS_CHANGE` **never
  in v1**.
- **Shipped behaviour** (FR-CNP-062; `engine.rs::attach_peer`): a registered
  connection **does** receive `TOPOLOGY_CHANGE: NEW_NODE` and `STATUS_CHANGE:
  UP` when an in-process peer is attached. No gossip exists, so no
  cross-process `DOWN`/`REMOVED_NODE` is claimed (capability row "Partial").
- **Reconciliation**: 002's "never in v1" is superseded for the in-process
  peer case; the authoritative statement is `contracts/events.md`. The
  boundary is unchanged: cross-process membership events remain unsupported
  and documented as such.

## Follow-up (not this feature)

A small 002-scoped change should amend those two rows (or add a superseded-by
pointer to `specs/024-cassandra-native-protocol/contracts/`). Until then,
readers of the 002 tree should treat this file as the delta record.
