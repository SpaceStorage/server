#!/usr/bin/env bash
# 025 T037 — link isolation for the ClickHouse front end and columnar engine.
#
# Fails when:
#   * `spacestorage-chsql` or `spacestorage-columnar` is linked into the default
#     `spacestorage-node` graph (the `clickhouse` feature must be optional);
#   * either crate appears in `spacestorage-query`'s normal graph (the one-IR
#     boundary: `query` must not depend on the front end or the engine).
# Passes only when the positive case (`--features clickhouse`) links both.
set -euo pipefail

cd "$(dirname "$0")/.."

crates=(spacestorage-chsql spacestorage-columnar)

graph() {
  # Normal dependencies only: dev/build edges never reach the shipped binary.
  cargo tree -p "$1" -e normal ${2:-}
}

fail=0

default_graph="$(graph spacestorage-node)"
for crate in "${crates[@]}"; do
  if grep -q " ${crate} v" <<<"$default_graph"; then
    echo "FAIL: ${crate} is linked into spacestorage-node without --features clickhouse" >&2
    fail=1
  fi
done

clickhouse_graph="$(graph spacestorage-node "--features clickhouse")"
for crate in "${crates[@]}"; do
  if ! grep -q " ${crate} v" <<<"$clickhouse_graph"; then
    echo "FAIL: ${crate} is not linked into spacestorage-node --features clickhouse" >&2
    fail=1
  fi
done

query_graph="$(graph spacestorage-query)"
for crate in "${crates[@]}"; do
  if grep -q " ${crate} v" <<<"$query_graph"; then
    echo "FAIL: spacestorage-query depends on ${crate}" >&2
    fail=1
  fi
done

if [[ "$fail" -ne 0 ]]; then
  exit 1
fi

echo "check-ch-isolation: OK (node default has neither; --features clickhouse has both; query has neither)"
