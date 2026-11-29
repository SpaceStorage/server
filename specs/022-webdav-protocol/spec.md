# Feature Specification: WebDAV Protocol (Complete Product)

**Feature Branch**: `022-webdav-protocol`

**Created**: 2026-11-28

**Status**: Draft

**Input**: Full WebDAV support (RFC 4918, WebDAV class 1 and 2), complete product. A WebDAV protocol handler on its own entrypoint port that maps stock WebDAV clients onto SpaceStorage object storage and **relies on the existing S3 support (`019`) and the object/bucket layer** rather than inventing a parallel object model. Collections map onto S3 buckets (containers) in the credential-bound namespace; WebDAV resources map onto S3 object keys; intermediate collections are synthesised from `/`-separated key prefixes; object body, `Content-Type`, ETag, size and Last-Modified are the same as S3. Support OPTIONS, GET (Range, conditional), HEAD, PUT, DELETE (resource/collection), PROPFIND (Depth 0/1/infinity), PROPPATCH, MKCOL, COPY, MOVE (Depth, Overwrite), LOCK/UNLOCK (class 2, distributed lock store honoured by any node), and REPORT for SpaceStorage type ops. Basic and Digest auth, credential-bound namespace. A published capability property table with three statuses (supported and tested / unsupported by design / not yet implemented), a protocol conformance suite (Suite A) and a headless stock-client Docker interop harness (Suite B: **`curl` as the universal method/pattern driver**, plus `cadaver`, `davfs2`, `rclone webdav`, and Cyberduck CLI `duck`; **no GUI client is required**). **NOT** in the first binary (`016`).

## Clarifications

Record of specification decisions encoded during this expansion (no open `[NEEDS CLARIFICATION]` markers).

