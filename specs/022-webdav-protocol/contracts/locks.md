# Contract: WebDAV Locks (Class 2)

**Feature**: `022-webdav-protocol` | Spec FR-040–FR-044, US3 | Aligns with `002` `protocols/webdav.md`

RFC 4918 **write locks** that guard WebDAV writes. This is **not** a general distributed-lock product (intent `15`, FR-044).

## Lock store

- Locks live in the hidden per-namespace **`.webdav_locks`** container (`002` `ordered_map`, hidden from all listings).
- Because it is an ordinary container in the shared catalog/placement, **every node reads the same lock state** — a lock taken on node A is honoured on node B (FR-043, US3 sc.8).
- Expired locks are purged lazily on the next access and never block a write (US3 sc.6).

## Lock record

`token` (`urn:uuid:<v4>`) · `resource_href` · `scope` (`exclusive`|`shared`) · `depth` (`0`|`infinity`) · `owner_xml` · `timeout_seconds` · `expires_at` · `principal` (see [data-model.md](../data-model.md) §5).

## LOCK

- Request body `<D:lockinfo>` with `<D:lockscope>` (exclusive/shared), `<D:locktype><D:write/>`, `<D:owner>`.
- Success → `200 OK` with `Lock-Token: <urn:uuid:…>` header and a `<D:prop><D:lockdiscovery>` body advertising the lock.
- `Timeout` header: default `Second-3600`, max `Second-604800`; `Infinite` is clamped to the max.
- `Depth: 0` (default) or `Depth: infinity` (applies to descendants).
- Locking a non-existent resource (lock-null resource): per RFC — never a silent success that later cannot be found (Edge Cases).
- `supportedlock` on any resource advertises exclusive + shared write locks (US3 sc.1).

## Conflict matrix

| Held | Requested | Result |
|------|-----------|--------|
| none | exclusive | granted |
| none | shared | granted |
| shared (by others) | shared | granted |
| shared | exclusive | `423 Locked` |
| exclusive | shared | `423 Locked` |
| exclusive (same principal/token) | refresh | granted |

US3 sc.1–sc.4.

## Guards on writes

- A write (`PUT`/`DELETE`/`COPY`/`MOVE`/`PROPPATCH`) to a locked resource **without** the matching `If:` token → `423 Locked`, resource unchanged (FR-041, US3 sc.2).
- A write **with** the correct `If:` token (and `Lock-Token` on the request where required) → succeeds (US3 sc.3).
- `Depth: infinity` locks apply to descendants per RFC (US3 sc.7).

## Refresh

- `LOCK` with no body and an `If:` header carrying the token refreshes the lock with the new `Timeout`.
- Refresh with a token that does not match → `412 Precondition Failed` (US3 sc.5).

## UNLOCK

- Requires the matching `Lock-Token` header.
- Success → `204 No Content`; the lock is removed and a subsequent unguarded write succeeds (US3 sc.9).
- Wrong or missing token → error, and the lock is retained (FR-042, Edge Cases).

## `If:` header parsing

- Tagged and untagged lists, `Not` negation, and ETag conditions are parsed.
- A lock token that does not match any active lock → `412 Precondition Failed` (Edge Cases).
- Missing/incorrect conditions MUST NOT bypass namespace or container authorization (FR-008).

## Preconditions / postconditions

`<D:error>` bodies per RFC 4918 for lock failures, e.g. `<D:lock-token-submitted/>` when a locked resource is written without the token. See [errors.md](errors.md).

## Scope limit

Locks guard WebDAV writes only. No lock-manager API or cluster lock service is exposed (FR-044, capability table **Unsupported by design** row).
