# Data Model: WebDAV Protocol (022)

Entities for the complete-product WebDAV dialect. Wire shapes: [contracts/operations.md](contracts/operations.md). Properties: [contracts/properties.md](contracts/properties.md). Locks: [contracts/locks.md](contracts/locks.md). Auth: [contracts/auth.md](contracts/auth.md). Capability statuses: [contracts/capability-matrix.md](contracts/capability-matrix.md).

The **object model is owned by `019`/`003`**, not by this feature. WebDAV adds a *view* plus a small set of WebDAV-owned entities (session, lock, dead-property mapping, capability table, suite runs). WebDAV entities reference S3/`object_collection` objects; they never duplicate them.

## 1. WebDAV Capability Property Table

Authoritative three-status inventory of methods, property classes, lock behaviours, and unsupported capabilities (FR-011). Mirrors the spec's capability profile.

| Field | Type | Notes |
|-------|------|-------|
| `capability_id` | string | method (`PROPFIND`), property class (`live_properties`), lock behaviour (`shared_lock`), or unsupported capability (`ACL`) |
| `status` | enum | `supported_tested` \| `unsupported_by_design` \| `not_yet_implemented` |
| `http_shape` | string | summary method/path/headers |
| `suite_a` | bool/ref | dedicated Suite A module/coverage when supported |
| `suite_b_rows` | string[] | client rows that exercise it (`curl`, `cadaver`, …) |
| `error_on_refuse` | string | RFC 4918 status/precondition when not supported / NYI |

**Validation**: Every **Supported and tested** row has Suite A coverage before DoD; status changes require a spec/matrix update (FR-011/FR-086).

**Relationships**: Consumed by `compat::classify_webdav`, the docs generator, and Suite A probes of **Unsupported by design** rows.

## 2. WebDAV Session

An authenticated session on one TCP connection (keep-alive MAY reuse), bound to exactly one principal and one namespace.

| Field | Type | Notes |
|-------|------|-------|
| `principal` | PrincipalId / login | from `014` role system |
| `namespace` | NamespaceName | exactly one; unbound → auth fail (FR-006/FR-071) |
| `client_app` | string | from `User-Agent` |
| `auth_scheme` | enum | `basic` \| `digest` |
| `digest_nonce` | string | per-connection; monotonic `nc` verified |
| `options` | QueryOptions | quorum/timeout; headers or administrator defaults (FR-009) |
| `option_source` | enum | `query` \| `session` \| `namespace_default` \| `global_default` |
| `profile` | DialectProfile | HandlersComplete / CompleteProduct |
| `connection_quota` / `principal_hold` | hold | `015` limits, as in the HC smoke |

**Transitions**: TCP accept → signature peek (1 s) → auth (Basic/Digest) → namespace bind → request loop → drain/close. Auth failure closes **without data access**.

**Validation**: FR-006/FR-009/FR-070/FR-072; authz (`READ`/`WRITE`/`CREATE`/`DROP`) is checked per operation after auth.

## 3. Collection (WebDAV view of a container)

| Field | Type | Notes |
|-------|------|-------|
| `name` | string | first path segment; `ContainerName` rules; unique **per namespace** (FR-007) |
| `namespace` | NamespaceName | binding |
| `container` | ContainerRef | underlying `019` container |
| `type_name` | TypeName | default `object_collection`; set via MKCOL type option |
| `kind` | enum | `container` \| `namespace_root` \| `synthesized_prefix` \| `marker` |
| `collection_get` | enum | `listing` \| `method-not-allowed`; from the `\0opts` control record; default `method-not-allowed` (FR-027/R6) |
| `created_at` | timestamp | live property `creationdate` |

**Validation**:
- `MKCOL` on an existing collection → `405`; unrecognised `X-SpaceStorage-Opt-Collection-Get` value → refused before creation (FR-026/FR-027).
- Names beginning with `.` are reserved (hidden system containers); clients cannot create or list them (FR-025).
- `namespace_root` (`/`) lists every container in the namespace and nothing else (FR-034).
- `synthesized_prefix` collections come from `/`-separated key prefixes; `marker` collections come from a zero-length `<prefix>/` object written by in-container `MKCOL` (FR-022).
- Top-level container `DELETE` maps to the drop-container operation; `409` if the type refuses (FR-024).

**Relationships**: 1:N GenericResource (objects with that container/prefix); owns 1 container options record (`\0opts`).

## 4. GenericResource (WebDAV view of an S3 object)

| Field | Type | Notes |
|-------|------|-------|
| `container` / `key` | string | container + object key (`/`-separated) |
| `body` | bytes | streamed via the shared object layer; never fully resident in handler RAM (FR-063) |
| `size` | u64 | live property `getcontentlength` |
| `etag` | string | live property `getetag`; **same value S3 exposes** (FR-023) |
| `content_type` | string | live property `getcontenttype` |
| `last_modified` | timestamp | live property `getlastmodified` |
| `user_meta` | map | `x-amz-meta-*` **plus** dead properties `dav:<ns>:<name>` (FR-032) |
| `displayname` | string | live property; derived from key tail |
| `resourcetype` | element | empty for a resource; `<D:collection/>` for a collection |

