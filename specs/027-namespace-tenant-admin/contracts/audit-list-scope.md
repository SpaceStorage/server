# Contract: Audit list scope

**Feature**: `027-namespace-tenant-admin` | Extends [`018` audit-list](../../018-admin-ui-modernization/contracts/audit-list.md)

The entry shape, order (`id` descending), page size (default 50, max 100), 256 KiB budget, and the absence of key bytes, token hex, and passwords stay as in `018`. This contract adds the namespace-grant filter `018` described and the implementation does not yet apply.

## Who may read

| Caller | `audit_list` and `GET /v1/ui/audit` |
| --- | --- |
| `CLUSTER_ADMIN` or admin-token bearer | All entries, including rows whose `namespace_id` is absent. Optional `namespace` filters to that name, as `018` already states |
| Namespace grant with `AUDIT_READ` | Rows whose `namespace_id` equals the bound namespace id only |
| Namespace grant without `AUDIT_READ` | **403** `forbidden`, no `entries` array |
| No session | **401** `session_invalid` |

The verb is the live role bit, not the login-time affordance cache.

## Request

`GET /v1/ui/audit?limit=&cursor=&namespace=`

`POST /v1/admin` op `audit_list` with the same three fields. CSRF rules for that post are unchanged.

| Field | Namespace grant with `AUDIT_READ` |
| --- | --- |
| `limit` | Default 50, max 100. Outside that range → `400` `limit_exceeded` |
| `cursor` | Omitted → first page of the authorized subset. An id that is in the subset → the following page of that subset. An id that is unknown or outside the subset → `400` `invalid_cursor` and `entries: []`. Those two cases are the same response |
| `namespace` | Omitted or equal to the bound name → authorized subset. Any other value → **403** `forbidden`, empty `details`, `entries` omitted. The log is not used to decide the status |

The `namespace` field is not a grant. Sending the bound name does not add verbs. Sending another name does not reveal whether that namespace exists.

## Success body

**200**, same keys as `018`:

```json
{
  "generated_at": "2026-12-12T12:00:00Z",
  "limit": 50,
  "next_cursor": null,
  "entries": [
    {
      "id": "018f2c6e-7b1a-7c3d-8e4f-1a2b3c4d5e6f",
      "principal": "acme-operator",
      "action": "console.write",
      "target": "orders",
      "time": null,
      "namespace": "acme"
    }
  ]
}
```

`namespace` on each entry is the bound name. It is not `null` for a row that passed the id filter. Rows with `namespace_id` absent (membership, join, key rotate, cluster reload) are not in `entries` for this grant. They remain visible to `CLUSTER_ADMIN`.

`next_cursor` is the last returned id when another authorized row exists, otherwise null. The next page does not skip into another tenant’s ids; those ids were removed before paging.

An empty authorized log is **200**, `entries: []`, `next_cursor: null`.

## Writes

This feature does not add an audit mutation, export, or retention control. Actions the namespace principal is allowed to perform (Browse mutations, allowed console config) are still appended by the existing `014` audit hook, with that principal id and the bound namespace id. The principal can read those rows back only when they hold `AUDIT_READ`.

## Filter cost

The filter is a predicate on the in-memory log: keep `namespace_id == bound`, then apply cursor and `limit`. It does not resolve every namespace in the registry and it does not load other tenants’ containers.
