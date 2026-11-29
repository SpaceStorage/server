#!/bin/sh
# T078 helper: run the WebDAV Suite A gate and record the real result as
# `tests/webdav-interop/matrix/suite-a.json` for the capability-table generator.
# Non-zero when any dialect target fails.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
WS=$(CDPATH= cd -- "$ROOT/../.." && pwd)
cd "$WS"

set +e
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
code=$?
set -e

mkdir -p "$ROOT/matrix"
if [ "$code" -eq 0 ]; then
  printf '{"pass":true}\n' > "$ROOT/matrix/suite-a.json"
  echo "Suite A green → suite-a.json = pass"
else
  printf '{"pass":false}\n' > "$ROOT/matrix/suite-a.json"
  echo "Suite A FAILED (exit $code) → suite-a.json = fail" >&2
fi
exit "$code"
