# Research: WebDAV Protocol (022)

Phase 0 decisions for `specs/022-webdav-protocol`. All Technical Context unknowns and every plan-time "NEEDS CLARIFICATION" are resolved here. Spec clarifications (2026-11-28) are taken as given: rely on S3, class 1+2, per-container `collection-get` (default `method-not-allowed`), headless Suite B with `curl` as universal driver, no GUI client.

## R1 — Crate layout: expand `handler-webdav` vs new crate

- **Decision**: Expand `crates/handler-webdav` in place, mirroring the `handler-s3` module split (`handler`, `router`, `dispatch`, `auth`, `xml`, `props`, `collections`, `locks`, `stream`, `report`, `vector`). Keep `crates/node/src/handler/webdav.rs` as the thin port adapter and add `with_tenancy_and_protocol(WebDavProtocolDecl)`.
- **Rationale**: The HC smoke crate, `WIRE_VERSION = "RFC4918"`, the `node` registration, the conformance build, and `release-profile` already target this crate. A second WebDAV crate would fork the dialect. The dep set already carries `md-5`, `tokio`, `bytes`, `compat`, `protocol-core`, `query`, `tenancy`, `types`.
- **Alternatives considered**: New `handler-webdav-cp` crate — rejected (duplicate listen path, dual classify). Rewrite entirely on `axum` router — rejected: the existing tokio HTTP/1.1 loop gives the required streaming/`100-continue`/request-line-timeout control and matches `handler-s3`.

## R2 — Reuse of the S3 object/bucket layer (the core "one object model" decision)

- **Decision**: WebDAV **relies on the S3 object/bucket layer** through a narrow **public `object_layer` facade exposed by `handler-s3`**: container ensure/create/drop (with type option), object put (body + `Content-Type` + user metadata → ETag/size/Last-Modified), staged/chunked put + durable commit, get/head/range, delete, copy, prefix listing, key-exists, and the container options control record. `handler-webdav` performs HTTP/XML/property/lock semantics itself; it never touches object bytes or metadata formatting directly.
- **Rationale**: FR-020/FR-023 require collections = S3 buckets, resources = S3 object keys, and body/`Content-Type`/ETag/size/Last-Modified **the same values the S3 handler exposes** — identity, not compatibility. Producing them with the same code is the only way to guarantee it and is the constitution's "adapter ≠ a second type system / no parallel object model". `handler-s3` already exports the primitives (`put_object_bytes`, `put_object_with_meta`, `stage_object_chunk`, `commit_staged_object`, `read_staged_chunk`, `copy_object`, `S3Reply`, `SessionState`, `apply_query_headers`, `object_key_exists`); `meta`/`stream` need `pub(crate)` → `pub` promotion.
- **Alternatives considered**: (a) A second object path inside `handler-webdav` — **rejected**, that is exactly the parallel object model the spec forbids. (b) Extract a neutral `spacestorage-object-layer` crate consumed by both `handler-s3` and `handler-webdav` — the cleaner long-term shape and the recommended hardening; **deferred** because the first slice must not risk `019` Suite A with a large refactor. (c) Depend on `handler-s3`'s verb-level `dispatch` — rejected; WebDAV needs lower-level object ops, not S3 verbs.
- **Risk / fallback**: If the facade cannot be carved out cleanly, use a direct `handler-webdav → spacestorage-handler-s3` dependency on the exported surface (same code, slightly larger public API). `dialect_s3_*` Suite A is the regression gate.

## R3 — HTTP transport, request line, streaming

