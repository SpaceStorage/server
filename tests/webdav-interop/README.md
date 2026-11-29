# Suite B — WebDAV headless interop harness

Docker Compose stack driving **headless** stock WebDAV clients against an
**external** running `spacestoraged`. Client images **must not** build the
server (FR-081). No GUI client is required and none may gate CI/DoD/SC (FR-082).

Contract: [`specs/022-webdav-protocol/contracts/harness.md`](../../specs/022-webdav-protocol/contracts/harness.md).

## Layout

```text
tests/webdav-interop/
├── docker-compose.yml
├── README.md
├── harness/          # orchestrator: selftest.sh, run.sh (aggregate + exit code),
│                     # start-local.sh (in-process boot), run-suite-a.sh
├── clients/          # curl / cadaver / davfs2 / rclone / cyberduck
└── matrix/           # machine-readable row results for the capability-table generator
```

## Mandatory rows

| Row | Client | Notes |
|-----|--------|-------|
| `curl` | `curl` | **universal driver** — every method + Mini-Redirector / Finder flows; Basic + `--digest`; both `collection-get` values |
| `cadaver` | `cadaver` | scripted list / put / get / move / delete |
| `davfs2` | `davfs2` | FUSE mount (needs `/dev/fuse`) + independent remount read-back |
| `rclone` | `rclone webdav` | copy / list / checksum verification |
| `duck` | Cyberduck CLI | scripted upload / list / download / delete (compose service `cyberduck`) |

Each row writes → reads back → **SHA256-verifies**. The harness exits non-zero
if any row fails **or cannot reach** the endpoint (a connection error is never a
pass).

## Prerequisites (FR-091)

- Docker Engine / Desktop (Linux containers). On macOS/Windows the Compose
  `extra_hosts` `host.docker.internal:host-gateway` lets containers reach the
  host server.
- A running `spacestoraged` (or equivalent) with a dedicated `webdav` entrypoint
  and a **namespace-bound credential with `WRITE`**.
- Raised object limits for the large-object rows — use
  [`webdav-limits-raised.conf`](../../specs/022-webdav-protocol/contracts/fixtures/webdav-limits-raised.conf).
- TLS where a client requires it (`webdav-tls.conf`); set `WEBDAV_INSECURE=1`
  for a self-signed local endpoint.
- The client images never compile `spacestoraged` (FR-081).

## One-command run (local or CI)

```bash
# from the workspace root: server/
export WEBDAV_ENDPOINT=http://127.0.0.1:<webdav-port>
export WEBDAV_USER=<namespace-bound-user>
export WEBDAV_PASSWORD=<password>
export WEBDAV_CONTAINER=suiteb          # >= 3 chars (an S3-container-name rule)
export WEBDAV_INSECURE=1                # self-signed TLS only

tests/webdav-interop/harness/selftest.sh        # fails fast if the endpoint is unset
tests/webdav-interop/harness/run.sh             # builds + runs every headless row
```

`run.sh` rewrites a loopback `WEBDAV_ENDPOINT` to
`http://host.docker.internal:<port>` for the containers, runs one
`docker compose run` per row, writes `matrix/results.json` and
`matrix/<row>.log`, and exits non-zero on any failure.

### Local, without standing up the full daemon

The `022` fixture confs are **offline-only** (they fail
`internode_required` / `replication_required` / `master_key_required` under
`ValidateOptions::complete_product()`), and there is no local cluster. For a
local Suite B run use the in-process `webdav_listen` example — the real
`WebDavHandler` on a loopback port with the built-in `demo`/`demo`
namespace-bound credential and raised limits — mirroring
`tests/s3-interop/harness/start-local.sh`:

```bash
tests/webdav-interop/harness/start-local.sh
# = cargo run -p spacestorage-handler-webdav --example webdav_listen (0.0.0.0:9021)
#   then harness/run.sh against http://127.0.0.1:9021 with demo/demo
```

`start-local.sh` honours `WEBDAV_LISTEN` (default `0.0.0.0:9021`),
`WEBDAV_MAX_VALUE` / `WEBDAV_MAX_KEY` (raised limits), and forwards
`WEBDAV_ROWS` / `WEBDAV_BOUND` to `run.sh`.

