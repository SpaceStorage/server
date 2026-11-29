---
description: "Task list for the complete-product WebDAV RFC 4918 class 1+2 dialect, conformance, and headless client interop"
---

# Tasks: WebDAV Protocol (Complete Product)

**Input**: Design documents from `/specs/022-webdav-protocol/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md), [research.md](research.md), [data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md)

**Task count**: 80 tasks (T001–T080)

**Tests**: Requested. Spec Independent Tests + Definition of Done + FR-080–FR-086 + [contracts/suite-a.md](contracts/suite-a.md) + [contracts/harness.md](contracts/harness.md). **Write the conformance Suite A modules before/with the handler behavior they prove.** Mandatory cases MUST NOT rely exclusively on mocks (DoD 9).

**Scope of this feature**: Promote `crates/handler-webdav` from the HandlersComplete smoke (`ensure_kv`, KV model, demo auth, `HEAD`/`OPTIONS`/`LOCK` classified `MustNot`) into a **production-quality RFC 4918 class 1+2 handler** for profiles with the `webdav` handler. Tonality: collections = S3 buckets (containers) in the credential-bound namespace, resources = S3 object keys, body/`Content-Type`/ETag/size/Last-Modified produced by the **same object layer S3 uses** through a narrow `object_layer` facade. Locks live in the hidden per-namespace `.webdav_locks` container so **any node honours them**; `collection-get` is a per-container `\0opts` option (default `method-not-allowed`); dead properties live in object `user_meta` as `dav:<ns>:<name>`; a three-status capability property table is published from the static table + Suite A/B results. **FirstBinary unchanged** — `webdav` stays in the forbidden set (`crates/release-profile`, FR-013).

**Sibling crates** (wire into; do not fork the object model): `crates/handler-webdav` (expand in place), `crates/handler-s3` (export the `object_layer` facade), `crates/authz`, `crates/config`, `crates/node`, `crates/compat`, `crates/types`/`query`/`storage`, `crates/release-profile`, `crates/conformance`. Suite B lives under `tests/webdav-interop/` (not a Cargo member).

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Can run in parallel (different files, no dependencies on incomplete tasks)
- **[Story]**: `[US1]`–`[US10]` on user-story phase tasks only
- Every task includes an exact file path

## Path Conventions

- Handler: `crates/handler-webdav/src/`
- Object/bucket reuse facade: `crates/handler-s3/src/`
- Conformance Suite A: `crates/conformance/tests/dialect_webdav_*.rs` (+ `crates/conformance/tests/support/webdav_live.rs`)
- Interop Suite B: `tests/webdav-interop/`
- Fixtures: `specs/022-webdav-protocol/contracts/fixtures/`
- Published table: `docs/webdav-capability-table.{md,json}` → `specs/022-webdav-protocol/artifacts/`

---

## Phase 1: Setup (Shared Infrastructure)

**Purpose**: Crate dependencies, module tree, the `handler-s3` `object_layer` facade, fixture confs, and Suite B scaffold per [plan.md](plan.md) Project Structure

- [X] T001 Expand `crates/handler-webdav/Cargo.toml`: add `quick-xml` (same version as `handler-s3`), `uuid`, `spacestorage-authz`, and `spacestorage-handler-s3` (for the `object_layer` facade); keep `md-5`/`tokio`/`bytes`/`thiserror`/`tokio-util`/`spacestorage-{types,compat,protocol-core,query,tenancy}`. Confirm the server graph stays Rust-only (no new `*-sys` deps)
- [X] T002 [P] Create the handler module tree stubs in `crates/handler-webdav/src/` — `router.rs`, `xml.rs`, `props.rs`, `collections.rs`, `locks.rs`, `stream.rs`, `report.rs` — and declare them (`mod`/`pub use`) from `crates/handler-webdav/src/lib.rs` without breaking the existing HC smoke build or `crates/node/src/handler/webdav.rs`
- [X] T003 [P] Expose the narrow **`object_layer` facade** in `crates/handler-s3/src/lib.rs` (+ a new `crates/handler-s3/src/object_layer.rs`): re-export `put_object_bytes`, `put_object_with_meta`, `stage_object_chunk`, `commit_staged_object`, `read_staged_chunk`, `abort_staged_chunks`, `copy_object`, `object_key_exists`, the prefix-listing helper (`list_keys`), and the `\0opts` container-options helpers — promote the existing private `store_bucket_opts(session, bucket, opts)` to `pub`, and add/rename a concrete raw reader `read_bucket_opts(session, bucket) -> Vec<(String, String)>` returning the stored `name`/`value` pairs (the existing private `bucket_opt_headers` re-prefixes keys with `x-spacestorage-opt-`, so it is not the raw reader WebDAV needs); promote `meta`/`stream` items from `pub(crate)`/private to `pub` as needed. `handler-s3` Suite A stays green (regression gate, R2)
- [X] T004 [P] Add fixture confs per [contracts/fixtures/README.md](contracts/fixtures/README.md): `specs/022-webdav-protocol/contracts/fixtures/webdav-entrypoint.conf` (distinct port, e.g. `9020`), `webdav-limits-raised.conf` (`limits.max_value` raised), `webdav-multi-namespace.conf` (two namespaces, same-named container), `webdav-tls.conf`
- [X] T005 [P] Add `crates/handler-webdav/README.md`: complete-product module map, the streaming invariant (no full-object `Vec` on the mandatory large PUT/GET path), and the `cargo test -p spacestorage-handler-webdav` supplement scope
- [X] T006 [P] Scaffold the Suite B tree `tests/webdav-interop/{docker-compose.yml,README.md,harness/,clients/{curl,cadaver,davfs2,rclone,cyberduck}/,matrix/}` per [contracts/harness.md](contracts/harness.md), mirroring `tests/s3-interop/`; client images MUST NOT build `spacestoraged`
- [X] T007 [P] Document the Suite A gate and module map in `crates/conformance/tests/README.md`: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_*`; note the bare `dialect_webdav_` filter also matches function names (use explicit `--test` targets)

---

## Phase 2: Foundational (Blocking Prerequisites)

**Purpose**: compat matrix rows, config knobs, authz credential fields, node/session wiring, the shared Suite A live harness, and the FirstBinary guard. No user-story handler work until the checkpoint.

**⚠️ CRITICAL**: No user story work can begin until this phase is complete

### Tests for Foundation ⚠️

> **NOTE: Write these tests FIRST, ensure they FAIL before implementation**

