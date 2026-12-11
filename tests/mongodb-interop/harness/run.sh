#!/usr/bin/env bash
# MongoDB driver interop harness (`026` T100/T101, FR-MDB-112 / SC-MDB-001).
#
# Runs stock clients against an already-running complete-product `spacestoraged`
# MongoDB entrypoint. It never builds or embeds the server binary. Each client
# flow follows quickstart.md §3: authenticate → create → insert → find →
# update → delete → unique index → closed aggregation, plus the named refusal
# probes for `replSetInitiate` and `commitTransaction`.
#
# Every client connects with API version 1 (`--apiVersion 1` / Node
# `serverApi: { version: "1" }`). Without it stock clients open with the legacy
# `OP_QUERY isMaster`, which this entrypoint refuses by name
# (`not_supported:OP_QUERY`, FR-MDB-003), so they never reach the OP_MSG
# handshake the feature implements (T106).
#
# The shipped daemon binds the `demo` login to the `demo` namespace only, so
# `authSource=demo` and database `demo` are the authorized pair (T107).
#
# Usage:
#   MONGO_URI='mongodb://demo:demo@127.0.0.1:27017/?authSource=demo' \
#     tests/mongodb-interop/harness/run.sh
#
# `mongosh` and the Node.js `mongodb` driver are both optional; at least one has
# to be installed. Missing clients are skipped with an explicit message.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MONGO_URI="${MONGO_URI:-mongodb://demo:demo@127.0.0.1:27017/?authSource=demo}"
export MONGO_URI

# Never echo credentials from the URI.
display_uri="${MONGO_URI}"
if [[ "${display_uri}" == *"@"* ]]; then
  display_uri="${display_uri##*@}"
fi
echo "MongoDB interop target: ${display_uri}"

ran=0

if command -v mongosh >/dev/null 2>&1; then
  echo "== mongosh round trip"
  mongosh "${MONGO_URI}" --quiet --apiVersion 1 --file "${here}/mongosh.js"
  echo "== mongosh refusal probes"
  mongosh "${MONGO_URI}" --quiet --apiVersion 1 --file "${here}/refusals.js"
  ran=$((ran + 1))
else
  echo "skip: mongosh is not installed (use the mongo:7.0 image or install mongosh)"
fi

if command -v node >/dev/null 2>&1 && node -e "require.resolve('mongodb')" >/dev/null 2>&1; then
  echo "== official Node.js driver round trip"
  node "${here}/driver.js"
  ran=$((ran + 1))
else
  echo "skip: the Node.js 'mongodb' package is not installed (npm install mongodb@6)"
fi

if [[ "${ran}" -eq 0 ]]; then
  echo "error: neither mongosh nor the Node.js driver is available" >&2
  echo "hint: docker compose -f tests/mongodb-interop/docker-compose.yml up --abort-on-container-exit" >&2
  exit 1
fi

echo "interop harness: OK"
