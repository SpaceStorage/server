#!/bin/sh
# T060: the universal WebDAV driver. Every method with positive **and** negative
# cases plus SHA256 read-back; the Mini-Redirector and Finder client flows
# replayed as scripts; Basic **and** Digest auth; both `collection-get` values
# (FR-082; US8 sc.2/3; contracts/harness.md §curl scenario coverage).
set -eu

BASE="${WEBDAV_ENDPOINT_DOCKER:-${WEBDAV_ENDPOINT:-}}"
: "${BASE:?WEBDAV_ENDPOINT(_DOCKER) unset}"
: "${WEBDAV_USER:?WEBDAV_USER unset}"
: "${WEBDAV_PASSWORD:?WEBDAV_PASSWORD unset}"
C="${WEBDAV_CONTAINER:-suiteb}"
AUTH="${WEBDAV_USER}:${WEBDAV_PASSWORD}"
TLS=""
[ "${WEBDAV_INSECURE:-0}" = "1" ] && TLS="-k"

WORK=$(mktemp -d)
BODY="$WORK/body"
HDR="$WORK/hdr"
ST=""

fail() { echo "curl-row FAIL: $*" >&2; exit 1; }
ok() { echo "curl-row ok: $*"; }

# Bodyless request: `req METHOD PATH [curl args…]`; status in $ST.
req() {
  m=$1; p=$2; shift 2
  ST=$(curl -sS $TLS -u "$AUTH" -X "$m" -H "Content-Length: 0" -D "$HDR" -o "$BODY" \
        -w '%{http_code}' "$BASE$p" "$@") || fail "connection error: $m $p"
}
# Request with a file body: `reqb METHOD PATH FILE [curl args…]`.
reqb() {
  m=$1; p=$2; bf=$3; shift 3
  ST=$(curl -sS $TLS -u "$AUTH" -X "$m" -D "$HDR" -o "$BODY" -w '%{http_code}' \
        --data-binary @"$bf" "$BASE$p" "$@") || fail "connection error: $m $p"
}
# HEAD must use `-I` (curl's real HEAD), never `-X HEAD`: with `-X HEAD` curl
# still waits for the `Content-Length`-sized body a HEAD never returns and hangs.
# `reqhead PATH [curl args…]`; status in $ST.
reqhead() {
  p=$1; shift
  ST=$(curl -sS $TLS -u "$AUTH" -I -D "$HDR" -o "$BODY" -w '%{http_code}' "$BASE$p" "$@") \
        || fail "connection error: HEAD $p"
}
# `expect <status> "<label>"` — reads the 2 passed args ($1/$2).
expect() { [ "$ST" = "$1" ] || fail "$2: expected $1 got $ST :: $(head -c 240 "$BODY" 2>/dev/null)"; }
# `expect_any "<label>" <status…>` — a set of acceptable statuses (RFC may allow
# more than one, e.g. a PUT onto an existing locked-empty resource → 200 or 204).
expect_any() {
  label=$1; shift
  for s in "$@"; do [ "$ST" = "$s" ] && return 0; done
  fail "$label: expected one of [$*] got $ST :: $(head -c 240 "$BODY" 2>/dev/null)"
}
hdr_has() { tr -d '\r' < "$HDR" | grep -qi "^$1:.*$2" || fail "header $1 must contain '$2'"; }
sha() { sha256sum "$1" | awk '{print $1}'; }
contains() { grep -q "$2" "$1" || fail "$3"; }

# --- fixtures ---
printf 'suite-b webdav curl\n' > "$WORK/fixture.bin"
dd if=/dev/urandom bs=1024 count=32 >> "$WORK/fixture.bin" 2>/dev/null
FIX_SHA=$(sha "$WORK/fixture.bin")
LOCKINFO="$WORK/lockinfo.xml"
printf '%s' '<?xml version="1.0" encoding="utf-8"?><D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>curl</D:owner></D:lockinfo>' > "$LOCKINFO"
PROPPATCH="$WORK/proppatch.xml"
printf '%s' '<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:set><D:prop><Z:author>curl</Z:author></D:prop></D:set></D:propertyupdate>' > "$PROPPATCH"
PROPFIND="$WORK/propfind.xml"
printf '%s' '<D:propfind xmlns:D="DAV:"><D:prop><D:getetag/><D:getcontentlength/></D:prop></D:propfind>' > "$PROPFIND"
FOREIGN_REPORT="$WORK/report.xml"
printf '%s' '<D:expand-property xmlns:D="DAV:"><D:property name="getetag"/></D:expand-property>' > "$FOREIGN_REPORT"