- [X] T008 [P] Add `#[cfg(test)]` cases in `crates/compat/src/matrix.rs` asserting the expanded `classify_webdav`: `Must` for HandlersComplete/CompleteProduct on `OPTIONS`, `GET`, `HEAD`, `PUT`, `DELETE`, `PROPFIND`, `PROPPATCH`, `MKCOL`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`, `REPORT`; `MustNot` for `ACL`, `VERSIONING`, `SEARCH`, `CALDAV`, `CARDDAV`, `BIND` with stable codes; FirstBinary stays `no_handler` → `MustNot`. **This replaces the current `webdav_head_options_must_not` assertion that `HEAD`/`OPTIONS` are `MustNot` (R15) and MUST fail before T016**
- [X] T009 [P] Add conformance in `crates/conformance/tests/release_profile_s3.rs` (or a new `release_profile_webdav.rs`): `ReleaseProfile::FirstBinary` / `HandlerBuildSet` still lists `webdav` as forbidden; an invalid conf with `entrypoint webdav` fails `entrypoint_unknown_handler` on FirstBinary (FR-013)
- [X] T010 [P] Add config parse tests in `crates/config/tests/webdav_protocol.rs` for `protocols.webdav`: `realm` (default `"SpaceStorage"`), `lock_timeout_default` (default `3600`), `lock_timeout_max` (default `604800`), `propfind_cap` (default `10000`), `locks_container` (default `.webdav_locks`) per [contracts/config-directives.md](contracts/config-directives.md)
- [X] T011 [P] Add failing auth-foundation cases in `crates/conformance/tests/dialect_webdav_auth_isolation.rs`: a credential with `namespace == None` is refused at authentication **before** any data access (FR-006/FR-071; US5 sc.1) — MUST fail before T045/T046 land
- [X] T012 [P] Add the shared Suite A live harness `crates/conformance/tests/support/webdav_live.rs` (pattern of `support/s3_live.rs`): boot the real `WebDavHandler` over a shared `ContainerCatalog` on an ephemeral loopback port; `sha256_record_and_verify`/`sha256_hex`; Basic (`Authorization: Basic …`) and Digest request builders; a **second-handler-over-one-catalog** helper for the cross-node lock scenario; register it from `crates/conformance/tests/support/mod.rs`. **Owns the `webdav_live` module declaration in `support/mod.rs`; T055 must not re-declare it**

### Implementation for Foundation

- [X] T013 Expand `crates/config/src/model.rs` + `resolve.rs` + `validate.rs` with the `protocols.webdav` block (`realm`, `lock_timeout_default`, `lock_timeout_max`, `propfind_cap`, `locks_container`) and rejection of duplicate webdav entrypoint addresses via the existing `entrypoint_duplicate_address` ([contracts/config-directives.md](contracts/config-directives.md))
- [X] T014 Extend the `014` namespace-bound credential record in `crates/authz/src/principal.rs` (+ `access_key.rs`) to carry a **Basic password verifier** and a **per-realm Digest HA1** (`MD5(user:realm:password)`) alongside the existing SCRAM verifier — the same store, not a WebDAV-private DB (R5, FR-010)
- [X] T015 Wire `protocols.webdav.*` knobs and the namespace-bound credential resolver into `crates/node/src/handler/webdav.rs` (add `with_tenancy_and_protocol(WebDavProtocolDecl)`, mirroring `s3.rs`) and into the `WebDavHandler` session context in `crates/handler-webdav/src/handler.rs`
- [X] T016 Expand `classify_webdav` in `crates/compat/src/matrix.rs` per R15 (Must/MustNot sets from T008); keep non-type `REPORT` bodies and `qop=auth-int` as **Not yet implemented** placeholders, not classify rows; leave FirstBinary `no_handler`
- [X] T017 Ensure `crates/handler-webdav/src/dispatch.rs` (or `router.rs`) calls `compat::classify_outcome` **before** routing/IR for every method; `MustNot` → an RFC-shaped refusal, never a silent `200` (FR-004; `015`). **Owns the single classify call site; T021 only maps method/path → operation after this gate — do not implement the gate in both**

**Checkpoint**: `cargo test -p spacestorage-compat` classify tests pass; config parses `protocols.webdav`; FirstBinary still forbids WebDAV; the shared harness compiles; T011 auth cases fail until T045/T046.

---

## Phase 3: User Story 1 — Core resource CRUD and collections via a stock client (Priority: P1) 🎯 MVP

**Goal**: `OPTIONS`/`GET`/`HEAD`/`PUT`/`DELETE`/`PROPFIND`/`MKCOL`; collections map onto S3 buckets, resources onto object keys; intermediate collections synthesised from `/`-separated key prefixes; `MKCOL` marker objects; the per-container `collection-get` option; streaming large `PUT`/`GET`.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_ops --test dialect_webdav_boundary` on one namespace-bound credential, single node, every write read back with **SHA256**.

### Tests for User Story 1 ⚠️

- [X] T018 [P] [US1] Add `crates/conformance/tests/dialect_webdav_ops.rs`: `OPTIONS /` advertises `DAV: 1, 2`, the `Allow` method set, and `MS-Author-Via: DAV` (`401` for unauthenticated when auth required); `MKCOL /{container}` (`201`), `PUT` body, `GET`/`HEAD`, `DELETE` (`204`) round-trip with `sha256_record_and_verify`; `GET` body equals `PUT` body; `HEAD` headers (`Content-Type`/`Content-Length`/`ETag`/`Last-Modified`) match; overwrite is last-writer-wins; unauthenticated `OPTIONS` status per US1 sc.1 (FR-002/023; [contracts/suite-a.md](contracts/suite-a.md))
- [X] T019 [P] [US1] Add `crates/conformance/tests/dialect_webdav_boundary.rs` **`collection-get`** coverage: default (no option) → `GET`/`HEAD` on the collection returns `405`; `X-SpaceStorage-Opt-Collection-Get: listing` → `200` + synthesized listing; unrecognised value → refused **before** the container is created (a following `PROPFIND` shows `404`) (FR-027; US1 sc.8; [quickstart.md](quickstart.md) §4)
- [X] T020 [P] [US1] Extend `dialect_webdav_ops.rs`: intermediate collections `a/` and `a/b/` synthesised from `/{container}/a/b/c` with `Depth: 1`; `MKCOL /{container}/empty` persists as a `marker` collection; `DELETE /{container}` with `Depth: infinity` removes contained resources; non-empty `DELETE` without required depth → `409` where the type refuses; parent-not-exist handled without an unlistable resource (FR-022/024; US1 sc.4,5,7)

### Implementation for User Story 1

