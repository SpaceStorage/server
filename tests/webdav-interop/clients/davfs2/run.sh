#!/bin/sh
# T062: davfs2 kernel FUSE mount, file write, and an **independent** read-back
# (unmount, remount, read) with SHA256 verification. Compose provides
# privileged + /dev/fuse as in tests/s3-interop.
set -eu

BASE="${WEBDAV_ENDPOINT_DOCKER:-${WEBDAV_ENDPOINT:-}}"
: "${BASE:?WEBDAV_ENDPOINT(_DOCKER) unset}"
: "${WEBDAV_USER:?WEBDAV_USER unset}"
: "${WEBDAV_PASSWORD:?WEBDAV_PASSWORD unset}"
C="${WEBDAV_CONTAINER:-suiteb}"
COLL="${C}-davfs2"
MOUNT=/mnt/dav

mkdir -p "$MOUNT" /etc/davfs2

# davfs2 refuses a self-signed/plaintext server unless asked; keep_if_match and
# easy trust for the harness's local deployment.
cat >> /etc/davfs2/davfs2.conf <<EOF
if_match_bug 1
trust_server_cert 1
EOF
# Secrets: `<mount-url> <user> <password>`.
printf '%s %s %s\n' "$BASE/$COLL" "$WEBDAV_USER" "$WEBDAV_PASSWORD" > /etc/davfs2/secrets
chmod 600 /etc/davfs2/secrets

mount -t davfs "$BASE/$COLL" "$MOUNT" -o rw,conf=/etc/davfs2/davfs2.conf
trap 'umount "$MOUNT" 2>/dev/null || true' EXIT

printf 'suite-b webdav davfs2\n' > "$MOUNT/fixture.bin"
EXPECT=$(sha256sum "$MOUNT/fixture.bin" | awk '{print $1}')
sync

# Independent read-back: drop the mount and read the server-side object again.
umount "$MOUNT"
mount -t davfs "$BASE/$COLL" "$MOUNT" -o rw,conf=/etc/davfs2/davfs2.conf
GOT=$(sha256sum "$MOUNT/fixture.bin" | awk '{print $1}')
test "$EXPECT" = "$GOT"

rm -f "$MOUNT/fixture.bin"
umount "$MOUNT"
echo "davfs2 sha256 ok $GOT"
