# Intent 28 — Operator security hardening

**Proposed spec:** `039-operator-security-hardening`

Split from intent 23 so tenant-role work can land independently.

## Problem

Unauthenticated `GET /metrics` returns process metrics. Admin token and join secret files start the daemon at mode `0644`. The static admin file token remains valid after tenant principal disable, and operators have no explicit retirement procedure. Syslog ingest has no credential check and discards append errors. `metrics.audit_log` is parsed and unused by the daemon.

## Outcome

Production-profile metrics scrape requires a documented credential. Admin and join secret files are refused unless mode is `0600`. Static admin authority is rotatable and retirable without locking operators out of recovery. Syslog ingest authenticates or is refused unless an explicit documented ingest credential is configured; append failures are not silently dropped. Principal, access-key, and role mutations append a durable audit record readable after restart.

## In scope

- `/metrics` authentication or a documented, enforced scrape credential
- Admin token and join secret mode `0600`
- Static admin rotation and retirement procedure, including a recovery path
- Syslog ingest authentication and honest append failure
- Durable audit of principal, key, and role changes

## Out of scope

- LDAP/SSO
- Tenant mTLS
- ClickHouse role grant and custom-role administration (intent 23)
- Changing `031` lab credential refusals
