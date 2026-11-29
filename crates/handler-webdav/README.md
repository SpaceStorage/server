# `spacestorage-handler-webdav`

RFC 4918 **class 1+2** WebDAV wire dialect for complete-product profiles
(`HandlersComplete` / `CompleteProduct`). `webdav` is **not** in the FirstBinary
build set (FR-013).

This handler is a *protocol adapter*: collections are S3 buckets (containers) in
the credential-bound namespace, resources are S3 object keys, and the object
body / `Content-Type` / ETag / size / `Last-Modified` / user metadata come from
the **same** object layer S3 uses, re-exported as the narrow `object_layer`
facade in `spacestorage-handler-s3` (`crates/handler-s3/src/object_layer.rs`).
There is one object model and no WebDAV-private engine (FR-020; research R2).

## Module map

| Module | Responsibility |
|--------|----------------|
| `lib.rs` | Crate re-exports; `WIRE_VERSION = "RFC4918"`, `HANDLER_NAME = "webdav"` |
| `handler.rs` | Async HTTP/1.1 serve loop: keep-alive, chunked, `Expect: 100-continue`, 1 s request-line guard (`protocol-core::peek_signature`) |
| `router.rs` | **The single classify gate** (`compat::classify_*` before routing/IR) and method/path → operation |
| `dispatch.rs` | Object/bucket operations through the `object_layer` facade; `QueryOptions` from quorum/timeout headers |
| `auth.rs` | Basic + Digest (MD5 `qop=auth`) over the `014` namespace-bound credential |
| `xml.rs` | `207 Multi-Status` / `PROPFIND` / `PROPPATCH` / `LOCK` / error bodies (`quick-xml`) |
| `props.rs` | Live-property model + dead-property `dav:<ns>:<name>` mapping |
| `collections.rs` | Synthesized prefix collections, marker objects, `Depth` walk, 10 000-entry cap |
| `locks.rs` | Hidden `.webdav_locks` store, exclusive/shared matrix, `Depth`/`Timeout`/refresh, `If:` parser |
| `stream.rs` | Async `PUT`/`GET` pump into the shared staged/chunked object path |
| `report.rs` | `REPORT` type ops + the canonical carrier |
| `vector.rs` | Generic vector `TypeOp` emission (020) |

## Streaming invariant

Large `PUT`/`GET` MUST stream through the shared staged/chunked object path and
MUST NOT hold the whole object in handler RAM (FR-063). Peak RSS must not grow
linearly with object size. Fsync / durable-quorum waits run on the dedicated
blocking pool (`spawn_blocking` / the storage durability pool shared with
`handler-s3`), never on a Tokio worker (constitution II; research R8/R18).

## Tests

- **Suite A (live server, the merge gate)** lives in `crates/conformance/tests/`
  (`dialect_webdav_*` + `support/webdav_live.rs`) — see
  `crates/conformance/tests/README.md` for the exact `cargo test` commands.
- **In-crate unit tests** are *supplements, never substitutes* for live HTTP:
  XML round-trip, `If:` parsing, Digest vectors, ETag identity. Run them with:

  ```bash
  cargo test -p spacestorage-handler-webdav
  ```
