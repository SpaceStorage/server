# Contract: Suite B — Headless Client Interop Harness

**Feature**: `022-webdav-protocol` | Spec FR-081, FR-082, FR-085, FR-090, FR-091, US8, SC-003 | Modeled on `019` `suite-b.md`

## Purpose

A Docker image/compose stack runs **headless** stock WebDAV clients against a **live external** SpaceStorage WebDAV endpoint. **No GUI client is required** and none may gate CI, the Definition of Done, or any Success Criterion. Client images MUST NOT build `spacestoraged`.

## Layout

```text
tests/webdav-interop/
├── docker-compose.yml
├── README.md                 # single-command local/CI run + prerequisites
├── harness/                  # orchestrator: config, run rows, aggregate, exit code
├── clients/
│   ├── curl/                 # universal driver: every method + client-behaviour patterns
│   ├── cadaver/
│   ├── davfs2/               # needs /dev/fuse (Compose sets it, as in tests/s3-interop)
│   ├── rclone/               # rclone webdav
│   └── cyberduck/            # Cyberduck CLI (`duck`)
└── matrix/                   # machine-readable row results for the capability-table generator
```

## Mandatory rows

| Row | Client | Why |
|-----|--------|-----|
| curl | `curl` | **Universal driver** — covers **every** WebDAV method and replayed client-behaviour patterns with deterministic, containerisable control |
| cadaver | `cadaver` | interactive/scripted list·put·get·move·delete |
| davfs2 | `davfs2` | kernel FUSE mount, file write, independent read-back |
| rclone | `rclone webdav` | copy/sync + list with checksum verification |
| duck | Cyberduck CLI (`duck`) | scripted upload/list/download/delete |

GUI-only clients (macOS Finder, Windows Explorer Mini-Redirector, Nextcloud desktop) are **optional non-mandatory notes** only.

## `curl` scenario coverage (mandatory)

- Every method: `OPTIONS`, `GET`, `HEAD`, `PUT`, `DELETE`, `PROPFIND` (Depth 0/1/infinity), `PROPPATCH`, `MKCOL`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`, `REPORT` — each with positive **and** negative cases and read-back.
- Client-behaviour patterns replayed as scripts (US8 sc.3):
  - Mini-Redirector: `OPTIONS` → `PROPFIND` → `LOCK`-before-write → `PUT` → `UNLOCK`.
  - Finder: `COPY`/`MOVE` rename flow.
- Auth: Basic and Digest (`curl --digest`).
- `collection-get`: both values (`405` default vs `200` listing).

## Per-client minimum scenarios

Each row MUST cover its relevant ops among: list, upload, download, **SHA256 verify**, overwrite, move, delete, lock.

## Configuration (harness env / file)

| Input | Required |
|-------|----------|
| Endpoint URL | yes |
| Credentials (namespace-bound WRITE) | yes — Basic and/or Digest credential |
| Container (or auto-create) | yes |
| TLS trust / plaintext | yes (per-client trust requirements) |

## Pass/fail

- Structured per-row result (`matrix/results.json` + `matrix/<row>.log`).
- Harness exits **non-zero** if any row fails **or cannot reach** the endpoint (connection error ≠ pass).
- One harness run produces one row per mandatory headless client; `curl` covers the full method/pattern surface.

## CI shape

1. Start SpaceStorage (handlers-complete / complete-product build) with a dedicated `webdav` entrypoint and namespace-bound credentials.
2. Run Suite A (cargo).
3. Run Suite B (`docker compose …` or harness entrypoint).
4. Generate the capability-table artifact from results.

## Documented prerequisites (FR-091)

Server version/profile, a namespace-bound credential with `WRITE`, TLS where a client requires it, and a single command for the full matrix locally or in CI (mirrors `tests/s3-interop/README.md`).
