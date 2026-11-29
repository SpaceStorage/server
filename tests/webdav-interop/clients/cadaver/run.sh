#!/bin/sh
# T061: scripted cadaver list / put / get / move / delete with SHA256 read-back.
set -eu

BASE="${WEBDAV_ENDPOINT_DOCKER:-${WEBDAV_ENDPOINT:-}}"
: "${BASE:?WEBDAV_ENDPOINT(_DOCKER) unset}"
: "${WEBDAV_USER:?WEBDAV_USER unset}"
: "${WEBDAV_PASSWORD:?WEBDAV_PASSWORD unset}"
C="${WEBDAV_CONTAINER:-suiteb}"
COLL="${C}-cadaver"

HOST=$(printf '%s' "$BASE" | sed -e 's#^[a-z]*://##' -e 's#/.*$##' -e 's#:.*$##')

# cadaver authenticates from ~/.netrc for the host.
cat > "$HOME/.netrc" <<EOF
machine $HOST
login $WEBDAV_USER
password $WEBDAV_PASSWORD
EOF
chmod 600 "$HOME/.netrc"

cd /tmp
printf 'suite-b webdav cadaver\n' > fixture.bin
EXPECT=$(sha256sum fixture.bin | awk '{print $1}')

# `mkcol` is tolerated if the collection already exists (a rerun prints 405 but
# cadaver keeps the session); the remaining commands must succeed. cadaver cannot
# `open` a collection that does not exist yet, so connect at the root and mkcol
# the collection before cd-ing into it.
cadaver "$BASE/" <<EOF
mkcol $COLL
cd $COLL
put fixture.bin
ls
get fixture.bin out.bin
move fixture.bin renamed.bin
ls
delete renamed.bin
quit
EOF

GOT=$(sha256sum /tmp/out.bin | awk '{print $1}')
test "$EXPECT" = "$GOT"
echo "cadaver sha256 ok $GOT"
