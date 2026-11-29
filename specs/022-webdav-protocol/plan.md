# Implementation Plan: WebDAV Protocol (Complete Product)

**Branch**: `022-webdav-protocol` | **Date**: 2026-11-28 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/022-webdav-protocol/spec.md` (Draft, clarified 2026-11-28; no open `[NEEDS CLARIFICATION]`). Clarifications table and FR-001–FR-091 are authoritative for the complete-product WebDAV dialect. Wire shapes in `specs/002-protocol-drivers/contracts/protocols/webdav.md` inform implementation; **FR-011** makes this feature own the WebDAV capability property table and conformance for merge.

## Summary

Promote the existing `crates/handler-webdav` HandlersComplete smoke (classify-gated, KV-backed, demo auth) into a **production-quality RFC 4918 WebDAV class 1+2 handler** for profiles that already include the `webdav` handler (`HandlersComplete` and later; **not** FirstBinary). The handler listens on its own entrypoint port, authenticates with **Basic and Digest** (RFC 2617/7616 MD5, `qop=auth`) against the **014** namespace-bound principal store, and is a **second wire dialect over the same object/bucket layer as `019` S3**: collections are S3 buckets (containers) in the credential-bound namespace, resources are S3 object keys, and body / `Content-Type` / ETag / size / Last-Modified / user metadata are produced by the **same** object-layer code S3 uses. There is **one** object model and **one** shared execution IR (`005`); WebDAV MUST NOT introduce a parallel object model or a protocol-private engine.

Protocol semantics are first-class: `OPTIONS`/`GET`/`HEAD`/`PUT`/`DELETE`/`PROPFIND`/`PROPPATCH`/`MKCOL`/`COPY`/`MOVE`/`LOCK`/`UNLOCK`/`REPORT`; synthesized collections from `/`-separated key prefixes; dead properties in object `user_meta` (`dav:<ns>:<name>`) with protected live properties; `207 Multi-Status` for partial outcomes; class-2 write locks (exclusive/shared, `Depth`, `Timeout`, refresh) in a hidden per-namespace `.webdav_locks` container so **any node honours the same locks**; a per-container **`collection-get`** option (`listing` | `method-not-allowed`, default `method-not-allowed`); streaming large `PUT`/`GET` without full-object RAM. Coverage is proven by two independent live-server suites: **Suite A** (protocol conformance in `crates/conformance`) and **Suite B** (a **headless** Docker interop harness with **`curl` as the universal driver** plus `cadaver`, `davfs2`, `rclone webdav`, Cyberduck CLI `duck`; **no GUI client**). A three-status **capability property table** is published from the static table plus Suite A/B results.

First-binary builds stay unchanged: `webdav` remains in the FirstBinary forbidden set (`crates/release-profile`). Docker Suite B is **test tooling** (client images targeting an external `spacestoraged`), not a second server.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version` 1.88 (workspace `Cargo.toml`). Same Cargo workspace as `001`–`021`.

