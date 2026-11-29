# Quickstart: WebDAV Protocol (022)

Validation guide for the complete-product WebDAV class 1+2 dialect. Implementation details belong in `tasks.md` (later). Contracts: [operations.md](contracts/operations.md), [properties.md](contracts/properties.md), [locks.md](contracts/locks.md), [auth.md](contracts/auth.md), [capability-matrix.md](contracts/capability-matrix.md), [suite-a.md](contracts/suite-a.md), [harness.md](contracts/harness.md).

## Prerequisites

- Workspace root: `server/`.
- Build profile that **includes** the `webdav` handler (`handlers-complete` or `complete-product`). FirstBinary intentionally omits WebDAV.
- A namespace-bound credential with `WRITE` (Basic and Digest; mint via `014` / admin surfaces).
- For Suite B: Docker; `davfs2` needs `/dev/fuse` (Compose sets it).

## 1. Start a node with a WebDAV entrypoint

Fixtures (already present under `specs/022-webdav-protocol/contracts/fixtures/`):

- `webdav-entrypoint.conf` — minimal entrypoint on port `9020`
- `webdav-limits-raised.conf` — raised `limits` for large-object / Suite B, port `9021`
- `webdav-multi-namespace.conf` — two namespaces `n1`/`n2`, port `9022`
- `webdav-tls.conf` — TLS entrypoint, port `9023`

Shape (exact directives in [config-directives.md](contracts/config-directives.md); see
`webdav-entrypoint.conf` for the smallest form):

```text
protocols {
  webdav {
    realm "SpaceStorage";
    lock_timeout_default 3600;
    lock_timeout_max 604800;
    propfind_cap 10000;
    locks_container ".webdav_locks";
  }
}
entrypoint webdav {
  address 127.0.0.1;
  port 9020;
  handler webdav;
  plaintext;
}
```

Start `spacestoraged` with the chosen fixture (`--config specs/022-webdav-protocol/contracts/fixtures/webdav-limits-raised.conf`);
confirm no other handler shares the entrypoint port. Namespace-bound credentials still come from the `014` store.

## 2. `curl` smoke — core CRUD (universal driver)

```bash
U=http://127.0.0.1:9020 ; C='-u demo:demo -sS'
curl $C -X OPTIONS $U/ -i | grep -E 'DAV:|MS-Author-Via|Allow'   # DAV: 1, 2 ; MS-Author-Via: DAV
curl $C -X MKCOL $U/davc                                          # 201 Created
printf 'hello' | curl $C -T - $U/davc/hello.txt                   # 201/200
curl $C $U/davc/hello.txt | shasum -a 256                         # SHA256 of the PUT body
curl $C -I $U/davc/hello.txt                                      # Content-Type/Content-Length/ETag/Last-Modified
curl $C -X DELETE $U/davc/hello.txt                               # 204
curl $C -X DELETE $U/davc                                         # drop-container
```

Expect: each step's RFC 4918 status; GET body equals the PUT body (SHA256 match).

## 3. PROPFIND / PROPPATCH

```bash
# Depth 1 listing with live properties
curl $C -X PROPFIND -H 'Depth: 1' -H 'Content-Type: application/xml' \
  --data '<D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>' $U/davc -i | grep -c '<D:response>'

# Set a dead property, then read it back
curl $C -X PROPPATCH -H 'Content-Type: application/xml' \
  --data '<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:set><D:prop><Z:author>me</Z:author></D:prop></D:set></D:propertyupdate>' $U/davc/hello.txt
curl $C -X PROPFIND -H 'Depth: 0' --data '<D:propfind xmlns:D="DAV:" xmlns:Z="urn:z"><D:prop><Z:author/></D:prop></D:propfind>' $U/davc/hello.txt | grep me

# Live property is protected
curl $C -X PROPPATCH --data '<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><D:getetag x=""/></D:prop></D:set></D:propertyupdate>' $U/davc/hello.txt -i | grep -E '403|207'
```

Expect: `207` responses with `200`/`404` propstats; dead property round-trips; live-property write → `403` in a `207`, ETag unchanged.

## 4. `collection-get` — both values (per-container option)

```bash
# Default: method-not-allowed
curl $C -X MKCOL $U/cg-default
curl $C -o /dev/null -w '%{http_code}\n' $U/cg-default            # 405

# Opt in: listing
curl $C -X MKCOL -H 'X-SpaceStorage-Opt-Collection-Get: listing' $U/cg-listing
curl $C -i $U/cg-listing | grep -E '200 OK|<D:response>|<D:multistatus'   # 200 OK + synthesized listing

# Unrecognised value refused before creation
curl $C -X MKCOL -H 'X-SpaceStorage-Opt-Collection-Get: bogus' $U/cg-bad -i | grep -E '400|403'
curl $C -X PROPFIND -H 'Depth: 0' $U/cg-bad -i | grep -E '404'   # container was not created
```

Expect: `405` for the default; `200` + listing for `listing`; bad value refused with no partial container.

## 5. Class-2 locking

