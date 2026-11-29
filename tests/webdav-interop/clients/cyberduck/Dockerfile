# Cyberduck CLI (`duck`) row. Installed from the upstream DEB repository: the
# legacy `https://update.cyberduck.io/cli/duck-linux-*.zip` archive now returns
# HTTP 403. The image MUST NOT build `spacestoraged` (FR-081).
#
# The DEB bundles its own JRE, so the `eclipse-temurin` base only supplies a
# launcher-compatible runtime. Override `DUCK_KEY` / `DUCK_REPO` when upstream
# rotates the signing key or repository.
ARG DUCK_KEY=FE7097963FEFBE72
ARG DUCK_REPO=https://s3.amazonaws.com/repo.deb.cyberduck.io
FROM eclipse-temurin:21-jre
ARG DUCK_KEY
ARG DUCK_REPO
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gnupg \
 && gpg --keyserver hkp://keyserver.ubuntu.com --recv-keys "$DUCK_KEY" \
 && gpg --export "$DUCK_KEY" > /etc/apt/trusted.gpg.d/cyberduck.gpg \
 && echo "deb $DUCK_REPO stable main" > /etc/apt/sources.list.d/cyberduck.list \
 && rm -rf /var/lib/apt/lists/* \
 && apt-get update \
 && apt-get install -y --no-install-recommends duck \
 && rm -rf /var/lib/apt/lists/* \
 && duck --version
COPY run.sh /run.sh
ENTRYPOINT ["/bin/sh", "/run.sh"]
