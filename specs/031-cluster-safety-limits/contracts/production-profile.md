# Contract: Production profile, credentials, durable identity

**Feature**: `031-cluster-safety-limits` | **Satisfies**: FR-008–FR-015, SC-005–SC-007

## Configuration

```text
cluster {
  production_profile;                    # fail-closed tenant + TLS policy
  # commit_path_production is the 030 daemon seam (separate)
  allow_plaintext_internode_lab_override false;
  bootstrap_admin_login "admin";
  bootstrap_admin_password_verifier ...;  # SCRAM or documented bootstrap form
}
```

Harness: `NodePlan { production_profile: true, .. }` must call admin APIs to create tenant principals **before** Redis/S3/WebDAV auth assertions (FR-011).

## Fail-closed rules

| Rule | Behaviour |
| --- | --- |
| Lab logins | `demo`/`demo`, `cassandra`/`cassandra` MUST NOT authenticate when `production_profile` |
| Empty namespace | No provisioned tenant principal for namespace N → refuse session before data path |
| Bootstrap | Only `CLUSTER_ADMIN` from bootstrap; tenant principals via `POST /v1/...` (027 surfaces) |

## Cluster operations (new variants)

| `ClusterOp` | Effect |
| --- | --- |
| `UpsertPrincipal { record: PrincipalRecord }` | Insert/replace principal in `ClusterState.principals` |
| `DisablePrincipal { id }` | Refuse auth on all nodes after apply |
| `DeletePrincipal { id }` | Remove principal and cascade its access keys (`login` match) |
| `RevokeSession { token_hash, revoked_at_micros }` | Append revocation; survivors reject bearer/cookie on next request |
| `UpsertAccessKey { record: AccessKeyRecord }` | Insert or rotate a durable protocol access key |
| `RevokeAccessKey { access_key_id }` | Remove one key from the projection |
| `DeleteAccessKey { access_key_id }` | Delete one key from the projection |

Join secret unchanged (FR-031, CC-005).

## Admin HTTP

Existing login/logout (`/v1/auth/login`, `/v1/auth/logout`). Logout MUST commit `RevokeSession` when control plane is open.

Identity and key mutation routes (`POST /v1/principals`, `DELETE /v1/principals/{login}`, `POST /v1/access-keys`, rotate/revoke/delete under `/v1/access-keys/{id}`) require a resolved caller grant with `CLUSTER_ADMIN` for principal mutations per `014`/`007`, append leader-only, and return HTTP 409 `not_leader` on followers. Access-key list/create/rotate/revoke/delete are replication-backed and project to survivor processes after restart.

## One-namespace binding (CC-004)

Tenant principals carry exactly one `namespace_binding`. Redis, S3, WebDAV, Prometheus credential MUST match routed namespace.

## Process tests

| SC | Test name (planned) |
| --- | --- |
| SC-005 | `production_profile_provisions_redis_survivor_after_leader_kill` |
| SC-006 | `production_profile_s3_or_webdav_unprovisioned_namespace_refused` |
| SC-007 | `durable_identity_restart_logout_revocation` |