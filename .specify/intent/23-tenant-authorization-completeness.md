# Intent 23 — Tenant authorization completeness

**Proposed spec:** `034-tenant-authorization-completeness`

This intent is the tenant-role slice of the original authorization backlog. Metrics scrape, secret-file mode, static admin retirement, syslog ingest, and durable audit move to intent 28 so ClickHouse tenant tables are not blocked on those items.

## Problem

Provisioning a production tenant principal does not create a tenancy role. ClickHouse table statements then fail `ACCESS_DENIED: principal <login> has no role`, while `SELECT 1` succeeds. The query engine skips role checks when no role exists. Operators can list roles but have no admin API to create or bind a custom role. Redis and PostgreSQL currently rely on the `014` implicit bound-tenant grant; a role fix MUST NOT break those grants.

## Outcome

A provisioned namespace-bound principal can perform the documented tenant data operations on every shipped protocol, including ClickHouse tables, without a hidden extra grant. Missing or disabled roles fail closed on every protocol that enforces roles. Operators can create, bind, and revoke custom roles. A READ-only role cannot write. Role state survives restart and is visible on a survivor.

## In scope

- Role grant as part of principal provisioning, or an explicit operator role API used by the same workflow
- Fail-closed missing-role behavior on ClickHouse and the shared query engine
- Preserve documented implicit bound-tenant grants on protocols that already honor them
- Process tests: provision → ClickHouse CREATE/INSERT/SELECT; foreign database refused; READ-only role cannot write
- Role create, bind, list, revoke; survival across restart and leader loss

## Out of scope

- LDAP/SSO
- Tenant mTLS
- UI polish
- `/metrics` authentication, admin token mode, static admin retirement, syslog ingest, durable audit (intent 28)
- Changing `031` lab credential refusals