### Row selection and bounding (`WEBDAV_ROWS` / `WEBDAV_BOUND`)

- `WEBDAV_ROWS="curl cadaver rclone duck"` runs only those rows (default: the
  full mandatory set).
- `WEBDAV_BOUND` (`;`-separated entries, each `id` or `id=reason`) records
  mandatory rows that **cannot run on this host** as honest residuals in
  `matrix/bounded.json` — never as a false failure in `matrix/results.json`.
  Example (macOS Docker Desktop, no `/dev/fuse`):

  ```bash
  WEBDAV_ROWS="curl cadaver rclone duck" \
  WEBDAV_BOUND="davfs2=requires /dev/fuse (unavailable to Linux containers on this host)" \
    tests/webdav-interop/harness/run.sh
  ```

Single row (debug):

```bash
cd tests/webdav-interop
export WEBDAV_ENDPOINT=http://127.0.0.1:9021
export WEBDAV_ENDPOINT_DOCKER=http://host.docker.internal:9021
export WEBDAV_USER=demo WEBDAV_PASSWORD=demo WEBDAV_CONTAINER=suiteb WEBDAV_INSECURE=1
docker compose run --rm --build curl      # or cadaver, davfs2, rclone, cyberduck
```

## CI shape (FR-081/FR-091)

1. **Start SpaceStorage** with `webdav-limits-raised.conf` (a `webdav` entrypoint
   on a dedicated port) and mint a namespace-bound credential with `WRITE`.
2. **Suite A** (cargo, no Docker):

   ```bash
   cargo test -p spacestorage-conformance --features handlers-complete \
     --test dialect_webdav_ops \
     --test dialect_webdav_boundary \
     --test dialect_webdav_props \
     --test dialect_webdav_locks \
     --test dialect_webdav_copy_move \
     --test dialect_webdav_auth_isolation \
     --test dialect_webdav_cross_dialect \
     --test dialect_webdav_transport \
     --test dialect_webdav_report \
     --test dialect_webdav_unsupported
   ```

   Do **not** use a bare `dialect_webdav_` filter — it matches function names and
   can run nothing (see `crates/conformance/tests/README.md`).
3. **Suite B** — `tests/webdav-interop/harness/run.sh` (`docker compose`, headless
   rows only; no GUI row).
4. **Generate the capability table**:

   ```bash
   rustc scripts/webdav-capability-gen.rs -o target/webdav-capability-gen
   ./target/webdav-capability-gen
   # writes docs/webdav-capability-table.{md,json} and
   # specs/022-webdav-protocol/artifacts/webdav-capability-table.{md,json}
   ```

The client Dockerfiles **do not** build `spacestoraged`; the server is always an
external target (FR-081). The published artifacts live under
`specs/022-webdav-protocol/artifacts/` (T073; SC-009).

## Interpreting results

| Artifact | Meaning |
|----------|---------|
| `matrix/results.json` | aggregate `pass` / `exit` / short `detail` per row **that ran** |
| `matrix/bounded.json` | mandatory rows deliberately not run on this host (`id` + `reason`), honest residuals, never a pass or a fail |
| `matrix/<row>.log` | full compose / client stdout+stderr |
| exit code of `run.sh` | `0` = all executed rows passed; non-zero = a failure or an unreachable endpoint |

## Troubleshooting

| Symptom | What to check |
|---------|----------------|
| `WEBDAV_ENDPOINT unset` | export it, or run `harness/selftest.sh` first |
| Connection refused from a container | server bound to `0.0.0.0`; `extra_hosts` has `host-gateway`; `WEBDAV_ENDPOINT_DOCKER` derived by `run.sh` |
| `MKCOL` / container errors | the container name must be ≥ 3 chars (S3 rule) |
| davfs2 fails | privileged + `/dev/fuse` (Compose sets them); `trust_server_cert` for a self-signed local endpoint |
| cyberduck image build fails | it installs `duck` from the upstream DEB repo (the legacy `duck-linux-*.zip` URL now returns HTTP 403); override `--build-arg DUCK_KEY=` / `DUCK_REPO=` if upstream rotates the signing key or repository |
| TLS handshake errors | use `webdav-tls.conf` and `WEBDAV_INSECURE=1` for a self-signed CA |