- **Decision**: Keep the tokio async HTTP/1.1 serve loop (keep-alive, chunked request bodies, `Expect: 100-continue`); parse the request line within **1 s** via `protocol-core::peek_signature(ProtocolFamily::WebDav, …)` (already wired), else `400` and close. Large `PUT` streams into the shared staged/chunked object path; large `GET` streams body chunks out; neither holds the full object in RAM. HTTP/2 over TLS is honored where the entrypoint declares it (same machinery as `handler-s3`).
- **Rationale**: FR-060/FR-062/FR-063/FR-065; constitution II; matches `handler-s3` R3/R6.
- **Alternatives considered**: `axum`/`hyper` 1.x server — the `002` contract names it, but the existing crate's tokio loop is already the streaming-capable transport and shares the protocol-core signature peek; keep it and revisit only if HTTP/2 multiplexing is needed.

## R4 — Namespace binding and path mapping

- **Decision**: Credential-bound namespace (FR-009a/`014`). First path segment = container (S3 bucket) in the bound namespace; `/` = namespace root (synthetic container listing); remainder = object key. No namespace token appears in any path. Unbound credentials refused at authentication. Path segments percent-decoded per RFC 3986; names beginning with `.` are reserved hidden system containers and cannot be created or listed by clients (FR-025/FR-066).
- **Rationale**: FR-006/FR-021/FR-066; `002` FR-009/FR-009a; the S3 dialect uses the same rule so both views agree.
- **Alternatives considered**: Namespace-as-first-path-segment — rejected (leaks tenancy and contradicts `002`). Raw (non-decoded) path names — rejected (breaks spaces/Unicode round-trip).

## R5 — Basic/Digest authentication over the platform authenticator

- **Decision**: Basic (cleartext over the exchange, TLS recommended) verifies the presented password against the namespace-bound principal's password verifier in the `014` role store; Digest (RFC 2617/7616 MD5, `qop=auth`) verifies against a **per-realm Digest HA1 = MD5(user:realm:password)** stored on the same `014` credential record. Realm = value of `protocols.webdav.realm` (default `"SpaceStorage"`). Unauthenticated requests return `401` with **both** `WWW-Authenticate: Basic` and `WWW-Authenticate: Digest` challenges. Nonces are per-connection with monotonic `nc`. **No protocol-private credential store.**
- **Rationale**: FR-010/FR-070/FR-071; US5. `authz::PrincipalRecord` currently holds only a salted SCRAM verifier, from which an MD5 HA1 cannot be derived — so the credential record MUST also carry the Basic password verifier plus the Digest HA1 for the configured realm (the standard Apache/nginx Digest arrangement). This extends the existing principal store; it is not a new store.
- **Alternatives considered**: Plaintext storage — rejected (unacceptable). Digest-only or Basic-only — rejected (FR-070 requires both). Deriving HA1 from SCRAM — impossible. A WebDAV-local credential DB — rejected (FR-010).
- **Note**: The current smoke's `REALM = "protocols.webdav.realm"` literal is a misread of the config **directive name**; the realm value default is `"SpaceStorage"` (`002` config-directives). Correct at implement.

## R6 — `collection-get` per-container option wiring

- **Decision**: `MKCOL /{container}` reads `X-SpaceStorage-Opt-Collection-Get: listing|method-not-allowed` (and the RFC 5689 extended body) and persists it in the **same container options control record S3 already uses** — object key `\0opts` inside the bucket, stored as `name\tvalue` lines (`handler-s3` `store_bucket_opts`). An unrecognised value is refused **before** the container is created (no partial creation). Absent → default `method-not-allowed`. `GET`/`HEAD` on a collection consult the option: `listing` → `200 OK` + synthesized listing; `method-not-allowed` → `405 Method Not Allowed`.
- **Rationale**: FR-027, US1 scenario 8, spec Session 2026-11-28 decision #2; reusing the S3 option record keeps one object model and makes the option visible/identical across dialects.
- **Alternatives considered**: A WebDAV-only option sidecar — rejected (drift from S3 options). Container metadata field in a new schema — rejected (would mint parallel container metadata). Making `listing` the default — rejected (spec default is `method-not-allowed`; `PROPFIND` is canonical).

## R7 — Lock store and cross-node honoring

