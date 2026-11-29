# Contract: Suite A — WebDAV Protocol Conformance

**Feature**: `022-webdav-protocol` | Spec FR-080, FR-083, FR-084, FR-085, US1–US7, US9–US10, DoD | Modeled on `019` `suite-a.md`

## Purpose

Independent **live-server** tests for every **Supported and tested** method, property class, and lock behaviour, plus semantics / auth / isolation / limits / boundary / cross-dialect / Unsupported probes. Mandatory cases MUST NOT rely exclusively on mocks (DoD 9).

## Location

`crates/conformance/tests/dialect_webdav_*.rs`, plus a shared live harness `crates/conformance/tests/support/webdav_live.rs` (boots the real `WebDavHandler` over a shared `ContainerCatalog` on an ephemeral loopback port; provides SHA256 record/verify helpers — pattern of `support/s3_live.rs`).

| Module | Coverage |
|--------|----------|
| `dialect_webdav_ops` | Each Supported method: positive path + SHA256 round-trip; `OPTIONS` advertises `DAV: 1, 2` |
| `dialect_webdav_props` | `allprop`/`propname`/named `prop`; dead-property set/remove; live-property protection; `PROPFIND /` container listing |
| `dialect_webdav_locks` | Exclusive/shared, conflict matrix, `Depth`, `Timeout`+refresh, expired purge, `UNLOCK`; **two-handler-over-one-catalog** cross-node scenario |
| `dialect_webdav_copy_move` | `Depth` 0/infinity, `Overwrite` T/F, cross-container move, own-descendant refusal, cross-namespace refusal, partial `207` |
| `dialect_webdav_auth_isolation` | Basic, Digest `qop=auth`, bad password, unbound credential, both challenges, two-namespace isolation, authz `403` |
| `dialect_webdav_transport` | Keep-alive, `Range`, conditionals, `100-continue`, chunked, `Content-MD5` mismatch, request-line 1 s, percent-encoding/Unicode |
| `dialect_webdav_report` | `REPORT` type ops on the shared stack + canonical `op-result`; other reports → `403 supported-report`; non-native type round-trip via the canonical carrier; `MKCOL` foreign type visible through every protocol (US9; FR-011; R13) |
| `dialect_webdav_unsupported` | Every **Unsupported by design** row and NYI placeholder → explicit refusal naming the method/report |
| `dialect_webdav_cross_dialect` | WebDAV↔S3 identity: bytes, `Content-Type`, ETag, size, `Last-Modified`, dead-property/user-metadata (FR-083) |
| `dialect_webdav_boundary` | Exactly the infinity cap; empty collections; mixed present/missing props; `collection-get` both values; marker-object persistence |

## Gate

```bash
cargo test -p spacestorage-conformance --features handlers-complete \
  --test dialect_webdav_ops \
  --test dialect_webdav_props \
  --test dialect_webdav_locks \
  --test dialect_webdav_copy_move \
  --test dialect_webdav_auth_isolation \
  --test dialect_webdav_transport \
  --test dialect_webdav_report \
  --test dialect_webdav_unsupported \
  --test dialect_webdav_cross_dialect \
  --test dialect_webdav_boundary
```

Complete-product CI also runs the same modules under the complete-product feature set when that profile is the merge gate. Do **not** use a bare `dialect_webdav_` name filter (it also matches function names).

## Requirements

1. Zero mandatory skips for Supported methods/properties/locks.
2. Every successful write records SHA256 at put and verifies on `GET` (SC-004).
3. Negatives assert HTTP status **and** multi-status per-resource status ([errors.md](errors.md)).
4. `PROPFIND Depth: infinity` boundary: exactly the cap succeeds, over the cap → `403 propfind-finite-depth` with no partial tree (SC-008).
5. Cross-dialect cases compare against the S3 handler view of the same container/key (FR-083).
6. Namespace isolation: unbound credential refused; two-namespace reads/writes denied; cross-namespace `Destination` refused (FR-084).
7. Cross-node lock honouring: a lock taken on handler A yields the same locked/unlocked judgement on handler B sharing the store (US3 sc.8).
8. Unit tests in `handler-webdav` (XML round-trip, `If:` parsing, Digest vectors, ETag identity) are **supplements, never substitutes**.

## Out of Suite A

Docker client images (Suite B). FirstBinary (no WebDAV handler).
