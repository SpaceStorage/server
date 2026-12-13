#!/usr/bin/env bash
# Build spacestoraged + spacestorage and wrap them in a native .deb or .rpm.
# Intended to run as root inside the target distro container.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

DISTRO="${DISTRO:?set DISTRO, e.g. ubuntu-24.04}"
PKG_FORMAT="${PKG_FORMAT:?set PKG_FORMAT to deb or rpm}"
NFPM_VERSION="${NFPM_VERSION:-2.49.2}"
CARGO_HOME="${CARGO_HOME:-$root/.cargo-home}"
# Keep toolchains next to cargo. rustup defaults RUSTUP_HOME to ~/.rustup,
# which is outside the bind mount / cache and then the cargo proxy falls back
# to the distro compiler (CentOS Stream 10 AppStream is rustc 1.87).
RUSTUP_HOME="${RUSTUP_HOME:-$CARGO_HOME/rustup}"
export CARGO_HOME RUSTUP_HOME CARGO_TERM_COLOR=always CARGO_INCREMENTAL=0
export PATH="$CARGO_HOME/bin:$PATH"
mkdir -p "$CARGO_HOME" "$RUSTUP_HOME" dist

install_build_deps() {
  if command -v apt-get >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -y
    apt-get install -y --no-install-recommends \
      ca-certificates curl git build-essential pkg-config \
      libssl-dev xz-utils
  elif command -v dnf >/dev/null 2>&1; then
    # Stream images ship curl-minimal, which conflicts with the full curl RPM.
    dnf -y install gcc gcc-c++ make git ca-certificates pkgconf-pkg-config \
      openssl-devel tar gzip
    if ! command -v curl >/dev/null 2>&1; then
      dnf -y install --allowerasing curl
    fi
  else
    echo "unsupported package manager" >&2
    exit 1
  fi
}

install_rustup() {
  if [ ! -x "$CARGO_HOME/bin/rustup" ]; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain none
  fi
  # shellcheck disable=SC1091
  . "$CARGO_HOME/env"
  # rust-toolchain.toml selects the compiler; install that channel, not "stable".
  rustup show
  local ver min
  ver="$(rustc --version | awk '{print $2}')"
  min="$(awk '/^rust-version/{gsub(/"/, "", $3); print $3; exit}' Cargo.toml)"
  min="${min:-1.88.0}"
  if [ "$(printf '%s\n%s\n' "$min" "$ver" | sort -V | head -n1)" != "$min" ]; then
    echo "rustc $ver is too old (need >= $min); rustc=$(command -v rustc) cargo=$(command -v cargo)" >&2
    rustc --version --verbose >&2
    exit 1
  fi
}

install_nfpm() {
  if command -v nfpm >/dev/null 2>&1; then
    return
  fi
  local tmp url
  tmp="$(mktemp -d)"
  url="https://github.com/goreleaser/nfpm/releases/download/v${NFPM_VERSION}/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz"
  curl -fsSL "$url" -o "$tmp/nfpm.tgz"
  tar -xzf "$tmp/nfpm.tgz" -C "$tmp"
  install -m 0755 "$tmp/nfpm" /usr/local/bin/nfpm
  rm -rf "$tmp"
}

pkg_version() {
  local cargo_ver
  cargo_ver="$(awk '/^\[workspace.package\]/{p=1} p&&/^version =/{gsub(/"/, "", $3); print $3; exit}' Cargo.toml)"
  if [ -n "${GITHUB_REF:-}" ] && [[ "$GITHUB_REF" == refs/tags/v* ]]; then
    echo "${GITHUB_REF#refs/tags/v}"
  else
    echo "${cargo_ver}"
  fi
}

pkg_release() {
  local sha="${GITHUB_SHA:-$(git rev-parse --short=7 HEAD 2>/dev/null || echo local)}"
  sha="${sha:0:7}"
  if [ -n "${GITHUB_REF:-}" ] && [[ "$GITHUB_REF" == refs/tags/v* ]]; then
    echo "1.${DISTRO}"
  else
    echo "0.git${sha}.${DISTRO}"
  fi
}

install_build_deps
install_rustup
install_nfpm

export PKG_VERSION PKG_RELEASE PKG_ARCH
PKG_VERSION="$(pkg_version)"
PKG_RELEASE="$(pkg_release)"
if [ "$PKG_FORMAT" = rpm ]; then
  PKG_ARCH=x86_64
else
  PKG_ARCH=amd64
fi

echo "Building SpaceStorage ${PKG_VERSION}-${PKG_RELEASE} (${DISTRO}, ${PKG_FORMAT}, ${PKG_ARCH})"

cargo build --release -p spacestorage
cargo build --release -p spacestoraged --features clickhouse,ch-ui

mkdir -p dist
outfile="dist/spacestorage_${PKG_VERSION}-${PKG_RELEASE}_${PKG_ARCH}.${DISTRO}.${PKG_FORMAT}"
nfpm package --config packaging/nfpm.yaml --packager "$PKG_FORMAT" --target "$outfile"
ls -l "$outfile"