# --- OPTIONS: capability advert + unauthenticated challenge ---
req OPTIONS /
expect 200 "OPTIONS"
hdr_has DAV "1, 2"
hdr_has Allow "PROPFIND"
hdr_has MS-Author-Via "DAV"
un=$(curl -sS $TLS -X OPTIONS -o "$BODY" -w '%{http_code}' "$BASE/") || fail "OPTIONS unauth"
[ "$un" = "401" ] || fail "unauthenticated OPTIONS must be 401 (got $un)"
ok "OPTIONS positive + 401 challenge"

# --- MKCOL (container) + PUT + GET/HEAD round-trip with SHA256 ---
req MKCOL "/$C"
expect 201 "MKCOL /$C"
req MKCOL "/$C"
expect 405 "MKCOL existing container"
reqb PUT "/$C/curl/fixture.bin" "$WORK/fixture.bin"
expect 201 "PUT fixture"
req GET "/$C/curl/fixture.bin"
expect 200 "GET fixture"
[ "$(sha "$BODY")" = "$FIX_SHA" ] || fail "GET body SHA256 mismatch"
reqhead "/$C/curl/fixture.bin"
expect 200 "HEAD fixture"
hdr_has Content-Length "$(wc -c < "$WORK/fixture.bin" | tr -d ' ')"
hdr_has ETag ""
ok "PUT/GET/HEAD round-trip SHA256 verified"

# --- PROPFIND Depth 0 / 1 / infinity ---
for d in 0 1 infinity; do
  reqb PROPFIND "/$C" "$PROPFIND" -H "Depth: $d" -H "Content-Type: application/xml"
  expect 207 "PROPFIND Depth $d"
done
reqb PROPFIND "/" "$PROPFIND" -H "Depth: 1" -H "Content-Type: application/xml"
expect 207 "PROPFIND namespace root"
ok "PROPFIND Depth 0/1/infinity + root"

# --- PROPPATCH dead property set ---
reqb PROPPATCH "/$C/curl/fixture.bin" "$PROPPATCH" -H "Content-Type: application/xml"
expect 207 "PROPPATCH set dead prop"
reqb PROPFIND "/$C/curl/fixture.bin" "$PROPFIND" -H "Depth: 0" -H "Content-Type: application/xml"
expect 207 "PROPFIND after PROPPATCH"
ok "PROPPATCH dead property"

# --- COPY (positive + negative: missing Destination) ---
req COPY "/$C/curl/fixture.bin"
expect 400 "COPY without Destination"
req COPY "/$C/curl/fixture.bin" -H "Destination: /$C/curl/copy.bin"
expect 201 "COPY with Destination"
req GET "/$C/curl/copy.bin"
[ "$ST" = "200" ] && [ "$(sha "$BODY")" = "$FIX_SHA" ] || fail "COPY read-back mismatch"
ok "COPY"

# --- MOVE (positive + read-back + source gone) ---
req MOVE "/$C/curl/copy.bin" -H "Destination: /$C/curl/moved.bin"
expect 201 "MOVE"
req GET "/$C/curl/copy.bin"
expect 404 "MOVE source removed"
req GET "/$C/curl/moved.bin"
[ "$ST" = "200" ] && [ "$(sha "$BODY")" = "$FIX_SHA" ] || fail "MOVE read-back mismatch"
ok "MOVE"

# --- LOCK / guarded write / UNLOCK ---
reqb LOCK "/$C/curl/moved.bin" "$LOCKINFO" -H "Timeout: Second-3600" -H "Content-Type: application/xml"
expect 200 "LOCK"
hdr_has Lock-Token ""
TOKEN=$(tr -d '\r' < "$HDR" | awk 'tolower($1)=="lock-token:"{print $2}')
[ -n "$TOKEN" ] || fail "no Lock-Token header"
# Unguarded write against the exclusive lock → 423, body untouched.
ST=$(curl -sS $TLS -u "$AUTH" -X PUT -D "$HDR" -o "$BODY" -w '%{http_code}' \
      --data-binary @"$WORK/fixture.bin" "$BASE/$C/curl/moved.bin") || fail "PUT locked"