- **Decision**: Locks live in the hidden per-namespace **`.webdav_locks`** container (`002` `ordered_map`, hidden from listings). Lock record keyed by token: `{ token: urn:uuid:<v4>, resource_href, scope: exclusive|shared, depth: 0|infinity, owner_xml, timeout, expires_at, principal }`. Because it is an ordinary container in the shared catalog/placement, **any node reads the same lock state**; expired locks are purged lazily on access. `If:` headers (tagged/untagged lists, `Not`, ETags) are parsed against active locks.
- **Rationale**: FR-040/FR-042/FR-043; US3 scenario 8; `002` webdav contract ("stored in the namespace's system container `.webdav_locks` (`ordered_map`, hidden) so any node honours them").
- **Cross-node test shape**: The in-process conformance two-handler-over-one-catalog harness proves the shared store is consulted on both sides; a real two-`spacestoraged` run is the deployment confirmation. No new distributed-lock service is created (FR-044 / intent `15`).
- **Alternatives considered**: Per-connection/in-memory lock map — rejected (FR-043 cross-node). A dedicated lock manager/Raft group — rejected (intent `15`: locks guard WebDAV writes only).

## R8 — Blocking / durability

- **Decision**: Object writes go through the shared staged/chunked object path; any fsync or durable-quorum wait runs on the dedicated blocking pool (`spawn_blocking` / the storage durability pool) shared with `handler-s3`. Handler MUST NOT ack a durable/hybrid write on an in-memory-only write.
- **Rationale**: Constitution II; intent `13`; FR-063; same policy as `019` R8.
- **Alternatives considered**: Reusing the smoke's synchronous `execute_blocking` on the serve task — rejected for large objects. Full async `QueryEngine` rewrite — out of scope (shared debt).

## R9 — Synthesized collection listing and `PROPFIND` turns

- **Decision**: A collection listing is built from the shared prefix listing (`list_keys`/delimiter): direct child objects become resources; `/`-separated prefixes become synthesized collections; zero-length marker objects `<prefix>/` (created by in-container `MKCOL`) keep empty folders listable (FR-022). `PROPFIND` `Depth: 0` returns only the target; `Depth: 1` returns the target + immediate members; `Depth: infinity` walks the subtree and is **capped at 10 000 entries**, returning `403` with `<D:propfind-finite-depth/>` and **no partial tree** when exceeded (FR-030). Control keys (`\0opts`, `.webdav_locks`, `.`-prefixed) are never listed.
- **Rationale**: FR-021/FR-022/FR-030/FR-034; US1 scenarios 4–5; US2 scenario 8.
- **Alternatives considered**: Materializing every collection as a real container — rejected (not how S3 keys work; would fork the model). Emitting partial trees on overflow — rejected by SC-008.

## R10 — Live vs dead properties

- **Decision**: Live properties are computed on demand from the object layer (never stored twice): `displayname`, `getcontentlength`, `getcontenttype`, `getlastmodified`, `getetag`, `creationdate`, `resourcetype`, `supportedlock`, `lockdiscovery`, `quota-available-bytes`, `quota-used-bytes`, `{urn:spacestorage}type`, `{urn:spacestorage}created-via`. Dead properties are stored in object `user_meta` under `dav:<ns>:<name>` and round-trip via `PROPFIND`; a `PROPPATCH` against a live property returns a `207` with `403`/`409` for that property and leaves the live value unchanged. Mixed present/missing requests yield one `207` with per-property `200 OK` / `404 Not Found` propstats (FR-031/FR-032/FR-033).
- **Rationale**: FR-031–FR-033; US2. `quota-*-bytes` report `-1`/used bytes until `07` finalizes semantics (spec Assumptions).
- **Alternatives considered**: Storing live properties as dead properties — rejected (drift from S3; forbidden by "MUST NOT be stored a second time"). Silently accepting live-property writes — rejected (US2 scenario 6).

## R11 — Suite A layout (protocol conformance)