- [X] T021 [P] [US1] Implement `crates/handler-webdav/src/router.rs`: method + path → operation, percent-decoding per RFC 3986; first path segment = container in the credential-bound namespace, `/` = namespace root, remainder = object key, no namespace prefix in any path (FR-021; R4). **Consumes the classify gate defined in T017 — this task maps to the operation only and must not re-add the classify call**
- [X] T022 [US1] Implement `crates/handler-webdav/src/collections.rs`: namespace-root container listing; synthesized prefix collections; `marker` objects; hidden `.`-prefixed containers and the `\0opts` control key excluded from every listing; the `Depth` walk with the 10 000-entry cap (FR-022/025/030/034; R9)
- [X] T023 [P] [US1] Implement `crates/handler-webdav/src/xml.rs`: the `207 Multi-Status` envelope + per-resource `<D:response>`/`<D:propstat>` with `200 OK`/`404 Not Found`/`403 Forbidden` statuses (quick-xml), shared by `PROPFIND`/`PROPPATCH` and partial `COPY`/`MOVE`/`DELETE` (FR-033/052)
- [X] T024 [US1] Implement `crates/handler-webdav/src/dispatch.rs` object/bucket operations through the `object_layer` facade: `MKCOL` (type option `X-SpaceStorage-Type`, default `object_collection`; `collection-get` persisted into `\0opts`; existing collection → `405`), `PUT`/`GET`/`HEAD`/`DELETE`, and the container drop path (`409` on refusal); enforce `015` `max_key`/`max_value` with named errors (FR-020/023/026; R2)
- [X] T025 [US1] Implement `crates/handler-webdav/src/stream.rs`: async streaming `PUT`/`GET` into the shared staged/chunked object path with any fsync / durable-quorum wait on `spawn_blocking` / the storage durability pool (never a Tokio worker); no full-object RAM on the large path (FR-063; constitution II; R8/R18)
- [X] T026 [US1] Implement the `collection-get` read in `crates/handler-webdav/src/dispatch.rs`: `listing` → `200` + the documented synthesized collection listing; `method-not-allowed` (the default) → `405 Method Not Allowed` with the listing reachable only through `PROPFIND` (FR-027; R6; US1 sc.8)
- [X] T027 [US1] Wire the HTTP/1.1 loop in `crates/handler-webdav/src/handler.rs`: keep-alive, chunked request bodies, `Expect: 100-continue`, and the 1 s request-line guard via `protocol-core::peek_signature` → `400` + close (FR-012/060/062; R3)

**Checkpoint**: US1 acceptance scenarios 1–8 pass in `dialect_webdav_ops` + `dialect_webdav_boundary`.

---

## Phase 4: User Story 2 — Listing, live properties, and dead properties (Priority: P1)

**Goal**: `PROPFIND` selectors (`allprop`/`propname`/named `prop`), `Depth` 0/1/infinity with cap; live properties computed from the object layer (never stored twice); dead properties round-trip via `user_meta`; live properties protected.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_props` — selectors, dead-property set/remove, and live-property protection each verified against fixtures.

### Tests for User Story 2 ⚠️

- [X] T028 [P] [US2] Add `crates/conformance/tests/dialect_webdav_props.rs`: `<D:allprop/>` returns every documented live property with values derived from the object layer; `<D:propname/>` returns names matching the live list + present dead properties; a named `<D:prop>` with a missing property yields one `207` with a `404` propstat beside a `200` propstat; `PROPFIND /` `Depth: 1` lists every container with `{urn:spacestorage}type` (+ `{urn:spacestorage}created-via`); `Depth: infinity` over the cap → `403` `<D:propfind-finite-depth/>` with no partial tree (FR-030/033/034; SC-008)
- [X] T029 [P] [US2] Extend `dialect_webdav_props.rs`: `PROPPATCH` `<D:set>` of `<Z:author>` round-trips through a later `PROPFIND` and is stored as object user metadata (`dav:<ns>:<name>`); `<D:remove>` removes it; a `PROPPATCH` against a live property returns one `207` with `403`/`409` for that property and leaves the live value + file unchanged (FR-031/032; US2 sc.4–6)

### Implementation for User Story 2

- [X] T030 [P] [US2] Implement `crates/handler-webdav/src/props.rs`: the live-property model computed on demand from the object layer (`displayname`, `getcontentlength`, `getcontenttype`, `getlastmodified`, `getetag`, `creationdate`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-available-bytes`, `quota-used-bytes`, `{urn:spacestorage}type`, `{urn:spacestorage}created-via`) and the protected live-property set; `quota-*-bytes` report the documented `-1`/used bytes until `07` (FR-031; R10)
- [X] T031 [US2] Implement `PROPFIND` request parsing + selectors + `Depth` semantics + the 10 000-entry cap in `crates/handler-webdav/src/xml.rs` + `collections.rs` (FR-030; R9)
- [X] T032 [US2] Implement `PROPPATCH` dead-property mapping to object `user_meta` `dav:<ns>:<name>` (set/remove, XML stored verbatim) and live-property protection via the `object_layer` meta surface (FR-032; R10)

**Checkpoint**: US2 acceptance scenarios 1–8 pass in `dialect_webdav_props`.

---

## Phase 5: User Story 3 — Class 2 locking on one node and across nodes (Priority: P1)

**Goal**: Exclusive/shared write locks with `Depth`/`Timeout`/refresh; `423 Locked` guards; `If:` parsing; the lock store in the hidden per-namespace `.webdav_locks` container so **any node honours** locks.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_locks` — single-node locking plus a **two-handler-over-one-catalog** scenario where a lock taken on handler A is judged identically on handler B.

### Tests for User Story 3 ⚠️

- [X] T033 [P] [US3] Add `crates/conformance/tests/dialect_webdav_locks.rs`: `LOCK` exclusive → `200` + `Lock-Token` + `lockdiscovery`; `supportedlock` advertises exclusive + shared write; an unguarded `PUT` against an exclusive lock → `423` (no write); a `PUT` with the correct `If:` token succeeds; shared+shared granted, exclusive refused while shared held; `Timeout: Second-3600` refresh via `If:`, wrong-token refresh → `412`; expired lock lazily purged and no longer blocks; `Depth: infinity` lock applies to descendants; `UNLOCK` correct token → `204`, wrong/missing token retains the lock (FR-040–FR-042; US3 sc.1–7,9)
- [X] T034 [P] [US3] Extend `dialect_webdav_locks.rs`: the **two-handler-over-one-catalog** cross-node scenario — a lock taken on handler A results in `423 Locked` (or the same locked/unlocked judgement) for a conflicting request handled by handler B sharing the store (FR-043; US3 sc.8; SC-007; R7)

### Implementation for User Story 3

- [X] T035 [US3] Implement `crates/handler-webdav/src/locks.rs`: the lock record (token `urn:uuid:<v4>`, `resource_href`, `scope`, `depth`, `owner_xml`, `timeout`, `expires_at`, `principal`) stored in the hidden per-namespace `.webdav_locks` container (`ordered_map`) via the `object_layer` facade, with lazy expiry purge (FR-042/043; R7)
- [X] T036 [US3] Implement `LOCK`/`UNLOCK` + the conflict matrix + `Timeout` (default `3600`, max `604800`, `Infinite` clamps) + refresh via `If:` + the lock-null resource path in `crates/handler-webdav/src/locks.rs`/`dispatch.rs` (FR-040; [contracts/locks.md](contracts/locks.md))
- [X] T037 [US3] Implement the `If:` header parser (tagged/untagged lists, `Not` negation, ETags) and enforce lock guards on `PUT`/`DELETE`/`COPY`/`MOVE`/`PROPPATCH`: missing/wrong token → `423` + `<D:lock-token-submitted/>`, resource unchanged (FR-041; [contracts/locks.md](contracts/locks.md))
- [X] T038 [US3] Emit `lockdiscovery`/`supportedlock` from the lock store and document that WebDAV locks guard WebDAV writes only — no general distributed-lock product (FR-042/044; capability table **Unsupported by design** row)

**Checkpoint**: US3 acceptance scenarios 1–9 pass, including the cross-node lock scenario.

---

## Phase 6: User Story 4 — COPY and MOVE with Depth and Overwrite (Priority: P1)

**Goal**: `COPY`/`MOVE` within the namespace with `Depth` and `Overwrite`; destination resolution and refusal of cross-namespace targets; own-descendant refusal; partial `207`.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_copy_move`.

