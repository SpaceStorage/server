# `spacestorage-handler-mongodb`

MongoDB wire protocol (OP_MSG) on a **dedicated** complete-product entrypoint
(`026`). The crate is linked into `spacestoraged` unconditionally; there is no
Cargo feature that selects it.

## What it is

- **Wire**: OP_MSG only (`2013`). Kind-0 body plus kind-1 document sequences.
  Legacy opcodes (`OP_QUERY`, `OP_INSERT`, …) and `OP_COMPRESSED` are refused by
  name; so are the `checksumPresent` / `moreToCome` flags and unknown flag bits.
- **Auth**: SCRAM-SHA-256 against the product `014` principal store
  (`PrincipalRecord::scram`). Other mechanisms are refused with the exact string
  the client sent (`not_supported:SCRAM-SHA-1`, `not_supported:MONGODB-X509`,
  `not_supported:PLAIN`). A principal with no namespace binding is refused at
  authentication, including the product `admin` login; a per-command database
  outside the binding is `unauthorized:<database>` (13).
- **Storage**: one collection is one container, one document is one catalog row.
  The key is the canonical `_id`, the value is the BSON document, with no private
  wrapper. There is no second planner and no second storage engine: reads lower
  to `RelationalPlan` and the `document_scan` executor in `spacestorage-query`.

## Profile fence

`mongodb` is complete-product only. A first-binary configuration that names
`handler mongodb` fails validation with `entrypoint_unknown_handler`
(`FR-MDB-002`); `first_binary_handler_names()` omits it while
`built_handler_names()` and `DialectProfile::CompleteProduct::protocol_handlers`
include it.

## Tests

```bash
cargo test -p spacestorage-handler-mongodb
cargo test -p spacestorage-conformance --features complete-product \
  --test mongodb_wire --test mongodb_profile --test mongodb_handshake \
  --test mongodb_auth --test mongodb_crud --test mongodb_cursor \
  --test mongodb_index --test mongodb_agg --test mongodb_catalog \
  --test mongodb_concern --test mongodb_cross --test mongodb_refuse \
  --test mongodb_limits
```

The driver-interop lab (mongosh plus one official driver against a live
`spacestoraged`) lives in [`tests/mongodb-interop/`](../../tests/mongodb-interop/README.md).
