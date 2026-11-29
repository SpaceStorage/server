# Definition of Done verification — WebDAV Protocol (022)

Recorded by the Phase 15 convergence pass (T086). Evidence is the **actually executed**
Suite A and Suite B runs listed below — no bullet is marked satisfied without a real run.

## Evidence runs

- **Suite A gate** — `sh tests/webdav-interop/harness/run-suite-a.sh` → green;
  `tests/webdav-interop/matrix/suite-a.json` = `{"pass":true}`.
  Per-module (all green, 72 tests across 10 modules):
  `dialect_webdav_ops` 8, `boundary` 8, `props` 7, `locks` 6, `copy_move` 7,
  `auth_isolation` 5, `cross_dialect` 6, `transport` 11, `report` 7, `unsupported` 7.
  Plus `release_profile_webdav` 3 (FirstBinary still forbids WebDAV).
- **Suite B run** — `tests/webdav-interop/harness/run.sh` against a local
  `webdav_listen` server (`WEBDAV_ROWS="curl cadaver rclone duck"`), recorded in
  `tests/webdav-interop/matrix/results.json`; each passing row logged a `sha256 ok`
  read-back.
- **Capability table** — `docs/webdav-capability-table.{md,json}` (twin copied to
  `specs/022-webdav-protocol/artifacts/`), tag `ec3dc11`: 32 rows
  (22 supported / 8 unsupported by design / 2 not yet implemented),
  `suite_a_pass=true`, `suite_b_executed=true`,
  `suite_b_rows=[curl,cadaver,rclone,duck]` all `pass`.
- **Capability audit** — `cargo test -p spacestorage-conformance --features complete-product --test webdav_capability_audit`
  → 2 passed.

## DoD items 1–11

| # | Requirement | Status | Evidence |
|---|-------------|--------|----------|
| 1 | Every **Supported and tested** method/property class/lock behavior has Suite A coverage | MET | 10 `dialect_webdav_*` modules, 72 tests green (module counts above) |
| 2 | Every mandatory protocol-semantics FR (020–027, 030–034, 040–044, 050–053, 060–066, 070–072) has Suite A tests | MET | ops/boundary (020–027, 034), props (030–034), locks (040–044), copy_move (050–053), transport (060–066), auth_isolation (070–072) |
| 3 | All mandatory **headless** Suite B rows pass in one run; every WebDAV method has a passing **`curl`** scenario | **PARTIAL** | `curl`, `cadaver`, `rclone`, `duck` pass (see the davfs2 residual below); `curl` is the universal driver covering every method. GUI rows not required. |
| 4 | Every successful write in Suites A and B verified by read-back **SHA256** | MET | Suite A `sha256_record_and_verify` helpers; Suite B rows log `sha256 ok` with the fixture digest |
| 5 | Cross-dialect consistency (FR-083) passes | MET | `dialect_webdav_cross_dialect` 6/6 green (bytes/ETag/size/`Content-Type`/`Last-Modified`/`dav:` metadata vs the S3 view) |
| 6 | Cross-node lock honoring (US3 sc.8) passes on a **two-node deployment** | **PARTIAL** | `dialect_webdav_locks::lock_on_one_handler_is_honoured_by_another_sharing_the_catalog` proves two handlers over **one shared catalog** (the same `.webdav_locks` store); a real two-`spacestoraged` deployment was not stood up here (residual below) |
| 7 | Negative tests assert correct HTTP status and per-resource multi-status | MET | `403`<D:propfind-finite-depth/>, `412`, `423`, `409`, `405`, `401`, `207` per-resource propstats across ops/boundary/props/locks/copy_move/unsupported |
| 8 | Namespace isolation (FR-084) passes | MET | `dialect_webdav_auth_isolation` 5/5 (two namespaces, same-named container, no cross-namespace access) |
| 9 | No mandatory test relies exclusively on mocks | MET | Suite A boots the real `WebDavHandler` over loopback/`duplex` (live HTTP); Suite B runs real clients over TCP |
| 10 | Unsupported capabilities listed; **Unsupported by design** probes pass US10 | MET | `dialect_webdav_unsupported` 7/7; 8 unsupported rows carry probes |
| 11 | Published capability table accurately reflects implementation/test status | MET | generator + `webdav_capability_audit` (2/2) green; table regenerated from Suite A/B JSON |

