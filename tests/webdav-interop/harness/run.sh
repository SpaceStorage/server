#!/bin/sh
# T059/T065: run every Suite B headless row. Non-zero if any row fails **or the
# endpoint cannot be reached** (a connection error is never a pass).
# Emits `matrix/results.json` + `matrix/<row>.log` (FR-085; SC-003;
# contracts/harness.md). Client images MUST NOT build `spacestoraged` (FR-081).
set -eu

ROOT=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
cd "$ROOT"

if [ -z "${WEBDAV_ENDPOINT:-}" ]; then
  echo "WEBDAV_ENDPOINT unset" >&2
  exit 1
fi

export WEBDAV_USER="${WEBDAV_USER:-demo}"
export WEBDAV_PASSWORD="${WEBDAV_PASSWORD:-demo}"
export WEBDAV_CONTAINER="${WEBDAV_CONTAINER:-suiteb}"
export WEBDAV_INSECURE="${WEBDAV_INSECURE:-1}"

# Rewrite a loopback endpoint to the Docker host gateway so containers can reach
# a server bound on the host (mirrors tests/s3-interop/harness/run.sh).
case "$WEBDAV_ENDPOINT" in
  http://127.0.0.1:*|http://localhost:*|http://[::1]:*|https://127.0.0.1:*|https://localhost:*)
    scheme=${WEBDAV_ENDPOINT%%://*}
    hostpart=${WEBDAV_ENDPOINT#*://}
    port=${hostpart%%/*}
    port=${port##*:}
    export WEBDAV_ENDPOINT_DOCKER="${scheme}://host.docker.internal:${port}"
    ;;
  *)
    export WEBDAV_ENDPOINT_DOCKER="$WEBDAV_ENDPOINT"
    ;;
esac

# Reachability preflight (best effort on the host): a connection error must fail
# the run, never pass silently.
if command -v curl >/dev/null 2>&1; then
  tls=""
  [ "$WEBDAV_INSECURE" = "1" ] && tls="-k"
  set +e
  curl -sS $tls -m 10 -u "${WEBDAV_USER}:${WEBDAV_PASSWORD}" -X OPTIONS \
    -o /dev/null "$WEBDAV_ENDPOINT"
  reach=$?
  set -e
  if [ "$reach" -ne 0 ]; then
    echo "WEBDAV_ENDPOINT unreachable: $WEBDAV_ENDPOINT" >&2
    exit 1
  fi
fi

mkdir -p matrix
# Row `duck` runs the compose service `cyberduck` (Cyberduck CLI).
# The default is the full mandatory set; `WEBDAV_ROWS` selects a subset for a
# single-row / local run, and `WEBDAV_BOUND` (space separated; `id` or
# `id=reason`) records mandatory rows that **cannot run on this host** as honest
# residuals in `matrix/bounded.json` — never as a failing `results.json` row
# (FR-081/FR-082; T085).
rows="${WEBDAV_ROWS:-curl cadaver davfs2 rclone duck}"
bound="${WEBDAV_BOUND:-}"
fail=0
json="$ROOT/matrix/results.json"
tmp="$ROOT/matrix/results.json.tmp"
printf '%s\n' '{"rows":[' > "$tmp"
first=1

for row in $rows; do
  case "$row" in
    duck) svc=cyberduck ;;
    *) svc=$row ;;
  esac
  echo "=== Suite B: $row ==="
  log="$ROOT/matrix/${row}.log"
  set +e
  docker compose run --rm --build "$svc" >"$log" 2>&1
  code=$?
  set -e
  if [ "$code" -eq 0 ]; then
    pass=true
    echo "PASS $row"
  else
    pass=false
    fail=1
    echo "FAIL $row (exit $code)" >&2
    tail -n 40 "$log" >&2 || true
  fi
  # Escape the short detail for the JSON string.
  detail=$(tail -n 5 "$log" | tr '\n\r\t' '   ' | python3 -c 'import json,sys; print(json.dumps(sys.stdin.read())[1:-1])')
  if [ "$first" -eq 0 ]; then
    printf ',\n' >> "$tmp"
  fi
  first=0
  printf '  {"id":"%s","pass":%s,"exit":%s,"detail":"%s"}' "$row" "$pass" "$code" "$detail" >> "$tmp"
done

printf '\n]}\n' >> "$tmp"
mv "$tmp" "$json"
echo "wrote $json"

# Bounded rows: mandatory rows that could not be run on this host, kept as
# machine-readable honest residuals instead of a false failure (T085).
# `WEBDAV_BOUND` is `;` separated, each `id` or `id=reason`.
btmp="$ROOT/matrix/bounded.json.tmp"
printf '%s\n' '{"bounded":[' > "$btmp"
bfirst=1
oldifs=$IFS
IFS=';'
for entry in $bound; do
  entry=$(printf '%s' "$entry" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
  [ -n "$entry" ] || continue
  id=${entry%%=*}
  reason=${entry#*=}
  [ "$reason" = "$entry" ] && reason="bounded on this host"
  reason=$(printf '%s' "$reason" | python3 -c 'import json,sys; print(json.dumps(sys.stdin.read())[1:-1])')
  if [ "$bfirst" -eq 0 ]; then
    printf ',\n' >> "$btmp"
  fi
  bfirst=0
  printf '  {"id":"%s","ran":false,"reason":"%s"}' "$id" "$reason" >> "$btmp"
done
IFS=$oldifs
printf '\n]}\n' >> "$btmp"
mv "$btmp" "$ROOT/matrix/bounded.json"
[ -n "$bound" ] && echo "bounded (residual, not run): $bound"
exit "$fail"
