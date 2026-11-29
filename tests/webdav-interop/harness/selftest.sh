#!/bin/sh
# T057 / SC-003: fail fast when the endpoint is unset. A connection error must
# never be reported as a pass.
set -eu
if [ -z "${WEBDAV_ENDPOINT:-}" ]; then
  echo "WEBDAV_ENDPOINT unset" >&2
  exit 1
fi
echo "WEBDAV_ENDPOINT=$WEBDAV_ENDPOINT"
exit 0
