# Intent 24 — Production clients, packaging, and validate parity

**Proposed spec:** `035-production-clients-and-operations`

This intent is the stock-client and production-install slice of the original operations backlog. Operator runbooks, README inventory, and toolchain alignment move to intent 29 so client fixes can land without waiting for every recovery procedure.

## Problem

Packaged and example configs leave `production_profile` off, listeners plaintext, and lab logins available. Stock `psql` fails SCRAM with `invalid client-first` because libpq may send an empty `n=` username. A TLS PostgreSQL port expects TLS from the first byte, so `psql sslmode=require` fails SSL negotiation. `spacestorage validate` uses a first-binary handler list and offline fixtures, so it rejects shipped handlers such as `s3` and `mongodb` and accepts a mistyped `production_profil` key. Redis session write quorum defaults to `two` even when `query_defaults write_quorum ONE` is set, so a one-node example cannot write until the session overrides quorum. Docker lab joiners wipe identity on restart and MUST NOT be documented as a production restart path.

## Outcome

An operator can install a production-profile node from documented artifacts and connect with stock clients for every advertised protocol. Lab configs remain labeled lab-only. Production defaults fail closed. CLI validate matches daemon validation. Documented query defaults match the quorum a new session actually uses.

## In scope

- Production example config with `production_profile on` and TLS
- Packaging default that does not silently ship lab credentials
- PostgreSQL SCRAM compatibility with stock `psql`, including empty client-first username
- PostgreSQL TLS compatible with stock `sslmode=require` or an explicit documented non-support that README no longer contradicts
- CLI validate parity with daemon handler list, secret, transport, and unknown-key checks
- Production profile refuses plaintext tenant listeners unless an explicit documented lab override is set
- Redis and other protocol session defaults honor documented `query_defaults`
- Docker lab restart is not a production restart path

## Out of scope

- One-command multi-daemon orchestration
- LDAP/SSO
- Declaring PRODUCTION READY
- Operator runbooks, README protocol inventory, and toolchain docs (intent 29)
- Restore durability (intent 21)
- Node replace implementation (intent 27)