| Topic | Decision |
| --- | --- |
| Relationship to S3 (`019`) | **Rely on S3, do not reinvent it.** WebDAV is a second wire dialect over the *same* object/bucket layer. Collections are S3 buckets (containers) in the credential-bound namespace and resources are S3 object keys. There is **one** object model, **one** shared execution stack (`005` IR), and **no** protocol-private engine or parallel object model. `019`'s object/bucket semantics (body, ETag, size, Last-Modified, `Content-Type`, user metadata) govern and MUST NOT be contradicted. |
| Class scope | **WebDAV class 1 and 2** (RFC 4918). `OPTIONS` returns `DAV: 1, 2` and `MS-Author-Via: DAV`. Class 3 (collections) is not claimed. |
| LOCK / UNLOCK scope | Supported as **per-resource WebDAV write locks** (exclusive and shared), including `Depth` and refresh — **not** as a general distributed-lock product. Intent `15`'s WebDAV MUST NOT ("LOCK/UNLOCK as a distributed lock product") is honoured: locks guard WebDAV writes, they are not a lock-manager API. |
| Lock store location | Locks live in a **hidden system container** (`.webdav_locks`, per namespace) so that **every node honours the same locks**; tokens are `urn:uuid:<v4>` and are visible through `lockdiscovery`. Expired locks are purged lazily. Hidden system containers MUST NOT appear in listings. |
| Namespace binding | **Credential-bound** (FR-009a, intent `14`): a credential with no namespace binding is refused at authentication; no namespace prefix appears in any collection or resource path. Reaching another namespace requires different credentials. |
| Containers and resources | First path segment = container (S3 bucket) in the credential-bound namespace; `/` is the namespace root (a synthetic collection listing containers). Resources are object keys; intermediate collections are **synthesised from `/`-separated key prefixes**. `MKCOL` inside a container creates a zero-length marker object `<prefix>/` so empty folders persist. |
| PROPPATCH | **Dead properties** are stored in object `user_meta` under `dav:<ns>:<name>`. **Live properties** (`getcontentlength`, `getlastmodified`, `getetag`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-*`, `{urn:spacestorage}type`, …) are protected → a write attempt returns a precondition/postcondition failure, never silent success. |
| Multi-status (207) | `207 Multi-Status` is the response for `PROPFIND`/`PROPPATCH` and for partial success/failure of `COPY`/`MOVE`/`DELETE`, with per-resource `<D:status>`. Never a silent success and never a silent drop. |
| Auth | **Basic** (recommended over TLS) and **Digest** (RFC 2617/7616 MD5, `qop=auth`); the Digest realm is the configured **value** of the `protocols.webdav.realm` directive (default `"SpaceStorage"`), **not** the literal directive name. Unauthenticated requests receive `401` with **both** `WWW-Authenticate` challenges. Credentials resolve against the cluster role system; no protocol-private credential store. |
| Type option | `MKCOL /{container}` accepts `X-SpaceStorage-Type: <type>` and `X-SpaceStorage-Opt-<Name>: <value>` (and the extended `MKCOL` body of RFC 5689 with `<spacestorage:type>`); **default `object_collection`**. Any inventory type MUST be creatable from WebDAV (FR-014a of `002`). |
| Method signature guard | The request line MUST be parsed within **1 second**; otherwise `400` and close. |
| Type-report carrier | `REPORT` carries SpaceStorage type operations only; any other report received is refused (`403 supported-report`) naming the report. Canonical carrier is the entity body with `Content-Type: application/vnd.spacestorage.canonical+json; v=1` on `PUT`/`GET` for any type. |
| Infinity depth cap | `PROPFIND Depth: infinity` is capped at 10 000 entries; a larger request returns `403` with `<D:propfind-finite-depth/>` and no partial listing. |
| First binary | **Not** in the first binary. `016` is unchanged; first-binary PostgreSQL/Redis obligations and the Redis dialect of `017` MUST NOT regress. |

### Session 2026-11-28

- Q: How should the GUI-only clients (macOS Finder, Windows Explorer Mini-Redirector) and Nextcloud desktop be exercised when Suite B is defined as a Docker harness orchestrating client images only? → A: **No GUI client is required.** They are **dropped from the mandatory automated Suite B matrix** (GUI-only; MUST NOT be a CI dependency and MUST NOT gate the Definition of Done or any Success Criterion), and are recorded only as optional non-mandatory notes. The mandatory harness is **headless**: **`curl` is the universal driver** and MUST cover **every** WebDAV method and every client-behaviour pattern — including the Mini-Redirector's `OPTIONS` → `PROPFIND` → `LOCK`-before-write flow and Finder's `COPY`/`MOVE` rename flow, replayed as curl scenarios — alongside the containerised headless real clients **`cadaver`**, **`davfs2`**, **`rclone webdav`**, and **Cyberduck CLI (`duck`)**.
- Q: What must the server return for `GET`/`HEAD` on a collection URL, which RFC 4918 leaves server-defined? → A: **A per-container creation option, `collection-get`**, set through the existing `MKCOL` `X-SpaceStorage-Opt-<Name>` mechanism, with values **`listing`** (`GET`/`HEAD` returns `200 OK` with a synthesized collection listing) and **`method-not-allowed`** (`GET`/`HEAD` returns `405 Method Not Allowed`; listing reachable only via `PROPFIND`). **Default: `method-not-allowed`**, overridable per container at creation.
- Q: Is the Digest realm the literal string `protocols.webdav.realm`? → A: **No.** The realm is the configured **value** of the `protocols.webdav.realm` directive, defaulting to `"SpaceStorage"`; every mention of the realm in this spec denotes that value, never the literal directive name.

## User Scenarios & Testing *(mandatory)*

The first binary does **not** include a WebDAV handler (intent `16`). This feature defines the **complete-product WebDAV dialect**, a **WebDAV capability property table** with three statuses, and **two independent test suites** against a live server (no mock-only coverage for mandatory behavior). Because WebDAV relies on the S3 object layer (`019`), consistency between the two dialects is itself a tested behavior.

### User Story 1 — Core resource CRUD and collections via a stock client (Priority: P1)

An operator or end user mounts or points a stock WebDAV client at the SpaceStorage WebDAV entrypoint, creates a collection, uploads a file, reads it back, overwrites it, and deletes both the file and the collection. Each step succeeds with the RFC 4918 status form, and the file bytes round-trip unchanged.

**Why this priority**: Collection + resource CRUD is the irreducible WebDAV promise; nothing else is reachable without it.

**Independent Test**: Execute the **WebDAV protocol conformance suite (Suite A)** core-resource scenarios for one namespace-bound credential on a single node; every successful write is read back and **SHA256** of the body is compared to the fixture.

**Acceptance Scenarios**:

1. **Given** a running WebDAV entrypoint and namespace-bound credentials, **When** the client sends `OPTIONS /`, **Then** the response advertises `DAV: 1, 2`, the `Allow` method set, `MS-Author-Via: DAV`, and `401` is returned for an unauthenticated `OPTIONS` where the entrypoint requires auth.
2. **Given** an authenticated session, **When** the client `MKCOL /{container}`, `PUT /{container}/{key}` with a body, `GET /{container}/{key}`, `HEAD /{container}/{key}`, and `DELETE /{container}/{key}`, **Then** each returns the documented status (`201`/`200`/`204`), `GET` body equals the `PUT` body, and `HEAD` headers (`Content-Type`, `Content-Length`, `ETag`, `Last-Modified`) match the stored object.
3. **Given** a collection with several resources, **When** the client `PROPFIND` the collection with `Depth: 1`, **Then** each resource appears as one `<D:response>` with `getcontentlength`, `getcontenttype`, `getlastmodified`, and `getetag`.
4. **Given** nested `/{container}/a/b/c` resources, **When** the client `PROPFIND /{container}` with `Depth: 1`, **Then** the intermediate collections `a/` and `a/b/` are synthesised from the `/`-separated key prefixes.
5. **Given** an empty collection created with `MKCOL /{container}/empty`, **When** the client `PROPFIND /{container}` with `Depth: 1`, **Then** `empty/` persists as a collection (marker object) rather than disappearing.
6. **Given** an existing resource, **When** the client `PUT` to the same URL again, **Then** the object is overwritten and the new body/ETag/`Last-Modified` are visible; a sequential overwrite never corrupts or duplicates the resource.
7. **Given** a collection, **When** the client `DELETE /{container}` with `Depth: infinity`, **Then** the collection and its contained resources are removed per the documented rules; `DELETE` of a non-empty collection without the required depth returns `409 Conflict` where the collection type refuses the drop.
8. **Given** a container created with `X-SpaceStorage-Opt-Collection-Get: listing`, **When** the client `GET`s the collection URL, **Then** `200 OK` returns the documented synthesized collection listing; **Given** a container created without the option (the default `method-not-allowed`), **When** the client `GET`s or `HEAD`s the collection, **Then** `405 Method Not Allowed` is returned and the listing is reachable only via `PROPFIND`.

---

### User Story 2 — Listing, live properties, and dead properties (Priority: P1)

A client browses a collection and inspects properties. Live properties are computed from the S3 object layer (never stored twice); dead properties set by the client round-trip. `allprop`, `propname`, and named `prop` requests all behave per RFC 4918.

**Why this priority**: `PROPFIND`/`PROPPATCH` are what stock clients (davfs2, Cyberduck, rclone) use to render a listing and to persist their own metadata.

**Independent Test**: Suite A property scenarios: `allprop`, `propname`, named `prop`, and `PROPPATCH` set/remove of a dead property, each verified against fixtures; live-property protection verified by an attempted write.

**Acceptance Scenarios**:

1. **Given** a collection with resources, **When** the client `PROPFIND` with `<D:allprop/>`, **Then** every documented live property is present with values derived from the S3 object (same ETag, size, `Content-Type`, and Last-Modified as the S3 handler reports).
2. **Given** a resource, **When** the client `PROPFIND` with `<D:propname/>`, **Then** only property *names* are returned in a `200 OK` propstat, and the set matches the documented live-property list plus any dead properties present.
3. **Given** a resource, **When** the client `PROPFIND` with a named `<D:prop>` that is not readable, **Then** the missing property appears in a `404 Not Found` propstat while readable ones appear in `200 OK`—within one `207` response.
4. **Given** a resource, **When** the client `PROPPATCH` sets a dead property (`<D:set><D:prop><Z:author>…</Z:author>`), **Then** a subsequent `PROPFIND` returns it with the same value, and it is stored as object user metadata (visible to the S3 layer under `dav:<ns>:<name>`).
5. **Given** a resource with a dead property, **When** the client `PROPPATCH` removes it with `<D:remove>`, **Then** the subsequent `PROPFIND` no longer returns it.
6. **Given** a live property, **When** the client `PROPPATCH` attempts to set it, **Then** the response is a `207` with a `403 Forbidden` (or `409`) status for that property and the live value is unchanged; the file itself is not modified.
7. **Given** `PROPFIND /` at the namespace root, **When** the client requests `Depth: 1`, **Then** every container in the namespace is listed as a collection with live property `{urn:spacestorage}type` (and `{urn:spacestorage}created-via`), and no container is omitted.
8. **Given** `PROPFIND Depth: infinity` over more than 10 000 entries, **When** submitted, **Then** `403` with `<D:propfind-finite-depth/>` is returned and no partial tree is emitted.

---

### User Story 3 — Class 2 locking on one node and across nodes (Priority: P1)

A class 2 client (for example an Office-style writer) takes an exclusive or shared write lock on a resource, writes under the lock, refreshes it, and unlocks. A lock taken on one node is honoured by another node handling the next request to the same resource.

**Why this priority**: Without `LOCK`/`UNLOCK`, class 2 clients and Office-style writers refuse to write; class 2 is a stated product promise.

**Independent Test**: Suite A locking scenarios run on a single node, then a **two-node** scenario takes a lock on node A and asserts that a write guarded by that lock is judged identically on node B (the lock store is shared).

**Acceptance Scenarios**:

1. **Given** a resource, **When** the client sends `LOCK` with an exclusive-write body and a `Timeout` header, **Then** `200 OK` returns a `Lock-Token` header and a `lockdiscovery` body, and the resource's `supportedlock` advertises exclusive and shared write locks.
2. **Given** an exclusive lock held by client A, **When** client B `PUT`s the resource without the lock token, **Then** the write is refused with `423 Locked` and no data is written.
3. **Given** an exclusive lock held by client A, **When** client A `PUT`s with the correct `If:` lock token, **Then** the write succeeds.
4. **Given** a shared lock, **When** two clients take shared locks on the same resource, **Then** both succeed; **When** a third client attempts an exclusive lock, **Then** it is refused with `423 Locked`.
5. **Given** a lock with `Timeout: Second-3600`, **When** the client refreshes it with an `If:` header carrying the token and a new `Timeout`, **Then** the lock is refreshed; a refresh with a token that does not match returns `412 Precondition Failed`.
6. **Given** a lock past its timeout, **When** a later request targets the resource, **Then** the expired lock no longer blocks the write (lazily purged).
7. **Given** a deep lock (`Depth: infinity`) on a collection, **When** a client attempts a locked operation inside it, **Then** the lock applies per the documented `Depth` semantics.
8. **Given** two nodes serving the same namespace, **When** a lock is taken on node A and a conflicting request reaches node B, **Then** node B refuses it with `423 Locked` — locks are honoured by any node.
9. **Given** a `UNLOCK` with the correct `Lock-Token`, **When** submitted, **Then** the lock is removed and a subsequent unguarded write succeeds; `UNLOCK` with a wrong or missing token returns an error and leaves the lock in place.

---

### User Story 4 — COPY and MOVE with Depth and Overwrite (Priority: P1)

A client copies and moves resources and collections within its namespace, controlling depth and overwrite behavior. Overwrite of an existing destination is reported per RFC; cross-collection moves stay inside the credential-bound namespace.

**Why this priority**: davfs2, rclone, and other stock clients drive their rename/duplicate operations through `COPY`/`MOVE`.

**Independent Test**: Suite A `COPY`/`MOVE` scenarios covering Depth 0/infinity, `Overwrite: T`/`F`, cross-collection moves within a namespace, and refusal of cross-namespace attempts.

**Acceptance Scenarios**:

1. **Given** a source resource, **When** the client `COPY` with `Destination` and `Overwrite: F` when the destination exists, **Then** `412 Precondition Failed` is returned and the destination is unchanged.
2. **Given** a source resource, **When** the client `COPY` with `Overwrite: T`, **Then** the destination is replaced and its body/ETag/`Last-Modified` match the new content.
3. **Given** a source collection, **When** the client `COPY` with `Depth: infinity`, **Then** the collection and its descendants are copied; **When** `Depth: 0`, **Then** only the collection (and its properties) is copied without members.
4. **Given** a source resource, **When** the client `MOVE` to a new collection, **Then** the resource exists only at the destination and the source URL returns `404`.
5. **Given** a `MOVE` where the destination is in a different container **within the same namespace**, **When** submitted, **Then** it succeeds per documented rules.
6. **Given** a `Destination` that resolves to another namespace, **When** the client attempts `COPY`/`MOVE`, **Then** the request is refused with the documented error and **no** cross-namespace data is touched.
7. **Given** a partially failing multi-resource `MOVE`/`COPY`, **When** submitted, **Then** a `207 Multi-Status` reports per-resource status rather than a silent partial success.

---

### User Story 5 — Authentication, namespace isolation, and options (Priority: P1)

Clients authenticate with Basic or Digest; a credential decides exactly one namespace; no tenant sees another tenant's containers or resources. Session and per-request options (quorum, timeout, applied-options echo) behave as documented for protocols without native fields.

**Why this priority**: Conflating tenants is a critical data-leak class, and Digest/Basic are the only auth stock clients speak.

**Independent Test**: Suite A isolation scenarios with two namespaces and two credentials; auth scenarios for Basic, Digest, bad password, and unbound credential; options inspection scenario.

**Acceptance Scenarios**:

1. **Given** a credential with **no namespace binding**, **When** any WebDAV request authenticates, **Then** authentication fails with `401` and no session or data access occurs.
2. **Given** two namespaces N1 and N2 that each contain a container of the same name, **When** each credential lists `/`, **Then** each sees only its own container and no namespace prefix appears in names.
3. **Given** two credentials bound to different namespaces, **When** one `PROPFIND`s or `PUT`s a path that exists in both, **Then** neither session reaches the other's data and cross-tenant access is denied.
4. **Given** `Digest` auth with `qop=auth`, **When** the client completes the challenge/response, **Then** the request is authenticated and a wrong password is rejected with `401`.
5. **Given** an unauthenticated request, **When** the entrypoint requires authentication, **Then** `401` is returned with **both** Basic and Digest `WWW-Authenticate` challenges.
6. **Given** a session, **When** the client sets quorum/timeout via the documented option headers, **Then** subsequent requests carry those values and the response echoes the applied options.
7. **Given** a credential valid on the role system but without WebDAV `WRITE` permission on a container, **When** the client `PUT`s with valid auth, **Then** the write is refused with `403 Forbidden` (authentication alone does not bypass authz).

---

### User Story 6 — Consistency with the S3 object layer (Priority: P1)

An object written through WebDAV is the same object that the S3 handler (`019`) sees, and vice versa. Body, `Content-Type`, ETag, size, Last-Modified, and user metadata agree across the two dialects for the same container/key.

**Why this priority**: Relying on S3 is the core design decision; if the two dialects diverge, the "one object model" promise is false.

**Independent Test**: Cross-dialect Suite A scenarios: put via WebDAV → get via S3 and vice versa; compare bytes, `Content-Type`, ETag, size, and Last-Modified; compare user metadata with dead properties.

**Acceptance Scenarios**:

1. **Given** a WebDAV `PUT /{container}/{key}`, **When** the same key is fetched through the S3 handler, **Then** the body bytes and `Content-Type` are identical and the ETag matches.
2. **Given** an S3 `PutObject` into a bucket that is a WebDAV container, **When** the client `PROPFIND`s the collection, **Then** the object appears as a resource with matching size, `getetag`, `getlastmodified`, and `getcontenttype`.
3. **Given** a WebDAV dead property stored for a resource, **When** the resource is fetched via the S3 handler, **Then** the value is present as object user metadata under the documented `dav:` key.
4. **Given** a resource created via WebDAV, **When** it is deleted via the S3 handler, **Then** a subsequent WebDAV `GET` returns `404` and the collection listing no longer contains it.
5. **Given** a container created via WebDAV `MKCOL`, **When** the S3 handler lists buckets, **Then** the container appears as a bucket with the documented default type (or the type set via the option).

---

### User Story 7 — WebDAV protocol conformance suite (Suite A) (Priority: P1)

A maintainer runs **Suite A**: independent tests for every **Supported and tested** method, property class, and lock behavior — positive, negative, malformed, boundary, and multi-status cases — against a running SpaceStorage deployment.

**Why this priority**: Proves the dialect without conflating coverage with any single client.

**Independent Test**: `cargo test` (or documented equivalent) for the WebDAV conformance profile executes Suite A with **zero** mandatory skips and **zero** mock-only mandatory cases.

**Acceptance Scenarios**:

1. **Given** Suite A configuration (endpoint, credentials, containers), **When** the suite runs, **Then** each mandatory method and property class has a dedicated test module and results are pass/fail.
2. **Given** negative cases (malformed XML, missing `Depth`, bad `Destination`, wrong lock token, protected live property), **When** executed, **Then** HTTP status and multi-status per-resource status match the capability property table.
3. **Given** `PROPFIND` boundary conditions (exactly the infinity cap, empty collections, mixed present/missing properties), **When** run, **Then** responses match ground truth inserted by the test.

---

### User Story 8 — Headless stock-client interop harness (Suite B) (Priority: P1)

A maintainer or CI job runs **Suite B**: a **Docker** image or compose stack that exercises a **headless** client set against the same live WebDAV endpoint, covering every WebDAV method and each client's relevant operations (list, upload, download, SHA256 verify, overwrite, move, delete, lock). **`curl` is the universal driver** and MUST cover **every** method and every client-behaviour pattern (including the request sequences GUI clients emit), alongside the containerised headless real clients. **No GUI client is required** and none may gate CI, the Definition of Done, or any Success Criterion.

**Why this priority**: The product promise is real-world client behaviour, and `curl` gives deterministic, containerisable coverage of the full method surface without a GUI dependency.

**Independent Test**: One harness run produces one row per mandatory headless client plus complete `curl` method/pattern coverage, and exits non-zero on any failure.

**Acceptance Scenarios**:

1. **Given** harness config (endpoint, credentials, TLS trust, container), **When** the harness starts, **Then** it does **not** build the SpaceStorage server inside client images; it targets an external running server.
2. **Given** **`curl`** as the universal driver, **When** every WebDAV method (`OPTIONS`, `GET`, `HEAD`, `PUT`, `DELETE`, `PROPFIND`, `PROPPATCH`, `MKCOL`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`, `REPORT`) is exercised with positive and negative cases and read-back, **Then** each method's curl scenario passes.
3. **Given** `curl`, **When** the Mini-Redirector's `OPTIONS` → `PROPFIND` → `LOCK`-before-write flow and Finder's `COPY`/`MOVE` rename flow are replayed as scripted curl scenarios, **Then** both client-behaviour patterns pass.
4. **Given** **cadaver**, **When** its scripted list/put/get/move/delete run, **Then** the row passes.
5. **Given** **davfs2**, **When** a mount, file write, and independent read-back run, **Then** the row passes.
6. **Given** **rclone webdav**, **When** copy/sync and list with checksum verification run, **Then** the row passes.
7. **Given** **Cyberduck CLI (`duck`)**, **When** a scripted upload/list/download/delete run, **Then** the row passes.