**Validation**: `max_key`/`max_value` (`015`) with named errors; `Content-MD5` validated before publish (FR-064); interrupted `PUT` never publishes a readable resource; overwrite is last-writer-wins atomic publish.

**Relationships**: Belongs to exactly one Collection (prefix); optional lock coverage (Locks with `Depth: infinity` on an ancestor collection).

## 5. WebDAV Lock

A per-resource class-2 write lock. Stored in the hidden per-namespace `.webdav_locks` container so **any node honours it** (FR-043/R7).

| Field | Type | Notes |
|-------|------|-------|
| `token` | string | `urn:uuid:<v4>` (FR-042) |
| `resource_href` | string | locked resource path |
| `scope` | enum | `exclusive` \| `shared` |
| `depth` | enum | `0` \| `infinity` |
| `owner_xml` | string | opaque owner element stored verbatim |
| `timeout_seconds` | u32 | default `3600`, max `604800` |
| `expires_at` | timestamp | `now + timeout`; purge trigger |
| `principal` | PrincipalId | lock holder |
| `state` | enum | `active` \| `expired` (lazy) |

**Rules**: Conflict matrix (exclusive vs shared) enforced on `LOCK`; a write to a locked resource without the matching `If:` token → `423`, unchanged; refresh via `If:` + new `Timeout`, wrong token → `412`; `UNLOCK` requires the matching `Lock-Token`, wrong/missing leaves the lock in place (FR-040–FR-042).

**Transitions**: `LOCK` → active → (refresh) active → (`UNLOCK` | timeout) → removed. Expired locks are purged lazily on the next access and never block.

## 6. Dead Property

| Field | Type | Notes |
|-------|------|-------|
| `namespace_uri` | string | XML namespace of the property |
| `local_name` | string | property local name |
| `value_xml` | string | serialized value |
| `storage_key` | string | `dav:<ns>:<name>` in object `user_meta` (FR-032) |

**Validation**: Setting/removing a **live** property is refused (`207` with `403`/`409` for that property, live value unchanged); dead properties round-trip via `PROPFIND` and are removable via `PROPPATCH` (FR-032; US2 scenarios 4–6).

## 7. Container Options Record

The shared per-container options object (owned by `019`, reused here). WebDAV reads/writes it to store `collection-get` (R6).

| Field | Type | Notes |
|-------|------|-------|
| `container` | ContainerRef | owning container |
| `control_key` | string | S3 `\0opts` (hidden; never listed) |
| `options` | map | `name → value`; includes `collection-get` |

**Validation**: `collection-get` ∈ {`listing`, `method-not-allowed`}; unrecognised value refused before container creation (FR-027).

## 8. Suite A Run / Suite B Run

| Field | Type | Notes |
|-------|------|-------|
| `config_snapshot` | endpoint, credentials, limits, TLS | |
| `results` | per-method / per-property / per-client pass/fail | |
| `sha256_pairs` | fixture hash ↔ read hash | mandatory on success paths (SC-004/DoD 4) |
| `exit_code` | int | Suite B non-zero on any fail (FR-085) |

## 9. Harness Client Row (Suite B)

| Field | Type | Notes |
|-------|------|-------|
| `client_id` | enum | `curl` \| `cadaver` \| `davfs2` \| `rclone` \| `duck` |
| `scenarios` | list | method/pattern coverage (`curl` = **every** method + Mini-Redirector + Finder flows) |
| `status` | pass/fail | |
| `failure_excerpt` | optional string | |

## State diagrams (summary)

```text
Session:  Accept → Peek(1s) → Auth → NamespaceBound ⟲ Request → Close
Lock:     (absent) → LOCK → Active ⟲ Refresh → (UNLOCK | Expire) → absent
Resource: (absent) → PUT/COPY/MOVE → Present → (overwrite) Present → DELETE → absent
Collection: (absent) → MKCOL → Present ⟲ MKCOL(child)/PUT → Present → DELETE(Depth) → absent
```

## Mapping to existing crates

| Entity | Primary owner |
|--------|----------------|
| Capability table | this feature contracts + `compat::classify_webdav` |
| Session / principal / credential | `authz` (`014`) + `handler-webdav::auth` |
| Collection / GenericResource / Container options record | `handler-s3` **object layer** (`object_layer` facade) over `types`/`query`/`storage` |
| WebDAV Lock | `handler-webdav::locks` + `.webdav_locks` container via the object layer |
| Dead Property | object `user_meta` via the object layer |
| Suite A runs | `crates/conformance` (+ `support/webdav_live.rs`) |
| Suite B runs | `tests/webdav-interop/` |
