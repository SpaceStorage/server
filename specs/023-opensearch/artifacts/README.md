# Artifacts — generator inputs vs generated outputs

**Feature**: `specs/023-opensearch`

This directory holds the **inputs** the release artifacts are generated from. The generated artifacts themselves (`capability-matrix.json`, `capability-matrix.md`) are produced by the generator and checked in when complete; a hand edit is a defect (FR-OS-010).

| File | Kind | Purpose |
|---|---|---|
| `capability-matrix.source.json` | hand-written input | Domain registry (D1–D14), row schema, status default. `rows` is intentionally empty until M0. **Not** the matrix. |
| `perf-profile.json` | hand-written input | `os_perf_v1` hardware, corpus seed/shape, query targets, tolerances (R8). Cited by `crates/conformance/tests/os_perf.rs` and by matrix rows. |
| `differential.example.yml` | hand-written example | Shape of the opt-in reference endpoint config (FR-OS-013/1803). No secrets. |
| `capability-matrix.json` | **generated** (Inc-1 onward) | Machine gate; one row per documented feature id. |
| `capability-matrix.md` | **generated** (Inc-1 onward) | Human-readable matrix, one table per domain. |

## Generation

```bash
# validate + confirm the committed artifacts are current
cargo run -p spacestorage-search --bin os-capability-matrix -- --check

# CI only: rewrite the artifacts
cargo run -p spacestorage-search --bin os-capability-matrix -- --write
```

`--check` exits `0` clean, `2` validation error, `3` unresolved evidence/probe, `4` byte diff.

## M0 seeding

1. Complete the documented inventory for the pinned 3.0 band, mapped to D1–D14.
2. Add one `CapabilityRow` const per documented feature id, `status = Unsupported`, with a named probe.
3. Run `--write` to produce the initial `capability-matrix.json` / `.md`.
4. Commit the generated pair with the source table.

From that point, an increment may only change a row to `implemented`/`partial` by landing the test/probe that the row cites. The baseline matrix is the release artifact; prose cannot override it.