- **Decision**: New live-server modules under `crates/conformance/tests/` gated by `handlers-complete` (also run under complete-product CI): `dialect_webdav_ops`, `dialect_webdav_props`, `dialect_webdav_locks`, `dialect_webdav_copy_move`, `dialect_webdav_auth_isolation`, `dialect_webdav_transport`, `dialect_webdav_report`, `dialect_webdav_unsupported`, `dialect_webdav_cross_dialect`, `dialect_webdav_boundary`, plus a `support/webdav_live.rs` harness that boots the real handler over a shared catalog on an ephemeral loopback port and provides SHA256 record/verify helpers (pattern of `support/s3_live.rs`). Mandatory cases are live HTTP; in-crate unit tests are supplements only.
- **Rationale**: FR-080/FR-085; DoD; mirrors `019` R11. Merge gate is `cargo test -p spacestorage-conformance`.
- **Alternatives considered**: External pytest-only Suite A — rejected (merge gate is cargo conformance). Mock-only — rejected by DoD item 9.

## R12 — Suite B headless harness (`curl` universal driver)

- **Decision**: `tests/webdav-interop/` Docker Compose orchestrating **headless** clients against an **external** running server; client images MUST NOT build `spacestoraged`. Rows: **`curl`** (universal driver — every method + the Mini-Redirector `OPTIONS→PROPFIND→LOCK`-before-write flow and Finder `COPY`/`MOVE` rename flow replayed as scripts), **cadaver**, **davfs2** (needs `/dev/fuse`), **rclone webdav**, **Cyberduck CLI `duck`**. Each row writes → reads back → **SHA256** verifies → exercises its relevant ops (list/upload/download/overwrite/move/delete/lock). Harness exits **non-zero** if any row fails or cannot reach the endpoint (connection error ≠ pass).
- **Rationale**: FR-081/FR-082/FR-085; US8; spec Session decision #1. Mirrors `tests/s3-interop/` (`harness/run.sh`, `matrix/results.json`).
- **Alternatives considered**: GUI clients (Finder/Mini-Redirector/Nextcloud) — **dropped from the mandatory matrix** (GUI-only; MUST NOT gate CI/DoD/SC), recorded as optional notes. Embedding the server in client images — rejected (FR-081).

## R13 — `REPORT` and the canonical carrier

- **Decision**: `REPORT /{container}` carries SpaceStorage type operations only, lowered through `protocol-core` into the shared typed engine (`005`/`020` precedent, generalizing `vector.rs`). Any other report name → `403` with `<D:supported-report>` naming the report and nothing executed. Non-native types `GET`/`PUT` via the canonical entity body with `Content-Type: application/vnd.spacestorage.canonical+json; v=1`. `REPORT` bodies beyond the type op (`expand-property`, `principal-property-search`) are **Not yet implemented** placeholders.
- **Rationale**: FR-011 capability table; US9; `002` webdav contract type ops.
- **Alternatives considered**: A WebDAV-private op engine — rejected (constitution Architectural Contracts).

## R14 — `COPY` / `MOVE` semantics

- **Decision**: `COPY` honors `Depth` (`0`/`infinity`) and `Overwrite` (`T`/`F`); `Overwrite: F` onto an existing destination → `412` unchanged. Collection copy = prefix copy (reusing the shared `copy_object` per member). `MOVE` = copy + delete source, allowed cross-container **within** the bound namespace; a `Destination` resolving to another namespace/host is refused and touches no data. Copy/move of a collection into its own descendant → `409`, no partial move. Partial multi-resource failures → one `207` with per-resource `<D:status>` (FR-050–FR-053).
- **Rationale**: US4; `002` webdav contract COPY/MOVE.
- **Alternatives considered**: Silent overwrite — rejected (FR-050). Cross-namespace move — rejected (FR-051/FR-084).

## R15 — Capability table and `classify_webdav`