### Tests for User Story 4 ⚠️

- [X] T039 [P] [US4] Add `crates/conformance/tests/dialect_webdav_copy_move.rs`: `COPY` `Overwrite: F` onto an existing destination → `412` (destination unchanged); `Overwrite: T` replaces with matching body/ETag/`Last-Modified`; collection `COPY` `Depth: infinity` copies descendants while `Depth: 0` copies the collection only; `MOVE` removes the source (source URL → `404`); cross-container `MOVE` within the namespace succeeds; a `Destination` resolving elsewhere → refused with no data touched; own-descendant `MOVE` → `409`; a partially failing multi-resource `COPY`/`MOVE` returns one `207` with per-resource status (FR-050–FR-053; US4 sc.1–7)

### Implementation for User Story 4

- [X] T040 [US4] Implement `COPY`/`MOVE` in `crates/handler-webdav/src/dispatch.rs` over the `object_layer` `copy_object` (per-member prefix copy for collections): `Depth`, `Overwrite`, source removal on `MOVE`, and `Destination` host/namespace resolution restricted to the bound namespace (FR-050/051; R14)
- [X] T041 [US4] Implement own-descendant refusal (`409`) and the partial multi-resource `207` with per-resource `<D:status>` for `COPY`/`MOVE`/`DELETE` (FR-052/053)

**Checkpoint**: US4 acceptance scenarios 1–7 pass in `dialect_webdav_copy_move`.

---

## Phase 7: User Story 5 — Authentication, namespace isolation, and options (Priority: P1)

**Goal**: Basic + Digest (`qop=auth`) over the `014` store; both `WWW-Authenticate` challenges; unbound credentials refused; two-namespace isolation; authz after auth; quorum/timeout option threading + applied-options echo.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_auth_isolation`.

### Tests for User Story 5 ⚠️

- [X] T042 [P] [US5] Extend `crates/conformance/tests/dialect_webdav_auth_isolation.rs`: Basic success; Digest `qop=auth` success; wrong password → `401`; unauthenticated request → `401` with **both** `WWW-Authenticate` challenges; a valid credential without `WRITE` on a container → `403` on `PUT` (FR-070–FR-072; US5 sc.4,5,7)
- [X] T043 [P] [US5] Extend `dialect_webdav_auth_isolation.rs`: two namespaces N1/N2 each containing a same-named container — each credential lists only its own `/`, no namespace prefix appears in names, and cross-namespace `PROPFIND`/`PUT` is denied (FR-007/008/084; US5 sc.2,3)
- [X] T044 [P] [US5] Add an options case: `X-SpaceStorage-Quorum`/`X-SpaceStorage-Timeout`/`X-SpaceStorage-Session` thread into `QueryOptions` and the response echoes `X-SpaceStorage-Applied-Quorum`/`-Applied-Timeout`/`-Options-Source`; administrator `query_defaults` apply when unset (FR-009; US5 sc.6)

### Implementation for User Story 5

- [X] T045 [US5] Implement `crates/handler-webdav/src/auth.rs`: Basic + Digest (RFC 2617/7616 MD5, `qop=auth`, per-connection nonce with monotonic `nc`) verified against the `014` namespace-bound credential (Basic password verifier + per-realm HA1); both challenges on `401`; **correct the realm** to the value of `protocols.webdav.realm` (default `"SpaceStorage"`) — remove the smoke's `REALM = "protocols.webdav.realm"` literal (R5)
- [X] T046 [US5] Enforce namespace binding and per-operation authz (`READ`/`WRITE`/`CREATE`/`DROP` via the `014` verb vocabulary) after authentication in `crates/handler-webdav/src/dispatch.rs`: refuse unbound credentials; `403` for a missing verb even with valid auth (FR-006/008/071/072)
- [X] T047 [US5] Map quorum/timeout/session headers into `QueryOptions` on every WebDAV request in `crates/handler-webdav/src/handler.rs` + `dispatch.rs` and echo the applied values (FR-009; constitution VIII)
- [X] T048 [US5] Handle Digest `qop=auth-int` as a **Not yet implemented** documented placeholder naming the capability ([contracts/auth.md](contracts/auth.md); capability table)

**Checkpoint**: US5 acceptance scenarios 1–7 pass; zero cross-namespace reads/writes in the isolation module.

---

## Phase 8: User Story 6 — Consistency with the S3 object layer (Priority: P1)

**Goal**: An object written through WebDAV is the same object the S3 handler (`019`) sees, and vice versa — identical bytes/`Content-Type`/ETag/size/`Last-Modified`, and dead properties visible as `dav:` user metadata.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_cross_dialect` (both handlers over one catalog).

### Tests for User Story 6 ⚠️

- [X] T049 [P] [US6] Add `crates/conformance/tests/dialect_webdav_cross_dialect.rs`: a WebDAV `PUT` fetched through the S3 handler equals bytes (SHA256), `Content-Type`, ETag, size, `Last-Modified`; an S3 `PutObject` appears in a WebDAV `PROPFIND` with matching size/`getetag`/`getlastmodified`/`getcontenttype`; a WebDAV dead property is present as S3 user metadata under the `dav:` key; a container created via WebDAV `MKCOL` appears as an S3 bucket with the documented/default type; an S3-side delete makes a WebDAV `GET` return `404` (FR-083; US6 sc.1–5; SC-006)

### Implementation for User Story 6

- [X] T050 [US6] Audit `crates/handler-webdav/src/dispatch.rs` + `stream.rs` so all object/bucket operations go through the **same** `object_layer` facade (no second object path), guaranteeing ETag/`Content-Type`/size/`Last-Modified` identity by construction (FR-020/023; R2)
- [X] T051 [US6] Confirm the dead-property ↔ S3 `user_meta` (`dav:<ns>:<name>`) mapping and the `MKCOL` type-option ↔ container-type mapping in `crates/handler-webdav/src/props.rs`/`dispatch.rs` are visible and identical across both dialects (FR-023/032; R6/R10)

**Checkpoint**: US6 acceptance scenarios 1–5 pass; SC-006 holds for bytes/ETag/size/`Content-Type`/`Last-Modified`.

---

## Phase 9: User Story 7 — WebDAV protocol conformance suite (Suite A) (Priority: P1)

