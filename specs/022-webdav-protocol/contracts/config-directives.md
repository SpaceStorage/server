# Contract: WebDAV Config Directives

**Feature**: `022-webdav-protocol` | Spec FR-001, FR-009, FR-027, FR-090–FR-091 | Extends `002` `config-directives.md`

## Entrypoint

```text
entrypoint webdav {
  address 0.0.0.0:9020;   # distinct port — required (002 recommended 9020)
  tls ... | plaintext;
}
```

Two handlers MUST NOT share `address:port` (`entrypoint_duplicate_address`, `002` FR-003). `webdav` is `ClientFacing`, owner `02-protocol-drivers`; it is not in the FirstBinary build set.

## `protocols.webdav` block

| Knob | Default | Meaning |
|------|---------|---------|
| `realm` | `"SpaceStorage"` | Basic/Digest realm string (`002`). **Not** the literal directive name |
| `lock_timeout_default` | `3600` (Second) | Default `LOCK` timeout when the client omits `Timeout` |
| `lock_timeout_max` | `604800` (Second) | Maximum `LOCK` timeout (`Timeout: Infinite` clamps here) |
| `propfind_cap` | `10000` | Max entries for `Depth: infinity`; over → `403 propfind-finite-depth` |
| `locks_container` | `.webdav_locks` | Hidden per-namespace system container for the lock store |

`protocols.webdav.realm` is the only `002`-declared directive reused here; the others are additive and documented with starter examples (constitution XI).

## `collection-get` (per-container, not cluster config)

Set at container creation through the existing mechanism, not a `protocols.webdav` knob:

```text
MKCOL /{container}
X-SpaceStorage-Type: object_collection          # optional; default is object_collection
X-SpaceStorage-Opt-Collection-Get: listing      # or method-not-allowed (default)
```

- Stored in the shared container options control record (S3 `\0opts`), so the S3 dialect and WebDAV agree (R6).
- Absent → `method-not-allowed`.
- Unrecognised value → request refused before the container is created (FR-027).

## Quorum / timeout options

| Direction | Header |
|-----------|--------|
| Request | `X-SpaceStorage-Quorum`, `X-SpaceStorage-Timeout`, `X-SpaceStorage-Session` |
| Response | `X-SpaceStorage-Applied-Quorum`, `X-SpaceStorage-Applied-Timeout`, `X-SpaceStorage-Options-Source` |

Every request maps these into `QueryOptions`; unset values come from administrator `query_defaults` (write `TWO` / read `ONE`) (FR-009, constitution VIII).

## Limits interaction (`015`)

| Knob | Default | WebDAV check |
|------|---------|--------------|
| `limits.max_key` | 1 KiB | object key length |
| `limits.max_value` | 16 MiB | object body size |
| `limits.max_connections_per_entrypoint` | 10000 | accept on the webdav port |
| `limits.max_connections_per_principal` | 1000 | after auth |

Suite A large-object and Suite B fixtures MUST raise `max_value` via a dedicated conf; defaults stay for ordinary smoke (same pattern as `019`).

## Auth

Credentials are namespace-bound principals from the `014` role system (not inline in conf). Basic and Digest share the configured `realm`; Digest uses the principal's stored per-realm HA1 (R5). TLS vs plaintext per the entrypoint declaration.

## First binary

`ReleaseProfile::FirstBinary` forbids handler `webdav`; config that declares a `webdav` entrypoint on a FirstBinary build MUST fail validation / refuse to start that listener (existing profile machinery, FR-013).
