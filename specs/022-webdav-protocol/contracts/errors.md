# Contract: WebDAV Errors

**Feature**: `022-webdav-protocol` | Spec FR-004, FR-005, FR-052, FR-064, Edge Cases | Aligns with `002` `protocols/webdav.md`

## HTTP status forms

RFC 4918 / HTTP status codes; a failure is **never** a `200` with an empty success body.

| Status | When |
|--------|------|
| `400 Bad Request` | malformed request line / XML / `Content-MD5` mismatch on the wire |
| `401 Unauthorized` | no/invalid credentials; both `WWW-Authenticate` challenges ([auth.md](auth.md)) |
| `403 Forbidden` | authz failure; protected live-property write; unsupported capability refusal |
| `404 Not Found` | missing resource; missing named property (inside a `207` propstat) |
| `405 Method Not Allowed` | collection `GET`/`HEAD` under `collection-get=method-not-allowed`; `MKCOL` on an existing collection |
| `409 Conflict` | collection type refuses delete; `MOVE` into own descendant; type/state conflict |
| `412 Precondition Failed` | `Overwrite: F` onto existing destination; wrong lock-token refresh; unmatched `If:` token |
| `416 Range Not Satisfiable` | bad `Range` |
| `423 Locked` | write to a locked resource without the token |
| `501 Not Implemented` | Unsupported by design / NYI where RFC allows `501` |
| `504 Gateway Timeout` | request timeout |

## RFC 4918 concise/XML bodies

- `207 Multi-Status` for `PROPFIND`/`PROPPATCH` and partial `COPY`/`MOVE`/`DELETE`, with per-resource `<D:status>` — never a silent success or silent drop (FR-052).
- Precondition/postcondition XML inside `<D:error>`:
  - `<D:propfind-finite-depth/>` with `403` when `Depth: infinity` exceeds 10 000 entries (no partial tree).
  - `<D:lock-token-submitted/>` when a locked resource is written without the token.
  - `<D:supported-report/>` naming the report when `REPORT` is not a SpaceStorage type op.
- Protected live-property write: a `207` with a `403` (or `409`) `<D:status>` for that property; live value unchanged.

## Refusals naming the capability

**Unsupported by design** and **Not yet implemented** capabilities MUST return an explicit RFC-shaped refusal naming the method/report/capability (never silent success) — probed in Suite A (US10). See the capability table for the list (ACL, versioning/DeltaV, `SEARCH`, CalDAV/CardDAV, `BIND`, class-3, distributed-lock product, non-HTTP transports; and NYI `REPORT` bodies + `qop=auth-int`).

## Extension codes

Where `002` defines `X-SpaceStorage-Error: timeout|quorum_unsatisfiable|not_supported|type_mismatch` on `504/503/501/400`, WebDAV reuses the same extension header so the applied status maps to the same cause.

## Rules

- Unsupported / NYI: **never** `200` with an empty body.
- Extension statuses remain listed in the published capability table.
- Suite A negative cases assert **HTTP status and** the multi-status per-resource status.
- `015` limit failures use named errors carrying limit/current/max.