- **Decision**: This feature owns the three-status **capability property table** ([contracts/capability-matrix.md](contracts/capability-matrix.md), machine-readable twin generated at implement). `compat::classify_webdav` is extended: `OPTIONS`, `HEAD`, `LOCK`, `UNLOCK`, `PROPFIND`, `PROPPATCH`, `REPORT` join `GET/PUT/DELETE/MKCOL/MOVE/COPY` as `Must` for HandlersComplete/CompleteProduct; `ACL`, `VERSIONING`, `SEARCH`, `CALDAV`, `CARDDAV`, `BIND` → `MustNot` with stable codes; `REPORT` non-type reports and `qop=auth-int` are NYI placeholders. FirstBinary stays `no_handler` → `MustNot`.
- **Rationale**: FR-011/FR-003/FR-004/FR-005/FR-086; `015` requires `classify` before IR. Current `classify_webdav` marks `HEAD`/`OPTIONS`/`LOCK`/`UNLOCK` as `MustNot` — that changes here.
- **Alternatives considered**: Handler-only routing without classify — rejected (`015`). Deriving statuses solely from an enum — insufficient for method/property/lock/client rows.

## R16 — Publish / audit artifact

- **Decision**: After A+B green, generate `docs/webdav-capability-table.{md,json}` (or `specs/022-webdav-protocol/artifacts/`) merging static statuses with Suite A/B pass marks; the machine-readable twin carries `suite_a_pass`, `suite_b_rows[]`, and git/release tag for the SC-009 audit.
- **Rationale**: FR-086, SC-009; mirrors `019` R14.
- **Alternatives considered**: Hand-maintained wiki only — rejected (drift).

## R17 — Feature / profile gating (first binary unchanged)

- **Decision**: `ReleaseProfile::FirstBinary` continues to forbid handler name `webdav`; `016` is unchanged. Deep dialect + Suite A/B are required for HandlersComplete wire maturity and CompleteProduct merge claims. Conformance feature flags reuse `handlers-complete`; Suite B is a separate CI job not linked into FirstBinary tests.
- **Rationale**: FR-013; `release-profile` already encodes the forbidden set (`webdav` in FirstBinary forbidden, HC/CP required).
- **Alternatives considered**: New Cargo feature `webdav-dialect` on FirstBinary — rejected (would ship WebDAV). CompleteProduct-only gating — rejected (HC already requires the `webdav` handler presence; this feature fills its dialect).

## R18 — Full async durability for the object path

- **Decision**: Confirms R8 for WebDAV: object writes/durable waits run through the shared object layer, which schedules fsync/quorum on the blocking pool; the WebDAV serve task never blocks on durability. Multipart-style staging is reused for chunked `PUT` (no WebDAV-specific staging registry).
- **Rationale**: Constitution II; FR-063; consistency with `019` R8.
- **Alternatives considered**: A WebDAV-local staging registry — rejected (parallel state). Direct synchronous `execute_blocking` on the worker — rejected.

## Resolved Technical Context checklist

| Item | Resolution |
|------|------------|
| Language | Rust 1.88 / edition 2024 |
| HTTP stack | Existing tokio HTTP/1.1 loop + `quick-xml` (R3) |
| Auth | Basic + Digest (MD5 `qop=auth`) over `014` principal store (R5) |
| Object model | Shared S3 object/bucket layer via `object_layer` facade (R2) |
| Namespace | Credential-bound; first path segment = container (R4) |
| Collections | Synthesized prefixes + marker objects; 10k `PROPFIND` cap (R9) |
| Properties | Live computed; dead in `user_meta` `dav:<ns>:<name>` (R10) |
| Locks | `.webdav_locks` hidden container; any node honors (R7) |
| `collection-get` | Per-container `\0opts` option; default `method-not-allowed` (R6) |
| Suites | A = conformance Rust (live); B = Docker, `curl` universal driver (R11/R12) |
| Limits | `015` defaults; named errors (Constraints) |
| First binary | unchanged / `webdav` forbidden (R17) |
