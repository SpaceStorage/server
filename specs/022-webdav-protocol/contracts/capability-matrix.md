# Contract: WebDAV Capability Property Table

**Feature**: `022-webdav-protocol` | Spec FR-011, FR-003–FR-005, FR-086, SC-009 | Extends `015` WebDAV rows and `002` `protocols/webdav.md`

This is the authoritative three-status table owned by this feature (FR-011). It extends intent `15` and aligns with `specs/002-protocol-drivers/contracts/protocols/webdav.md` without replacing it; where this contract adds detail, it governs for complete-product WebDAV implementation and conformance merge.

## Status vocabulary

| Status | Meaning | Runtime | Tests |
|--------|---------|---------|-------|
| **Supported and tested** | MUST work | Success per [operations.md](operations.md) | Suite A dedicated coverage; Suite B where a client uses it |
| **Unsupported by design** | Product non-goal / intent `15` MUST NOT | Explicit RFC 4918 refusal naming the method/report — never silent success | Suite A probes ([suite-a.md](suite-a.md)) |
| **Not yet implemented** | Placeholder until promoted | Predictable documented placeholder naming the capability | Suite A probe; promote via spec change |

## Supported and tested — methods

| Method | HTTP shape (summary) | Notes |
|--------|----------------------|-------|
| OPTIONS | `OPTIONS /` | `DAV: 1, 2`, `Allow`, `MS-Author-Via: DAV`; `401` when auth required |
| GET | `GET /{container}/{key}` | Resource `Range` + `If-*`; canonical carrier for non-native types; collection GET per `collection-get` |
| HEAD | `HEAD /{container}/{key}` | Same headers as GET, no body; collection HEAD per `collection-get` |
| Collection GET/HEAD | `X-SpaceStorage-Opt-Collection-Get: listing\|method-not-allowed` | Per-container; **default `method-not-allowed`** → `405`; `listing` → `200` + synthesized listing |
| PUT | `PUT /{container}/{key}` | `If-Match`/`If-None-Match`, `If:` lock tokens, chunked, `Expect: 100-continue`, `Content-MD5` |
| DELETE | `DELETE /{container}/{key}` or `/{container}` | Resource or collection; top-level = drop container; `409` if the type refuses; partial → `207` |
| PROPFIND | `PROPFIND /{container}/…` | `Depth: 0\|1\|infinity` (infinity capped at 10 000), `allprop`, `propname`, named `prop` |
| PROPPATCH | `PROPPATCH /{container}/{key}` | Dead properties in `user_meta`; live properties protected (`403`/`409`) |
| MKCOL | `MKCOL /{container}` (and inside a container) | Type option; in-container marker object; extended MKCOL (RFC 5689) accepted |
| COPY | `COPY /{container}/{key}` + `Destination` | `Depth`, `Overwrite`; within the namespace |
| MOVE | `MOVE /{container}/{key}` + `Destination` | `Overwrite`; cross-container within the namespace allowed |
| LOCK | `LOCK /{container}/{key}` | Exclusive/shared; `Timeout` (default 3600, max 604800); refresh via `If:`; `Depth: 0\|infinity`; owner XML |
| UNLOCK | `UNLOCK /{container}/{key}` | Requires the matching `Lock-Token` |
| REPORT | `REPORT /{container}` | SpaceStorage type ops only; other reports → `403 supported-report` |

## Supported and tested — property classes

| Class | Notes |
|-------|-------|
| Live properties (`displayname`, `getcontentlength`, `getcontenttype`, `getlastmodified`, `getetag`, `creationdate`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-available-bytes`, `quota-used-bytes`, `{urn:spacestorage}type`, `{urn:spacestorage}created-via`) | Computed from the object layer; protected from `PROPPATCH` → `403`. `quota-*-bytes` report documented values until `07` |
| Dead properties (client-defined, arbitrary namespace) | Stored in object `user_meta` under `dav:<ns>:<name>`; round-trip; removable |
| `allprop` / `propname` / named `prop` | `207` with per-property `200 OK` / `404 Not Found` propstats |

## Supported and tested — lock behaviour

| Behaviour | Notes |
|-----------|-------|
| Exclusive write lock | `lockdiscovery`, `Lock-Token`, `423 Locked` for conflicting writes |
| Shared write lock | Multiple shared holders; exclusive refused while shared held |
| `Depth: 0` and `Depth: infinity` | Applied per RFC |
| `Timeout` and refresh | Default 3600, max 604800; refresh via `If:` token |
| Cross-node lock visibility | Store in the hidden `.webdav_locks` container; any node honours it |

## Unsupported by design

| Capability | Error expectation |
|------------|-------------------|
| ACL (RFC 3744) methods and `access-control` properties | RFC-shaped refusal naming the method/property |
| Versioning / DeltaV (RFC 3253) reports and properties | `403`/`501` naming the report |
| `SEARCH` (RFC 5323) | Refused naming `SEARCH` |
| CalDAV / CardDAV | Refused naming the capability |
| `BIND` / `UNBIND` (RFC 5842) | Refused naming the method |
| Class 3 (RFC 4918 collections extension) claims | `DAV` advertises `1, 2` only |
| General distributed-lock product | WebDAV locks guard WebDAV writes only (intent `15`) |
| WebDAV over WebSockets / non-HTTP transports | Only HTTP/1.1 (keep-alive) and HTTP/2 over TLS |

## Not yet implemented

| Capability | Notes |
|------------|-------|
| `REPORT` bodies beyond the SpaceStorage type op (`expand-property`, `principal-property-search`) | Documented placeholder naming the report until built |
| Native Digest `qop=auth-int` | `qop=auth` supported; `auth-int` returns a documented placeholder |

## Machine-readable twin

Implement MUST emit `webdav-capability-table.json` with the same rows plus `suite_a_pass`, `suite_b_rows[]`, and the git/release tag for the SC-009 audit (FR-086).

## Relationship to `015` and `002`

- `015` MUST/MUST NOT ceiling remains; this table **adds** required method and property-class rows for complete-product WebDAV dialect ownership under FR-011.
- `002` `protocols/webdav.md` remains the wire-contract reference; this feature is authoritative for the complete-product dialect and its conformance.
