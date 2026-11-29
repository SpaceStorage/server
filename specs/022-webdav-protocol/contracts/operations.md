# Contract: WebDAV Operations

**Feature**: `022-webdav-protocol` | Spec FR-001–FR-013, FR-020–FR-027, FR-060–FR-066, FR-050–FR-053 | Aligns with `002` `protocols/webdav.md`

RFC 4918 class 1+2 method semantics over the shared S3 object/bucket layer. Path: first segment = container (bucket) in the credential-bound namespace; `/` = namespace root; remainder = object key; intermediate collections are synthesized from `/`-separated key prefixes (FR-021/FR-022).

## Endpoint

- `entrypoint webdav { address …; tls … | plaintext; }` — distinct port, protocol-per-port (FR-001, `002` FR-003).
- `OPTIONS /` → `DAV: 1, 2`, `Allow: OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK, REPORT`, `MS-Author-Via: DAV`; `401` when the entrypoint requires auth (FR-002, US1 sc.1).
- Request line parsed within **1 s**, else `400` and close (FR-012).

## Method semantics

### GET / HEAD (resource)
- `Range` (`206`/`416`) and conditionals (`If-Match`, `If-None-Match`, `If-Modified-Since`, `If-Unmodified-Since`) per RFC 7232/7233 (FR-061).
- `Content-Type`, `Content-Length`, `ETag`, `Last-Modified` are the **same values S3 exposes** for that container/key (FR-023).
- Non-native type: canonical entity body with `Content-Type: application/vnd.spacestorage.canonical+json; v=1` (R13).

### GET / HEAD (collection) — `collection-get`
- Per-container option set at creation via `X-SpaceStorage-Opt-Collection-Get` (stored in the shared `\0opts` control record; default `method-not-allowed`).
- `listing` → `200 OK` with the documented synthesized collection listing.
- `method-not-allowed` → `405 Method Not Allowed`; listing reachable only via `PROPFIND` (FR-027; US1 sc.8).

### PUT (resource)
- Body streamed through the shared object layer; no full-object RAM (FR-063).
- `If-Match`/`If-None-Match`; `If:` lock tokens; chunked transfer; `Expect: 100-continue` (FR-062).
- `Content-MD5` validated **before** publish; mismatch refused (FR-064).
- Parent collection need not pre-exist (intermediate collections synthesized); an interrupted PUT never publishes a readable resource.
- Success `201` (created) / `200`/`204` per RFC; overwrite is atomic last-writer-wins.

### DELETE
- Resource → removes exactly that object key.
- Collection: `Depth: infinity` removes contained resources per the rules; a non-empty collection without the required depth → `409` where the container type refuses the drop; top-level container delete maps to the drop-container operation (FR-024).
- Partial multi-resource failure → one `207` with per-resource `<D:status>` (FR-052).

### PROPFIND
- `Depth: 0` (self), `Depth: 1` (self + immediate members), `Depth: infinity` (subtree) — default `Depth: infinity` per RFC when absent, subject to the cap (Edge Cases).
- `Depth: infinity` capped at 10 000 entries → `403` + `<D:propfind-finite-depth/>`, **no partial tree** (FR-030, SC-008).
- Selectors: `<D:allprop/>`, `<D:propname/>`, named `<D:prop>`; mixed present/missing → one `207` with `200 OK` / `404 Not Found` propstats (FR-033).
- `PROPFIND /` `Depth: 1` lists every container with `{urn:spacestorage}type` (+`{urn:spacestorage}created-via`), omitting none (FR-034).
- Response: `207 Multi-Status`, `Content-Type: application/xml`.
- Hidden system containers (`.`-prefixed, `.webdav_locks`) and control keys (`\0opts`) never appear (FR-025).

### PROPPATCH
- Dead properties stored in object `user_meta` under `dav:<ns>:<name>`; removable via `<D:remove>` (FR-032).
- Live-property write → `207` with `403`/`409` for that property; live value unchanged; the resource is not modified (R10, US2 sc.6).

### MKCOL
- On an existing collection → `405` (FR-026).
- Creates the default type `object_collection` when no type option is given; honors `X-SpaceStorage-Type` and `X-SpaceStorage-Opt-<Name>`; extended body (RFC 5689) with `<spacestorage:type>` accepted (FR-026).
- In-container MKCOL creates a zero-length marker object `<prefix>/` so empty folders persist and list (FR-022).
- Unrecognised `X-SpaceStorage-Opt-Collection-Get` value → refused before creation (FR-027).

### COPY / MOVE
- `Destination` header (absolute URL or absolute path); resolves inside the bound namespace only.
- `COPY` honors `Depth` (`0`/`infinity`) and `Overwrite` (`T`/`F`); `Overwrite: F` on existing destination → `412`, destination unchanged (FR-050).
- `MOVE` honors `Overwrite`, removes the source on success, allows cross-container **within** the namespace; a `Destination` resolving elsewhere → refused, no data touched (FR-051).
- Collection copy/move = prefix copy (reuse shared `copy_object`); into own descendant → `409`, no partial move (FR-053).
- Partial failures → one `207` with per-resource status, never a silent partial success (FR-052).

### LOCK / UNLOCK
See [locks.md](locks.md). Class-2 write locks only; not a distributed-lock product (FR-044).

### REPORT
- `REPORT /{container}` carries SpaceStorage type operations; the operation runs on the shared execution stack (`005`) and returns the canonical `op-result` (FR-011, US9).
- Any other report name → `403` `<D:supported-report>` naming the report, nothing executed (US9 sc.2).
- Canonical carrier: `PUT`/`GET` entity body with `Content-Type: application/vnd.spacestorage.canonical+json; v=1` for any type (R13, US9 sc.3).
- `MKCOL` type option naming a foreign type creates a container of exactly that type, visible through every protocol (US9 sc.4).

## Multi-status (207)

`PROPFIND`/`PROPPATCH` and partial `COPY`/`MOVE`/`DELETE` return `207 Multi-Status` with per-resource `<D:status>` — never a silent success and never a silent drop (FR-052, Edge Cases).

## Common response headers

- `ETag`, `Content-Type`, `Content-Length`/`Last-Modified` on resource responses (identical to S3).
- `DAV`, `Allow`, `MS-Author-Via` on `OPTIONS`.
- `X-SpaceStorage-Applied-Quorum` / `-Timeout` / `X-SpaceStorage-Options-Source` when options are set (see [config-directives.md](config-directives.md)).

## Quorum / timeout options

Headers `X-SpaceStorage-Quorum`, `X-SpaceStorage-Timeout`, `X-SpaceStorage-Session` map into `QueryOptions` on every WebDAV request; administrator/`query_defaults` when unset; the applied values are echoed (FR-009, constitution VIII).

## Classify verb names

Handlers map HTTP methods to uppercase verbs for `compat::classify_webdav`: `OPTIONS`, `GET`, `HEAD`, `PUT`, `DELETE`, `PROPFIND`, `PROPPATCH`, `MKCOL`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`, `REPORT`, plus MustNot verbs `ACL`, `VERSIONING`, `SEARCH`, `CALDAV`, `CARDDAV`, `BIND`.

## Class scope

Class 1 and 2 only (`DAV: 1, 2`). Class 3 collections-extension features are **not** claimed (capability table).
