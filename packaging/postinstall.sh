#!/bin/sh
set -e

if command -v systemd-sysusers >/dev/null 2>&1; then
  systemd-sysusers spacestorage.conf 2>/dev/null || systemd-sysusers /usr/lib/sysusers.d/spacestorage.conf || true
fi

if ! getent group spacestorage >/dev/null 2>&1; then
  groupadd --system spacestorage
fi
if ! getent passwd spacestorage >/dev/null 2>&1; then
  nologin=/usr/sbin/nologin
  [ -x "$nologin" ] || nologin=/sbin/nologin
  useradd --system --gid spacestorage --home-dir /var/lib/spacestorage \
    --create-home --shell "$nologin" spacestorage
fi

if command -v systemd-tmpfiles >/dev/null 2>&1; then
  systemd-tmpfiles --create /usr/lib/tmpfiles.d/spacestorage.conf || true
fi

mkdir -p /var/lib/spacestorage/db-1/nvme0 /etc/spacestorage
chown spacestorage:spacestorage /var/lib/spacestorage /var/lib/spacestorage/db-1 /var/lib/spacestorage/db-1/nvme0
chmod 0750 /var/lib/spacestorage /etc/spacestorage

if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload >/dev/null 2>&1 || true
fi

echo "SpaceStorage is installed. Create /etc/spacestorage/master.key, admin.token, and join.secret, then: systemctl enable --now spacestoraged"