---

### User Story 9 — REPORT type operations and the canonical carrier (Priority: P2)

A developer uses the documented `REPORT` surface to invoke SpaceStorage type operations on a container and to carry non-native types via the canonical representation, so the full type system is reachable through WebDAV without a protocol-private model.

**Why this priority**: It is what makes WebDAV a full member of the type system rather than an object-only view; it builds on Stories 1–2.

**Independent Test**: Suite A `REPORT` scenarios: run a documented type op (e.g. a nearest-neighbour operation) and compare the canonical `op-result`; round-trip a non-native type via the canonical carrier.

**Acceptance Scenarios**:

1. **Given** a container of a type with a documented operation, **When** the client sends `REPORT /{container}` with a SpaceStorage `op` body, **Then** `207`/`200` returns the canonical `op-result` body and the operation ran on the shared execution stack.
2. **Given** a `REPORT` with a report name other than the SpaceStorage type op, **When** submitted, **Then** `403 supported-report` is returned naming the report, and nothing is executed.
3. **Given** a container of a non-native type, **When** the client `GET`s a resource, **Then** the type's canonical representation is returned with the canonical `Content-Type`; **When** it `PUT`s the same bytes back unchanged, **Then** the write is accepted and stored with fidelity.
4. **Given** a `MKCOL` with the type option naming a foreign type, **When** submitted, **Then** a container of exactly that type is created and is visible with that type through every protocol.
5. **Given** a `REPORT` whose operation the shared stack does not support, **When** submitted, **Then** a not-supported error naming the operation is returned without partial execution.

