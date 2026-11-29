#!/bin/sh
# T064: Cyberduck CLI (`duck`) scripted upload / list / download / delete with
# SHA256 read-back.
set -eu

BASE="${WEBDAV_ENDPOINT_DOCKER:-${WEBDAV_ENDPOINT:-}}"
: "${BASE:?WEBDAV_ENDPOINT(_DOCKER) unset}"
: "${WEBDAV_USER:?WEBDAV_USER unset}"
: "${WEBDAV_PASSWORD:?WEBDAV_PASSWORD unset}"
C="${WEBDAV_CONTAINER:-suiteb}"
COLL="${C}-cyberduck"

HOSTPORT=$(printf '%s' "$BASE" | sed -e 's#^[a-z]*://##')
URL="dav://$HOSTPORT/$COLL"
CRED="-y --username $WEBDAV_USER --password $WEBDAV_PASSWORD"

cd /tmp
printf 'suite-b webdav cyberduck\n' > fixture.bin
dd if=/dev/urandom bs=1024 count=32 >> fixture.bin 2>/dev/null
EXPECT=$(sha256sum fixture.bin | awk '{print $1}')

# shellcheck disable=SC2086
duck $CRED --mkdir "$URL" || true
# shellcheck disable=SC2086
duck $CRED --upload "$URL/fixture.bin" /tmp/fixture.bin
# shellcheck disable=SC2086
duck $CRED --list "$URL"
# shellcheck disable=SC2086
duck $CRED --download "$URL/fixture.bin" /tmp/out.bin
GOT=$(sha256sum /tmp/out.bin | awk '{print $1}')
test "$EXPECT" = "$GOT"
# shellcheck disable=SC2086
duck $CRED --delete "$URL/fixture.bin"
echo "cyberduck sha256 ok $GOT"