```bash
# Exclusive lock
TOK=$(curl $C -X LOCK -H 'Timeout: Second-3600' \
  --data '<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>me</D:owner></D:lockinfo>' \
  $U/davc/hello.txt -i | awk -F': ' '/Lock-Token/{print $2}' | tr -d '\r')
echo "token=$TOK"

# Unlocked write is refused
curl $C -o /dev/null -w '%{http_code}\n' -X PUT --data 'x' $U/davc/hello.txt   # 423

# Write under the lock succeeds
curl $C -o /dev/null -w '%{http_code}\n' -X PUT -H "If: ($TOK)" --data 'y' $U/davc/hello.txt

# Unlock
curl $C -X UNLOCK -H "Lock-Token: $TOK" $U/davc/hello.txt -o /dev/null -w '%{http_code}\n'
```

Expect: `200` + `Lock-Token`; `423` for the unguarded write; success with the token; `204` on `UNLOCK`. (Cross-node honoring is proven by Suite A's two-handler-over-one-catalog scenario.)

## 6. COPY / MOVE and REPORT

```bash
curl $C -X COPY -H 'Destination: /davc/copy.txt' -H 'Overwrite: F' $U/davc/hello.txt -o /dev/null -w '%{http_code}\n'
curl $C -X MOVE -H 'Destination: /davc/moved.txt' $U/davc/copy.txt -o /dev/null -w '%{http_code}\n'
curl $C -o /dev/null -w '%{http_code}\n' $U/davc/copy.txt          # 404 (source gone)

# REPORT: SpaceStorage type op (example: nearest-neighbour on a vector container)
curl $C -X REPORT -H 'Content-Type: application/xml' \
  --data '<spacestorage:op xmlns:spacestorage="urn:spacestorage" name="knn"><spacestorage:args>{}</spacestorage:args></spacestorage:op>' \
  $U/davc -i | grep -E '207|200'

# Other reports refused
curl $C -X REPORT --data '<D:expand-property xmlns:D="DAV:"/>' $U/davc -i | grep -E '403|supported-report'
```

## 7. WebDAV ↔ S3 cross-dialect check

Put through WebDAV, read through the S3 handler (`019`) on its own port, comparing bytes/ETag/`Content-Type`/size/Last-Modified; then the reverse:

```bash
# WebDAV PUT -> S3 HEAD/GET (S3 endpoint/creds from 019)
printf 'cross' | curl $C -T - $U/davc/cross.txt
curl -u "$AWS_ACCESS_KEY_ID:$AWS_SECRET_ACCESS_KEY" -o /dev/null -I \
  http://127.0.0.1:9000/davc/cross.txt | grep -E 'ETag|Content-Type|Content-Length|Last-Modified'

# Dead property is S3-visible user metadata
curl $C -X PROPFIND -H 'Depth: 0' --data '<D:propfind xmlns:D="DAV:" xmlns:Z="urn:z"><D:prop><Z:author/></D:prop></D:propfind>' $U/davc/cross.txt | grep me
```

Expect: identical bytes (SHA256), ETag, `Content-Type`, size, `Last-Modified`; `dav:*` dead properties visible to S3 as user metadata (FR-083).

## 8. Suite A (protocol conformance)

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

Expect: all mandatory modules pass; zero mandatory skips; negatives show correct status and per-resource status.

## 9. Suite B (headless harness)

Full manual steps, single-client debug, troubleshooting: **[`tests/webdav-interop/README.md`](../../tests/webdav-interop/README.md)**.

```bash
# Endpoint already up:
cd tests/webdav-interop
export WEBDAV_ENDPOINT=http://127.0.0.1:9020
export WEBDAV_USER=demo WEBDAV_PASSWORD=demo
export WEBDAV_CONTAINER=suiteb
./harness/selftest.sh        # fail-fast: WEBDAV_ENDPOINT must be set
./harness/run.sh
```

Expect: one row each for **curl**, **cadaver**, **davfs2**, **rclone webdav**, Cyberduck CLI (`duck`); `curl` covers every method + the Mini-Redirector/Finder flows; harness exit `0`; each successful write SHA256-verified. Connection failure → non-zero, not pass. Results: `tests/webdav-interop/matrix/results.json`. **No GUI client** is required.

## 10. Unsupported probes

`ACL`, versioning/DeltaV, `SEARCH`, CalDAV/CardDAV, `BIND` → explicit refusal naming the method/report (`403`/`501`), never a `200` with empty data.

## 11. Capability-table artifact

After Suite A is green, record the run and regenerate the table:

```bash
# Records the real Suite A result to tests/webdav-interop/matrix/suite-a.json:
sh tests/webdav-interop/harness/run-suite-a.sh

# Regenerates docs/webdav-capability-table.{md,json} and copies both into
# specs/022-webdav-protocol/artifacts/:
rustc scripts/webdav-capability-gen.rs -o target/webdav-capability-gen
./target/webdav-capability-gen

# Audit (complete-product): statuses match contracts/capability-matrix.md and
# every Unsupported-by-design row has a real Suite A probe:
cargo test -p spacestorage-conformance --features complete-product --test webdav_capability_audit
```

The JSON twin carries `suite_a_pass`, `suite_b_rows[]`, and the git tag (SC-009).
Confirm every **Supported and tested** row is covered and statuses match
[contracts/capability-matrix.md](contracts/capability-matrix.md).

## First-binary regression

`ReleaseProfile::FirstBinary` forbids handler `webdav`; a conf declaring a `webdav` entrypoint on a FirstBinary build MUST fail validation (`entrypoint_unknown_handler`-class error). WebDAV Suite A is not part of this regression.

```bash
cargo test -p spacestorage-conformance --test release_profile_webdav --test release_profile_s3 --test handlers_absent
```

Do **not** claim FirstBinary WebDAV support.