---

### User Story 10 — Explicit unsupported surface (Priority: P2)

Clients probing capabilities outside the product ceiling (ACL, versioning/DeltaV, `SEARCH`, CalDAV/CardDAV, `BIND`) receive predictable RFC-shaped errors; the **capability property table** is published and accurate.

**Why this priority**: Prevents false class-3/parity claims and silent failures.

**Independent Test**: Rows marked **Unsupported by design** are probed in Suite A; each returns not-supported/not-implemented naming the method/report, never silent success.

**Acceptance Scenarios**:

1. **Given** a resource, **When** the client invokes an ACL method (RFC 3744) or requests `DAV: access-control`, **Then** the operation is refused per RFC with the method/report named.
2. **Given** a resource, **When** the client invokes a versioning/DeltaV report or property, **Then** it is refused (`403`/`501`) naming the report.
3. **Given** a `SEARCH` (RFC 5323) request, **When** submitted, **Then** it is refused naming `SEARCH`.
4. **Given** a CalDAV/CardDAV or `BIND` request, **When** submitted, **Then** it is refused naming the capability.
5. **Given** any capability marked **Not yet implemented**, **When** invoked before it ships, **Then** a documented placeholder error names it and the capability property table is updated when its status changes to **Supported and tested**.

---

### Edge Cases

