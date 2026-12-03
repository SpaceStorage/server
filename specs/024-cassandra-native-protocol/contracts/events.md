# Contract: events

**Feature**: `specs/024-cassandra-native-protocol` | **Surface**: `REGISTER`,
`EVENT` pushes | **Code**: `crates/handler-cassandra/src/events.rs`,
`engine.rs` (broadcast channel, `attach_peer`, event emission), `handler.rs`
(`serve_engine` event select loop), `native.rs` (`encode_event`,
`decode_register`)

## REGISTER — FR-CNP-060

- Body: `[string list]` of event types.
- Accepted, case-insensitively: `SCHEMA_CHANGE`, `TOPOLOGY_CHANGE`,
  `STATUS_CHANGE` (normalised; `schema_change` is accepted per the spec's edge
  case).
- Any other value → `ERROR PROTOCOL_ERROR` naming the value.
- Reply: `READY` on the request's own stream (the reply echoes it); events later arrive on stream `-1`.

## EVENT push — FR-CNP-061/062

`EVENT` opcode, stream `-1`, body `[string] event type` then the
type-specific payload:

- `SCHEMA_CHANGE`: `[string] change_type` (`CREATED`/`UPDATED`/`DROPPED`),
  `[string] target` (`KEYSPACE`/`TABLE`/`TYPE`/`FUNCTION`/`AGGREGATE`),
  `[string] keyspace`, and the target name when not a keyspace — pushed for
  every DDL that returns a schema change.
- `TOPOLOGY_CHANGE`: `[string] change_type` (`NEW_NODE`/`REMOVED_NODE`) +
  `[inet]`.
- `STATUS_CHANGE`: `[string] change_type` (`UP`/`DOWN`) + `[inet]`.

**Emission sites in this build**: DDL schema changes (any connection), and
in-process peer attach — `engine.rs::attach_peer` emits
`TOPOLOGY_CHANGE: NEW_NODE` and `STATUS_CHANGE: UP` to registered connections.
There is no gossip, so `DOWN`/`REMOVED_NODE` are **never claimed** for
memberships this build cannot observe (FR-CNP-062; capability row "Partial").

## Delivery semantics — FR-CNP-063/064 (documented deviation)

- The bus is a `tokio::sync::broadcast` channel with capacity **128**
  (`engine.rs`); each registered connection holds a receiver drained in the
  connection's `select!` loop alongside request handling.
- Event delivery **never blocks request handling**: the loop multiplexes
  socket reads and event receives, and other connections are independent
  tasks.
- A reader that falls more than 128 events behind receives
  `RecvError::Lagged`: the missed events are **dropped** and the connection
  stays usable. There is no per-connection queue that can grow without bound.
- **Deviation from Cassandra**: Cassandra applies per-channel backpressure;
  this build drops instead. Reason (spec clarification Q2): one stalled driver
  must not become a memory leak, events are advisory, and drivers refresh
  schema on their own schedule. A closed connection was rejected because it
  punishes a slow but healthy client.

## Evidence

| Claim | Test |
| --- | --- |
| REGISTER + cross-connection schema events | `register_receives_schema_change_events` |

**Gaps carried to the work list**: FR-CNP-063/064 — no test yet proves (a) a
stalled reader does not delay other connections and (b) its missed events are
dropped (the `Lagged(_) => {}` path) while the connection remains usable.
FR-CNP-062's `NEW_NODE`/`UP` from `attach_peer` is likewise implemented but
not pinned by a wire test.