## Honest residuals

- **DoD 3 — `davfs2` not run.** The row is recorded as bounded, not failed:
  `tests/webdav-interop/matrix/bounded.json` →
  `{"id":"davfs2","ran":false,"reason":"requires /dev/fuse (unavailable to Linux containers on this host)"}`.
  It is **not** marked `pass`; it was never executed. The other four mandatory headless
  rows ran and passed, and `curl` (the universal driver) covers every method.
- **DoD 6 — two-node lock honored via the shared store, not a real two-node deployment.**
  The lock store (hidden per-namespace `.webdav_locks` container) is proven to be the
  single source of truth by running two independent `WebDavHandler` instances over one
  shared `ContainerCatalog`; a lock taken on handler A yields identical judgement on
  handler B. Standing up two `spacestoraged` processes (multi-process orchestration) was
  not performed in this environment.

## Fixes landed during this convergence (with evidence)

- **T081** `tests/webdav-interop/clients/curl/run.sh`: `expect()` argument indices
  (`$1`/`$2`), new `expect_any`, `reqhead()` via `curl -I`, and both `collection-get`
  paths now `"/${C}-default"`. Verified: `curl` row PASS.
- **T082** LOCK on an **unmapped** URL materialises a lock-null resource →
  **`201 Created`**; an existing resource → **`200 OK`** (RFC 4918 §7.3, §9.10.4, §9.10.6;
  spec edge-case line 245). `crates/handler-webdav/src/locks.rs` returns 201/200. The
  two tests that asserted `200` for an unmapped LOCK were the losers and were corrected:
  `crates/conformance/tests/dialect_webdav_copy_move.rs:227` and
  `crates/conformance/tests/compat_wire_handlers_complete.rs`
  (`wire_webdav_must_propfind_and_lock_must_acl_must_not`). Verified:
  `dialect_webdav_locks` 6/6, `dialect_webdav_copy_move` 7/7, the compat wire test 1/1.
- **RFC 7231 §4.3.2 (HEAD body)** — a newly surfaced defect in the containerised `duck`
  row: the server sent a message body on `HEAD` responses (`401`/`403`/`429`/`501` and
  dispatched `404`/`405`), desyncing clients. Fixed in
  `crates/handler-webdav/src/auth.rs` (`unauthorized_http(_, _, head)`) and
  `crates/handler-webdav/src/handler.rs` (`write_plain(_, _, head)`, `write_reply`
  suppresses the body for HEAD while keeping `Content-Length`). Verified: raw `HEAD`
  replies carry no body; `curl --digest -I /` returns `405` with auth accepted.
- **T083** `crates/handler-webdav/examples/webdav_listen.rs` +
  `tests/webdav-interop/harness/start-local.sh` provide the bootable local start path
  (fixture confs are offline-only and fail `complete_product()` validation). README
  aligned. Verified: `start-local.sh` boots and all rows PASS.
- **T085** containerised rows `curl`, `cadaver`, `rclone`, `duck` all ran and PASS;
  `davfs2` bounded (`bounded.json`).

## Merge gate

`cargo test -p spacestorage-conformance --features handlers-complete` →
the only failures are the **4 pre-existing, non-WebDAV** ones recorded in
`specs/020-vector-engine/tasks.md` (line 396): `_smoke_boot::smoke_boot_three`,
`first_binary::g2_three_node_join_write_quorum_two`,
`compat_handlers_complete::s3_must_smoke_and_versioning_refuse`,
`compat_wire_handlers_complete::wire_s3_sigv4_must_put_get_versioning_must_not`
(SigV4 date rot). No `dialect_webdav_*` module fails; `cargo test -p
spacestorage-handler-webdav` is green (50 tests).
