# WebDAV Protocol Fixtures

Fixtures for Suite A / config validation land during implement. Expected set (pattern of `specs/019-s3-protocol/contracts/fixtures/`):

| Fixture | Purpose |
|---------|---------|
| `webdav-entrypoint.conf` | Minimal node with a distinct `webdav` port (recommended 9020), plaintext or TLS, namespace-bound credential |
| `webdav-limits-raised.conf` | Raises `max_value` (and related) for large-object / Suite B |
| `webdav-multi-namespace.conf` | Two namespaces with same-named containers for isolation tests |
| `webdav-tls.conf` | TLS entrypoint for Basic-over-TLS and Digest client trust |
| Digest vector files | Canonical `HA1`/`HA2`/`response` hex (unit + Suite A), plus realm from `protocols.webdav.realm` |
| Object bodies | empty, sub-large, large streaming fixture + SHA256 sidecars |
| Collection/XML bodies | `PROPFIND` (allprop/propname/named), `PROPPATCH` set/remove, `LOCK` lockinfo, `REPORT` type-op, canonical-carrier body |

Invalid conf cases (duplicate port, missing `tls|plaintext`, FirstBinary `webdav` entrypoint) reuse `002` / `019` fixture patterns where applicable.