- `PUT` to a URL whose parent collection does not exist: parent collections are synthesised from `/`-separated key prefixes, or the request is refused per documented rules; it never silently creates an unlistable resource.
- `MKCOL` on an existing collection: `405 Method Not Allowed`.
- `MKCOL` with an extended body (RFC 5689) that is malformed or names an unsupported type: documented refusal and never partial creation of the collection.
- `PROPFIND` with no `Depth` header: default `Depth: infinity` per RFC, subject to the 10 000-entry cap.
- `PROPFIND Depth: infinity` exceeding the cap: `403` with `<D:propfind-finite-depth/>`, no partial tree.
- `COPY`/`MOVE` with a `Destination` equal to the source: documented no-op or refusal, never data loss.
- `MOVE` of a collection into its own descendant: refused (`409`), no partial move.
- `LOCK` on a non-existent resource (lock-null resource): per documented RFC handling; never a silent success that cannot later be found.
- `UNLOCK` with a wrong or missing `Lock-Token`: error, lock retained.
- Lock token supplied in an `If:` header that does not match any active lock: `412 Precondition Failed`.
- Named resource with characters requiring percent-encoding (spaces, `#`, `?`, Unicode): round-trips through `GET`/`PUT`/`PROPFIND` with correct encoding.
- `Content-MD5` present on `PUT` but not matching the body: refused before the object is published.
- Interrupted `PUT` mid-body: no readable resource appears unless the write completes.
- Expired lock encountered by a later request: purged lazily and does not block.
- Hidden system containers (`.webdav_locks`, and names beginning with `.`): never appear in `PROPFIND` listings.
- Client authenticates but is unauthorized for the requested container: `403` at authz, not a namespace-selection error.
- Harness cannot reach endpoint: row fails with a connection error, not pass.
- `GET`/`HEAD` on a collection with `collection-get=listing`: `200 OK` with the documented synthesized listing shape; with `collection-get=method-not-allowed` (the default): `405 Method Not Allowed`, listing reachable only via `PROPFIND`.
- `MKCOL` with an unrecognised `X-SpaceStorage-Opt-Collection-Get` value: refused before the container is created (no partial creation).

## WebDAV capability profile *(mandatory for this feature)*

This section is the **WebDAV capability property table** owned by FR-011. It extends intent `15` and aligns with `specs/002-protocol-drivers/contracts/protocols/webdav.md` without replacing that contract. Status values:

| Status | Meaning |
| --- | --- |
| **Supported and tested** | MUST work; Suite A has dedicated tests; appears in the published capability table. |
| **Unsupported by design** | MUST return an explicit RFC-shaped not-supported/not-implemented error naming the method/report; Suite A probes per User Story 10. |
| **Not yet implemented** | MUST return a predictable documented placeholder until promoted; the capability table MUST list it. |

### Mandatory methods (complete-product)

| Method | HTTP shape (summary) | Status | Notes |
| --- | --- | --- | --- |
| OPTIONS | `OPTIONS /` | Supported and tested | Returns `DAV: 1, 2`, `Allow`, `MS-Author-Via: DAV`. |
| GET | `GET /{container}/{key}` | Supported and tested | Resource `Range`, conditional `If-*`; canonical carrier for non-native types. Collection `GET` follows the per-container `collection-get` option (see the Collection `GET`/`HEAD` behaviour row). |
| HEAD | `HEAD /{container}/{key}` | Supported and tested | Same headers as `GET`, no body. Collection `HEAD` follows the per-container `collection-get` option (see the Collection `GET`/`HEAD` behaviour row). |
| Collection `GET`/`HEAD` behaviour | `MKCOL` `X-SpaceStorage-Opt-Collection-Get: listing\|method-not-allowed` | Supported and tested | Per-container option set at creation; **default `method-not-allowed`**. `listing` → `200 OK` with a synthesized collection listing; `method-not-allowed` → `405 Method Not Allowed` (listing only via `PROPFIND`). |
| PUT | `PUT /{container}/{key}` | Supported and tested | `If-Match`/`If-None-Match`, `If:` lock tokens, chunked bodies, `Expect: 100-continue`. |
| DELETE | `DELETE /{container}/{key}` or `/{container}` | Supported and tested | Resource or collection; top-level container delete maps to the drop-container operation; `409` if the container type refuses. |
| PROPFIND | `PROPFIND /{container}/…` | Supported and tested | `Depth: 0\|1\|infinity` (infinity capped), `allprop`, `propname`, named `prop`. |
| PROPPATCH | `PROPPATCH /{container}/{key}` | Supported and tested | Dead properties in object `user_meta`; live properties protected. |
| MKCOL | `MKCOL /{container}` (and inside a container) | Supported and tested | Type option; inside a container creates a marker object so empty folders persist; extended `MKCOL` (RFC 5689) accepted. |
| COPY | `COPY /{container}/{key}` + `Destination` | Supported and tested | `Depth`, `Overwrite`; within the namespace. |
| MOVE | `MOVE /{container}/{key}` + `Destination` | Supported and tested | `Overwrite`; cross-container within the namespace allowed. |
| LOCK | `LOCK /{container}/{key}` | Supported and tested | Exclusive/shared write locks; `Timeout` (default `Second-3600`, max `Second-604800`); refresh via `If:`; `Depth: 0\|infinity`; owner XML stored. |
| UNLOCK | `UNLOCK /{container}/{key}` | Supported and tested | Requires the matching `Lock-Token`. |
| REPORT | `REPORT /{container}` | Supported and tested | SpaceStorage type ops only; other reports → `403 supported-report`. |

### Property classes