**Primary Dependencies** (server, all Rust): existing `tokio`, `bytes`, `md-5` (already in `handler-webdav`), `thiserror`, `tokio-util`; add `quick-xml` (multistatus / propfind / lock / error bodies — same crate and version as `handler-s3`), `uuid` (lock tokens `urn:uuid:<v4>`), and `spacestorage-authz` (`014` principals/verbs, mirror of `handler-s3`'s use). Reuse `spacestorage-{compat,protocol-core,query,types,tenancy}` (already deps) and the **S3 object/bucket layer** through a narrow public facade (research R2). No new C/`*-sys` deps in the server graph. Suite B tools (curl/cadaver/davfs2/rclone/duck) live entirely outside Cargo (Docker). Optional Suite A client-side `reqwest`/`reqwest_dav` is a **dev-dependency** of `spacestorage-conformance` only, not a runtime dep, and never a substitute for live HTTP.

**Storage**: Containers = namespace-scoped S3 buckets (default type `object_collection`). Object bodies, ETags, `Content-Type`, size, Last-Modified, and user metadata go through the **shared object layer** (`003` types + `019` S3 + `013` durability), never a second store. Dead properties are object `user_meta` keys `dav:<ns>:<name>`. The `collection-get` per-container option and the S3 `x-spacestorage-opt-*` options live in the same container **options control record** (S3 `\0opts` key, research R6). Locks live in the hidden per-namespace `.webdav_locks` container (`002` `ordered_map`, hidden from listings) so any node reads the same lock state; expired locks are purged lazily.

**Testing**: Suite A — `cargo test -p spacestorage-conformance --features handlers-complete` (live in-process / live-TCP handler over the shared catalog), new `dialect_webdav_*.rs` modules. Suite B — Docker harness under `tests/webdav-interop/` against an already-running server; **`curl` universal driver** plus four containerised headless clients. Every successful write records fixture SHA256 and verifies on read. The published capability table is generated from the static table ([contracts/capability-matrix.md](contracts/capability-matrix.md)) + Suite A/B pass marks.

**Target Platform**: Linux x86_64/aarch64 servers (primary); macOS for development. Suite B requires Docker locally/CI; `davfs2` needs `/dev/fuse` (Compose sets it, as in `tests/s3-interop`).

**Project Type**: Extension of existing crates (`handler-webdav`, `node`, `config`, `authz`, `compat`, `conformance`) plus a new test harness tree `tests/webdav-interop/`. No new daemon binary and no new listen-port family beyond the existing `webdav` entrypoint.

**Performance Goals**: Peak RSS during large `PUT`/`GET` MUST NOT grow linearly with object size (FR-063; same ceiling as `019` R6 / `019` SC-007 — object size MUST NOT appear as a linear term for the documented large fixture). `PROPFIND Depth: infinity` is hard-capped at 10 000 entries. HTTP request line parsed within **1 s** (FR-012, `protocol-core::peek_signature`). Basic/Digest verify is O(microseconds); Digest nonces are per-connection with monotonic `nc`.

**Constraints**: Protocol-per-port; unbound credentials refused at auth (`014`/FR-071); FirstBinary MUST NOT link or listen `webdav`; `classify` before IR; **Unsupported / Not-yet-implemented never a silent success**; `015` `max_key`/`max_value`/connection caps enforced with named errors; hidden system containers (`.`-prefixed, `.webdav_locks`, the `\0opts` control key) MUST NOT appear in any listing. Quorum and timeout headers (`X-SpaceStorage-Quorum`/`-Timeout`/`-Session`) MUST map into `QueryOptions` on every request (FR-009, constitution VIII), and the applied values echoed (`X-SpaceStorage-Applied-*`, `X-SpaceStorage-Options-Source`). Fsync / durable-quorum waits run on the dedicated blocking pool (`spawn_blocking`), never on a Tokio worker (constitution II; research R8).

**Scale/Scope**: 13 supported methods; 13 live properties + dead-property round-trip; 5 lock behaviours (+1 unsupported by design); capability table with three statuses; Suite A modules (ops, props, locks, copy-move, auth/isolation, transport, report, unsupported, cross-dialect); Suite B harness with `curl` + 4 headless clients. Roughly 4–7k net new lines in `handler-webdav` + `node`/`config`/`authz`/`compat` wiring + conformance modules; Suite B scripts/compose separate.

## Constitution Check

*GATE: Must pass before Phase 0 research. Re-check after Phase 1 design.*

| # | Principle | Gate for this feature | Status |
|---|-----------|------------------------|--------|
| I | Rust-Only Stack | Server and CLI remain Rust-only. Suite B Docker images (curl/cadaver/davfs2/rclone/duck) are **client test tooling**, not server dependencies (parallel to `019` Suite B). No second WebDAV server in another language. | PASS |
| II | Fully Asynchronous Tokio Runtime | Handler `serve` is async; body upload/download streams asynchronously (FR-063). Fsync / durable-quorum waits use `spawn_blocking` / the storage durability pool shared with `handler-s3` (research R8). The handler MUST NOT buffer an entire large object on a Tokio worker before writing. | PASS |
| III | Single-Process Multithreaded Monolith | WebDAV is one handler crate (`handler-webdav`) linked into `spacestoraged`. Suite B never spawns a second SpaceStorage process inside client images. | PASS |
| IV | Type-Driven Multiparadigm | Collections/resources map onto `object_collection` (plus documented types via the create type option); the handler is a protocol adapter over the shared IR (`005`) and the object layer, not a parallel object engine. `REPORT` type ops lower through `protocol-core` into the typed engine (`020` precedent). | PASS |
| V | Protocol Compatibility on Distinct Ports | WebDAV keeps its own entrypoint; `entrypoint_duplicate_address` already forbids sharing. `DAV: 1, 2` advertised; class 3 not claimed. | PASS |
| VI | Every Node Is a Request Coordinator | Any node with a `webdav` entrypoint serves the dialect; locks and objects are read through the shared container store so any node honours them (FR-043). | PASS |
| VII | Label-Based Planetary Placement | No new farness keys. Object/container placement uses existing `004` placement; `planet` stays a label. | PASS (N/A) |
| VIII | Cassandra-Style Quorum with Protocol Defaults | Every WebDAV request maps `X-SpaceStorage-Quorum`/`-Timeout` into `QueryOptions` (session header when set; administrator / `query_defaults` when unset) (FR-009) and echoes the applied values. Write `TWO` counts only durable replicas in the source `quorum_domain`. | PASS |
| IX | Multi-Tenant Namespaces | Credential-bound namespace only; unbound credentials refused at auth with both challenges (FR-006/FR-071); containers unique per namespace (FR-007); no namespace prefix in any path. | PASS |
| X | Observability as a Product Surface | `protocol="webdav"`, `kind` = method lower-case; existing `008` label set; unsupported/must-not counted (`compat::record_must_not`). Additive series only; no renames. | PASS |
| XI | Documented, Expandable Configuration | New `protocols.webdav.*` knobs (`realm`, lock timeouts, propfind cap, system-container name) documented in [contracts/config-directives.md](contracts/config-directives.md); the capability table and client set are expandable. | PASS |
| XII | Raft Controller Elections and Local Restore | No WebDAV-specific Raft. Lock container and object data restore with datatype durability (`013`); a node restores the `.webdav_locks` container definitions/options like any other local datatype. | PASS (N/A) |
| XIII | Security Defaults for Data and Roles | Basic/Digest resolve against the cluster `014` role system; no protocol-private credential store (FR-010). Data encryption remains per-container via `013`/`07`, not a WebDAV concern. | PASS |
| Arch. Contracts | Adapter ≠ type system; quorum/timeout/namespace expressible without native fields | `handler-webdav` depends on `protocol-core` / object layer / `query` / `types` / `authz` / `compat` — not a private storage fork. Quorum/timeout/namespace ride the documented option mechanism. Reusing the S3 object layer is the concrete "one object model" mechanism. | PASS |
| Observability Contract | Intent `08` labels | Additive series only if needed; required labels unchanged; `protocol="webdav"` added to the protocol-label set. | PASS |

**Gate result (pre-research)**: PASS. Docker Suite B and the `handler-webdav → object-layer` reuse are recorded in Complexity Tracking as **test tooling** and an **intentional single-object-model reuse**, not principle waivers.

**Gate result (post-Phase 1 design)**: PASS. Contracts and data model keep the adapter boundary, credential-bound namespace, protocol-per-port, shared-IR routing, hidden-system-container rules, and the streaming + `spawn_blocking` durability path. No new Complexity Tracking rows beyond those noted. Still PASS after design.

## Project Structure

### Documentation (this feature)

```text
specs/022-webdav-protocol/
├── plan.md                       # This file
├── research.md                   # Phase 0 (R1–R18)
├── data-model.md                 # Phase 1 entities
├── quickstart.md                 # Phase 1 validation guide
├── contracts/
│   ├── capability-matrix.md      # Three-status table (FR-011)
│   ├── operations.md             # Method semantics + multi-status (RFC 4918)
│   ├── properties.md             # Live + dead property contract
│   ├── locks.md                  # Class-2 lock store + If: parsing
│   ├── auth.md                   # Basic/Digest over 014
│   ├── errors.md                 # HTTP + RFC 4918 precondition/postcondition forms
│   ├── config-directives.md      # protocols.webdav.* + limits interaction
│   ├── suite-a.md                # Protocol conformance contract
│   ├── harness.md                # Suite B headless harness contract
│   └── fixtures/
│       └── README.md
├── checklists/                   # reviewer gate (not a workflow phase)
└── tasks.md                      # Phase 2 (/speckit-tasks — NOT created here)
```

### Source Code (repository root)

```text
crates/
├── handler-webdav/                     # Expand HC smoke → CP RFC 4918 class 1+2 handler
│   └── src/
│       ├── lib.rs                      # Re-exports; WIRE_VERSION RFC4918; HANDLER_NAME webdav
│       ├── handler.rs                  # HTTP/1.1 serve, keep-alive, 100-continue, chunked,
│       │                               #   request-line timeout (peek_signature), method parse
│       ├── router.rs                   # Method + path → operation; classify gate
│       ├── dispatch.rs                 # object-layer calls; QueryOptions from quorum/timeout;
│       │                               #   durable waits on the blocking pool
│       ├── auth.rs                     # Basic + Digest (MD5, qop=auth) via 014 store; both challenges
│       ├── xml.rs                      # multistatus / propfind / proppatch / lock XML (quick-xml)
│       ├── props.rs                    # live-property model + dead-property dav: mapping (protected live set)
│       ├── collections.rs              # synthesized prefixes, marker objects, Depth walk, 10k cap
│       ├── locks.rs                    # .webdav_locks store, Depth/Timeout/refresh, If: header parser
│       ├── stream.rs                   # async PUT/GET pump into the shared object layer (no full-object RAM)
│       ├── report.rs                   # REPORT type ops + canonical carrier
│       └── vector.rs                   # keep generic TypeOp emission (020), retarget to shared lowering
├── handler-s3/                         # Object/bucket layer plus a narrow public `object_layer` facade
│   └── src/…                           # (facade exported for handler-webdav; S3 Suite A stays green)
├── authz/                              # namespace-bound password credential (Basic verifier + Digest HA1)
├── config/                             # protocols.webdav.{realm,lock_timeout*,propfind_cap,locks_container}
├── node/                               # webdav port adapter gains with_tenancy_and_protocol(WebDavProtocolDecl)
├── compat/                             # classify_webdav: extend Must set, stable MustNot codes
├── types/ | query/ | storage/          # object_collection streaming / durable object path (shared)
├── release-profile/                    # FirstBinary still forbids webdav (unchanged)
└── conformance/
    └── tests/
        ├── support/webdav_live.rs      # live harness: boot handler over shared catalog; SHA256 helpers
        └── dialect_webdav_*.rs         # Suite A modules (ops, props, locks, copy_move, auth_isolation,
                                        #   transport, report, unsupported, cross_dialect, boundary)

tests/
└── webdav-interop/                     # Suite B (Docker) — not a Cargo member
    ├── docker-compose.yml
    ├── README.md
    ├── harness/                        # orchestrator: config, run rows, aggregate, exit non-zero
    ├── clients/{curl,cadaver,davfs2,rclone,cyberduck}/
    └── matrix/                          # emits machine-readable row results

docs/ or specs/022-webdav-protocol/artifacts/ (generated at implement)
└── webdav-capability-table.{md,json}    # FR-011/FR-086
```

**Structure Decision**: Expand `crates/handler-webdav` in place, mirroring the `handler-s3` module split (R1). WebDAV reuses the S3 object/bucket layer through a narrow public `object_layer` facade in `handler-s3` (R2) so ETag/size/`Content-Type`/Last-Modified are identical by construction (FR-023). Suite A lives in `crates/conformance` (live in-process harness, R11). Suite B is a sibling Docker tree under `tests/webdav-interop/` so client images never build the server (FR-081). FirstBinary inventory in `release-profile` stays as-is (FR-013).

## Complexity Tracking

| Violation / tension | Why Needed | Simpler Alternative Rejected Because |
|---------------------|------------|--------------------------------------|
| Docker Suite B with curl + cadaver/davfs2/rclone/duck | Spec FR-081–FR-082 / SC-003 mandate headless stock clients including `curl` as universal driver | Pure-Rust-only interop would not exercise real client request patterns (Mini-Redirector `OPTIONS→PROPFIND→LOCK`, Finder `COPY`/`MOVE`); constitution I applies to the **server**, not client test images |
| `handler-webdav` consumes the `handler-s3` object/bucket layer | Spec FR-020/FR-023 "rely on S3, one object model"; identity of ETag/size/`Content-Type`/Last-Modified is required, not merely compatible | A second object path in `handler-webdav` would be exactly the "parallel object model" the constitution and spec forbid. A neutral `object-layer` crate is the recommended later extraction (R2), tracked as hardening, not a slice |
| Digest `qop=auth` needs MD5 HA1 the salted SCRAM verifier cannot derive | Spec FR-070 + US5 require Digest as a Supported capability | Storing plaintext is unacceptable; a protocol-private credential DB is forbidden (FR-010). The `014` credential record carries a Basic password verifier **and** a per-realm Digest HA1 (R5) |

No principle is waived. Docker Suite B is explicitly **not** a second server implementation, and object-layer reuse is the constitution-aligned way to keep one object model.

## Risks, Assumptions, and Open Points

- **Object-layer extraction vs direct reuse (R2)** — the single largest integration risk. If the `handler-s3` primitives prove too entangled to expose cleanly, the fallback is a direct `handler-webdav → spacestorage-handler-s3` dependency on the exported `put_object_*`/`staging`/`copy_object`/`meta` surface; the neutral-crate extraction stays tracked hardening. `handler-s3` Suite A is the regression gate for any refactor.
- **Cross-node lock honoring** — the two-node user-story scenario is proven in-process by two handlers sharing one catalog plus the durable `.webdav_locks` container; a true two-`spacestoraged` deployment run is the deployment-level confirmation (R7). Plan assumes the shared catalog/durable path is the mechanism; no new distributed service.
- **Digest realm** — the realm is the value of `protocols.webdav.realm` (default `"SpaceStorage"`, `002` config-directives), **not** the literal directive name; the current smoke's `REALM = "protocols.webdav.realm"` string is corrected at implement (R5).
- **Quota properties** — `quota-*-bytes` report documented values (`-1` / used bytes) until `07` finalizes semantics (spec Assumptions); the plan does not block on `07`.
- **`REPORT` beyond the type op** and **Digest `qop=auth-int`** stay **Not yet implemented** placeholders (spec capability table); promoting them is a spec change, not plan-time work.
- **Suite A live-server realism** — mandatory cases run against a live handler over a real TCP loopback socket (never mock-only), matching the `019` `dialect_s3_*` pattern.
