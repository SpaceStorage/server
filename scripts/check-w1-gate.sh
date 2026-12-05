#!/usr/bin/env bash
# 025 T138 — the W1 gate.
#
# Run from the shell only. Every `cargo test` below is a child of this script and
# receives `SPACESTORAGE_GATE_CHILD=1`, so `ch_core_gate::w1_gate_runs_on_and_off`
# returns early inside the child run instead of shelling back out to this script.
#
# Default scope (`SPACESTORAGE_GATE_SCOPE=w1`) runs the W0/W1 binaries plus one
# non-regression binary per existing feature (`015`, `017`–`024`). `--full` runs the
# exact commands from `specs/025-clickhouse-analytics/contracts/conformance-profiles.md`
# §4, including the whole workspace suite.
set -euo pipefail

cd "$(dirname "$0")/.."

SCOPE="${SPACESTORAGE_GATE_SCOPE:-w1}"
case "${1:-}" in
  --full) SCOPE=full ;;
  "") ;;
  *)
    echo "unknown argument $1 (expected --full or nothing; env SPACESTORAGE_GATE_SCOPE)" >&2
    exit 2
    ;;
esac
export SPACESTORAGE_GATE_CHILD=1

record() {
  printf 'GATE-COMMAND:'
  printf ' %q' "$@"
  printf '\n'
  "$@"
}

covered() {
  echo "GATE-COVERED: $1"
}

# The exact §4 commands, kept as literal lines so the gate test can read the
# script and prove the recorded command set has not drifted.
full_commands() {
  record cargo test -p spacestorage-chsql
  record cargo test -p spacestorage-columnar --lib
  record cargo test -p spacestorage-query
  record cargo test -p spacestorage-conformance --features ch-core -- wave0_
  record cargo test -p spacestorage-conformance --features ch-core -- wave0_matrix
  record scripts/check-ch-isolation.sh
  record cargo test -p spacestorage-conformance --features ch-core
  record cargo test -p spacestorage-conformance --test compat_wire_handlers_complete
  record cargo test -p spacestorage-conformance --test ch_default_auth_gate
  record cargo test -p spacestorage-conformance
  record cargo test -p spacestorage-conformance --features complete-product
  record cargo test --workspace
}

w1_gate() {
  # W0 surfaces: the front end and the engine, then the refusal/wiring matrix.
  record cargo test -p spacestorage-chsql
  record cargo test -p spacestorage-columnar --lib
  record cargo test -p spacestorage-query
  record cargo test -p spacestorage-conformance --features ch-core -- wave0_
  record scripts/check-ch-isolation.sh

  # W1 binaries (`contracts/conformance-profiles.md` §3.2). `ch_core_gate`
  # itself is included; its gate test returns early under the child marker.
  record cargo test -p spacestorage-conformance --features ch-core,ch-failpoints \
    --test ch_w0_refusals \
    --test ch_w0_wiring \
    --test ch_w0_matrix \
    --test ch_core_ddl \
    --test ch_core_insert \
    --test ch_core_select \
    --test ch_core_formats \
    --test ch_core_wire \
    --test ch_core_system \
    --test ch_core_durability \
    --test ch_core_gate
  covered w1-binaries

  # Non-regression for the existing feature line, one real binary per spec.
  # `015` is the oldest owner of the wire handlers, so its `compat_wire` binary
  # is the executable guard for the ClickHouse HTTP no-data shape (T223/T225).
  # `017`-`024` must stay green with no `ch-*` feature in place.
  record cargo test -p spacestorage-conformance --test compat_wire_handlers_complete
  covered 015-compat

  # `025` T254/T256: the default build's credential-less `021` Hello guard is a
  # no-feature non-regression, so the routine W1 gate runs it instead of relying
  # on `--full`/the whole-crate suite to pick it up.
  record cargo test -p spacestorage-conformance --test ch_default_auth_gate
  covered 025-default-auth

  record cargo test -p spacestorage-conformance \
    --test first_binary \
    --test handlers_absent \
    --test redis_binary_safety \
    --test ui_session_auth \
    --test dialect_s3_ops \
    --test dialect_webdav_ops \
    --test cassandra_admin
  covered 017-redis
  covered 018-admin-ui
  covered 019-s3
  covered 022-webdav
  covered 024-cassandra
  covered first-binary
  covered handlers-absent

  # `020`/`021`/`023` live behind `complete-product` / `opensearch`.
  record cargo test -p spacestorage-conformance --features complete-product \
    --test vector_protocols \
    --test ts_protocols \
    --test ts_matrix_audit \
    --test opensearch_core
  covered 020-vector
  covered 021-timeseries
  covered 023-opensearch
}

case "$SCOPE" in
  w1) w1_gate ;;
  full) full_commands ;;
  *)
    echo "unknown SPACESTORAGE_GATE_SCOPE=$SCOPE (expected w1 or full)" >&2
    exit 2
    ;;
esac

echo "check-w1-gate: OK (${SCOPE})"