| Property class | Status | Notes |
| --- | --- | --- |
| Live properties (`displayname`, `getcontentlength`, `getcontenttype`, `getlastmodified`, `getetag`, `creationdate`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-available-bytes`, `quota-used-bytes`, `{urn:spacestorage}type`, `{urn:spacestorage}created-via`) | Supported and tested | Computed from the S3 object layer; protected from `PROPPATCH` (→ `403`). `quota-available-bytes`/`quota-used-bytes` report the documented values until `07` quota semantics are wired. |
| Dead properties (client-defined, arbitrary namespace) | Supported and tested | Stored in object `user_meta` under `dav:<ns>:<name>`; round-trip via `PROPFIND`; removable via `PROPPATCH`. |
| `allprop` / `propname` / named `prop` selectors | Supported and tested | `207` with per-property `200 OK` and `404 Not Found` propstats. |

### Lock behaviour

| Behaviour | Status | Notes |
| --- | --- | --- |
| Exclusive write lock | Supported and tested | `lockdiscovery`, `Lock-Token`, `423 Locked` for conflicting writes. |
| Shared write lock | Supported and tested | Multiple shared holders; exclusive refused while shared held. |
| `Depth: 0` and `Depth: infinity` locks | Supported and tested | Applied per RFC. |
| Lock `Timeout` and refresh | Supported and tested | Default `Second-3600`, max `Second-604800`; refresh via `If:` with the token. |
| Cross-node lock visibility | Supported and tested | Lock store in the hidden `.webdav_locks` system container so any node honours locks. |
| Distributed-lock **product** (a general lock-manager API outside WebDAV writes) | Unsupported by design | Intent `15` WebDAV MUST NOT. WebDAV locks guard WebDAV writes only. |

### Unsupported by design (intent `15` MUST NOT and product non-goals)

| Capability | Status | Error expectation |
| --- | --- | --- |
| ACL (RFC 3744) methods and `access-control` properties | Unsupported by design | RFC-shaped refusal naming the method/property. |
| Versioning / DeltaV (RFC 3253) reports and properties | Unsupported by design | `403`/`501` naming the report. |
| `SEARCH` (RFC 5323) | Unsupported by design | Refused naming `SEARCH`. |
| CalDAV / CardDAV | Unsupported by design | Refused naming the capability. |
| `BIND` / `UNBIND` (RFC 5842) | Unsupported by design | Refused naming the method. |
| Class 3 (RFC 4918 collections extension) claims | Unsupported by design | `DAV` response advertises `1, 2` only. |
| General distributed-lock product | Unsupported by design | See lock behaviour table. |
| WebDAV over WebSockets / non-HTTP transports | Unsupported by design | Only HTTP/1.1 (keep-alive) and HTTP/2 over TLS per the entrypoint. |

### Not yet implemented (explicit placeholder — promote via spec change)

| Capability | Status | Notes |
| --- | --- | --- |
| `REPORT` bodies beyond the SpaceStorage type op (e.g. `expand-property`, `principal-property-search`) | Not yet implemented | Return a documented placeholder naming the report until built. |
| Native `Digest` `qop=auth-int` | Not yet implemented | `qop=auth` supported; `auth-int` returns a documented placeholder. |

Published **capability property table** artifact (human-readable + machine-readable) MUST be generated from this table and Suite A/B results and MUST ship with the complete-product profile.

## Requirements *(mandatory)*

### Functional Requirements — handler and tenancy

- **FR-001**: The complete product MUST expose a WebDAV protocol handler on its own entrypoint port (protocol-per-port, intent `02`); it MUST NOT share a listen address with another protocol handler.
- **FR-002**: The WebDAV handler MUST implement the RFC 4918 class 1 and 2 method set and MUST advertise `DAV: 1, 2` and `Allow` for the methods it implements on `OPTIONS`.
- **FR-003**: The handler MUST implement every method and property class marked **Supported and tested** in the capability property table.
- **FR-004**: Capabilities marked **Unsupported by design** MUST return explicit RFC-shaped refusals naming the method/report; **never** silent success.
- **FR-005**: Capabilities marked **Not yet implemented** MUST return predictable documented placeholders until promoted to **Supported and tested** and the table is updated.
- **FR-006**: The handler MUST refuse credentials with **no namespace binding** at authentication (intent `14`); all operations MUST scope to exactly one namespace per session.
- **FR-007**: Containers MUST be unique per namespace, not cluster-wide; the same display name MAY exist in two namespaces with isolation.
- **FR-008**: Invalid credentials, lock tokens, `Destination` targets, and `If:` conditions MUST NOT bypass namespace or container authorization.
- **FR-009**: Each request MUST honor session or per-operation quorum and timeout through the documented option mechanism (`02`), with administrator defaults when unset, and MUST echo applied options.
- **FR-010**: The handler MUST authenticate using the platform authentication exchange (Basic and Digest) and resolve credentials against the cluster role system; it MUST NOT keep a protocol-private credential store.
- **FR-011**: This feature MUST own the **WebDAV capability property table** (three statuses); where this spec adds WebDAV detail beyond `015` and the `002` contract, this spec governs for WebDAV implementation and conformance merge.
- **FR-012**: The request line MUST be parsed within **1 second**; otherwise the handler MUST return `400` and close the connection without affecting other connections.
- **FR-013**: First-binary builds MAY omit the WebDAV handler; `016` MUST remain unchanged.

### Functional Requirements — resource and collection semantics (reuse of S3)

- **FR-020**: WebDAV collections MUST map onto S3 buckets (containers) in the credential-bound namespace, and WebDAV resources MUST map onto S3 object keys. The handler MUST reuse the object/bucket layer of `019`/`003` and MUST NOT introduce a parallel object model.
- **FR-021**: The first path segment MUST be a container in the namespace; `/` MUST be the namespace root (a synthetic collection listing containers). No namespace prefix MAY appear in any collection or resource path.
- **FR-022**: Intermediate collections MUST be synthesised from `/`-separated key prefixes; `MKCOL` inside a container MUST create a zero-length marker object `<prefix>/` so empty folders persist and are listable.
- **FR-023**: Object body, `Content-Type`, ETag, size, and Last-Modified exposed through WebDAV MUST be the same values the S3 handler exposes for the same container/key.
- **FR-024**: `DELETE` of a resource MUST remove exactly that object key; `DELETE` of a collection with `Depth: infinity` MUST remove the contained resources per documented rules, and a top-level container delete MUST map to the drop-container operation, returning `409` if the container type does not allow it.
- **FR-025**: Hidden system containers (names beginning with `.`, including `.webdav_locks`) MUST NOT appear in any listing.
- **FR-026**: `MKCOL` on an existing collection MUST return `405`; `MKCOL` MUST accept the documented type option and MUST create the documented default type (`object_collection`) when the option is absent.
- **FR-027**: `GET`/`HEAD` on a collection MUST follow a per-container creation option, **`collection-get`**, set through the `MKCOL` `X-SpaceStorage-Opt-<Name>` mechanism: **`listing`** returns `200 OK` with a synthesized collection listing; **`method-not-allowed`** returns `405 Method Not Allowed`, with the listing reachable only through `PROPFIND`. The **default is `method-not-allowed`**; the option is overridable per container at creation, and an unrecognised value MUST be refused before the container is created.

### Functional Requirements — properties

- **FR-030**: `PROPFIND` MUST support `Depth: 0`, `Depth: 1`, and `Depth: infinity` (capped at 10 000 entries; larger requests return `403` with `<D:propfind-finite-depth/>` and no partial tree), plus `allprop`, `propname`, and named `prop` selectors.
- **FR-031**: Live properties MUST be computed from the S3 object layer and MUST NOT be stored a second time; their set MUST include `displayname`, `getcontentlength`, `getcontenttype`, `getlastmodified`, `getetag`, `creationdate`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-available-bytes`, `quota-used-bytes`, `{urn:spacestorage}type`, and `{urn:spacestorage}created-via`.
- **FR-032**: `PROPPATCH` MUST store dead properties in object `user_meta` under `dav:<ns>:<name>` and MUST protect live properties (write attempts return `403`/`409` for that property inside a `207` and leave live values unchanged).
- **FR-033**: A `PROPFIND`/`PROPPATCH` for a mix of present and missing properties MUST return one `207` with per-property `200 OK` and `404 Not Found` propstats.
- **FR-034**: `PROPFIND /` with `Depth: 1` MUST list every container as a collection with the `{urn:spacestorage}type` (and `{urn:spacestorage}created-via`) live property, omitting no container.

### Functional Requirements — locking

- **FR-040**: `LOCK`/`UNLOCK` MUST implement RFC 4918 write locks: exclusive and shared, `Depth: 0` and `Depth: infinity`, `Timeout` (default `Second-3600`, max `Second-604800`), refresh via the `If:` header, and owner XML storage.
- **FR-041**: A write to a locked resource without the matching lock token MUST be refused with `423 Locked` and MUST NOT alter the resource.
- **FR-042**: Lock tokens MUST be `urn:uuid:<v4>`; `lockdiscovery` MUST return active locks; `UNLOCK` with a wrong or missing token MUST fail and leave the lock in place.
- **FR-043**: Locks MUST be stored in a hidden per-namespace system container so that **any node** honours the same locks; expired locks MUST be purged lazily.
- **FR-044**: WebDAV locks MUST guard WebDAV writes only; the handler MUST NOT expose a general distributed-lock product (intent `15`), and this MUST be documented.

### Functional Requirements — COPY / MOVE

- **FR-050**: `COPY` MUST honor `Depth` (`0` / `infinity`) and `Overwrite` (`T` / `F`); `Overwrite: F` on an existing destination MUST return `412` and leave the destination unchanged.
- **FR-051**: `MOVE` MUST honour `Overwrite`, remove the source on success, and allow cross-container moves **within** the credential-bound namespace; a `Destination` resolving to another namespace MUST be refused.
- **FR-052**: A partially failing multi-resource `COPY`/`MOVE`/`DELETE` MUST return `207 Multi-Status` with per-resource status; never a silent partial success.
- **FR-053**: `COPY`/`MOVE` of a collection into its own descendant MUST be refused (`409`) with no partial move.

### Functional Requirements — HTTP transport

- **FR-060**: HTTP/1.1 **keep-alive** MUST be supported for sequential requests on one connection; HTTP/2 over TLS MUST be supported where the entrypoint declares it.
- **FR-061**: `GET` on a **resource** MUST support `Range` and conditional requests (`If-Match`, `If-None-Match`, `If-Modified-Since`, `If-Unmodified-Since`) per RFC 7232/7233; `GET`/`HEAD` on a **collection** follows FR-027.
- **FR-062**: Chunked transfer encoding and `Expect: 100-continue` MUST be supported for applicable `PUT`s.
- **FR-063**: Large upload and download paths MUST stream without requiring the full object size in memory (constitution-compatible durability MAY still use the blocking pool for fsync).
- **FR-064**: When `Content-MD5` is sent, the server MUST validate it before publishing the object; a mismatch MUST be refused.
- **FR-065**: Responses MUST use correct `Content-Length` or chunked encoding; conflicting length and body MUST fail conformance tests.
- **FR-066**: Path segments MUST be percent-encoded per RFC 3986 and round-trip for special characters and Unicode; names beginning with `.` are hidden system containers.

### Functional Requirements — authentication and authorization

- **FR-070**: The handler MUST support **Basic** (recommended over TLS) and **Digest** (RFC 2617/7616 MD5, `qop=auth`); the Digest realm MUST be the configured **value** of the `protocols.webdav.realm` directive (default `"SpaceStorage"`), **not** the literal string `protocols.webdav.realm`. Unauthenticated requests MUST receive `401` with **both** `WWW-Authenticate` challenges.
- **FR-071**: A credential with no namespace binding MUST be refused at authentication with the protocol's authentication error form; reaching another namespace MUST require different credentials.
- **FR-072**: Authentication alone MUST NOT bypass authorization: a principal without WebDAV `WRITE` on a container MUST receive `403`.

### Functional Requirements — testing architecture

- **FR-080**: **Suite A (WebDAV protocol conformance)** MUST test every **Supported and tested** method, property class, and lock behavior independently against a live server with positive, negative, malformed, boundary, and multi-status cases; mandatory cases MUST NOT rely exclusively on mocks.
- **FR-081**: **Suite B (client interoperability)** MUST ship as a Docker image or compose orchestrating **headless** stock client images only; **no GUI client image is permitted**; it MUST NOT embed building the SpaceStorage server in client images.
- **FR-082**: Suite B MUST run scenarios for the mandatory **headless** client set — **`curl`** (the universal driver covering **every** WebDAV method and the client-behaviour patterns in User Story 8), **cadaver**, **davfs2**, **rclone webdav**, and **Cyberduck CLI (`duck`)** — each covering that client's relevant ops (list, upload, download, SHA256 verify, overwrite, move, delete, lock). GUI-only clients (macOS Finder, Windows Explorer Mini-Redirector, Nextcloud desktop) MUST NOT be required and MUST NOT gate CI or the Definition of Done.
- **FR-083**: **Cross-dialect** consistency tests MUST verify an object written through WebDAV is readable through S3 with matching bytes, `Content-Type`, ETag, size, and Last-Modified, and vice versa (User Story 6).
- **FR-084**: **Namespace isolation** tests MUST cover unbound credentials, same-named containers in two namespaces, and cross-namespace `Destination` attempts.
- **FR-085**: Suite A and B MUST emit structured pass/fail suitable for CI; Suite B MUST exit non-zero if any listed-client row fails.
- **FR-086**: The **capability property table** documentation MUST be generated so each capability's status (**Supported and tested** / **Unsupported by design** / **Not yet implemented**) matches implementation and test results.

### Functional Requirements — harness configuration

- **FR-090**: The harness MUST accept endpoint URL, credentials, container (or auto-create), and TLS trust required by the listed clients, including the Baseline/Digest credential selection.
- **FR-091**: Harness documentation MUST describe prerequisites (server version, namespace-bound credential with `WRITE`, TLS where a client requires it) and a single command for the full matrix locally or in CI.

### Definition of Done (feature complete)

Feature work on WebDAV for the complete-product profile is **done** only when all of the following hold:

1. Every **Supported and tested** method, property class, and lock behavior has Suite A coverage (mandatory scenarios).
2. Every mandatory protocol-semantics requirement (FR-020–FR-027, FR-030–FR-034, FR-040–FR-044, FR-050–FR-053, FR-060–FR-066, FR-070–FR-072) has Suite A tests.
3. All mandatory **headless** Suite B rows pass in one CI-equivalent run, and every WebDAV method has a passing **`curl`** scenario (no GUI row is required).
4. Every successful write in Suites A and B is verified by read-back **SHA256** comparison.
5. Cross-dialect consistency scenarios (FR-083) pass: WebDAV and S3 agree on bytes, ETag, size, `Content-Type`, Last-Modified, and dead/user metadata.
6. Cross-node lock honoring (User Story 3 scenario 8) passes on a two-node deployment.
7. Negative tests assert correct HTTP status and multi-status per-resource status.
8. Namespace isolation scenarios (FR-084) pass.
9. No mandatory test relies exclusively on mocks.
10. Unsupported capabilities are listed in the capability property table; probes for **Unsupported by design** pass User Story 10.
11. The published capability property table accurately reflects implementation and test status.

### Key Entities *(include if feature involves data)*

- **WebDAV Capability Property Table**: Authoritative three-status list of methods, property classes, lock behaviours, and unsupported capabilities; owned by this feature; consumed by implementation, docs, and conformance.
- **WebDAV Session**: Basic/Digest-authenticated session bound to one principal, one namespace, transport mode, and optional quorum/timeout options.
- **Collection (WebDAV view)**: An S3 bucket (container) in the bound namespace; the namespace root `/` is a synthetic collection listing containers; intermediate collections are synthesised from key prefixes.
- **Resource (WebDAV view)**: An S3 object key with body, `Content-Type`, ETag, size, Last-Modified, live properties, and dead properties (object user metadata).
- **WebDAV Lock**: A per-resource exclusive/shared write lock with an `urn:uuid:<v4>` token, `Depth`, `Timeout`, owner XML, and expiry; stored in the hidden `.webdav_locks` system container so any node honours it.
- **Dead Property**: Client-defined property stored in object `user_meta` under `dav:<ns>:<name>`.
- **Suite A Run / Suite B Run**: Executions of protocol conformance or Docker interop with configuration snapshot, logs, and aggregate pass/fail.
- **Matrix Client Row**: One mandatory headless client id (`curl`, `cadaver`, `davfs2`, `rclone webdav`, Cyberduck CLI `duck`) with scenario description, pass/fail, and failure excerpt.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: **100%** of User Stories **1–6** acceptance scenarios pass in **Suite A** against a reference deployment; **100%** of **User Stories 7–9** scenarios pass in the respective suite (Suite A or a cross-dialect sibling); **0** mandatory failures attributable to those stories.
- **SC-002**: **100%** of **Unsupported by design** probes in User Story 10 return explicit errors naming the method/report; **0** silent successes.
- **SC-003**: **100%** of Suite B mandatory **headless** client rows report **pass** in one harness run with verified writes, and **100%** of WebDAV methods have a passing **`curl`** scenario; **0** false passes; **0** GUI rows required.
- **SC-004**: **100%** of documented put/get pairs in Suites A and B (empty, sub-large, and large sizes) match on **SHA256**; **0** mismatches.
- **SC-005**: **100%** of unbound-credential authentication attempts fail before data access; **0** cross-namespace reads or writes in isolation tests.
- **SC-006**: **100%** of cross-dialect consistency cases report identical bytes, ETag, size, `Content-Type`, and Last-Modified between the WebDAV and S3 views of the same container/key.
- **SC-007**: **100%** of the locking scenarios that hold a lock on one node and act on another report the same lock outcome (locked/unlocked) on both nodes.
- **SC-008**: **100%** of `PROPFIND Depth: infinity` requests above the documented cap return `403` with `<D:propfind-finite-depth/>` and emit no partial tree.
- **SC-009**: Published capability property table matches implementation status for **100%** of listed capabilities at release tag (audit via automated table check or manual gate checklist).

## Assumptions

- **Complete-product scope.** WebDAV is not in the first binary (`016`); first-binary PostgreSQL/Redis obligations are unchanged.
- **Rely on S3.** This feature is a second wire dialect over the object/bucket layer of `019`/`003`; it introduces no parallel object model and no protocol-private engine (shared IR, intent `05`).
- **002 contract.** Wire details in `specs/002-protocol-drivers/contracts/protocols/webdav.md` inform this spec; FR-011 makes this feature authoritative for complete-product WebDAV dialect and tests.
- **Not a general WebDAV server.** The profile is explicit; gaps (ACL, versioning, `SEARCH`, CalDAV/CardDAV, `BIND`) are documented in the capability table, not implied.
- **Client TLS.** Basic authentication over TLS is recommended in production; the headless harness documents per-client TLS/trust requirements (`curl`, `davfs2`, `rclone` over HTTPS). No GUI client is required for any suite.
- **Collection `GET`/`HEAD`.** The per-container `collection-get` option defaults to `method-not-allowed`; `PROPFIND` is the canonical listing mechanism, and `listing` is an opt-in convenience for browser-style clients.
- **Quota properties.** `quota-available-bytes`/`quota-used-bytes` report documented values until the tenancy/quota feature (`07`) finalizes semantics; used bytes reflect stored bytes.
- **Harness target.** Suites assume a running SpaceStorage deployment; CI starts the server separately then runs A and B.
- **Credentials.** Tests use admin/role surfaces (`07`/`14`) to mint namespace-bound credentials with container `WRITE`.
- **Digest coverage.** Digest `qop=auth` is supported; `qop=auth-int` is a documented placeholder.
- **Client list stability.** The mandatory **headless** Suite B clients (**`curl`**, `cadaver`, `davfs2`, `rclone webdav`, Cyberduck CLI `duck`) are the product-mandated set; GUI-only clients are optional and non-mandatory, and additional headless clients MAY be added later without changing this profile.

## Dependencies

- Protocol handlers, entrypoints, namespace rules, option mechanism (`specs/002-protocol-drivers`).
- S3 object/bucket layer and compatibility profile that WebDAV reuses (`specs/019-s3-protocol`).
- Compatibility ceiling and limits (`specs/015-compatibility-and-limits`).
- Authz, namespace binding, TLS (`specs/014-authz-keys`, `specs/007-tenancy-security`).
- Shared types and object storage mapping (`specs/003-type-system`).
- Query execution / shared IR (`specs/005-query-execution`).
- Durability and quorum (`specs/013-durability-and-recovery`, `specs/012-internode-and-time`, `specs/004-distribution-placement`).
- Observability metric labels (`specs/008-observability`, protocol label `webdav`).
- MVP sequencing (`specs/016-mvp-and-nongoals`).

## Out of Scope

- First-binary delivery of any WebDAV handler (`016`).
- Full generic WebDAV parity beyond the capability property table.
- Class 3 (RFC 4918 collections) claims and any capability in the **Unsupported by design** table (ACL RFC 3744, versioning/DeltaV, `SEARCH` RFC 5323, CalDAV/CardDAV, `BIND` RFC 5842).
- A general distributed-lock product beyond per-resource WebDAV write locks (intent `15`).
- A parallel object model or a protocol-private execution engine — WebDAV maps onto `019`/`003` and the shared IR (`005`).
- Non-HTTP transports (WebSockets, custom framing) for WebDAV.
- Billing, invoicing, or multi-process `spacestoraged` orchestration beyond existing runtime specs.
- GUI WebDAV clients (macOS Finder, Windows Explorer Mini-Redirector, Nextcloud desktop) as mandatory automated interop rows; the headless `curl` driver plus `cadaver`/`davfs2`/`rclone webdav`/Cyberduck CLI cover the same behaviour.
- Replacing Basic/Digest with a custom auth scheme.
