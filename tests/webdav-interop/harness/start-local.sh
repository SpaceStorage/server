#!/bin/sh
# 022 T083: single-command local WebDAV boot for Suite B.
#
# The `specs/022-webdav-protocol/contracts/fixtures/*.conf` fixtures are
# offline-only: `spacestoraged` validates them with `ValidateOptions::complete_product()`
# and would fail `internode_required` / `replication_required` / `master_key_required`.
# This mirrors `tests/s3-interop/harness/start-local.sh`: it starts the in-process
# `webdav_listen` example (the real `WebDavHandler`) on a loopback port with the
# built-in namespace-bound `demo`/`demo` credential and raised limits, then runs
# Suite B against it.
#
#   WEBDAV_LISTEN   listen addr           (default 0.0.0.0:9021)
#   WEBDAV_MAX_VALUE / WEBDAV_MAX_KEY      raised limits (default 1GiB / 4KiB)
set -eu
SERVER=$(CDPATH= cd -- "$(dirname "$0")/../../.." && pwd)
cd "$SERVER"

export WEBDAV_LISTEN="${WEBDAV_LISTEN:-0.0.0.0:9021}"
export WEBDAV_MAX_VALUE="${WEBDAV_MAX_VALUE:-1GiB}"
export WEBDAV_MAX_KEY="${WEBDAV_MAX_KEY:-4KiB}"
port=${WEBDAV_LISTEN##*:}

if ! nc -z 127.0.0.1 "$port" 2>/dev/null; then
  echo "starting webdav_listen on $WEBDAV_LISTEN"
  cargo run -q -p spacestorage-handler-webdav --example webdav_listen \
    >"$SERVER/target/webdav_listen.log" 2>&1 &
  echo $! >"$SERVER/target/webdav_listen.pid"
  i=0
  while [ "$i" -lt 120 ]; do
    if nc -z 127.0.0.1 "$port" 2>/dev/null; then
      break
    fi
    i=$((i + 1))
    sleep 1
  done
  if ! nc -z 127.0.0.1 "$port" 2>/dev/null; then
    echo "webdav_listen did not accept on $port" >&2
    tail -n 50 "$SERVER/target/webdav_listen.log" >&2 || true
    exit 1
  fi
fi

export WEBDAV_ENDPOINT="http://127.0.0.1:${port}"
export WEBDAV_USER="${WEBDAV_USER:-demo}"
export WEBDAV_PASSWORD="${WEBDAV_PASSWORD:-demo}"
export WEBDAV_CONTAINER="${WEBDAV_CONTAINER:-suiteb}"
export WEBDAV_INSECURE="${WEBDAV_INSECURE:-1}"
exec "$SERVER/tests/webdav-interop/harness/run.sh"
