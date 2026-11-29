# Contract: WebDAV Properties

**Feature**: `022-webdav-protocol` | Spec FR-030–FR-034, US2 | Aligns with `002` `protocols/webdav.md`

`PROPFIND` / `PROPPATCH` behavior. Live properties are computed from the object layer and MUST NOT be stored a second time; dead properties live in object `user_meta`.

## Response envelope

`207 Multi-Status`, `Content-Type: application/xml`, `D:multistatus` with one `<D:response>` per addressed resource. Each response carries `<D:href>` (URI-encoded, RFC 3986) and one or more `<D:propstat>`:

| propstat | Meaning |
|----------|---------|
| `<D:status>HTTP/1.1 200 OK</D:status>` | properties returned in this propstat are present/readable |
| `<D:status>HTTP/1.1 404 Not Found</D:status>` | named properties not present/readable |
| `<D:status>HTTP/1.1 403 Forbidden</D:status>` | `PROPPATCH` attempt to change a protected live property |

Mixed present/missing in one request → a single `207` with both `200` and `404` propstats (FR-033).

## Selectors

- `<D:allprop/>` → every live property plus every dead property.
- `<D:propname/>` → names only, in a `200 OK` propstat (matches the live-property list plus any dead properties present).
- Named `<D:prop>` → only the requested properties; missing ones in a `404` propstat.

## Live properties (protected)

| Property | Source (object layer) |
|----------|-----------------------|
| `displayname` | key tail / container display name |
| `getcontentlength` | object size |
| `getcontenttype` | stored `Content-Type` |
| `getlastmodified` | object `Last-Modified` |
| `getetag` | object ETag (**same value S3 exposes**) |
| `creationdate` | container/object creation timestamp |
| `resourcetype` | empty (resource) or `<D:collection/>` (collection) |
| `supportedlock` | `<D:lockentry>` exclusive + shared write |
| `lockdiscovery` | active locks for the resource (see [locks.md](locks.md)) |
| `quota-available-bytes` / `quota-used-bytes` | documented values until `07` finalizes semantics (`-1` / used bytes) |
| `{urn:spacestorage}type` | container type name |
| `{urn:spacestorage}created-via` | creating protocol/dialect |

Live values MUST be identical to the S3 view of the same container/key (FR-023); they are **never** stored as dead properties (FR-031). A `PROPPATCH` naming a live property MUST return a `207` with `403` (or `409`) for that property and MUST leave the live value unchanged and the file unmodified (FR-032; US2 sc.6).

## Dead properties

- Stored in object `user_meta` under the key `dav:<ns>:<name>` (namespace URI + local name).
- Set via `<D:set><D:prop><Z:author>…</Z:author></D:prop></D:set>`; a subsequent `PROPFIND` returns the value; the value is visible to the S3 layer as object user metadata (US2 sc.4, cross-dialect FR-083).
- Removed via `<D:remove>`; the subsequent `PROPFIND` no longer returns it (US2 sc.5).
- Arbitrary namespaces are allowed; XML is stored verbatim.

## Depth

`PROPFIND` honors `Depth: 0`, `Depth: 1`, `Depth: infinity` (FR-030). Absent `Depth` defaults to `infinity` per RFC (Edge Cases). `Depth: infinity` over more than 10 000 entries → `403` with `<D:propfind-finite-depth/>` and **no partial tree** (FR-030, SC-008).

## Namespace root

`PROPFIND /` `Depth: 1` lists every container in the bound namespace as a collection with live property `{urn:spacestorage}type` (and `{urn:spacestorage}created-via`); no container is omitted and no hidden system container appears (FR-034, FR-025).

## S3 agreement

For any container/key, `getcontentlength`/`getcontenttype`/`getlastmodified`/`getetag` returned by `PROPFIND` MUST equal what `019` S3 reports for the same object (`HeadObject`/`GetObject`), and `dav:*` user metadata MUST be visible to S3 as object user metadata (FR-023, FR-083).