**Goal**: Consolidate Suite A: transport, boundary/limits, and the full `dialect_webdav_*` gate with zero mandatory skips and zero mock-only mandatory cases.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete` with each `--test dialect_webdav_*` target ([contracts/suite-a.md](contracts/suite-a.md)).

### Tests for User Story 7 ⚠️

- [X] T052 [P] [US7] Add `crates/conformance/tests/dialect_webdav_transport.rs`: HTTP/1.1 keep-alive (sequential requests on one connection); **HTTP/2 over TLS (FR-060): when the entrypoint declares HTTP/2, an HTTP/2 request over TLS completes; when it does not declare it, the request is refused/falls back to the documented form (R3)**; `Range` (`206`/`416`) and conditionals (`If-Match`/`If-None-Match`/`If-Modified-Since`/`If-Unmodified-Since`); `Expect: 100-continue`; chunked bodies; `Content-MD5` mismatch refused before publish; **conflicting `Content-Length` (FR-065): a request whose declared length conflicts with the actual body → the documented error, never a silent accept or truncation**; **timeout / extension error ([contracts/errors.md](contracts/errors.md)): a request that exceeds the timeout → `504 Gateway Timeout` carrying `X-SpaceStorage-Error` mapped to the same cause (`timeout`) as the `019` S3 path — reuses that path, no WebDAV-private error channel**; request-line 1 s guard (FR-012); percent-encoding/Unicode round-trip (FR-060–FR-066; [contracts/suite-a.md](contracts/suite-a.md))
- [X] T053 [P] [US7] Finalize `crates/conformance/tests/dialect_webdav_boundary.rs`: exactly the infinity cap succeeds and over-cap → `403` `<D:propfind-finite-depth/>` with no partial tree; empty collections; mixed present/missing properties; both `collection-get` values; marker-object persistence (FR-030; SC-008)
- [X] T054 [P] [US7] Add limits coverage to `crates/conformance/tests/dialect_webdav_ops.rs`: `max_key`/`max_value` and connection caps → named `limit_exceeded`/connection refusal; `webdav-limits-raised.conf` permits the large-object write ([contracts/config-directives.md](contracts/config-directives.md) Limits interaction; the `015` `limits.max_key`/`limits.max_value`/`max_connections_*` they encode — not the FR-012 request-line guard)

### Implementation for User Story 7

- [X] T055 [US7] Wire the Suite A modules into `crates/conformance/Cargo.toml` + `crates/conformance/tests/support/mod.rs` (`handlers-complete`/`complete-product`); no mandatory `#[ignore]` for Supported rows ([contracts/suite-a.md](contracts/suite-a.md) gate). **The `support/mod.rs` edit here only enables/keeps the harness active; the `webdav_live` module declaration is T012 — do not duplicate it**
- [X] T056 [US7] Add supplementary in-crate unit tests in `crates/handler-webdav/src/{xml.rs,props.rs,locks.rs,auth.rs}` (XML round-trip, `If:` parsing, Digest vectors, ETag identity) — supplements that never substitute for live HTTP ([contracts/suite-a.md](contracts/suite-a.md) req 8)

**Checkpoint**: DoD items 1–2 and 7 satisfied for Suite A scope; zero mandatory skips.

---

## Phase 10: User Story 8 — Headless stock-client interop harness (Suite B) (Priority: P1)

**Goal**: Docker Compose headless rows against an external server: `curl` as the universal driver (every method + Mini-Redirector/Finder flows) plus `cadaver`, `davfs2`, `rclone webdav`, Cyberduck CLI `duck`; SHA256 verify; non-zero exit on any failure; no GUI client.

**Independent Test**: one `tests/webdav-interop/harness/run.sh` run produces one row per mandatory headless client and exits non-zero on any failure ([contracts/harness.md](contracts/harness.md)).

### Tests for User Story 8 ⚠️

- [X] T057 [P] [US8] Add harness dry-run `tests/webdav-interop/harness/selftest.sh` that fails fast when `WEBDAV_ENDPOINT` is unset (a connection error must not report pass) (FR-085; SC-003)
- [X] T058 [P] [US8] Add the CI documentation stub in `tests/webdav-interop/README.md`: (1) start `spacestoraged` with `webdav-limits-raised.conf` + namespace-bound credentials, (2) Suite A, (3) `docker compose` Suite B, (4) generate the capability table; document that the server is **not** built in client Dockerfiles (FR-081/091)

### Implementation for User Story 8

