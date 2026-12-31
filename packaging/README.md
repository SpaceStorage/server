# Native packages

CI (`.github/workflows/packages.yml`) builds `spacestoraged` and `spacestorage` inside each target distro and wraps them with [nfpm](https://nfpm.goreleaser.com/):

| Distro | Image | Package |
|--------|--------|---------|
| CentOS Stream 9 | `quay.io/centos/centos:stream9` | RPM (el9-compatible) |
| CentOS Stream 10 | `quay.io/centos/centos:stream10` | RPM (el10-compatible) |
| Ubuntu 22.04 | `ubuntu:22.04` | DEB |
| Ubuntu 24.04 | `ubuntu:24.04` | DEB |
| Ubuntu 26.04 | `ubuntu:26.04` | DEB |
| Debian 13 (trixie) | `debian:trixie` | DEB |

Rocky Linux / AlmaLinux 9 and 10 can install the matching CentOS Stream RPM.

Locally:

```bash
docker run --rm -e DISTRO=ubuntu-24.04 -e PKG_FORMAT=deb \
  -e CARGO_HOME=/src/.cargo-home -v "$PWD:/src" -w /src \
  ubuntu:24.04 bash packaging/ci-build.sh
```

The unit `spacestoraged.service` is installed but not enabled. Create `/etc/spacestorage/master.key`, `admin.token`, and `join.secret` before `systemctl enable --now spacestoraged`.

The packaged `/etc/spacestorage/node.conf` is the lab `docs/examples/one-node.conf`: `production_profile` is off, listeners are plaintext, and lab tenant logins remain. A production node must set `cluster { production_profile on; }`, declare `tls` on internode, replication, and tenant listeners, and provision principals through admin HTTP.

## Automatic GitHub Release

`.github/workflows/release-please.yml` runs on every push to `main`. It uses [Release Please](https://github.com/googleapis/release-please) and conventional commits (`feat:`, `fix:`, `feat!:`) since the last tag:

1. Opens or updates a **Release PR** (changelog in `docs/releases.md`, version bump in `Cargo.toml`). Speckit `CHANGELOG.md` is left alone.
2. When you merge that PR, it creates tag `vX.Y.Z` and a GitHub Release whose notes are those commits.
3. The same workflow then calls `packages.yml` and uploads the `.deb` / `.rpm` files onto that release.

`GITHUB_TOKEN` cannot start a second workflow from a tag it just pushed, so packages are invoked with `workflow_call` instead of waiting for `push: tags`.

A manual `git tag -a vX.Y.Z && git push origin vX.Y.Z` still builds packages and opens a release with GitHub’s generated notes.

## Where to publish

**Do this first: GitHub Releases.** A tag `v*` already uploads every `.deb` / `.rpm` from CI. That is the canonical download for a GitHub-hosted OSS repo, needs no extra account, and matches Apache/MIT source distribution.

For `apt install` / `dnf install` (a real repository, not a file download), pick one of:

1. **[Packagecloud](https://packagecloud.io/)** — best default for this matrix. One OSS project can host both apt (Ubuntu + Debian) and yum/dnf (el9/el10) with a one-line install script. Free OSS tier; GitHub Action `packagecloud/action` uploads after the build. Cloudsmith is the paid/enterprise analogue.
2. **Self-hosted on object storage** (Cloudflare R2, S3, or GitHub Pages) with `aptly`/`reprepro` + `createrepo_c`. Full control, GPG signing you own, more glue in CI. Use this if you do not want a third-party repo SaaS.
3. **OpenSUSE [Open Build Service](https://build.opensuse.org/)** — OBS rebuilds from spec/dsc for many distros. Strong if you want distro-native rebuilds rather than shipping binaries you compiled in GitHub Actions.

Avoid as the primary Linux repo:

- **GitHub Packages** — no first-class apt/dnf registry.
- **crates.io** — this workspace is `publish = false`; it is not a library crate.
- **Launchpad PPA + Fedora COPR as the only channel** — they split Ubuntu vs RPM and do not cover Debian trixie or CentOS Stream in one place.

Recommended rollout: tags → GitHub Releases now; add Packagecloud (or R2 + aptly) when you want a stable `deb https://…` / `dnf config-manager` line in the install docs.
