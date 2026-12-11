# Contract: OP_MSG wire

**Feature**: `026-mongodb-protocol` | FR-MDB-001, FR-MDB-003, FR-MDB-004, FR-MDB-005, FR-MDB-010, FR-MDB-011

## Header

Little-endian:

| Offset | Type | Field |
| --- | --- | --- |
| 0 | int32 | `messageLength`, including the header |
| 4 | int32 | `requestID` |
| 8 | int32 | `responseTo` (0 on requests) |
| 12 | int32 | `opCode` |

`messageLength` must be at least 16 and at most `limits.max_query_text`. A larger declared length is `limit_exceeded:query_text` and the socket closes. The bytes are not truncated into a shorter document.

## Signature (`ProtocolFamily::MongoDb`)

`peek_signature` deadline is 1 second (`DEFAULT_HANDSHAKE_TIMEOUT`).

| Bytes | Result |
| --- | --- |
| Fewer than 16 before the deadline | `NeedMore`, then `handshake_timeout` if the deadline passes |
| `opCode` is 2013, 2012, 2001, 2002, 2004, 2005, 2006, 2007, or 1, and the length is in range | match (this protocol) |
| Anything else, including HTTP, RESP, PostgreSQL startup, CQL, ClickHouse hello | mismatch |

Mismatch writes one OP_MSG body and closes:

```text
{ "ok": 0, "errmsg": "protocol_mismatch", "code": 17, "codeName": "ProtocolError" }
```

The body is what `MismatchRefusal` stores for `ProtocolFamily::MongoDb`.

## OP_MSG (opcode 2013)

After the header:

| Field | Type |
| --- | --- |
| `flagBits` | uint32 |
| sections | one or more, until `messageLength` bytes are consumed |

Section kind `0`: int8 `0`, then one BSON document.

Section kind `1`: int8 `1`, int32 size, cstring identifier (`documents`, `updates`, `deletes`, …), then BSON documents filling that size.

| Flag | Bit | Behaviour |
| --- | --- | --- |
| `checksumPresent` | 0 | refused `not_supported:checksumPresent` before the command. No checksum is computed. |
| `moreToCome` | 1 | refused `not_supported:moreToCome` before the command. No write. |
| `exhaustAllowed` | 16 | accepted. The reply is one message. The handler does not stream exhaust. |

No other flag bit may be set. An unknown bit is `not_supported:flagBits`.

The reply is opcode 2013, `responseTo` = request `requestID`, kind-0 body, flags 0.

## Legacy opcodes

Recognized by the signature, then refused. The handler writes the OP_MSG error below and closes. It does not run the command and it does not answer with `OP_REPLY`.

| Opcode | Name in the error |
| --- | --- |
| 1 | `OP_REPLY` |
| 2001 | `OP_UPDATE` |
| 2002 | `OP_INSERT` |
| 2004 | `OP_QUERY` |
| 2005 | `OP_GET_MORE` |
| 2006 | `OP_DELETE` |
| 2007 | `OP_KILL_CURSORS` |
| 2012 | `OP_COMPRESSED` |

```text
{ "ok": 0, "errmsg": "not_supported:<NAME>", "code": 17, "codeName": "ProtocolError" }
```

## `hello` and `isMaster`

Both succeed without authentication and without a user database. Body (fields that must be present):

```text
{
  "ok": 1,
  "ismaster": true,
  "isWritablePrimary": true,
  "minWireVersion": 6,
  "maxWireVersion": 17,
  "maxBsonObjectSize": <limits.max_value>,
  "maxMessageSizeBytes": <limits.max_query_text>,
  "maxWriteBatchSize": 1000,
  "readOnly": false
}
```

The document must not contain `setName`, `hosts`, `msg`, `compression`, `$clusterTime`, or `logicalSessionTimeoutMinutes`. Omitting the session timeout is how a standalone tells the driver not to start sessions.

When the client sent `saslSupportedMechs: "<db>.<user>"`, the reply also contains `saslSupportedMechs: ["SCRAM-SHA-256"]`.

`buildInfo` returns `ok: 1`, `version` a stable product string that does not claim to be a MongoDB release number, `gitVersion` empty or the product build id, `modules: []`, and no replica or shard fields. `ping` returns `{ok: 1}`. Neither requires a user database.

## Compression

`hello` omits `compression`. A client that compresses anyway is the `OP_COMPRESSED` refusal above.
