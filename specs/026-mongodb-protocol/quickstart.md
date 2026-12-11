# Quickstart: MongoDB wire protocol

**Feature**: `specs/026-mongodb-protocol`

Validation guide for after implementation. This file does not contain the handler. Contracts: [`contracts/`](contracts/).

The merge gate is one command. There is no `mongodb` Cargo feature.

```bash
cargo test -p spacestorage-conformance
cargo test -p spacestorage-handler-mongodb
cargo test -p spacestorage-query --lib document_scan
cargo test -p spacestorage-protocol-core --lib signature
```

`cargo test -p spacestorage-conformance` already includes the `mongodb_*.rs` suites named in [`contracts/capability-matrix.md`](contracts/capability-matrix.md). Do not pass `--features` to select them.

## 1. First-binary fence

Same shape as `crates/conformance/tests/release_profile_webdav.rs`.

Config text:

```text
node { name n; }
cluster { bootstrap; }
entrypoint mongodb { address 127.0.0.1; port 27017; handler mongodb; plaintext; }
```

`parse_validate` with `first_binary_handler_names()` and `ValidateOptions::first_binary()` returns `entrypoint_unknown_handler`.

`HANDLER_NAMES` on the complete-product node contains `mongodb`. `DialectProfile::HandlersComplete` does not. `DialectProfile::CompleteProduct` does.

## 2. Live server

Starter config (complete product). Ports for the other handlers stay whatever that deployment already uses; 27017 is only this entrypoint.

```text
node { name mongo-dev; }
cluster { bootstrap; }
runtime { threads 4; }
storage { data_dir "data"; }
entrypoint admin { address 127.0.0.1; port 5900; handler admin; plaintext; }
entrypoint internode { address 127.0.0.1; port 5700; handler internode; plaintext; }
entrypoint replication { address 127.0.0.1; port 5701; handler replication; plaintext; }
entrypoint mongodb { address 127.0.0.1; port 27017; handler mongodb; plaintext; }
```

```bash
cargo run -p spacestoraged -- --config mongo-dev.conf
```

A principal must exist in the product store, with `set_password` (so `ScramVerifier` is filled) and a namespace binding. The bootstrap login used by other protocol tests is the one to reuse. A login with no binding must fail SCRAM — and so must `admin` with no resolvable namespace, which `admit_tenant_login` alone would otherwise accept.

## 3. Driver path (SC-MDB-001, SC-MDB-002)

mongosh, or the official driver, against `mongodb://127.0.0.1:27017`:

1. The first reply to `hello` has `isWritablePrimary: true` and no `setName`.
2. SCRAM-SHA-256 as the bound principal succeeds. SCRAM-SHA-1 fails and the error names `SCRAM-SHA-1`.
3. `use <namespace>` then `db.createCollection("docs")`.
4. `db.docs.insertOne({a: 1})` returns an `insertedId` that is an ObjectId. `find({_id: that})` returns the same document.
5. `updateOne` with `$set`, then `deleteOne`.
6. `createIndex({a: 1}, {unique: true})`, insert two documents with the same `a`, and expect `duplicate_key` with the second document absent. Insert a document whose `_id` already exists: code 11000, and the stored document is unchanged.
7. `aggregate` a pipeline of `$match`, `$group` with `$sum`, and `$sort` only.
8. `db.adminCommand({replSetInitiate: {}})` and a commit of a transaction both fail, and the error names `replSetInitiate` or `commitTransaction`. The collection from step 3 is unchanged.

## 4. Cross-protocol (SC-MDB-003)

Insert `{_id: "doc1", hello: "world"}` through mongosh. With the Redis entrypoint on the same namespace and container `docs`, `GET doc1` returns the BSON bytes of that document, not a JSON re-encoding and not a private envelope. `_id` was a plain string, so the catalog key is `doc1` ([`data-model.md`](data-model.md)).

## 5. Wrong protocol and limits (SC-MDB-005, FR-MDB-100)

Send `GET / HTTP/1.1\r\n\r\n` to port 27017. Within one second the peer receives an OP_MSG document whose `errmsg` is `protocol_mismatch`.

`hello` must report `maxMessageSizeBytes` equal to `limits.max_query_text` and `maxBsonObjectSize` equal to `min(limits.max_value, limits.max_query_text)` — not 16 MiB unless `max_query_text` is that large.

Send a message whose declared length exceeds `limits.max_query_text`: `errmsg` contains `limit_exceeded:query_text` and the connection closes. Insert a document larger than the advertised `maxBsonObjectSize`: `errmsg` contains `limit_exceeded:document`, the write stores nothing, and `find` does not return a truncated document.

## 6. TTL (SC-MDB-006)

`createIndex({exp: 1}, {expireAfterSeconds: 0})` on a date field already in the past. The next `find` and the next `aggregate` omit that document. Within 60 seconds a `find` by `_id` is still empty and the catalog row is gone (the pass interval is 30 seconds).

## 7. What this guide does not do

It does not start a replica set, enable compression, or load GridFS helpers. Those probes belong to `mongodb_refuse.rs` and must fail by name.