expect 423 "PUT against exclusive lock"
ok "LOCK + 423 guard"
req UNLOCK "/$C/curl/moved.bin" -H "Lock-Token: $TOKEN"
expect 204 "UNLOCK"
req UNLOCK "/$C/curl/moved.bin" -H "Lock-Token: $TOKEN"
expect 409 "UNLOCK wrong/removed token"
ok "UNLOCK"

# --- REPORT: foreign report refused; never silent 200 ---
reqb REPORT "/$C" "$FOREIGN_REPORT" -H "Content-Type: application/xml"
expect 403 "REPORT foreign report"
contains "$BODY" "supported-report" "REPORT refusal must name the report"
ok "REPORT refusal"

# --- Negatives: unknown verb, missing container, collection GET default ---
req ACL "/$C/curl/fixture.bin"
expect 403 "ACL refused"
contains "$BODY" "compat_must_not" "ACL must be compat_must_not"
req GET "/nosuchcontainer-xyz/f"
expect 404 "GET missing container"
req GET "/$C"
expect 405 "collection GET default method-not-allowed"
ok "negatives: ACL 403, missing 404, collection GET 405"

# --- collection-get: 405 default vs 200 listing (per container) ---
CL="${C}-listing"
req MKCOL "/$CL" -H "X-SpaceStorage-Opt-Collection-Get: listing"
expect 201 "MKCOL with collection-get: listing"
req GET "/$CL"
expect 200 "collection GET listing"
req MKCOL "/${C}-default" -H "X-SpaceStorage-Opt-Collection-Get: method-not-allowed"
expect 201 "MKCOL with collection-get: method-not-allowed"
req GET "/${C}-default"
expect 405 "collection GET method-not-allowed"
ok "collection-get both values"

# --- Digest auth (--digest) ---
st=$(curl -sS $TLS --digest -u "$AUTH" -X OPTIONS -o /dev/null -w '%{http_code}' "$BASE/") \
  || fail "digest OPTIONS"
[ "$st" = "200" ] || fail "digest OPTIONS expected 200 got $st"
ok "Digest qop=auth"

# --- Mini-Redirector flow: OPTIONS → PROPFIND → LOCK → PUT → UNLOCK ---
req OPTIONS /
expect 200 "MR OPTIONS"
reqb PROPFIND "/$C" "$PROPFIND" -H "Depth: 1" -H "Content-Type: application/xml"
expect 207 "MR PROPFIND"
reqb LOCK "/$C/mr/written.txt" "$LOCKINFO" -H "Timeout: Second-3600" -H "Content-Type: application/xml"
expect 201 "MR LOCK-before-write (RFC 4918 §7.3: creates the locked empty resource)"
MRT=$(tr -d '\r' < "$HDR" | awk 'tolower($1)=="lock-token:"{print $2}')
printf 'mini-redirector body\n' > "$WORK/mr.txt"
ST=$(curl -sS $TLS -u "$AUTH" -X PUT -H "If: ($MRT)" -D "$HDR" -o "$BODY" -w '%{http_code}' \
      --data-binary @"$WORK/mr.txt" "$BASE/$C/mr/written.txt") || fail "MR PUT"
# RFC 4918 §7.3/§9.10.4: the LOCK already created an (empty) resource, so the
# guarded PUT updates an existing resource → 200 OK or 204 No Content, not 201.
expect_any "MR PUT into locked empty resource" 200 204
req UNLOCK "/$C/mr/written.txt" -H "Lock-Token: $MRT"
expect 204 "MR UNLOCK"
ok "Mini-Redirector flow"

# --- Finder flow: COPY then MOVE rename ---
printf 'finder body\n' > "$WORK/finder.txt"
reqb PUT "/$C/finder/original.txt" "$WORK/finder.txt"
expect 201 "Finder PUT"
req COPY "/$C/finder/original.txt" -H "Destination: /$C/finder/copy.txt" -H "Overwrite: T"
expect 201 "Finder COPY"
req MOVE "/$C/finder/copy.txt" -H "Destination: /$C/finder/renamed.txt" -H "Overwrite: T"
expect 201 "Finder MOVE rename"
req GET "/$C/finder/renamed.txt"
expect 200 "Finder renamed read-back"
ok "Finder flow"

# --- DELETE (positive + read-back 404) ---
req DELETE "/$C/curl/fixture.bin"
expect 204 "DELETE"
req GET "/$C/curl/fixture.bin"
expect 404 "DELETE read-back"

echo "curl-row PASS: every method + patterns + Basic/Digest + collection-get verified (sha256 $FIX_SHA)"
