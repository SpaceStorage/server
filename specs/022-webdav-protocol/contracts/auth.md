# Contract: WebDAV Authentication (Basic + Digest)

**Feature**: `022-webdav-protocol` | Spec FR-006, FR-010, FR-070–FR-072, US5 | Aligns with `002` `protocols/webdav.md`

Authentication resolves against the cluster **`014`** role system. There is **no protocol-private credential store** (FR-010).

## Challenge

An unauthenticated request to a listener that requires auth → `401 Unauthorized` with **both** challenges (FR-070, US5 sc.5):

```
WWW-Authenticate: Basic realm="<realm>"
WWW-Authenticate: Digest realm="<realm>", nonce="<nonce>", algorithm=MD5, qop="auth"
```

`<realm>` is the value of `protocols.webdav.realm` (default `"SpaceStorage"`; see [config-directives.md](config-directives.md)). The connection may be closed after the challenge (as the smoke does) or kept alive; either way no session and no data access occur before a successful verify.

## Basic

- `Authorization: Basic base64(user:password)`.
- The presented password is verified against the namespace-bound principal's password verifier in the `014` store.
- Recommended over TLS in production.

## Digest (RFC 2617/7616, MD5, `qop=auth`)

- `Authorization: Digest username=…, realm=…, nonce=…, uri=…, response=…, qop=auth, nc=…, cnonce=…, algorithm=MD5`.
- Response = `MD5(HA1:nonce:nc:cnonce:qop:HA2)` with `HA1 = MD5(user:realm:password)` and `HA2 = MD5(method:uri)`.
- The server verifies against the principal's **stored Digest HA1 for the configured realm** (the salted SCRAM verifier cannot yield an MD5 HA1, so the `014` credential record carries a per-realm HA1 in addition to the Basic password verifier — R5).
- Nonces are per-connection with monotonic `nc`; a stale/non-matching nonce → a fresh `401` challenge.
- `qop=auth-int` is **Not yet implemented** (documented placeholder; capability table).

## Namespace binding

- Every credential usable on WebDAV MUST be bound to **exactly one** namespace (`014`, FR-009a).
- A credential with **no** namespace binding is refused at authentication with `401` — no session, no data access (FR-071, US5 sc.1).
- Reaching another namespace requires different credentials; no namespace token appears in any path (FR-021).

## Authorization

- Authentication alone does **not** bypass authorization: a principal without WebDAV `WRITE` on a container receives `403 Forbidden` (FR-072, US5 sc.7).
- Verbs checked after auth: `READ` (GET/HEAD/PROPFIND), `WRITE` (PUT/PROPPATCH/LOCK/UNLOCK), `CREATE` (MKCOL/PUT new), `DROP` (DELETE) — using the `014` verb vocabulary / implicit tenant grant, as S3 does.

## Tenant isolation

- Two credentials bound to different namespaces MUST NOT reach each other's containers or resources; a `Destination` resolving outside the bound namespace is refused (FR-007/FR-008/FR-084; US5 sc.2/3, US4 sc.6).
- The same container display name MAY exist independently in two namespaces.

## Session identity

`User-Agent` → `client_app`; session carries the bound namespace, auth scheme, and quorum/timeout options (see [data-model.md](../data-model.md) §2).

## Unsupported

- Custom/alternate auth schemes beyond Basic/Digest: out of scope (spec "Out of Scope").
- Digest `qop=auth-int`: Not yet implemented.