- [X] T059 [US8] Implement the orchestrator `tests/webdav-interop/harness/run.sh` (+ `docker-compose.yml`) reading endpoint/credentials/container/TLS from env, running the headless rows, emitting `matrix/results.json` and `matrix/<row>.log`, and exiting non-zero if any row fails **or cannot reach** the endpoint (FR-085; [contracts/harness.md](contracts/harness.md))
- [X] T060 [P] [US8] Implement `tests/webdav-interop/clients/curl/` — the **universal driver**: every method (`OPTIONS`, `GET`, `HEAD`, `PUT`, `DELETE`, `PROPFIND` Depth 0/1/infinity, `PROPPATCH`, `MKCOL`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`, `REPORT`) with positive + negative cases and read-back; the Mini-Redirector `OPTIONS`→`PROPFIND`→`LOCK`-before-write→`PUT`→`UNLOCK` flow and the Finder `COPY`/`MOVE` rename flow replayed as scripts; Basic + `--digest`; both `collection-get` values (FR-082; US8 sc.2,3; [contracts/harness.md](contracts/harness.md))
- [X] T061 [P] [US8] Implement `tests/webdav-interop/clients/cadaver/`: scripted list/put/get/move/delete with SHA256 read-back verify
- [X] T062 [P] [US8] Implement `tests/webdav-interop/clients/davfs2/`: mount + file write + independent read-back (Compose sets `/dev/fuse` as in `tests/s3-interop`)
- [X] T063 [P] [US8] Implement `tests/webdav-interop/clients/rclone/`: `rclone webdav` copy/sync + list with checksum verification
- [X] T064 [P] [US8] Implement `tests/webdav-interop/clients/cyberduck/`: Cyberduck CLI (`duck`) scripted upload/list/download/delete
- [X] T065 [US8] Wire all five rows into the orchestrator aggregate so one run produces one row per mandatory headless client; no GUI row is required and none may gate CI/DoD (FR-082; DoD 3)

**Checkpoint**: All five Suite B rows pass against a reference deployment; each successful write SHA256-verified; exit `0`.

> **Status (honest)**: T057–T065 delivered as authored artifacts —
> `harness/selftest.sh`/`run.sh`, `docker-compose.yml`, and the five
> `clients/{curl,cadaver,davfs2,rclone,cyberduck}/` rows. Verified: every script
> passes `sh -n`; `docker compose config` exits 0; `selftest.sh`/`run.sh` exit
> non-zero with `WEBDAV_ENDPOINT` unset (fail-fast). The client rows were **not**
> executed against a live WebDAV deployment in this environment (no live
> endpoint; no external image pull), so the checkpoint above is unproven here and
> stays owned by **T079** (`[ ]`).

---

## Phase 11: User Story 9 — REPORT type operations and the canonical carrier (Priority: P2)

**Goal**: `REPORT` carries SpaceStorage type operations on the shared execution stack; other reports → `403 supported-report`; non-native types round-trip via the canonical carrier.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_report`.

### Tests for User Story 9 ⚠️

- [X] T066 [P] [US9] Add `crates/conformance/tests/dialect_webdav_report.rs` (or extend `dialect_webdav_ops.rs`): `REPORT /{container}` with a SpaceStorage `op` body returns the canonical `op-result` from the shared stack; a `REPORT` with another report name → `403` `<D:supported-report>` naming it with nothing executed; a non-native type `GET` returns the canonical representation with `Content-Type: application/vnd.spacestorage.canonical+json; v=1` and a same-bytes `PUT` is accepted with fidelity; a `MKCOL` naming a foreign type creates exactly that type, visible through every protocol; an unsupported operation → a not-supported error naming it without partial execution (FR-011; US9 sc.1–5; R13)

### Implementation for User Story 9

- [X] T067 [US9] Implement `REPORT` in `crates/handler-webdav/src/report.rs`: SpaceStorage type ops lowered through `protocol-core` into the shared typed engine (generalizing `crates/handler-webdav/src/vector.rs`); non-type reports → `403` `<D:supported-report>`; `expand-property`/`principal-property-search` remain **Not yet implemented** placeholders (FR-011; R13)
- [X] T068 [US9] Implement the canonical carrier: `PUT`/`GET` entity body with `Content-Type: application/vnd.spacestorage.canonical+json; v=1` for any non-native type, and the `MKCOL` `X-SpaceStorage-Type` / RFC 5689 extended `<spacestorage:type>` body creating the exact type (US9 sc.3,4)

**Checkpoint**: US9 acceptance scenarios 1–5 pass.

---

## Phase 12: User Story 10 — Explicit unsupported surface (Priority: P2)

**Goal**: Predictable RFC-shaped refusals for capabilities outside the product ceiling; the capability property table is accurate and no claim exceeds `DAV: 1, 2`.

**Independent Test**: `cargo test -p spacestorage-conformance --features handlers-complete --test dialect_webdav_unsupported` + the capability audit (Phase 13).

### Tests for User Story 10 ⚠️

- [X] T069 [P] [US10] Add `crates/conformance/tests/dialect_webdav_unsupported.rs`: probe every **Unsupported by design** row — ACL / `access-control`, versioning/DeltaV reports and properties, `SEARCH`, CalDAV/CardDAV, `BIND` — each returns an explicit RFC-shaped refusal naming the method/report; `OPTIONS` advertises `DAV: 1, 2` only (no class-3 claim); the **general distributed-lock product** (no lock-manager API outside WebDAV writes — the probe asserts no such surface is exposed; doc + runtime guard live in T038, refusal routing in T070); **WebDAV over WebSockets / non-HTTP transports** (a WebSocket-upgrade / non-HTTP attempt on the entrypoint is refused, not silently upgraded); the NYI placeholders (`REPORT` beyond the type op, `qop=auth-int`) return a documented placeholder naming the capability and never a silent `200` (FR-004/005; US10 sc.1–5; SC-002; [contracts/errors.md](contracts/errors.md))

### Implementation for User Story 10

- [X] T070 [US10] Route unsupported/NYI capabilities in `crates/handler-webdav/src/router.rs` + `dispatch.rs` to explicit refusals (`403`/`501`) **before** any accidental CRUD fallback, naming the method/report/capability; keep the `REPORT` non-type and `qop=auth-int` placeholders stable (FR-004/005; [contracts/errors.md](contracts/errors.md))

**Checkpoint**: SC-002 — zero silent successes on unsupported probes.

---

## Phase 13: Capability-Table Publication

**Purpose**: Generate the authoritative three-status capability property table from the static table + Suite A/B results and audit it (FR-011/FR-086; SC-009; R16)

- [X] T071 [P] Implement the capability-table generator `scripts/webdav-capability-gen.rs` consuming [contracts/capability-matrix.md](contracts/capability-matrix.md) plus the Suite A/B JSON results → output `docs/webdav-capability-table.md` and `docs/webdav-capability-table.json` (the JSON twin carrying `suite_a_pass`, `suite_b_rows[]`, and the git/release tag) (FR-086; R16; SC-009)
- [X] T072 [P] Add the automated audit test `crates/conformance/tests/webdav_capability_audit.rs` (complete-product): every **Supported and tested** row has `suite_a: true` when Suite A is green, every **Unsupported by design** row has a probe, every **Not yet implemented** row is listed, and each status matches [contracts/capability-matrix.md](contracts/capability-matrix.md) (FR-011/086; DoD 10–11)
- [X] T073 Copy the generated table into `specs/022-webdav-protocol/artifacts/webdav-capability-table.{md,json}` on the release-tagging workflow and document the path in `tests/webdav-interop/README.md` (R16; SC-009)

---

## Phase 14: Polish & Definition of Done

**Purpose**: Observability, limits, documentation, and the FirstBinary / Suite A / Suite B / DoD verification pass

- [X] T074 Ensure WebDAV observability uses `protocol="webdav"` and `kind=<method lower-case>` with unsupported/must-not counted via `compat::record_must_not` in `crates/handler-webdav/src/handler.rs` — additive series only, no label renames (intent `08`)
- [X] T075 Enforce `015` `max_key`/`max_value` and connection caps (`max_connections_per_entrypoint`/`_per_principal`) with named `limit_exceeded`/connection-refusal errors on the webdav entrypoint in `crates/handler-webdav/src/dispatch.rs` + the `crates/node/` accept path (never hang) ([contracts/config-directives.md](contracts/config-directives.md) Limits interaction; the `015` limit kinds — not FR-012, which is only the 1 s request-line guard)
- [X] T076 [P] Align [quickstart.md](quickstart.md) with the implemented commands and fixture paths; runbook for local Suite A + Suite B (FR-091)
- [X] T077 Run the FirstBinary regression: `cargo test -p spacestorage-conformance --test release_profile_s3 --test handlers_absent` — `webdav` stays forbidden and `entrypoint webdav` fails `entrypoint_unknown_handler`; do **not** claim FirstBinary WebDAV support (FR-013)
- [X] T078 Run the complete-product / handlers-complete merge gate: `cargo test -p spacestorage-conformance --features handlers-complete` with each `--test dialect_webdav_*` target (a bare `dialect_webdav_` filter matches function names and runs nothing); all green before a milestone claim ([contracts/suite-a.md](contracts/suite-a.md) gate)
- [ ] T079 Run Suite B end-to-end: `tests/webdav-interop/harness/run.sh` against a `webdav-limits-raised.conf` deployment — all five headless rows pass, exit `0`, every successful write SHA256-verified (FR-082/085; DoD 3–4; SC-003)

  **Still open (reconciled by the 2nd converge pass).** Phase 15 (T084/T085) ran `curl`, `cadaver`, `rclone`, and `duck` (4 of 5) and they PASS (`tests/webdav-interop/matrix/results.json`). `davfs2` is **bounded, not passed** (`tests/webdav-interop/matrix/bounded.json`: `requires /dev/fuse (unavailable to Linux containers on this host)`). The literal acceptance "all five headless rows pass" is therefore **not** met here; the one missing row is an environment-bounded residual with no low-risk closure on this host, so the task stays open rather than being marked done.

- [X] T080 Verify Definition of Done items 1–11 against the published capability table and the Suite A/B results (including the two-node lock scenario and cross-dialect consistency); record residuals honestly in `specs/022-webdav-protocol/` without marking unfinished work done (DoD)

  **Satisfied by Phase 15 (T086).** [`dod-verification.md`](dod-verification.md) verifies DoD 1–11 against the recorded Suite A (10 `dialect_webdav_*` modules, 72 tests) + Suite B (`curl`/`cadaver`/`rclone`/`duck` pass) runs and the published capability table/audit: **9 MET, 2 honest residuals** (item 3 — `davfs2` bounded; item 6 — cross-node lock proven at the two-handlers-over-one-catalog level, not a real two-node deploy). Independently re-verified by the 2nd converge pass: `dialect_webdav_*` 72/72, `handler-webdav` 50/50, `webdav_capability_audit` 2/2, `release_profile_webdav` 3/3 green. T080's duty (verify and record honestly, mark nothing unfinished as done) is met.

---

## Dependencies & Execution Order

### Phase Dependencies

- **Setup (Phase 1)**: No dependencies — start immediately
- **Foundational (Phase 2)**: Depends on Phase 1 — **BLOCKS** all user stories; **T008 (classify) before T016**; **T011 before T045/T046**; **T012 (harness) before every `dialect_webdav_*` test**
- **User Stories (Phases 3–12)**: All depend on Phase 2 completion
  - Recommended sequence: US1 → US2 → US3 → US4 → US5 (handler core), then US6 (cross-dialect), US7 (Suite A consolidation), US8 (Suite B), US9–US10 (P2)
- **Capability table (Phase 13)**: Depends on US7 (Suite A green) and US8 (Suite B JSON)
- **Polish (Phase 14)**: Depends on US1–US10 complete

### User Story Dependencies

| Story | Depends on | Independent test |
|-------|------------|-------------------|
| US1 | Phase 2 | `dialect_webdav_ops`, `dialect_webdav_boundary` |
| US2 | US1 collections/props surface | `dialect_webdav_props` |
| US3 | US1 PUT/DELETE, US2 live props | `dialect_webdav_locks` |
| US4 | US1 object/collection ops | `dialect_webdav_copy_move` |
| US5 | Phase 2 authz, US1 routing | `dialect_webdav_auth_isolation` |
| US6 | US1–US2 object/prop paths | `dialect_webdav_cross_dialect` |
| US7 | US1–US6 modules exist | full `dialect_webdav_*` gate |
| US8 | US1–US6 on a live server | `tests/webdav-interop` harness |
| US9 | US1–US2 (type ops build on them) | `dialect_webdav_report` |
| US10 | Phase 2 classify | `dialect_webdav_unsupported` |

### Within Each User Story

- Suite A modules are written **first** and MUST fail before the handler behavior they prove lands
- Models/lower layers before endpoints; core implementation before integration
- Each story completes and is validated before moving to the next priority

### Parallel Opportunities

- Phase 1: T002–T007 marked `[P]` (T001 is the shared dependency)
- Phase 2: tests T008–T012 `[P]` before impl T013–T017
- Within each story: the test tasks marked `[P]` before the implementation block; structs/property models (e.g. T023, T030) can be built alongside router/dispatch work when files differ
- Phase 10: client rows T060–T064 `[P]` after the T059 orchestrator skeleton
- Phase 13: T071–T072 `[P]` once Suite A/B JSON exists

---

## Parallel Example: User Story 1

```bash
# Write the failing Suite A modules first (different files):
crates/conformance/tests/dialect_webdav_ops.rs        # T018
crates/conformance/tests/dialect_webdav_boundary.rs   # T019
# then the independent implementation slices:
crates/handler-webdav/src/router.rs                   # T021
crates/handler-webdav/src/xml.rs                      # T023
```

## Parallel Example: Suite B (User Story 8)

```bash
# After T059 orchestrator skeleton, the client rows are independent:
tests/webdav-interop/clients/curl/       # T060
tests/webdav-interop/clients/cadaver/    # T061
tests/webdav-interop/clients/davfs2/     # T062
tests/webdav-interop/clients/rclone/     # T063
tests/webdav-interop/clients/cyberduck/  # T064
```

---

## Implementation Strategy

### MVP First (User Story 1 Only)

1. Complete Phase 1: Setup (facade + fixtures + scaffold)
2. Complete Phase 2: Foundational (classify, config, authz, node wiring, harness) — **CRITICAL**, blocks all stories
3. Complete Phase 3: US1 (core CRUD + collections + `collection-get`)
4. **STOP and VALIDATE**: `dialect_webdav_ops` + `dialect_webdav_boundary` green on `webdav-limits-raised.conf`
5. Add US2–US5 to reach the RFC 4918 class 1+2 promise

### Incremental Delivery

1. Foundation → US1 CRUD → US2 props → US3 locks → US4 copy/move → US5 auth/isolation
2. US6 cross-dialect → US7 Suite A full gate → US8 Suite B headless rows
3. US9–US10 (P2) → Phase 13 capability table → Phase 14 polish + FirstBinary regression before the complete-product WebDAV claim

### Parallel Team Strategy

- Developer A: `handler-webdav` US1–US4 implementation after foundation
- Developer B: conformance `dialect_webdav_*` modules (TDD ahead of A)
- Developer C: Suite B Docker tree (`tests/webdav-interop/`) once a live server is available
- Developer D: compat/config/authz/node foundation (Phase 2) + capability-table generator

---

## Notes

- Do **not** change the `016` FirstBinary forbidden handler set or claim FirstBinary WebDAV support (`webdav` stays forbidden in `crates/release-profile`)
- Wire version remains `RFC4918`; promoting the smoke is not a new protocol port
- One object model: WebDAV reuses the `handler-s3` object/bucket layer through the `object_layer` facade — no second object path, no protocol-private engine (FR-020; constitution IV/Arch. Contracts)
- Every successful put/get in Suites A and B MUST use the SHA256 verify helper (DoD 4)
- Lock store is the hidden per-namespace `.webdav_locks` container; any node honours locks (FR-043)
- `collection-get` default is **`method-not-allowed`**; `listing` is opt-in per container (FR-027)
- Suite B client images MUST NOT compile `spacestoraged`; no GUI client is required and none may gate CI/DoD (FR-081/082)
- Promote **Not yet implemented** capabilities (`REPORT` beyond the type op, `qop=auth-int`) only via a spec/matrix change
- Unsupported / NYI is **never** a silent success (FR-004/005)

---

## Phase 15: Convergence

**Purpose**: Close the two remaining open tasks (T079/T080). A local `spacestoraged` boot with a `webdav` entrypoint on loopback was demonstrated (real `curl` reached the live handler over TCP), and the `curl` Suite B row was run **natively** against it; that run exposed concrete runtime defects the `sh -n` dry-runs could not catch. Every task below traces to a finding from that run; none reopens an earlier phase.

- [X] T081 Fix the `curl` Suite B row runtime defects in `tests/webdav-interop/clients/curl/run.sh` — (a) the `expect()` helper reads `$2`/`$3` while every call passes a 2-arg `expect <status> "<label>"`, so it aborts with `$3: unbound variable` under `set -eu` (use `$1`/`$2`); (b) `HEAD` is sent as `-X HEAD`, so `curl` waits for the `Content-Length`-sized body a `HEAD` never returns and hangs (use `-I`); (c) two `collection-get` requests build `"${C}-default"` without the leading `/`, producing `curl: (3) URL rejected` (use `"/${C}-default"`) per FR-082/SC-003/US8-suite coverage (partial)

  **Done & verified**: `expect()` now reads `$1`/`$2` and an `expect_any` was added; `reqhead()` uses `curl -I` for `HEAD`; both `collection-get` paths build `"/${C}-default"`. The `curl` Suite B row runs end-to-end (native + containerised) and PASSES.

- [X] T082 Reconcile the lock-null `PUT` status: a `LOCK` on an unmapped URL materialises the lock-null resource as an empty object (`getcontentlength 0`, empty-body ETag), so the guarded `MR PUT` returns `204` while the row asserts `201` — decide per RFC 4918 §7.3/§9.10.4 and the spec edge case ("LOCK on a non-existent resource … never a silent success that cannot later be found") whether the handler or the row expectation is wrong, and fix the loser without regressing `dialect_webdav_locks` per FR-040/FR-041/US8-sc.3 (partial)

  **Done & verified**: RFC 4918 §7.3/§9.10.4/§9.10.6 are explicit — a LOCK on an unmapped URL creates a lock-null resource and MUST be **`201 Created`** (an existing resource instead gives `200 OK`). `crates/handler-webdav/src/locks.rs` was corrected to answer `201`/`200`; the guarded mini-redirector `PUT` (an update) stays `200`/`204`, never `201`. The two tests that had asserted `200` for an **unmapped** LOCK were the losers and were corrected: `dialect_webdav_copy_move.rs:227` and `compat_wire_handlers_complete.rs` (`wire_webdav_must_propfind_and_lock_must_acl_must_not`, which now asserts `201` for an unmapped LOCK **and** `200` for an existing resource). Verified: `dialect_webdav_locks` 6/6, `dialect_webdav_copy_move` 7/7, the compat wire test 1/1.

- [X] T083 Provide a bootable local WebDAV start path: the `022` fixture confs are offline-only and fail `internode_required`/`replication_required`/`master_key_required` under `ValidateOptions::complete_product()`, and there is no `webdav_listen` example or `harness/start-local.sh` analogue of `tests/s3-interop`; add the mirror so the documented single-command local run (README step 1) actually starts a `webdav` entrypoint with a namespace-bound credential and raised limits, and align `tests/webdav-interop/README.md` per FR-091 (missing)

  **Done & verified**: added `crates/handler-webdav/examples/webdav_listen.rs` (real `WebDavHandler` behind `Arc`, raised `WEBDAV_MAX_VALUE`/`WEBDAV_MAX_KEY` limits, `WEBDAV_LISTEN` bind) and `tests/webdav-interop/harness/start-local.sh` (the `s3-interop` pattern; the offline fixture confs are intentionally not used). `tests/webdav-interop/README.md` aligned (start-local section, `WEBDAV_ROWS`/`WEBDAV_BOUND`, `matrix/bounded.json`). Verified: `start-local.sh` boots the server and all rows PASS.

- [X] T084 Run the fixed `curl` row end-to-end against the local deployment (all methods + Mini-Redirector / Finder patterns + Basic/Digest + both `collection-get` values, SHA256-verified), write `tests/webdav-interop/matrix/results.json`, and regenerate `docs/webdav-capability-table.{md,json}` + `specs/022-webdav-protocol/artifacts/` so `suite_b_rows` reflects the passed row rather than the current empty array per FR-082/FR-085/FR-086/SC-003/SC-009/DoD 3–4 (missing)

  **Done & verified**: the `curl` row runs end-to-end (native and containerised) and PASSES. `tests/webdav-interop/matrix/results.json` records the row; the capability table was regenerated (`./target/webdav-capability-gen`) → 32 rows (22 supported / 8 unsupported by design / 2 not yet implemented), `suite_a_pass=true`, `suite_b_executed=true`, `suite_b_rows=[curl,cadaver,rclone,duck]` all `pass`, tag `ec3dc11`. `docs/webdav-capability-table.{md,json}` and `specs/022-webdav-protocol/artifacts/` are byte-identical (verified with `diff`).

- [X] T085 Run or explicitly bound the containerised headless rows `cadaver`, `rclone` and Cyberduck CLI `duck` where they are locally buildable (Docker Engine was present and a client image build succeeded), and record `davfs2` (requires `/dev/fuse`, unavailable to Linux containers on this host) and `duck` (requires the Cyberduck CLI archive) as honest residuals if they cannot run here — never mark a row `pass` without a real run per FR-081/FR-082/DoD 3 (partial)

  **Done & verified**: `curl`, `cadaver`, `rclone`, and `duck` all ran containerised and PASS (each logged a `sha256 ok`). `davfs2` is recorded as **bounded, not passed**: `tests/webdav-interop/matrix/bounded.json` → `{"id":"davfs2","ran":false,"reason":"requires /dev/fuse (unavailable to Linux containers on this host)"}`. Fixes landed to make the rows runnable: `harness/run.sh` gained `WEBDAV_ROWS`/`WEBDAV_BOUND`; `docker-compose.yml` passes `WEBDAV_ENDPOINT_DOCKER`; `clients/cadaver/run.sh` writes the port-stripped `.netrc` host; `clients/cyberduck/Dockerfile` installs `duck` from the Cyberduck DEB repo (GPG `FE7097963FEFBE72`) and `clients/cyberduck/run.sh` uses `dav://`.

- [X] T086 Complete the T080 Definition-of-Done verification against the recorded Suite A (green: 11 modules) + `curl` Suite B results, resolve DoD item 3 (all mandatory headless rows) and item 6 (cross-node lock on a two-node deployment, currently proven only by the two-handlers-over-one-catalog scenario), and record every unmet bullet honestly in `specs/022-webdav-protocol/` without marking unfinished work done per DoD 1–11 (partial)

  **Done & verified**: DoD items 1–11 were checked against the recorded runs and are written up in [`dod-verification.md`](dod-verification.md). **MET (9):** 1, 2, 4, 5, 7, 8, 9, 10, 11. **Honest residuals (2):** item **3** — 4 of 5 mandatory headless rows pass (`curl`, `cadaver`, `rclone`, `duck`); `davfs2` is bounded (no `/dev/fuse`) and is **not** marked `pass`; item **6** — cross-node lock honoring is proven by two handlers over **one shared catalog** (`dialect_webdav_locks::lock_on_one_handler_is_honoured_by_another_sharing_the_catalog`), not by a real two-`spacestoraged` deployment. Suite A: 10 `dialect_webdav_*` modules (72 tests) + `release_profile_webdav` (3) green. Merge gate: the only `handlers-complete` failures are the 4 pre-existing non-WebDAV ones recorded in `specs/020-vector-engine/tasks.md`; `cargo test -p spacestorage-handler-webdav` green (50 tests). T079/T080 remain `[ ]` (Phase 14) because DoD 3/6 are not fully satisfiable in this environment.
