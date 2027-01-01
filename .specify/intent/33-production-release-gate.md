# Intent 33 — Production release gate

**Proposed spec:** `044-production-release-gate`

The continuous-integration slice has no dependency and should start first. The final sign-off comes after every feature a supported surface needs.

## Problem

Nothing decides that a build is fit for production. Each of `032`–`041` lists "Declaring PRODUCTION READY" as out of scope, and `docs/production-readiness.md` has no owner who can change its verdict.

1. **A release can ship untested.** The GitHub workflows build packages and publish releases. None runs a test.
2. **Every surface is advertised equally.** The README lists all handlers as one product, although their durability, clustering, and client evidence differ widely.
3. **Rolling upgrade is unproven.** `015` requires mixed N/N+1 versions. Existing tests cover the version-window rule, not a running cluster upgraded between two builds.
4. **No sustained-load evidence.** There is no soak test, and no recorded limits an operator can size from.
5. **Stock clients are not a gate.** Process tests use hand-written clients, which is how the `psql` login failure stayed hidden.
6. **No supply-chain or hostile-input checks.** There is no dependency vulnerability or license check and no continuous fuzzing of network parsers.
7. **Smaller audit findings have no owner.** Examples: log sinks that are parsed and never started, Kafka ingest without SASL, MongoDB updates that collect every match, a liveness endpoint that always returns success.

## Outcome

Every change is tested before merge and every release before publication. Each protocol and engine has a published support tier backed by named evidence. One repeatable gate produces a dated go or no-go for a specific build, and the release cannot be called production-ready without it.

## Support tiers

- **Supported**: passes every gate for its surface. Safe under the production profile.
- **Experimental**: ships, is labeled everywhere it is advertised, and is refused by the production profile unless the operator explicitly opts in to that surface.
- **Refused**: not offered.

Every surface starts as experimental and is promoted by evidence. This lets a first production release support a few surfaces without removing the others. The first candidate set is Redis, S3, and PostgreSQL document rows on three nodes; the full product uses the same gate later.

## In scope

- Required checks on every pull request and on every release tag, with a documented split between fast, full, and scheduled suites
- Support-tier inventory, production-profile enforcement, and matching README and docs
- Live rolling upgrade from the previous release to the candidate under client load, including the documented rollback limit
- Soak under mixed load with process kills, a network partition, and a slow or full disk, checking that no acknowledged write is lost
- A stock-client matrix for each supported surface over TLS with provisioned principals
- Recorded sizing limits using the method from intent 32
- Dependency vulnerability and license checks, release checksums and a bill of materials, and scheduled fuzzing of network parsers
- Starter alert rules and a dashboard for the signals an operator needs
- A register of every open audit finding, each closed or accepted by name with a reason
- The dated go/no-go record, and sole authority to change the verdict in `docs/production-readiness.md`

## Out of scope

- Implementing what `032`–`043` own. The gate verifies them
- Invoicing, one-command multi-node start, and UI polish
- Feature parity with the emulated databases
- External penetration test or certification; record whether one was done
