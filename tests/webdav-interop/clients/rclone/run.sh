#!/bin/sh
# T063: `rclone webdav` copy/sync + list with checksum verification.
set -eu

BASE="${WEBDAV_ENDPOINT_DOCKER:-${WEBDAV_ENDPOINT:-}}"
: "${BASE:?WEBDAV_ENDPOINT(_DOCKER) unset}"
: "${WEBDAV_USER:?WEBDAV_USER unset}"
: "${WEBDAV_PASSWORD:?WEBDAV_PASSWORD unset}"
C="${WEBDAV_CONTAINER:-suiteb}"

# rclone stores the WebDAV password obscured.
OBSC=$(rclone obscure "$WEBDAV_PASSWORD")
cat > /tmp/rclone.conf <<EOF
[wd]
type = webdav
url = ${BASE}/${C}
vendor = other
user = ${WEBDAV_USER}
pass = ${OBSC}
EOF
[ "${WEBDAV_INSECURE:-0}" = "1" ] && printf 'no_check_certificate = true\n' >> /tmp/rclone.conf

printf 'suite-b webdav rclone\n' > /tmp/fixture.bin
dd if=/dev/urandom bs=1024 count=32 >> /tmp/fixture.bin 2>/dev/null
EXPECT=$(sha256sum /tmp/fixture.bin | awk '{print $1}')

rclone --config /tmp/rclone.conf mkdir wd:rclone || true
rclone --config /tmp/rclone.conf copyto /tmp/fixture.bin wd:rclone/fixture.bin
rclone --config /tmp/rclone.conf ls wd:rclone
rclone --config /tmp/rclone.conf copyto wd:rclone/fixture.bin /tmp/out.bin
GOT=$(sha256sum /tmp/out.bin | awk '{print $1}')
test "$EXPECT" = "$GOT"

rclone --config /tmp/rclone.conf deletefile wd:rclone/fixture.bin
echo "rclone sha256 ok $GOT"
