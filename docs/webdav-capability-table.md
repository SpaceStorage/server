# WebDAV capability property table

Generated from `specs/022-webdav-protocol/contracts/capability-matrix.md` by `scripts/webdav-capability-gen.rs`.

- Tag: `ec3dc11`
- Suite A (protocol conformance) green: `true`
- Suite B (headless interop) all rows passed: `true`
- Suite B rows: curl=pass, cadaver=pass, rclone=pass, duck=pass

Suite A marks are true for Supported rows when this file is regenerated after a green `dialect_webdav_*` run. Suite B is true only when every `tests/webdav-interop/matrix/results.json` row passed.

**Possibly stale collection walks (`030` FR-014).** `PROPFIND` with
`Depth: infinity` walks the local object tree (capped at 10 000 entries). It
does not claim an applied quorum level and may be stale relative to recent
writes or another replica; use depth-zero / depth-one `PROPFIND` or a point read
when you need a counted level.

| Capability | Status | Suite A | Suite B | Notes |
|---|---|---|---|---|
| OPTIONS | supported | true | true | `OPTIONS /` — `DAV: 1, 2`, `Allow`, `MS-Author-Via: DAV`; `401` when auth required |
| GET | supported | true | true | `GET /{container}/{key}` — Resource `Range` + `If-*`; canonical carrier for non-native types; collection GET per `collection-get` |
| HEAD | supported | true | true | `HEAD /{container}/{key}` — Same headers as GET, no body; collection HEAD per `collection-get` |
| Collection GET/HEAD | supported | true | true | `X-SpaceStorage-Opt-Collection-Get: listing\|method-not-allowed` — Per-container; **default `method-not-allowed`** → `405`; `listing` → `200` + synthesized listing |
| PUT | supported | true | true | `PUT /{container}/{key}` — `If-Match`/`If-None-Match`, `If:` lock tokens, chunked, `Expect: 100-continue`, `Content-MD5` |
| DELETE | supported | true | true | `DELETE /{container}/{key}` or `/{container}` — Resource or collection; top-level = drop container; `409` if the type refuses; partial → `207` |
| PROPFIND | supported | true | true | `PROPFIND /{container}/…` — `Depth: 0\|1\|infinity` (infinity capped at 10 000), `allprop`, `propname`, named `prop` |
| PROPPATCH | supported | true | true | `PROPPATCH /{container}/{key}` — Dead properties in `user_meta`; live properties protected (`403`/`409`) |
| MKCOL | supported | true | true | `MKCOL /{container}` (and inside a container) — Type option; in-container marker object; extended MKCOL (RFC 5689) accepted |
| COPY | supported | true | true | `COPY /{container}/{key}` + `Destination` — `Depth`, `Overwrite`; within the namespace |
| MOVE | supported | true | true | `MOVE /{container}/{key}` + `Destination` — `Overwrite`; cross-container within the namespace allowed |
| LOCK | supported | true | true | `LOCK /{container}/{key}` — Exclusive/shared; `Timeout` (default 3600, max 604800); refresh via `If:`; `Depth: 0\|infinity`; owner XML |
| UNLOCK | supported | true | true | `UNLOCK /{container}/{key}` — Requires the matching `Lock-Token` |
| REPORT | supported | true | true | `REPORT /{container}` — SpaceStorage type ops only; other reports → `403 supported-report` |
| Live properties (`displayname`, `getcontentlength`, `getcontenttype`, `getlastmodified`, `getetag`, `creationdate`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-available-bytes`, `quota-used-bytes`, `{urn:spacestorage}type`, `{urn:spacestorage}created-via`) | supported | true | true | Computed from the object layer; protected from `PROPPATCH` → `403`. `quota-*-bytes` report documented values until `07` |
| Dead properties (client-defined, arbitrary namespace) | supported | true | true | Stored in object `user_meta` under `dav:<ns>:<name>`; round-trip; removable |
| `allprop` / `propname` / named `prop` | supported | true | true | `207` with per-property `200 OK` / `404 Not Found` propstats |
| Exclusive write lock | supported | true | true | `lockdiscovery`, `Lock-Token`, `423 Locked` for conflicting writes |
| Shared write lock | supported | true | true | Multiple shared holders; exclusive refused while shared held |
| `Depth: 0` and `Depth: infinity` | supported | true | true | Applied per RFC |
| `Timeout` and refresh | supported | true | true | Default 3600, max 604800; refresh via `If:` token |
| Cross-node lock visibility | supported | true | true | Store in the hidden `.webdav_locks` container; any node honours it |
| ACL (RFC 3744) methods and `access-control` properties | unsupported_by_design | false | false | RFC-shaped refusal naming the method/property (probe: ACL) |
| Versioning / DeltaV (RFC 3253) reports and properties | unsupported_by_design | false | false | `403`/`501` naming the report (probe: VERSIONING) |
| `SEARCH` (RFC 5323) | unsupported_by_design | false | false | Refused naming `SEARCH` (probe: SEARCH) |
| CalDAV / CardDAV | unsupported_by_design | false | false | Refused naming the capability (probe: CALDAV) |
| `BIND` / `UNBIND` (RFC 5842) | unsupported_by_design | false | false | Refused naming the method (probe: BIND) |
| Class 3 (RFC 4918 collections extension) claims | unsupported_by_design | false | false | `DAV` advertises `1, 2` only (probe: CLASS3) |
| General distributed-lock product | unsupported_by_design | false | false | WebDAV locks guard WebDAV writes only (intent `15`) (probe: DISTRIBUTED_LOCK) |
| WebDAV over WebSockets / non-HTTP transports | unsupported_by_design | false | false | Only HTTP/1.1 (keep-alive) and HTTP/2 over TLS (probe: WEBSOCKET) |
| `REPORT` bodies beyond the SpaceStorage type op (`expand-property`, `principal-property-search`) | not_yet_implemented | false | false | Documented placeholder naming the report until built |
| Native Digest `qop=auth-int` | not_yet_implemented | false | false | `qop=auth` supported; `auth-int` returns a documented placeholder |
