# Spec 031 execution log

Campaign: autonomous completion of `031-cluster-safety-limits`.
Do not commit. Spec stays Draft until every mandatory requirement is verified.
`docs/production-readiness.md` stays **NOT PRODUCTION READY**.

## Current repository state

- Workspace: `/Users/g.kashintsev/devel/myrepo/spacestorage/server`
- Spec status: Draft
- Uncommitted working tree
- Last completed full regression: `/tmp/ss-031/verify-gapclose.log` (before later ops-review fixes)
- In-flight verification of ops-review fixes: `/tmp/ss-031/limits-opsfix.log` and follow-on suites in shell 91902

## Completed work

- TLS tenant authentication process tests exist for PostgreSQL SCRAM, Cassandra SASL, MongoDB SCRAM, ClickHouse native, and ClickHouse HTTP. Layer under test is client-to-tenant-listener TLS. Internode TLS is also enabled and is not treated as a substitute.
- OpenSearch Bearer `session_token` rotates with access-key secret rotation.
- Replica apply, inventory, and read refuse a missing placement with `placement_generation_changed`.
- Coordinator generation fence maps missing placement to `u64::MAX`.
- Restore CREATE TABLE and INSERT now assert backend errors.
- Redis oversize reply is `-ERR protocol limit exceeded`.
- Cassandra live codec honors `protocols.cassandra.max_frame_bytes` and writes a CQL protocol error.
- ClickHouse HTTP idle is armed from connection start. ClickHouse native Hello and Query honor idle timeout and emit a native oversize exception.
- OpenSearch `max_body_bytes` is configurable and wired.
- Operator configuration page lists protocol limit keys.

## Tests executed and results

See `spec.md` verification status and `/tmp/ss-031/verify-gapclose.log`.

Gap-close counts (before later ops-review source edits):

- Default 031: credentials 20, limits 26, transport 6
- ClickHouse 031: credentials 22, limits 29, transport 8
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 8, five 8
- `commit_path_guard` 4
- Default conformance 566; complete-product 1966

TLS isolated runs:

- `/tmp/ss-031/tls-pg2.log`: `production_profile_tls_tenant_auth_pg_cassandra_mongodb` passed
- `/tmp/ss-031/tls-ch2.log`: `production_profile_tls_tenant_auth_clickhouse` passed

## Restore failure analysis

1. First Phase 15 failure (`/tmp/ss-031/verify-phase15.log`): `restore_acknowledged_values_onto_fresh_data_directory` asserted `postgres INSERT must ack` with empty tag `""` vs `INSERT 0 1`. The PostgreSQL test client returned Ok even when the backend sent `ErrorResponse`, so the empty tag hid the SQL error. Immediate rerun passed. This was a test-observability defect plus a possible backend error.
2. After the client surfaced backend errors, `/tmp/ss-031/restore-repro.log` failed `INSERT` with `XX000 placement_generation_changed`. Cause: `CREATE TABLE` committed, then `INSERT` raced follower placement projection. Replica apply now waits briefly for placement. CREATE TABLE and INSERT assert `error.is_none()`. Ten restore reruns passed after that wait. The original empty-tag failure and the later generation-changed failure are both retained.

## Open findings

Independent reviews `a5083c90` (security/correctness) and `4fb2b59b` (operations/resource-safety) inspected the tree before the latest residual fixes. Remaining items after source inspection on 2026-12-29 23:25:

1. Prometheus `idle_timeout` and `max_request_bytes` are modeled and documented, but `resolve.rs` ignores those directives and the handler still uses hardcoded `MAX_REQUEST_BYTES`.
2. MongoDB unbounded sorted `find` declines the page path and materializes the full result (`INV-006`).
3. Cassandra unpaged `SELECT` still retains every partition before projecting rows.
4. Cassandra handshake serve path still closes an oversize buffer without a CQL error.
5. MongoDB live OP_MSG read cap was raised to `max(max_query_text, max_value)` while `hello` still advertises `max_query_text` (`026` contract).
6. Process tests still miss Cassandra configured-cap refusal, ClickHouse native oversize, first-request idle, Hello idle, and Prometheus configured request cap.
7. Fresh independent reviews of the latest diff have not been run.
8. Full regression after remaining fixes has not been run.

MongoDB 1 MiB document/message caps are the closed `026` wire contract (`maxBsonObjectSize = min(max_value, max_query_text)`). Raising them is outside 031 unless 026 is reopened. Production effect: MongoDB cannot store a 16 MiB `015` value.

## Model routing

- Coverage assessment and independent review: Grok 4.7 high.
- Implementation: Composer.

## Residual fixes landed after 23:25

- Prometheus `idle_timeout` / `max_request_bytes` parse, validate, Default, and live handler wiring.
- MongoDB unbounded sorted find pages with a bounded heap and re-scan continuation; live find no longer falls back to full materialization.
- Cassandra unpaged SELECT streams partitions; handshake oversize writes a CQL protocol error.
- MongoDB OP_MSG read cap restored to `max_query_text` to match the `026` hello advertisement.
- ClickHouse native Hello stays incomplete until the four version fields arrive, so idle close can fire on a partial Hello.
- Process tests added for Cassandra configured cap, ClickHouse native oversize, ClickHouse HTTP first-request idle, ClickHouse native Hello idle, Prometheus configured cap, unbounded Mongo sort first page, and replica read after drop.

Isolated reruns after those fixes: Cassandra cap, Prometheus cap, Mongo find page, ClickHouse native oversize, ClickHouse HTTP first-request idle, ClickHouse native Hello idle, delayed apply/read after drop, TLS PG/CQL/Mongo, TLS ClickHouse, restore 2, mongodb_cursor 3. All passed.

## Coverage assessment (Grok 4.7 high, 2026-12-29)

TLS tenant matrix assertions are present for PostgreSQL, Cassandra, MongoDB, ClickHouse native, and ClickHouse HTTP. Client-to-tenant-listener TLS is distinct from internode TLS.

Default credentials 20 passed in the interrupted residual regression. That regression was stopped after coverage found remaining live-path gaps, so later suites from that run are not completion evidence.

## Composer implementation (2026-12-29)

Composer closed the two coverage gaps:
- OpenSearch post-decode and gzip/deflate expansion now honor configured `max_body_bytes` and return 413 `content_too_long`.
- MongoDB fallback `find` pages KV keys and continues with a live cursor.

Independent reruns:
- `opensearch_configured_body_cap_returns_413` passed (`/tmp/ss-031/os-cap-rerun.log`)
- `mongodb_fallback_find_first_page_bounded` passed (`/tmp/ss-031/mongo-fallback-rerun.log`)

## Residual regression, first attempt

`/tmp/ss-031/verify-residuals.log`:
- Default credentials 20, limits 30, transport 6 passed.
- ClickHouse credentials 22 passed.
- ClickHouse limits failed `mongodb_find_first_page_bounded`: RSS grew 3136 KiB against ceiling 3072 KiB. Full-set materialization on that fixture is 5120 KiB.
- Isolated ClickHouse reruns of that test passed 3/3. Full ClickHouse limits rerun passed 36/36 (`/tmp/ss-031/C031_LIM-rerun.log`).
- Later suites were not run after the first failure.

## Residual regression resume

After the RSS sampler change, `/tmp/ss-031/verify-residuals-resume.log` recorded:
- Default limits 30 passed
- ClickHouse limits 36 passed
- ClickHouse transport 8 passed
- Commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 9, five 8 passed

The resume script then failed because it invoked `commit_path_guard` on `spacestoraged`. That test lives in `spacestorage-conformance`. This was a verification-script error, not a product failure.

## Guard and conformance

`/tmp/ss-031/verify-residuals-tail.log`:
- `commit_path_guard` 4 passed
- Default conformance 566 passed, 0 failed, 256 binaries
- Complete-product conformance 1966 passed, 0 failed, 256 binaries

## Security/correctness review (Grok 4.7 high)

Open findings:
1. High: unbounded unsorted MongoDB `find` scans the full matching set, sums every match into `total_bytes`, and can refuse the first page with `limit_exceeded:result`.
2. Medium: Cassandra `SELECT ... LIMIT n` without CQL page size materializes every matching row before applying the limit.

TLS tenant matrix held for PostgreSQL, Cassandra, MongoDB, ClickHouse native, and ClickHouse HTTP. Spec 031 is not converged.

## Operations/resource-safety review (Grok 4.7 high)

Open findings:
1. High: PostgreSQL startup/auth idle timer resets on every byte (`handler-postgresql/src/serve.rs` around 375-377).
2. High: ClickHouse native Hello idle timer resets on every byte (`handler-clickhouse/src/native.rs` around 195-197).
3. Medium: Prometheus idle close has no process test, though a live probe closed the connection.

Spec 031 is not converged.

## Pagination review fixes

Composer stopped unbounded unsorted MongoDB `find` after one page and streams Cassandra `SELECT ... LIMIT` without protocol paging.

Independent reruns:
- `mongodb_unbounded_find_first_page_respects_max_result` passed
- `cassandra_select_limit_does_not_materialize_table` passed
- `mongodb_cursor` 3 passed

## Idle review fixes

Composer armed fixed idle deadlines for PostgreSQL startup/auth and ClickHouse native Hello, and added process tests for PostgreSQL startup dribble, ClickHouse Hello dribble, and Prometheus idle close.

Independent reruns:
- `postgresql_startup_dribble_closes_on_idle` passed
- `clickhouse_native_hello_dribble_closes_on_idle` passed
- `prometheus_idle_close_after_handshake` passed

## Final regression

`/tmp/ss-031/verify-final.log`:
- Default 031: credentials 20, limits 34, transport 6
- ClickHouse 031: credentials 22, limits 41, transport 8
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 9, five 8
- `commit_path_guard` 4
- Default conformance 566 passed / 256 binaries
- Complete-product conformance 1966 passed / 256 binaries

## Operations review of the latest diff

Claimed idle, OpenSearch, Prometheus, unbounded find, and Cassandra LIMIT fixes held on live probes.

Open finding:
- High: MongoDB `find` with `sort` and `skip>0` and no `limit` is refused as `not_supported:find_page_shape` because `skip + u64::MAX` overflows in `can_execute_find_page`.

## Security review of the previous diff

The security review found the earlier live-path fixes holding and no additional finding in its inspected scope. It did not re-run the full matrix.

## Sorted-skip find fix

Composer treats unbounded sorted find as a page window of `skip + batch_size`. Independent reruns:
- `mongodb_sorted_skip_find_without_limit_pages` passed
- `mongodb_find_first_page_bounded` passed

## Post-fix regression

`/tmp/ss-031/verify-final.log` after the sorted-skip find fix:
- Default 031: credentials 20, limits 35, transport 6
- ClickHouse 031: credentials 22, limits 42, transport 8
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 9, five 8
- `commit_path_guard` 4
- Default conformance 566 passed / 256 binaries
- Complete-product conformance 1966 passed / 256 binaries

## Operations review after sorted-skip fix

The previously refused sort+skip find now succeeds on the live listener. PostgreSQL and ClickHouse dribble idle holds.

Open finding:
- Medium: sorted find `getMore` rebuilds a top-K heap of `skip + batchSize` full documents, so a cursor walk can retain nearly the full matching set.

## Sorted-find RAM fix

`TopKEntry` now stores catalog keys only. The live sorted walk of 40 × 128 KiB documents passed the existing RSS ceiling.

## Security review after the RAM fix

Open finding:
- Medium: MongoDB `getMore` does not enforce `limits.max_result`. First-page `find` does.

## getMore max_result fix

Every live `getMore` path now checks `limits.max_result` and refuses with `limit_exceeded:result`. Independent rerun of `mongodb_getmore_respects_max_result` passed.

## Post-getMore regression

`/tmp/ss-031/verify-final.log` after the getMore `max_result` fix:
- Default 031: credentials 20, limits 36, transport 6
- ClickHouse 031: credentials 22, limits 43, transport 8
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 9
- First `operational_cluster_five` run failed `coordinated_rebalance_quorum_monotonic_through_phases` (`/tmp/ss-031/final-FIVE.log`). Immediate full-suite rerun passed 8/8 in 33.21s (`/tmp/ss-031/five-rerun.log`).
- Guard and conformance were not reached because `verify-final.sh` exited on the five-process failure.

Daemons rebuilt for review at 2026-12-30 02:40–02:41:
- `/tmp/ss-031/review-bin/spacestoraged`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse`

## Coverage assessment after getMore fix (Grok 4.7 high, `1bef108d`)

**NOT CONVERGED.** Spec stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY. This pass inspected the current tree only.

Confirmed coverage holes against current tests:
- `mongodb_sorted_skip_find_without_limit_pages` asserts the first batch and a live cursor, and does not walk `getMore`.
- Idle dribble process tests exist for PostgreSQL startup and ClickHouse native Hello. Other listeners have stall/idle-close tests, not dribble tests.
- Inventory-after-drop in `delayed_apply_after_drop_refuses_without_catalog_mutation` asserts `ok: false` and does not assert the error name.
- `spec.md` and `quickstart.md` still quote stale open items and suite counts.
- Post-getMore default/complete-product conformance is still running in `/tmp/ss-031/verify-final-tail.log`.

Claimed live-path fixes that the coverage pass found present in source with named process tests include TLS tenant auth, getMore `max_result`, MongoDB paging, Cassandra LIMIT streaming, OpenSearch/Prometheus caps, and INV-001 missing-placement refusal.

## Security/correctness review after getMore fix (Grok 4.7 high, `4c5cefe3`)

**NOT CONVERGED.** Live probes of the 2026-12-30 02:41 review copies found the claimed live-path fixes holding. No Critical, High, or Medium finding on the inspected live paths violated an explicit Spec 031 FR, INV, or SC.

Held on live probe: MongoDB `getMore` `max_result` on unsorted, sorted, and fallback-KV cursors; sorted skip without limit paging through `getMore`; sorted key-only top-K; unbounded unsorted find paging; Cassandra `SELECT LIMIT` streaming; TLS tenant auth matrix on PostgreSQL, Cassandra, MongoDB, ClickHouse native, and ClickHouse HTTP; missing/stale placement refusal on apply, inventory, and read; production refusal of lab defaults and disabled/absent principals.

Outside 031, with production-readiness effect: stock `psql` 14 SSLRequest against TLS-from-first-byte PostgreSQL; MongoDB 1 MiB 026 caps; MongoDB update/delete/aggregate full collect; unpaged Cassandra SELECT.

Default conformance after the getMore fix: 566 passed, 0 failed, 256 binaries (`/tmp/ss-031/final-CONF.log`). Complete-product conformance: 1966 passed, 0 failed, 256 binaries (`/tmp/ss-031/final-CONFCP.log`). Guard: 4 passed.

## Operations/resource-safety review after getMore fix (Grok 4.7 high, `9601550b`)

**NOT CONVERGED.** Live probes of the same 02:41 copies found the claimed resource-safety fixes holding. No Critical, High, or Medium finding on the inspected FR-021–FR-025 / FR-027 live paths.

Held on live probe: PostgreSQL startup and ClickHouse Hello/HTTP dribbles close on a 1s idle timeout; Prometheus idle and 4 KiB request cap; OpenSearch body/gzip/deflate 413; Cassandra 4 KiB frame cap and `SELECT LIMIT 10`; MongoDB find paging, sorted skip `getMore`, sorted skip-20 RSS 1344 KiB, and `getMore` `max_result`; idle close after handshake on shipped listeners; post-handshake dribbles on Cassandra, MongoDB, Redis, OpenSearch, S3, WebDAV, and Prometheus; Redis pubsub slow-subscriber disconnect.

## Composer coverage-hole implementation

Composer added:
- `mongodb_sorted_skip_find_without_limit_pages` now walks `getMore` to cursor close for absent limit and `limit: 0`.
- Inventory-after-drop asserts `placement_generation_changed`.
- Post-handshake idle dribble tests: Redis, PostgreSQL, S3, WebDAV, Cassandra, MongoDB, OpenSearch, Prometheus, ClickHouse HTTP, ClickHouse native.

Composer reported default limits 44, ClickHouse limits 53, and the drop-inventory case passing. Those Composer runs are not independent proof.

## Independent coverage-hole reruns

`/tmp/ss-031/ind-coverage-holes.log`:
- Default idle dribble filter: 8 passed
- `mongodb_sorted_skip_find_without_limit_pages`: 1 passed
- ClickHouse idle dribble filter: 10 passed
- `delayed_apply_after_drop_refuses_without_catalog_mutation`: 1 passed

## Full regression after coverage-hole tests

`/tmp/ss-031/verify-final.log` after the coverage-hole tests:
- Default 031: credentials 20, limits 44, transport 6 passed
- ClickHouse credentials failed `disable_principal_refuses_next_clickhouse_request` (`/tmp/ss-031/final-C031_CRED.log`)
- Panic: parameterized native query before disable returned `POCO_EXCEPTION` `not found`
- Later ClickHouse credentials reruns sometimes passed 22/22; isolated disable-test reruns also sometimes passed. A green rerun does not close the race.

## ClickHouse SELECT 1 race

`SELECT 1` is SYNTAX for chsql because `FROM` is required, so the live ClickHouse path falls through to legacy SQL. Legacy `SELECT` with no `FROM` scans implicit table `t`, creating uncommitted local `demo/t`. Production ClickHouse connections call `sync_from_cluster`, which drops persistent tables absent from committed cluster state. A scan of the dropped table returns `TypeError::NotFound` / `POCO_EXCEPTION` `not found`.

## Composer SELECT 1 fix

Composer routed FROM-less constant `SELECT` through chsql and the columnar engine, stopped the legacy path from scanning implicit table `t`, and added `production_profile_clickhouse_constant_select_survives_new_connections`. Composer reports are not independent proof.

## Independent SELECT 1 verification

Live source inspection found:
- `select_body` accepts FROM-less `SELECT`
- `bind_constant_select` binds constant projections
- lowering emits `Values` rather than a scan of `t`
- legacy FROM-less `SELECT` returns `NOT_IMPLEMENTED` instead of scanning `t`
- disable assertions in `disable_principal_refuses_next_clickhouse_request` remain

Independent reruns (`/tmp/ss-031/ind-ch-select1.log`):
- `production_profile_clickhouse_constant_select_survives_new_connections` passed
- `disable_principal_refuses_next_clickhouse_request` passed 8/8
- ClickHouse `operational_cluster_credentials` passed 23/23 in 65.53s

## Full regression after SELECT 1 fix

`/tmp/ss-031/verify-final.log`:
- Default 031: credentials 20, limits 44, transport 6 passed
- ClickHouse credentials 23 passed
- ClickHouse limits failed `cassandra_select_limit_does_not_materialize_table`
- Panic: coordinator RSS grew by 5376 KiB on a 40-key fixture; ceiling 4736 KiB; naive full-set ~5120 KiB
- Later suites were not run

The first failure is preserved in `/tmp/ss-031/final-C031_LIM-first-fail.log`. An immediate ClickHouse limits rerun passed 53/53 (`/tmp/ss-031/C031_LIM-rerun-after-cass.log`). Isolated default reruns passed 5/5 and isolated ClickHouse reruns passed 5/5. A later isolated ClickHouse loop failed 1/20 with RSS growth 5392 KiB (`/tmp/ss-031/cass-limit-rss-loop2.log`). The query still returned 10 rows. A green rerun does not close this. The 4736 KiB ceiling must not be raised.

## Composer Cassandra LIMIT RSS fix

Composer changed SSTable reads to index-only open plus `read_exact_at`, disabled SSTable readahead, and added warmup/settle plus repeated RSS asserts on the Cassandra LIMIT and paging process tests. Composer reports are not independent proof.

## Independent Cassandra LIMIT verification

Live source inspection found:
- `SSTable` no longer keeps a full-file `Vec`; partition bodies use `read_exact_at`
- pagination ceiling remains `page_kib * 2 + 2176` (4736 KiB on this fixture)
- LIMIT test still asserts 10 rows and no paging state

Independent reruns:
- `select_limit_streams_without_full_table_read` passed
- ClickHouse isolated `cassandra_select_limit_does_not_materialize_table` passed 20/20
- Default isolated LIMIT test passed
- ClickHouse `cassandra_paging_bounded` passed
- Live first `SELECT ... LIMIT 10` on 4 fresh daemons returned 10 rows and grew RSS by 2912–2928 KiB, under the 4736 KiB ceiling (`/tmp/ss-031/cass-first-read/`)

## Full regression after Cassandra LIMIT RSS fix

`/tmp/ss-031/verify-final.log` ended with `FINAL_DONE`. Per-suite logs:
- Default 031: credentials 20, limits 44, transport 6
- ClickHouse 031: credentials 23, limits 53, transport 8
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 9, five 8
- `commit_path_guard` 4
- Default conformance 566 passed / 0 failed / 256 binaries
- Complete-product conformance 1966 passed / 0 failed / 256 binaries

This green regression is not by itself a convergence decision. Spec 031 stays Draft.

## Independent confirmation of the post-Cassandra-LIMIT regression

Per-suite logs under `/tmp/ss-031/final-*.log` were summed independently of the wrapper exit code:

- Default 031: credentials 20, limits 44, transport 6; 0 failed
- ClickHouse 031: credentials 23, limits 53, transport 8; 0 failed
- Parents: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 2, safety 9, five 8; 0 failed
- `commit_path_guard` 4; 0 failed
- Default conformance 566 passed / 0 failed / 256 binaries
- Complete-product conformance 1966 passed / 0 failed / 256 binaries
- Named process tests present and passed in those logs: `production_profile_tls_tenant_auth_pg_cassandra_mongodb`, `production_profile_tls_tenant_auth_clickhouse`, `disable_principal_refuses_next_clickhouse_request`, `production_profile_clickhouse_constant_select_survives_new_connections`, `cassandra_select_limit_does_not_materialize_table`, `presigned_s3_refused_after_disable`, `webdav_digest_refused_after_disable`, `admin_session_refused_after_principal_disable`, `absent_principal_refused_on_survivor`

`spec.md` still lists stale blockers (MongoDB unbounded-sort materialization, Prometheus hardcoded `max_request_bytes`). `quickstart.md` still quotes credentials 22 with ClickHouse and limits 26/29. Those docs stay unreconciled until fresh reviews finish.

## Fresh coverage assessment (Grok 4.7 high, `19639fd4`)

Verdict: **NOT CONVERGED**. The assessor inspected source and tests and did not live-probe the review binaries. Independent source checks of the named gaps:

1. **Confirmed live-path defect — SSTable CRC loads the whole file.** `verify_sstable_crc` allocates `vec![0u8; body_len]` and reads the entire SSTable (`store.rs` 763–774). `SSTable::open` uses that path; `TableStore::open` calls `SSTable::open` for every existing `.sst` (`store.rs` 1052); engine boot reopens stores (`engine.rs` 616). Flush uses `open_after_flush`, which skips CRC, so the green LIMIT/paging RSS tests do not cover restart/open. Maps to INV-006, FR-024, SC-014, FR-027.
2. **Confirmed coverage hole — sorted MongoDB skip has no RSS proof.** `mongodb_sorted_skip_find_without_limit_pages` walks getMore on 8×32-byte documents and does not sample RSS (`operational_cluster_limits.rs` 1701–1778). `TopKEntry` currently stores keys and `doc_key` only. Maps to INV-006, FR-024, SC-014, FR-029.
3. **Confirmed coverage hole — skip getMore `max_result` untested.** Live `get_more` checks `max_result`; `mongodb_getmore_respects_max_result` covers unsorted, sorted, and KV find, not sorted skip. Maps to FR-027.
4. **Confirmed coverage hole — US7 `015` maxima.** `production_profile_payloads_at_015_maxima` succeeds for Redis, S3, and WebDAV only. US7 acceptance requires an at-limit `015` payload to succeed for each FR-021 family, including PostgreSQL and ClickHouse HTTP. Maps to US7, FR-021.
5. **Confirmed coverage hole — Cassandra/MongoDB handshake dribble.** Source arms a fixed idle deadline and resets it only after a complete Cassandra frame or MongoDB OP_MSG. Process tests cover post-handshake dribble, plus PostgreSQL startup and ClickHouse Hello handshake dribble. Cassandra STARTUP and MongoDB first-message dribbles have no process test. Maps to FR-027, FR-029.
6. Campaign gates remain open: T133 unchecked, security review still in flight.

Stale docs confirmed: `spec.md` still lists MongoDB unbounded-sort materialization and Prometheus hardcoded `max_request_bytes`; `quickstart.md` still quotes safety 8, credentials 20/22, limits 26/29.

WebDAV COPY/MOVE `list_keys_async(..., usize::MAX)` and S3 `DeleteBucket` `user_keys` stay classified against FR-027 without expanding INV-006. They are not closed.

Composer implementation waits until the in-flight security review finishes, so that review keeps a stable tree and the 05:39/05:40 binaries.

## Fresh operations review (Grok 4.7 high, `84472bc6`)

Verdict: **NOT CONVERGED**. Live probes used `/tmp/ss-031/review-bin/spacestoraged` sha256 `9847445b…` and `spacestoraged-clickhouse` sha256 `f77435c3…`. The 3072 KiB MongoDB ceiling and 4736 KiB Cassandra LIMIT ceiling were unchanged. The full matrix was not rerun.

**High — Cassandra `SELECT LIMIT 10` RSS after SSTable reopen exceeds 4736 KiB.** Maps to FR-024, INV-006, SC-014, FR-027. The review reproduced this on 1 of 3 restart cycles (5584 KiB). Query still returned 10 rows and no paging state.

Independent reproduction (`/tmp/ss-031/ind-cass-reopen/results.json`) on the same frozen binary:

- Same-process LIMIT RSS delta stayed 3472 KiB on 3/3 cycles, under 4736 KiB.
- After restart, boot RSS rose from ~60 MiB to ~112 MiB.
- First LIMIT after reopen returned 10 rows with no paging state, and RSS grew 1696, 5408, and 5648 KiB. Two of three cycles exceeded the unchanged 4736 KiB ceiling.

Source path remains `SSTable::open` → `verify_sstable_crc` full-file `Vec` allocation. This finding stays open.

Held live paths in that review included idle/dribble close, configured caps, MongoDB paging/`max_result`, Redis pubsub bound, S3 LIST, catalog/version-log/OpenSearch pages. Outside-031 residuals recorded: stock `psql` SCRAM empty username, MongoDB 1 MiB 026 caps, `mongosh` OP_QUERY refusal, unpaged Cassandra SELECT, `container_count_complete: false`, deferred `/metrics` auth.

The operations review reported that stopping its daemons also signaled the concurrent security-review ClickHouse TLS cluster under `/tmp/ss-031/review-sec-031/tls-ch/`.

## Fresh security review (Grok 4.7 high, `0859b6a2`)

Verdict: **NOT CONVERGED**. Live probes used the same frozen 05:39/05:40 review binaries. The review found no Critical, High, or Medium violation of an explicit Spec 031 FR, INV, or SC on the inspected auth, disable, TLS tenant-auth, placement-fence, and ClickHouse `SELECT 1` paths.

Independent source check: `authorize_constant_select` requires an authenticated principal bound to the addressed namespace and does not require `columnar_table` READ. Table statements still go through `authorize_columnar`. Spec 031 FR-009, FR-010, FR-017, and CC-004 do not require table READ for a FROM-less constant SELECT. The review recorded this as outside explicit 031 requirements. Production residual: a newly provisioned ClickHouse login can run `SELECT 1` and still get `ACCESS_DENIED` on table SELECT until a role is granted.

Outside-031 residuals recorded by that review: stock `psql` TLS-from-first-byte failure, `mongosh` OP_QUERY refusal, ClickHouse tenant principals with no tenancy role, MongoDB 1 MiB 026 caps, and `docs/production-readiness.md` still NOT PRODUCTION READY.

## Combined review verdict

Coverage `19639fd4`, security `0859b6a2`, and operations `84472bc6` all concluded **NOT CONVERGED**. The mandatory open live-path defect is Cassandra SSTable CRC full-file allocation and reopen LIMIT RSS over the unchanged 4736 KiB ceiling. Coverage holes remain for sorted-skip RSS, skip getMore `max_result`, US7 PostgreSQL/ClickHouse HTTP 015 maxima, and Cassandra/MongoDB handshake dribble.

Composer is implementing those fixes and process tests. Spec 031 stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

## Composer streaming CRC + coverage (2026-12-30)

- `verify_sstable_crc` in `handler-cassandra/src/store.rs` now CRCs SSTable bodies in 64 KiB `read_exact_at` chunks (`crc32_update`).
- Process tests added/extended in `operational_cluster_limits.rs`: `cassandra_select_limit_bounded_after_restart`, `mongodb_sorted_skip_find_without_limit_bounded_rss`, `cassandra_startup_dribble_closes_on_idle`, `mongodb_handshake_dribble_closes_on_idle`, `production_profile_clickhouse_http_payload_at_015_max_value`; extended `mongodb_getmore_respects_max_result` and `production_profile_payloads_at_015_maxima`.
- MongoDB handler: buffered `try_decode_buffered_op_msg` so partial OP_MSG dribbles idle-close instead of immediate `protocol_mismatch`.

## Independent verification of the Composer CRC/coverage pass

Source inspection: CRC is streamed in 64 KiB chunks; ceilings remain `page_kib * 2 + 2176` and `page_kib * 2 + 512`. Spec stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

Independent reruns:
- `cargo test -p spacestorage-handler-cassandra --offline --lib`: 121 passed, including `checksum_rejects_corruption` (`/tmp/ss-031/ind-crc-lib.log`)
- Default limits filter: 8 passed, including the new restart/dribble/skip/015 tests (`/tmp/ss-031/ind-crc-limits.log`)
- ClickHouse `production_profile_clickhouse_http_payload_at_015_max_value`: 1 passed (`/tmp/ss-031/ind-ch-015.log`)

The High reopen finding is **not closed**. `cassandra_select_limit_bounded_after_restart` warms up with a LIMIT after restart, then measures later repeats. Independent live probe of the rebuilt daemon (`/tmp/ss-031/ind-cass-reopen-after-crc-more/results.json`) measured the FIRST LIMIT after restart: 4 of 6 cycles grew 5632–5712 KiB, over the unchanged 4736 KiB ceiling. Diagnostic `/tmp/ss-031/ind-cass-reopen-diag`: first LIMIT after restart grew 5696 KiB; the next two LIMIT 10 queries grew 32 KiB and 0 KiB.

## Composer reopen LIMIT pass 2 (2026-12-30)

Composer changed SSTable readahead/nocache order, bounded `recover_from_catalog` apply, catalog overlay on `read_partition`, LIMIT `key_page = limit + 2`, and removed warmup from `cassandra_select_limit_bounded_after_restart`. Composer reported the restart RSS test still intermittent.

## Independent verification of reopen LIMIT pass 2

Rebuilt `target/debug/spacestoraged` sha256 `c878914806bc211ab3f78b083a10c623a9c519a1a52cc47e7ace930bcd8368b2` at 2026-12-30 06:41. Ceiling remains 4736 KiB.

- Process-test loop `/tmp/ss-031/ind-restart-limit-loop.log`: `cassandra_select_limit_bounded_after_restart` 3 pass / 5 fail. Failures grew 5696–5776 KiB.
- Live probe `/tmp/ss-031/ind-cass-reopen-after-crc2/results.json`: first LIMIT after restart 4/6 over ceiling (5712, 5760, 5712, 5712 KiB). Second LIMIT after a failing first LIMIT grew 0–32 KiB. All queries returned 10 rows.

Source still decodes every catalog row in `recover_from_catalog` via `Mutation::decode`, even when the SSTable already holds the key. The High finding stays open. Spec 031 stays Draft.

## Composer reopen LIMIT pass 3 (2026-12-30)

Composer dropped SSTable-backed catalog payloads on recover, added a `.sst.verified` sidecar, and reported 8/8 restart RSS passes.

## Independent verification of reopen LIMIT pass 3

Rebuilt `target/debug/spacestoraged` sha256 `ae461f58b5f82728ce19129f5b9f24262d3a1ed61530133a956d32e32f9ccf4e` at 2026-12-30 07:32. Ceiling remains 4736 KiB.

Held:
- `/tmp/ss-031/ind-restart-limit-loop3.log`: `cassandra_select_limit_bounded_after_restart` 8/8 PASS
- `/tmp/ss-031/ind-cass-reopen-after-crc3/results.json`: first LIMIT after restart 6/6 under ceiling, deltas 1824–1952 KiB; point read of flushed id=39 returned 1 row

New mandatory defects from the same live probe:
1. **Unflushed overwrite lost after restart.** Flush id=1 `old-value`, then INSERT id=1 `new-value` and id=2 `brand-new`. Before restart id=1 was `new-value`. After restart id=1 was `old-value`. id=2 survived. `recover_from_catalog` skips catalog keys already on an SSTable and `replace_rows` drops those payloads.
2. **Verified sidecar skips body CRC.** After flush, a middle-byte SSTable corruption still let the daemon become ready and serve `SELECT`; no checksum error. `checksum_rejects_corruption` still passes because `write_sstable` does not write the marker.

The RSS finding is closed on this binary. Durability and CRC reopen checks are not. Spec 031 stays Draft. Composer is fixing both defects without raising the ceiling.

## Independent verification of durability and CRC pass (2026-12-30 07:39)

Rebuilt `target/debug/spacestoraged` sha256 `95f20e939da3c51d923c7895b1a159fb6c6d12b7de5091a9499aa4d0aacd3814`. Ceiling remains 4736 KiB. Spec stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

- Cassandra lib: 122 passed, including `checksum_rejects_corruption` and `verified_marker_does_not_skip_body_crc_on_reopen` (`/tmp/ss-031/ind-cass-lib4.log`)
- `cassandra_select_limit_bounded_after_restart`: 8/8 PASS (`/tmp/ss-031/ind-restart-limit-loop4.log`)
- `cassandra_unflushed_overwrite_survives_restart`: PASS (`/tmp/ss-031/ind-unflushed-overwrite.log`)
- `cassandra_select_limit_does_not_materialize_table` and `cassandra_paging_bounded`: PASS (`/tmp/ss-031/ind-cass-companion4.log`)
- Live probe `/tmp/ss-031/ind-cass-reopen-after-crc4/results.json`: first LIMIT after restart 6/6 under ceiling, deltas 1792–1840 KiB
- Live unflushed overwrite: after restart id=1 stayed `new-value` and id=2 stayed `brand-new`; a second restart kept both (`/tmp/ss-031/ind-cass-double-restart/results.json`)
- Live CRC: middle-byte SSTable corruption made restart fail with `SSTable checksum mismatch`

These durability and CRC findings held on the 07:39 binary. The restart LIMIT RSS finding did not stay closed.

## Full regression after restart durability fixes

`/tmp/ss-031/verify-final.sh` stopped at `D031_LIM`. Wrapper `VERIFY_EXIT:1`. `D031_CRED` passed 20. Default limits: 48 passed, 1 failed. Failure preserved in `/tmp/ss-031/final-D031_LIM-restart-rss-fail.log` and `/tmp/ss-031/verify-final-restart-rss-fail.log`.

`cassandra_select_limit_bounded_after_restart` grew RSS **5696 KiB** (before 114720, after 120416); ceiling 4736 KiB. Later suites were not run.

Independent follow-up:
- Isolated restart test 8/8 PASS (`/tmp/ss-031/ind-restart-limit-loop5.log`)
- Full default limits rerun 49/49 PASS (`/tmp/ss-031/ind-D031_LIM-rerun.log`)
- Live probe of current binary sha256 `4f3283ac4564106f05e53afda5ec2465197d8cf97ae0a0977c3710ca085de3ec`: first LIMIT after restart deltas 3248, **5568**, 1952, 1824 KiB (`/tmp/ss-031/ind-cass-reopen-after-suite-fail/results.json`)

A green isolated or suite rerun does not close this intermittent full-fixture RSS growth. Ceiling stays 4736 KiB. Recovery still reads full SSTable partition bodies in `sstable_partition_write_ts_for_catalog_key` just to compare timestamps. Spec 031 stays Draft.

## Composer SSTable v2 timestamp pass (2026-12-30)

Composer stored `max_write_ts` in SSTable format v2, stopped recovery from decoding partition bodies for timestamps, and skipped SSTable reads when memtable max ts >= SSTable ts.

## Independent verification of SSTable v2 pass

Daemon sha256 `b5f199a98b9ba5d83382829a9f826c7fc13693e86d6f6c52c8560dc8cb5410cd`. Ceiling remains 4736 KiB.

Held:
- Cassandra lib 123 passed (`/tmp/ss-031/ind-cass-lib5.log`)
- restart LIMIT test 8/8 (`/tmp/ss-031/ind-restart-limit-loop6.log`)
- unflushed overwrite test passed
- default limits 49/49 (`/tmp/ss-031/ind-D031_LIM-v2.log`)
- live first LIMIT after restart 8/8 under ceiling, deltas 1760–1984 KiB (`/tmp/ss-031/ind-cass-reopen-after-v2/results.json`)
- CRC corruption still fails open; on-disk format version 2

New mandatory defect:
- Live probe `/tmp/ss-031/ind-cass-partial-raw`: after INSERT `(1, a-old, b-keep)` and flush, `UPDATE ... SET a = 'a-new'` made `SELECT id, a, b` return `[null, a-new, null]` **before restart**. `read_partition_merged` skips SSTable bodies when memtable max ts is newer, so untouched cells from the flushed partition disappear.

RSS restart finding looks closed on this binary. Partial UPDATE correctness is not. Spec 031 stays Draft. Composer is restoring cell-level SSTable merge without raising the ceiling.

## Independent verification of partial UPDATE merge fix

Daemon sha256 `269ab9f0c1f5d212747b9a3eae8cf5fbf6e8ac074503bce5f5733fb535774c63`. Ceiling remains 4736 KiB.

Partial UPDATE holds: after flush and `UPDATE SET a='a-new'`, `SELECT id, a, b` returned `a-new` and `b-keep` before and after restart. Process tests for partial update, unflushed overwrite, restart LIMIT, LIMIT materialize, and paging passed in `/tmp/ss-031/ind-partial-limits.log`. Cassandra lib 124 passed.

Restart LIMIT RSS is open again:
- `/tmp/ss-031/ind-restart-limit-loop7.log`: 5 pass, 3 fail; failures grew 5616–5648 KiB
- Immediate live re-probe `/tmp/ss-031/ind-cass-reopen-after-merge/results.json`: 6/6 over ceiling, deltas 5632–5680 KiB, still 10 rows

Spec 031 stays Draft. Composer is fixing the restart LIMIT RSS spike without skipping SSTable cell merge and without raising the ceiling.

## Independent flushed restart LIMIT diagnosis (2026-12-30)

Frozen daemon sha256 `269ab9f0c1f5d212747b9a3eae8cf5fbf6e8ac074503bce5f5733fb535774c63`. Ceiling remains 4736 KiB. Probe scripts and results: `/tmp/ss-031/ind-rss-cause/`.

Without an explicit flush, the fixture left 32 partitions on one 4,199,001-byte SSTable. First `SELECT ... LIMIT 10` after restart grew 1760 KiB. That window is not the process-test fixture.

After admin flush, both SSTables were present (32 + 8 partitions, 5,248,789 bytes). First LIMIT 10 after restart, no warmup:
- 8 cycles: 2 over ceiling. Failures grew 5712 and 5632 KiB. Passes grew 1744–1872 KiB. Every cycle still returned 10 rows.
- First `LIMIT 1`: 448 KiB. First `LIMIT 10` projecting only `id`: 880 KiB. Ten point reads: 912 KiB.
- First `LIMIT 40`: 5616 KiB.

The failing LIMIT 10 delta matches a full-fixture load, not a 10-row page. The defect remains intermittent on this binary. A later green isolated run does not close it.

Composer has started a cache-release edit in `SSTable::get`. That edit is unverified.

## Independent verification of mmap / overlay pass (2026-12-30)

Independently rebuilt daemon sha256 `4149ffb50e9a7908d4dff34ba63887b5445393ae00498811eecf468d66b474d3`. Ceiling remains 4736 KiB. Results: `/tmp/ss-031/ind-mmap-verify/results.json`.

Held:
- Partial `UPDATE SET a='a-new'` after flush kept `b-keep` before and after restart.
- Unflushed overwrite `id=1` stayed `new-value` and new `id=2` stayed `brand-new` after restart.
- Middle-byte SSTable corruption refused restart with `SSTable checksum mismatch`.
- First LIMIT 10 after flush+restart: 8/8 under 4736 KiB. Deltas 1792, 2000, 4288, 4512, 4544, 4544, 4576, 4576. Empty boot RSS 61136 KiB; fixture restart boot RSS ~118144–118608 KiB.

Not closed:
- Live partial `INSERT INTO limits.partial_rows (id, a) VALUES (2, 'a2-new')` after flush of `(2, 'a2', 'b2')` returned `b=null` before and after restart. The previous always-merge daemon `269ab9f0c1f5d212747b9a3eae8cf5fbf6e8ac074503bce5f5733fb535774c63` kept `b=b2` on the same sequence (`/tmp/ss-031/ind-mmap-verify/insert-baseline`). `INSERT` writes only specified columns and does not set `cell_overlay`, so `read_partition_merged` skips the SSTable and drops untouched cells.
- First LIMIT 10 RSS is still often 4.3–4.6 MiB, just under the unchanged ceiling. That is not accepted as a closed INV-006 page until the INSERT regression is fixed and the restart window is re-probed.

Spec 031 stays Draft. Composer is restoring partial INSERT cell merge without raising the ceiling.

## Independent verification of partial INSERT fix (2026-12-30)

Independently rebuilt daemon sha256 `cb4ee14696091d38403e65523699c4b9c92b79a07ed5c8276fcdf3e74cb3b808`. Ceiling remains 4736 KiB. Results: `/tmp/ss-031/ind-insert-verify/results.json`.

Held:
- Partial `INSERT (id, a)` after flush of `(2, a2, b2)` kept `b=b2` before and after restart.
- Partial `UPDATE SET a='a-new'` kept `b-keep` before and after restart.
- Unflushed overwrite survived restart.
- SSTable corruption refused restart with checksum mismatch.
- First LIMIT 10 after flush+restart: 8/8 under 4736 KiB. Deltas 4480–4544 KiB. No warmup.
- Cassandra lib 126 passed (`/tmp/ss-031/ind-insert-lib.log`).
- Process tests passed: partial insert, partial update, unflushed overwrite, LIMIT materialize, paging (`/tmp/ss-031/ind-insert-proc-*.log`).
- `cassandra_select_limit_bounded_after_restart` 8/8 (`/tmp/ss-031/ind-insert-restart-loop.log`).

LIMIT 10 RSS is consistently about 4.5 MiB, under the unchanged ceiling. Spec 031 stays Draft pending the full regression and fresh reviews.

## Full regression after partial INSERT fix

`/tmp/ss-031/verify-final.sh` stopped at RESTORE. Wrapper `VERIFY_EXIT:1`. Failure preserved in `/tmp/ss-031/final-RESTORE-first-fail.log` and `/tmp/ss-031/verify-final-restore-fail.log`.

Passed before the stop: default credentials 20, limits 51, transport 6; ClickHouse credentials 23, limits 61, transport 8; parent commit 45, data 3, raft 2, cli 3, drain 5, definitions 4. Named passes included `cassandra_partial_insert_keeps_flushed_columns_after_restart`, `cassandra_partial_update_keeps_flushed_columns_after_restart`, `cassandra_select_limit_bounded_after_restart`, `production_profile_tls_tenant_auth_pg_cassandra_mongodb`, and `production_profile_tls_tenant_auth_clickhouse`.

RESTORE failed `restore_acknowledged_values_onto_fresh_data_directory`: `restored postgres row missing: SELECT 0`. Redis restore had already passed. Immediate rerun `/tmp/ss-031/restore-rerun1.log` failed the same assertion. Later suites were not run.

Independent live probe on daemon sha256 `13e2ae1b6bdfde2e4c322de7fea97ccc44b137b4b12777ce2d12ac53d042f113`:
- Source `INSERT` of `demo.t` row `pg-row` was readable.
- First in-place restart still returned `pg-row`.
- Second in-place restart returned `SELECT 0`.
- Copying the data directory onto a fresh path also returned `SELECT 0`.
- After the failed reads, WAL and `versions.jsonl` still contained `{"id":"1","v":"pg-row"}`, and boot logs still said `storage restore complete records=1 applied=1`.

This is a reproducible restore defect, not a dismissed flake. Spec 031 stays Draft. Composer is fixing PostgreSQL row restore without weakening the restore test.

## Independent verification of PostgreSQL restore fix (2026-12-30)

Independently rebuilt daemon sha256 `1b4808bd2bff9675ddb596b63243a24ba80b93acd5f1f9926ea588a558db3197`. Results: `/tmp/ss-031/ind-restore-verify/results.json`.

Held:
- `CREATE TABLE demo.t` now persists definition name `t` in namespace `demo`, container id `6f0fc3b7-1203-52d6-af77-a109f884d619` (`container_id_for("demo","t")`). The previous mis-parse id was `demo/demo` = `1e95bc30-fc09-55e8-a669-6bbd6d09ac86`.
- Version-log payload decodes to `{"id":"1","v":"pg-row"}` under that same container id.
- Live SELECT returned `pg-row` on the source, after first restart, after second restart, and after copying the data directory to a fresh path.
- `operational_cluster_restore` passed 3/3, including `restore_acknowledged_values_onto_fresh_data_directory` and `postgresql_qualified_table_row_survives_two_restarts` (`/tmp/ss-031/ind-restore-suite.log`).
- Cassandra partial INSERT and partial UPDATE process tests still passed.

The original restore assertion was not weakened. Spec 031 stays Draft pending the full regression and fresh reviews.

## Full regression after PostgreSQL restore fix

`/tmp/ss-031/verify-final.sh` stopped at GUARD. Wrapper `VERIFY_EXIT:1`. Failure preserved in `/tmp/ss-031/final-GUARD-first-fail.log` and `/tmp/ss-031/verify-final-guard-fail.log`.

Passed before the stop: default credentials 20, limits 51, transport 6; ClickHouse credentials 23, limits 61, transport 8; parent commit 45, data 3, raft 2, cli 3, drain 5, definitions 4; restore 3; safety 9; five-process 8. Restore included `restore_acknowledged_values_onto_fresh_data_directory` and `postgresql_qualified_table_row_survives_two_restarts`.

GUARD failed `converted_handlers_do_not_reintroduce_synchronous_catalog_writes`:
`crates/handler-cassandra/src/engine.rs:467: synchronous replace_rows without RowMaterialization`.
Independent rerun `/tmp/ss-031/guard-rerun1.log` failed the same scan. The guard scans converted handler roots for the token `replace_rows(` and the allowlist is empty. Conformance and complete-product suites were not run.

Spec 031 stays Draft. Composer is removing the converted-handler `replace_rows` call without weakening `commit_path_guard`.

## Independent verification of commit_path_guard fix (2026-12-30)

Source inspection: `crates/handler-cassandra/src/engine.rs` no longer contains `replace_rows(`. `recover_from_catalog` returns Cassandra catalog trims. `crates/node/src/lib.rs` `open_cassandra_engine` applies those trims with `RowMaterialization::Hydration`. `commit_path_guard.rs` still scans converted handler roots for `replace_rows(` and the allowlist is empty.

`cargo build -p spacestoraged` and `cargo test -p spacestoraged` currently emit different daemon binaries because test feature unification differs. Process tests spawn `CARGO_BIN_EXE_spacestoraged`, so live probes used the cargo-test binary.

Cargo-test daemon sha256 `d33f38ef331e0ec657deffbbf18996994b58cf6ee86b184cf330b661f13ca0fe`. Cargo-build daemon sha256 `72650c421add0f3cc3d272ad29a079d346912d43436925ac513df2516282672f`. Both live probes kept PostgreSQL `demo.t` / `pg-row` across two restarts and a fresh data-directory copy, and kept Cassandra partial INSERT `a=a2-new` / `b=b2` across the same restarts. Results: `/tmp/ss-031/ind-guard-testbin/results.json` and `/tmp/ss-031/ind-guard2/results.json`.

Independent reruns:
- `commit_path_guard` 4/4 (`/tmp/ss-031/ind-guard-rerun3.log`)
- `operational_cluster_restore` 3/3, including `restore_acknowledged_values_onto_fresh_data_directory` and `postgresql_qualified_table_row_survives_two_restarts` (`/tmp/ss-031/ind-guard-restore3.log`)
- `cassandra_partial_insert_keeps_flushed_columns_after_restart` and `cassandra_partial_update_keeps_flushed_columns_after_restart` passed

The original guard scan and restore assertions were not weakened. Spec 031 stays Draft pending the full regression and fresh reviews.

## Full regression after commit_path_guard fix

`/tmp/ss-031/verify-final.sh` stopped at CONF. Wrapper `VERIFY_EXIT:1`. The outer shell exit code was 0 because the command was `verify-final.sh; echo VERIFY_EXIT:$?`. Failure preserved in `/tmp/ss-031/final-CONF-first-fail.log` and `/tmp/ss-031/verify-final-conf-fail.log`.

Passed before the stop: default credentials 20, limits 51, transport 6; ClickHouse credentials 23, limits 61, transport 8; parent commit 45, data 3, raft 2, cli 3, drain 5, definitions 4; restore 3; safety 9; five-process 8; guard 4. Named passes included `cassandra_partial_insert_keeps_flushed_columns_after_restart`, `cassandra_partial_update_keeps_flushed_columns_after_restart`, `cassandra_select_limit_bounded_after_restart`, `restore_acknowledged_values_onto_fresh_data_directory`, `postgresql_qualified_table_row_survives_two_restarts`, `production_profile_tls_tenant_auth_pg_cassandra_mongodb`, and `production_profile_tls_tenant_auth_clickhouse`.

CONF failed `mongodb_limits` `named_caps`: `reply arrived within the deadline: Elapsed(())` at `crates/conformance/tests/support/mongodb_live.rs:365`. Isolated reruns failed 5/5 (`/tmp/ss-031/ind-named-caps-loop.log`). This is reproducible, not a dismissed flake.

Cause: `try_decode_buffered_op_msg` waits until the full declared frame arrives even when the 16-byte header already declares `message_length > max_query_text`. `read_op_msg` still refuses immediately after the header. The live serve loop uses the buffered decoder. `named_caps` writes only the header with declared length 9000 against `max_query_text` 8192 and waits 1s. Default idle timeout is 5 minutes, so no reply arrives.

Live probe of cargo-test daemon sha256 `d33f38ef331e0ec657deffbbf18996994b58cf6ee86b184cf330b661f13ca0fe`: hello advertised `maxMessageSizeBytes` 1048576; a header-only OP_MSG declaring 2000000 bytes produced no reply in 1.50s (`/tmp/ss-031/ind-mongo-oversize/results.json`). Maps to FR-027 and the `026` named-cap contract that a declared oversize message is refused before any section is decoded.

CONFCP was not run. Spec 031 stays Draft. Composer is restoring immediate MongoDB oversize refusal on the buffered live path without raising limits or weakening `named_caps`.

## Independent verification of MongoDB declared-oversize refusal (2026-12-30)

Source inspection: `try_decode_buffered_op_msg` now returns `Oversize` as soon as the 16-byte header declares `message_length > max_query_text`, for both OP_MSG and legacy opcodes. The live serve loop still maps that error to `limit_exceeded:query_text`. `named_caps` still waits 1s and still asserts that errmsg. `DEFAULT_MAX_QUERY_TEXT` remains 1 MiB.

Independently rebuilt cargo-test daemon sha256 `4e10cd76ef74c93cce6d9b1b94526f672005862aa0a4a3c3c9746ecda57b0813`.

Held:
- handler-mongodb lib 50 passed, including `buffered_op_msg_oversize_refuses_after_header_only` and `buffered_legacy_oversize_refuses_after_header_only` (`/tmp/ss-031/ind-mongo-oversize-lib.log`)
- `mongodb_limits` 2/2 (`/tmp/ss-031/ind-mongo-oversize-conf.log`)
- `named_caps` 5/5 (`/tmp/ss-031/ind-mongo-oversize-named-loop.log`)
- Live probe: hello advertised `maxMessageSizeBytes` 1048576; header-only OP_MSG declaring 2000000 bytes replied in 0.00017s with `limit_exceeded:query_text` (`/tmp/ss-031/ind-mongo-oversize-fix/results.json`)

The original 1s deadline and query_text assertion were not weakened. Spec 031 stays Draft pending the full regression and fresh reviews.

## Full regression after MongoDB declared-oversize fix

`/tmp/ss-031/verify-final.sh` finished with `FINAL_DONE` and `VERIFY_EXIT:0`. Counts were taken from per-suite logs, not the wrapper exit code.

- Default 031: credentials 20, limits 51, transport 6; 0 failed
- ClickHouse 031: credentials 23, limits 61, transport 8; 0 failed
- Parent: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8; 0 failed
- `commit_path_guard` 4; 0 failed
- Default conformance 566 passed / 0 failed / 256 binaries
- Complete-product conformance 1966 passed / 0 failed / 256 binaries, including `os_regression_fence` 3 and `named_caps`

Named passes included `cassandra_partial_insert_keeps_flushed_columns_after_restart`, `cassandra_partial_update_keeps_flushed_columns_after_restart`, `cassandra_select_limit_bounded_after_restart`, `cassandra_select_limit_does_not_materialize_table`, `cassandra_unflushed_overwrite_survives_restart`, `mongodb_find_first_page_bounded`, `mongodb_getmore_respects_max_result`, `restore_acknowledged_values_onto_fresh_data_directory`, `postgresql_qualified_table_row_survives_two_restarts`, `production_profile_tls_tenant_auth_pg_cassandra_mongodb`, `production_profile_tls_tenant_auth_clickhouse`, `named_caps`, and `converted_handlers_do_not_reintroduce_synchronous_catalog_writes`.

The first `named_caps` failure remains preserved in `/tmp/ss-031/final-CONF-first-fail.log`. This green matrix is not a convergence decision. Spec 031 stays Draft. Fresh Grok 4.7 high coverage, security, and operations reviews are next, against frozen cargo-test daemons `/tmp/ss-031/review-bin/spacestoraged` sha256 `4e10cd76ef74c93cce6d9b1b94526f672005862aa0a4a3c3c9746ecda57b0813` and `/tmp/ss-031/review-bin/spacestoraged-clickhouse` sha256 `4b143b961467993746fcc2cf9a63d94b45c5e77545d4bdddb8c5f4dee86a2590`.

## Grok 4.7 high coverage assessment (2026-12-30)

Coverage report: `/tmp/ss-031/reviews/coverage.md`. Verdict **NOT CONVERGED**. Frozen daemons unchanged after probes.

Reported mandatory gaps:
- Cassandra first `LIMIT 10` after flush+restart: 1 of 16 cycles grew 5552 KiB against the unchanged 4736 KiB ceiling, still returning 10 rows. Results: `/tmp/ss-031/coverage-031/results.json`.
- FR-027 pagination honesty: S3 `DeleteBucket` still walks `catalog.keys`; WebDAV COPY/MOVE and lock listing still call `list_keys_async(..., usize::MAX)`. Source inspection confirms those walks. INV-006 is not expanded.
- T133 remains unchecked.

This coverage pass is not independent reproduction. Security and operations reviews are still running. Spec 031 stays Draft.

## Fresh Grok 4.7 high reviews (2026-12-30)

Reports: `/tmp/ss-031/reviews/coverage.md`, `/tmp/ss-031/reviews/security.md`, `/tmp/ss-031/reviews/operations.md`. All three concluded **NOT CONVERGED**. Frozen daemons unchanged.

Security: no Critical/High/Medium violation reproduced on inspected production-profile auth, disable, TLS tenant-auth, placement fence, and rotation paths. TLS matrix layer was client-to-tenant-listener TLS.

Operations: required live-path resource probes held on that reviewer's run, including MongoDB header-declared oversize refusal, MongoDB first-page RSS 864 KiB against 3072 KiB, and Cassandra first LIMIT after restart 16/16 under 4736 KiB.

Coverage: reported Cassandra first LIMIT after restart 1 of 16 cycles grew 5552 KiB against 4736 KiB, and FR-027 full-key walks on S3 DeleteBucket and WebDAV COPY/MOVE/lock listing.

## Independent follow-up of the coverage RSS report

The coverage 5552 KiB cycle ran at 03:25:06–03:25:08 while the operations reviewer concurrently restarted another Cassandra RSS daemon (`ops-probe/cass-rss/restart-4.log` at 03:25:05.857 and `restart-5.log` at 03:25:07.833). That coverage cycle also booted at 124384 KiB versus the usual ~118400 KiB.

Independent isolated reproduction on frozen daemon `4e10cd76ef74c93cce6d9b1b94526f672005862aa0a4a3c3c9746ecda57b0813`:
- 16/16 first LIMIT 10 after flush+restart under 4736 KiB, max delta 4576 KiB, no warmup (`/tmp/ss-031/ind-rss-repro/results.json`)
- Concurrent two-daemon 4+4 cycles: max 4560 KiB, 0 over ceiling (`/tmp/ss-031/ind-rss-repro-concurrent/`)
- Coverage `cass_rss_cycle` rerun in isolation: 8/8 under ceiling, max 4560 KiB (`/tmp/ss-031/ind-rss-repro/coverage-script-isolated.json`)

The 5552 KiB / 124384 KiB boot sample was not independently reproduced. A green rerun does not close an intermittent RSS finding, so the reopen RSS window stays open until it is either reproduced in isolation or shown to be a measurement artifact. The 4736 KiB ceiling stays unchanged.

Source inspection confirms FR-027 pagination honesty remains open: `user_keys_local` calls `catalog.keys`, and WebDAV COPY/MOVE/lock listing call `list_keys_async(..., usize::MAX)`. Composer is paging those live paths without expanding INV-006 and without raising limits.

## Independent verification of FR-027 S3/WebDAV pagination (2026-12-30)

Source: `DeleteBucket` emptiness uses `list_keys_page_from_catalog(..., 1)`. WebDAV COPY/MOVE walks `list_keys_page*` in 256-key pages. Lock listing pages the lock container. `list_keys_async` is no longer called from WebDAV. `user_keys_local` still clones `catalog.keys` for multipart upload listing.

Independently rebuilt cargo-test daemon sha256 `8ad02a38901957154ac05745b736a5d0bfda76724d2f2b6a130670fa4365465d`.

Held:
- `s3_delete_bucket_nonempty_check_is_pagination_honest` passed (`/tmp/ss-031/ind-fr027-s3-del.log`)
- `webdav_copy_collection_walk_is_pagination_honest` passed (`/tmp/ss-031/ind-fr027-webdav-copy.log`)
- `webdav_lock_listing_is_pagination_honest` passed in 658.59s (`/tmp/ss-031/ind-fr027-webdav-lock.log`)
- `s3_list_first_page_bounded` and `webdav_propfind_listing_is_bounded` passed
- Live DeleteBucket on 6000 keys returned 409 `BucketNotEmpty` with RSS delta 64 KiB against the 2192 KiB list ceiling; empty bucket delete returned 204 (`/tmp/ss-031/ind-fr027/results.json`)
- Live COPY of members 0, 255, 256, and 511 created the destination objects across the 256-key page boundary

The COPY process test copies one `walk/` member beside 6000 unrelated `bulk/` keys, so it does not measure a large collection COPY. Live COPY of 6000 collection members returned 201 and grew RSS 49520 KiB; that growth includes object copy work, not only key listing. COPY still accumulates member keys in `plan`. Cassandra reopen RSS remains open. Spec 031 stays Draft pending the full regression.

## Full regression after FR-027 pagination fixes

`/tmp/ss-031/verify-final.sh` finished with `FINAL_DONE` and `VERIFY_EXIT:0`. Counts were taken from per-suite logs, not the wrapper exit code.

- Default 031: credentials 20, limits 54, transport 6; 0 failed
- ClickHouse 031: credentials 23, limits 64, transport 8; 0 failed
- Parent: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8; 0 failed
- `commit_path_guard` 4; 0 failed
- Default conformance 566 passed / 0 failed / 256 binaries
- Complete-product conformance 1966 passed / 0 failed / 256 binaries, including `os_regression_fence` 3 and `named_caps`

Named passes included the three new FR-027 tests, Cassandra restart LIMIT, restore, TLS tenant auth, and the commit-path guard. Default limits rose from 51 to 54 and ClickHouse limits from 61 to 64.

This green matrix is not a convergence decision. Spec 031 stays Draft. Fresh Grok 4.7 high reviews are next, against frozen cargo-test daemons `/tmp/ss-031/review-bin/spacestoraged` sha256 `8ad02a38901957154ac05745b736a5d0bfda76724d2f2b6a130670fa4365465d` and `/tmp/ss-031/review-bin/spacestoraged-clickhouse` sha256 `b774859eba4e70fcc069b1e2dd5e606a369e8dcd8aa8a3aeee770ba6612975c7`.

## Grok 4.7 high security re-review after FR-027 paging

Report: `/tmp/ss-031/reviews/security-after-fr027.md`. Verdict **NOT CONVERGED**. Frozen daemons unchanged. TLS tenant-auth matrix held on client-to-tenant-listener TLS.

Open Medium finding F-1: authenticated clients can list, read, copy, and write hidden `.webdav_locks`. Maps to 031 FR-026/FR-027 and parent 022 FR-025/FR-066. Not an anonymous bypass.

Independent reproduction on frozen daemon `8ad02a38901957154ac05745b736a5d0bfda76724d2f2b6a130670fa4365465d` (`/tmp/ss-031/ind-hidden-locks/results.json`):
- `PROPFIND /` omitted `.webdav_locks`
- S3 ListBuckets returned `x--2e7765626461765f6c6f636b73`
- `PROPFIND /.webdav_locks` returned 207 and the lock token
- S3 LIST `/.webdav_locks` returned 200 and the lock token
- WebDAV GET of the lock object returned 200 and the lock record
- `COPY /.webdav_locks` returned 201
- `PUT /.webdav_locks/injected` returned 201
- Unauthenticated `PROPFIND /.webdav_locks` returned 401

Source: `is_hidden_container` is applied on namespace-root PROPFIND only. S3 ListBuckets filters only `__` prefixes.

## Grok 4.7 high coverage re-review after FR-027 paging

Report: `/tmp/ss-031/reviews/coverage-after-fr027.md`. Verdict **NOT CONVERGED**. Frozen daemons unchanged.

Open FR-027 pagination residuals in current source:
- WebDAV COPY/MOVE pages the catalog walk, then still accumulates every member key in `plan: Vec<CopyItem>` before copying.
- WebDAV `active_locks` pages the lock container, then still retains every non-expired `LockRecord`.
- S3 DeleteBucket object emptiness uses one catalog page, but upload emptiness still clones `__s3_uploads` keys through `user_keys` / `catalog.keys`.

This coverage pass stayed under the unchanged 4736 KiB Cassandra restart LIMIT ceiling on 8/8 cycles. A green probe does not close the intermittent reopen RSS window. Spec/quickstart/plan text remains stale. T133 remains unchecked.

## Grok 4.7 high operations re-review after FR-027 paging

Report: `/tmp/ss-031/reviews/operations-after-fr027.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged:
- `/tmp/ss-031/review-bin/spacestoraged` `8ad02a38901957154ac05745b736a5d0bfda76724d2f2b6a130670fa4365465d`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` `b774859eba4e70fcc069b1e2dd5e606a369e8dcd8aa8a3aeee770ba6612975c7`

Required live probes held: DeleteBucket 409 with RSS delta 64 KiB, COPY across the 256-key page, lock discovery after noise keys, MongoDB header oversize and getMore `max_result`, Cassandra restart LIMIT 16/16 under 4736 KiB (max 1968 KiB, concurrent review daemons noted), partial UPDATE/INSERT, PostgreSQL restore, idle dribbles, Pub/Sub slow-subscriber disconnect.

The operations review recorded, and did not close, the same source residuals coverage found: COPY/MOVE `plan` accumulation, DeleteBucket upload-key clone through `user_keys`, and remaining `list_keys` / `user_keys` callers. Those residuals stay open. Operations did not reclassify them out of FR-027.

## Combined review decision after FR-027 paging

Coverage, security, and operations reviews all concluded **NOT CONVERGED**. Spec 031 stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

Open mandatory items for Composer:
1. Medium F-1: authenticated client listing and direct access to hidden `.webdav_locks`. Independently reproduced. Maps to 031 FR-026/FR-027 and parent 022 FR-025/FR-066.
2. FR-027: WebDAV COPY/MOVE still materializes every collection member key in `plan`.
3. FR-027: WebDAV `active_locks` still retains every non-expired lock record. The current lock listing process test writes undecodable noise through client PUT to `.webdav_locks`, so it cannot prove bounded retention of real lock records and will break once client writes to the hidden store are refused.
4. FR-027: S3 DeleteBucket upload emptiness still clones `__s3_uploads` keys through `catalog.keys`.

Cassandra reopen RSS stays an intermittent window: this operations pass was 16/16 under ceiling, and a green probe is not proof.

## Composer hidden-container and FR-027 pagination pass

Composer reported the four gaps closed. That report is not proof. Independent inspection and reruns used rebuilt cargo-test daemon sha256 `2974a268528cfb6e0a97eafe8a208ecbaf1dc58c3056b7076998ba17b05cc4a2`.

Held on independent rerun:
- `hidden_webdav_locks_container_not_client_visible` passed (`/tmp/ss-031/ind-hidden-fix/hidden-test.log`)
- `s3_delete_bucket_nonempty_check_is_pagination_honest` passed
- `s3_delete_bucket_multipart_upload_check_is_pagination_honest` passed
- `webdav_copy_collection_walk_is_pagination_honest` passed
- `webdav_copy_collection_own_members_are_pagination_honest` passed
- `commit_path_guard` 4 passed
- `dialect_webdav_locks` 6 passed

Live probe `/tmp/ss-031/ind-hidden-fix/results.json`:
- ListBuckets omitted `.webdav_locks` and `x--2e7765626461765f6c6f636b73`
- Direct S3 LIST/GET/PUT/multipart and WebDAV PROPFIND/GET/PUT/COPY of the hidden store returned 404
- Unauthenticated PROPFIND of the hidden store returned 401
- LOCK, lockdiscovery, and UNLOCK on `/demo/locked` still worked
- COPY of 300 members returned 201 and members 0, 255, 256, and 299 were present
- After restart, DeleteBucket of a bucket whose only remainder was a persisted multipart upload returned 409 `BucketNotEmpty`

Open F-1 residual, independently reproduced: S3 `PUT /demo/stolen-raw` with `x-amz-copy-source: /.webdav_locks/urn:uuid:70c53d68-ca9f-43ab-b784-ca91323690ef` returned 200, and GET of the destination returned the lock record. The HTTP COPYOBJECT path refuses a hidden destination bucket and does not refuse a hidden copy source. `copy_object_async` reads the source through internal GETOBJECT.

Independent rerun of `webdav_lock_listing_is_pagination_honest` passed in 1237.59s (`/tmp/ss-031/ind-hidden-fix/lock-listing.log`). Spec 031 stays Draft.

## Independent verification of hidden copy-source refusal

Composer reported the COPYOBJECT hole closed. That report is not proof. Independent rebuild produced cargo-test daemon sha256 `b916e980e0a37ce42483fef63c3e9534b219ff98c4cb6094b88e910a0675de77`.

Held:
- `hidden_webdav_locks_container_not_client_visible` passed (`/tmp/ss-031/ind-hidden-copy/hidden-test.log`)
- `commit_path_guard` 4 passed
- `dialect_webdav_locks` 6 passed
- Live probe `/tmp/ss-031/ind-hidden-copy/results.json`: copy from `.webdav_locks/<token>` and from `x--2e7765626461765f6c6f636b73/<token>` returned 404 `NoSuchBucket`; destination GET returned 404 and did not contain the lock record. The earlier leak, where that copy returned 200 and GET returned the lock record, was not reproducible.
- Ordinary S3 copy of a user object still returned 200. LOCK, lockdiscovery, and UNLOCK still worked. Unauthenticated PROPFIND of the hidden store still returned 401.

Full Spec 031 regression is next. Spec 031 stays Draft.

## Full regression after hidden-container and pagination fixes

`/tmp/ss-031/verify-final.sh` stopped at `FAILED:CONF`. The wrapper shell exit was 0 because the command ended with `echo VERIFY_EXIT:$?`; `VERIFY_EXIT` was 1. Suites before conformance passed with 0 failed: default credentials 20, limits 57, transport 6; ClickHouse credentials 23, limits 67, transport 8; parent commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8; `commit_path_guard` 4.

Default limits rose from 54 to 57 and ClickHouse limits from 64 to 67 because of the new pagination and hidden-container tests.

Conformance failed in `dialect_webdav_copy_move::partial_multi_resource_copy_returns_207_with_per_resource_status`: COPY of `/cpr/src/` onto `/cpr/dst/` with destination member `b` locked returned **423** instead of **207**. Failure preserved in `/tmp/ss-031/verify-final-conf-copy-207-fail.log` and `/tmp/ss-031/final-CONF-copy-207-fail.log`. Independent rerun reproduced the same assertion (`/tmp/ss-031/ind-copy-207.log`).

Source: `copy_move_inner` records a successful member only after `any_fail` is already set, and a single recorded 423 is returned as a bare 423. Parent 022 requires `207 Multi-Status` with per-resource status for a partially failing multi-resource COPY/MOVE. Spec 031 FR-026 requires that parent behavior to remain. Complete-product conformance was not run.

## Independent verification of partial COPY 207 restore

Composer reported the 207 regression closed. That report is not proof. Source now records every successful member status, so a mixed collection COPY has more than one result and returns 207. The page walk still copies one 256-key page at a time and does not rebuild a full pre-copy plan.

Independent reruns:
- `dialect_webdav_copy_move` 7 passed, including `partial_multi_resource_copy_returns_207_with_per_resource_status` (`/tmp/ss-031/ind-copy-207-verify/copy-move.log`)
- `hidden_webdav_locks_container_not_client_visible` passed
- `webdav_copy_collection_walk_is_pagination_honest` passed
- `commit_path_guard` 4 passed
- `dialect_webdav_locks` 6 passed

The earlier 423-instead-of-207 failure was not reproducible after this change. Full Spec 031 regression is being rerun because the tree changed after the previous matrix. Spec 031 stays Draft.

## Full regression after COPY 207 restore

`/tmp/ss-031/verify-final.sh` finished with `FINAL_DONE` and `VERIFY_EXIT:0`. Counts were taken from per-suite logs, not the wrapper exit code.

- Default 031: credentials 20, limits 57, transport 6; 0 failed
- ClickHouse 031: credentials 23, limits 67, transport 8; 0 failed
- Parent: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8; 0 failed
- `commit_path_guard` 4; 0 failed
- Default conformance 566 passed / 0 failed
- Complete-product conformance 1966 passed / 0 failed, including `named_caps` and `os_regression_fence`

Named passes included `hidden_webdav_locks_container_not_client_visible`, `cassandra_select_limit_bounded_after_restart`, and the FR-027 pagination tests. The earlier COPY 207 failure did not recur.

This green matrix is not a convergence decision. Spec 031 stays Draft. Fresh Grok 4.7 high reviews are next, against frozen cargo-test daemons:
- `/tmp/ss-031/review-bin/spacestoraged` sha256 `f3cb11fa1c7b7b3d05bbebd06db0d40244c77bdf3e66722064b575bf0c1e0e68`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` sha256 `7b1fecf52dcb1fedae2f4ce2497b45e2bbc9d2e684c50e5d32a631a0972a3413`

## Grok 4.7 high reviews after COPY 207 restore

Frozen daemons unchanged:
- `/tmp/ss-031/review-bin/spacestoraged` `f3cb11fa1c7b7b3d05bbebd06db0d40244c77bdf3e66722064b575bf0c1e0e68`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` `7b1fecf52dcb1fedae2f4ce2497b45e2bbc9d2e684c50e5d32a631a0972a3413`

Operations report `/tmp/ss-031/reviews/operations-after-copy207.md`: **NOT CONVERGED**. Required live probes held, including partial COPY 207, hidden copy-source refusal, and Cassandra restart LIMIT 16/16 under 4736 KiB. A green RSS pass does not close the intermittent reopen window.

Security report `/tmp/ss-031/reviews/security-after-copy207.md`: **NOT CONVERGED**. No open Critical, High, or Medium finding reproduced. TLS tenant auth held on client-to-tenant-listener TLS. Hidden `.webdav_locks` listing, direct access, and copy-source reads were refused.

Coverage report `/tmp/ss-031/reviews/coverage-after-copy207.md`: **NOT CONVERGED**.

Independently reproduced on frozen daemon `f3cb11fa…` (`/tmp/ss-031/ind-coverage-copy207/`):
- WebDAV `idle_timeout 1s`, MOVE of 300 members closed at 1.060 s with no status. Destination `m0000` existed; source `m0299` still returned 200; destination `m0299` returned 404.
- WebDAV `idle_timeout 3m` closed an incomplete request at 120.002 s, the default 2 m, not 3 minutes.
- `GET /mpulist?uploads&max-uploads=2` returned 200 with 12 `<Upload>` elements and no `IsTruncated`.

These map to FR-022, FR-026, and FR-027. Spec/quickstart text remains stale. Spec 031 stays Draft.

## Independent verification of idle and ListMultipartUploads fixes

Composer reported the three gaps closed. That report is not proof. Independent rebuild produced cargo-test daemon sha256 `a6ae6638640d3472a926b59f699c102719d72f4d24dab5ef8c00f8c03ee31906`.

Held:
- `protocol_idle_timeout_minute_units_resolve` passed
- `webdav_collection_move_survives_idle_timeout_while_in_progress` passed
- `webdav_idle_timeout_minute_units_close_before_two_minute_default` passed in 78.77 s
- `webdav_idle_timeout_seconds_still_close_on_time` passed
- `s3_list_multipart_uploads_honors_max_uploads` passed
- Live MOVE of 300 members with `idle_timeout 1s` returned 201 in 5.16 s and moved `m0299`
- Live `GET ?uploads&max-uploads=2` returned 2 uploads, `IsTruncated=true`, and a next marker

Still open:
- WebDAV `read_body` has no idle timeout. After PUT headers with `Content-Length: 10` and no body, `idle_timeout 1s` left the connection open for 3.00 s (`/tmp/ss-031/ind-idle-mpu/live.json`). The previous request-wide timeout also closed stalled bodies. FR-022 requires idle close.
- `list_multipart_uploads_async` still calls `merged_multipart_uploads_async`, which collects every upload before paging the response. `max-uploads` now limits the reply, but the live path still materializes the full upload set.

## Independent verification of stalled-body idle and bounded ListMultipartUploads

Composer reported both remaining gaps closed. That report is not proof. Independent rebuild produced cargo-test daemon sha256 `9a0b6847ed4167714e2b48033551f4f3493adca800ccbaf14f7f0fa3d747e9f6`.

Held:
- `webdav_put_stalled_body_closes_on_idle` passed
- `webdav_collection_move_survives_idle_timeout_while_in_progress` passed
- `s3_list_multipart_uploads_honors_max_uploads` passed
- `s3_list_multipart_uploads_first_page_bounded_memory` passed
- `hidden_webdav_locks_container_not_client_visible` passed
- `dialect_webdav_copy_move` 7 passed
- `commit_path_guard` 4 passed
- Live stalled PUT body with `idle_timeout 1s` closed at 1.100 s
- Live MOVE of 300 members with `idle_timeout 1s` returned 201 in 5.15 s
- Live `max-uploads=2` returned 2 uploads and `IsTruncated=true`

Source: WebDAV body reads use per-read idle timeout. ListMultipartUploads keeps a heap of `max-uploads + 1` and pages `__s3_uploads` instead of collecting the full upload set.

Full Spec 031 regression is next. Spec 031 stays Draft.

## Full regression after idle and ListMultipartUploads fixes

`/tmp/ss-031/verify-final.sh` finished with `FINAL_DONE` and `VERIFY_EXIT:0`. Counts were taken from per-suite logs, not the wrapper exit code. The previous green log was preserved at `/tmp/ss-031/verify-final-pre-stall-mpu.log`.

- Default 031: credentials 20, limits 64, transport 6; 0 failed
- ClickHouse 031: credentials 23, limits 74, transport 8; 0 failed
- Parent: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8; 0 failed
- `commit_path_guard` 4; 0 failed
- Default conformance 566 passed / 0 failed
- Complete-product conformance 1966 passed / 0 failed, including `named_caps` and `os_regression_fence`

Default limits rose from 57 to 64 and ClickHouse limits from 67 to 74 because of the new idle and ListMultipartUploads tests.

Named passes included `hidden_webdav_locks_container_not_client_visible`, `cassandra_select_limit_bounded_after_restart`, `webdav_put_stalled_body_closes_on_idle`, `webdav_collection_move_survives_idle_timeout_while_in_progress`, `webdav_idle_timeout_minute_units_close_before_two_minute_default`, `s3_list_multipart_uploads_honors_max_uploads`, `s3_list_multipart_uploads_first_page_bounded_memory`, and `partial_multi_resource_copy_returns_207_with_per_resource_status`. TLS tenant-auth process tests passed: `production_profile_tls_tenant_auth_pg_cassandra_mongodb` on default and ClickHouse transport, and `production_profile_tls_tenant_auth_clickhouse` on ClickHouse transport.

This green matrix is not a convergence decision. Spec 031 stays Draft. Fresh Grok 4.7 high reviews are next, against frozen cargo-test daemons:
- `/tmp/ss-031/review-bin/spacestoraged` sha256 `9a0b6847ed4167714e2b48033551f4f3493adca800ccbaf14f7f0fa3d747e9f6`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` sha256 `03994dba76918acedc6e04fc6e5253688e09f52ae81e5f7a11c1cd1d4c6876ad`

The previous post-COPY-207 review binaries were preserved under `/tmp/ss-031/review-bin-copy207/`.

## Grok 4.7 high security review after idle and ListMultipartUploads fixes

Report: `/tmp/ss-031/reviews/security-after-stall-mpu.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged:
- `/tmp/ss-031/review-bin/spacestoraged` `9a0b6847ed4167714e2b48033551f4f3493adca800ccbaf14f7f0fa3d747e9f6`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` `03994dba76918acedc6e04fc6e5253688e09f52ae81e5f7a11c1cd1d4c6876ad`

The first probe pass recorded three FAIL cases on S3 GET of the hidden lock object. Independent inspection of `/tmp/ss-031/reviews/security-probe-stall-mpu/results.json` found those three responses were HTTP 404 `NoSuchBucket`. The leak flag matched the client-requested token in the error `Resource` path. The bodies contained no lock-record fields. Follow-up `/tmp/ss-031/reviews/security-probe-stall-mpu/followup-results.json` recorded `record_leak: false` on the same three GET shapes, with LOCK discovery 207 and guarded PUT 423 still working. Source still refuses hidden client buckets and copy sources in `crates/handler-s3/src/dispatch.rs` and `handler.rs`. Converted-handler `replace_rows(` remains absent.

No Critical, High, or Medium security finding was reproduced. Coverage and operations reviews are still running. Spec 031 stays Draft.

## Grok 4.7 high coverage assessment after idle and ListMultipartUploads fixes

Report: `/tmp/ss-031/reviews/coverage-after-stall-mpu.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged.

Previous idle, minute-unit, stalled-body, first-page `max-uploads`, hidden-container, COPY 207, and FR-027 pagination findings held closed on this frozen pair. Cassandra restart LIMIT stayed under 4736 KiB on 8/8 cycles. A green RSS pass does not close the intermittent reopen window.

New mandatory gap, independently reproduced on frozen daemon `9a0b6847…` (`/tmp/ss-031/ind-mpu-marker/results.json`):
- `GET /mpumark?uploads&max-uploads=2` returned `k00`/`k01` with `NextKeyMarker=k02`.
- Walking the returned markers missed `k02`, `k05`, `k08`, and `k11` on 2/2 boots.
- Using the last returned page-1 upload (`k01`/`mpu-2`) as the exclusive marker returned `k02`/`k03`.

Source: `collect_multipart_upload_page` and `collect_multipart_upload_page_async` pop the first unread upload as the next marker, while `multipart_upload_after_marker` is exclusive. The process test `s3_list_multipart_uploads_honors_max_uploads` and unit test `list_multipart_uploads_pages_with_truncation` do not walk the full upload set. Maps to FR-027. Spec 031 stays Draft. Composer is assigned to emit the last returned upload as the exclusive continuation marker and add a full-walk regression, without weakening existing assertions or raising limits.

## Grok 4.7 high operations review after idle and ListMultipartUploads fixes

Report: `/tmp/ss-031/reviews/operations-after-stall-mpu.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged.

Required live probes held for WebDAV idle close, stalled PUT body, in-progress MOVE, `idle_timeout 3m`, first-page ListMultipartUploads `max-uploads`, hidden-container refusal, partial COPY 207, COPY/MOVE across 256-key pages, DeleteBucket 409, lock listing, Cassandra partial UPDATE/INSERT, PostgreSQL restore, idle dribbles, MongoDB `max_result`, and Redis pubsub slow-subscriber disconnect. Cassandra restart LIMIT stayed under 4736 KiB on 8/8 cycles, max delta 2016 KiB. A green RSS pass does not close the intermittent reopen window.

High F1 matches the independently reproduced coverage gap: walking ListMultipartUploads continuation missed `obj/02` and `obj/05` (`/tmp/ss-031/reviews/ops-probe-stall-mpu/results.json`). Maps to FR-027 without expanding INV-006.

## Combined review decision after idle and ListMultipartUploads fixes

Security, coverage, and operations reviews all concluded **NOT CONVERGED**. Spec 031 stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

Open mandatory item: ListMultipartUploads continuation skips the upload named by `NextKeyMarker`. Independently reproduced. Composer is implementing the exclusive last-returned marker and a full-walk regression. The parent will inspect and live-probe that change; a Composer report is not proof.

## Independent verification of ListMultipartUploads continuation marker

Composer reported the continuation skip closed. That report is not proof. Independent inspection found both collectors now pop the lookahead row and emit `NextKeyMarker` / `NextUploadIdMarker` from the last upload returned on the truncated page. Existing `max-uploads=2` and `IsTruncated` assertions were not weakened. The process and unit tests now walk every upload.

Independent cargo-test daemon sha256 `c183eaf50867dbd5c2db5f1a7b75a50ac71c7c3edd94f4ca5ade06a25ebec3ea`.

Held:
- `list_multipart_uploads_pages_with_truncation` passed (`/tmp/ss-031/ind-mpu-marker-fix/unit.log`)
- `s3_list_multipart_uploads_honors_max_uploads` and `s3_list_multipart_uploads_first_page_bounded_memory` passed (`/tmp/ss-031/ind-mpu-marker-fix/process.log`)
- Live walk of 12 uploads `k00`…`k11` with `max-uploads=2` returned every key on 2/2 boots. Page 1 next marker is now `k01`. Page 2 returned `k02`/`k03`. The earlier skip of `k02`/`k05`/`k08`/`k11` was not reproducible (`/tmp/ss-031/ind-mpu-marker-fix/results.json`).
- Live walk of five uploads on key `shared` plus `aaa` and `zzz` returned every `(key, upload_id)` with no duplicates (`/tmp/ss-031/ind-mpu-marker-fix/samekey-results.json`).

Full Spec 031 regression is next. Spec 031 stays Draft.

## Full regression after ListMultipartUploads continuation fix

`/tmp/ss-031/verify-final.sh` stopped at `FAILED:C031_LIM`. The wrapper shell exit was 0 because the command ended with `echo VERIFY_EXIT:$?`; `VERIFY_EXIT` was 1. Suites before ClickHouse limits passed with 0 failed: default credentials 20, limits 64, transport 6; ClickHouse credentials 23. Default limits included `mongodb_find_first_page_bounded` and `s3_list_multipart_uploads_honors_max_uploads`. Later suites were not run.

ClickHouse `operational_cluster_limits` failed with 73 passed and 1 failed on `mongodb_find_first_page_bounded`. Coordinator RSS grew 3648 KiB, from 92176 to 95824, against the unchanged 3072 KiB ceiling. The panic does not name which of the four RSS windows failed. Failure preserved in `/tmp/ss-031/verify-final-c031-lim-mongo-rss-fail.log` and `/tmp/ss-031/final-C031_LIM-mongo-rss-fail.log`.

Independent investigation on ClickHouse cargo-test daemon sha256 `6822e8c7423064ffc2056c846d5130b3c5138cd805e1bed23d552678ee3e1c45`:
- Isolated `mongodb_find_first_page_bounded` passed 8/8 (`/tmp/ss-031/ind-mongo-rss-c031/run-*.log`)
- Live probe of the four test windows on 8 fresh boots stayed under 3072 KiB. Max deltas: unsorted 1056, sorted limit 1040, unbounded sorted first page 1984, unbounded sorted walk 1504 (`/tmp/ss-031/ind-mongo-rss-c031/results.json`)

A green isolated or live rerun does not close the suite failure. The 3072 KiB ceiling was not raised. Spec 031 stays Draft.

## ClickHouse limits suite rerun after MongoDB first-page RSS failure

`cargo test -p spacestoraged --offline --features clickhouse --test operational_cluster_limits -- --test-threads=1` passed 74/74 in 2141.24s (`/tmp/ss-031/ind-mongo-rss-c031/C031_LIM-rerun.log`). `mongodb_find_first_page_bounded`, `s3_list_multipart_uploads_honors_max_uploads`, and `cassandra_select_limit_bounded_after_restart` passed. The rerun used the same ClickHouse cargo-test daemon sha256 `6822e8c7423064ffc2056c846d5130b3c5138cd805e1bed23d552678ee3e1c45`.

A green suite rerun does not close the first 3648 KiB failure. The 3072 KiB ceiling was not raised. The cause of the first failure is still open: isolated 8/8, live 8/8, and this suite rerun did not reproduce 3648 KiB. Spec 031 stays Draft.

## Independent diagnosis of MongoDB unbounded sorted first-page RSS

The ClickHouse suite rerun passed 74/74 and isolated `mongodb_find_first_page_bounded` passed 20/20. Those green reruns do not close the first 3648 KiB failure.

Live first-read probes, no warmup, ceiling unchanged at 3072 KiB:
- ClickHouse cargo-test daemon `6822e8c7…`: cold `find` with `sort {_id:-1}` and `batchSize 10` grew 3152, 3264, 3152, and 3280 KiB on 4/16 cycles. Typical passing first reads were 2976–3024 KiB. Second and third reads on the same daemon grew 0–32 KiB. Evidence: `/tmp/ss-031/ind-mongo-rss-c031/unbounded-sorted-first.json`.
- Default cargo-test daemon `c183eaf5…`: the same cold first read grew 3168 KiB on 2/8 cycles. Typical passing first reads were 2880–2912 KiB. Evidence: `/tmp/ss-031/ind-mongo-rss-c031/default-unbounded-sorted-first.json`.

Every probe still returned 10 rows and a live cursor. Source: `sorted_find_page` walks every match through `DocumentScanner::next_matching`, which `catalog.get`s and decodes the full document, including the 128 KiB value, before extracting sort keys. `TopKEntry` keeps only keys, but the first scan still faults and retains well beyond one page. The process test often passes because earlier RSS windows warm the daemon before the unbounded sorted window. Maps to INV-006, FR-024, FR-027, and SC-014. The 3072 KiB ceiling was not raised.

Composer is assigned to keep the sorted scan from retaining full payloads for non-returned rows, add a cold first-read regression with no warmup, and leave the 3072 KiB ceiling unchanged.

## Independent verification of MongoDB sparse sorted-scan RSS fix

Composer reported the cold sorted-scan RSS gap closed. That report is not proof. Source now sparse-decodes only filter/sort/TTL paths during `sorted_find_page`, and the returned page still reloads full documents. The new process test `mongodb_find_unbounded_sorted_cold_first_page_bounded` measures the first unbounded sorted page with no warmup and keeps the 3072 KiB ceiling.

Independent default cargo-test daemon sha256 `829784af5e3c36462cf4a8402e05e5d31452c66e14a2add50d9334345a773b0e`:
- `sparse_document_from_raw_omits_unreferenced_payload` passed
- `mongodb_find_first_page_bounded` and `mongodb_find_unbounded_sorted_cold_first_page_bounded` passed
- Cold first-read live probe 16/16 under 3072 KiB, max 3008 KiB (`/tmp/ss-031/ind-mongo-sorted-rss-fix/default-cold-clean.json`)
- Returned page still carried full 128 KiB values; filter `n>=30` sort `n:-1` returned 39..35 with full values

Independent ClickHouse cargo-test daemon sha256 `c620fdeeea047229389fd73e95ba49f501f0e9e0d01669141add07330992875a`:
- `mongodb_find_unbounded_sorted_cold_first_page_bounded` failed 8/8, RSS growth 3184–3200 KiB against 3072 KiB (`/tmp/ss-031/ind-mongo-sorted-rss-fix/ch-cold-*.log`)
- Live cold first-read probe exceeded the ceiling on 2/8 cycles at 3184 KiB (`/tmp/ss-031/ind-mongo-sorted-rss-fix/ch-cold-clean.json`)

The sparse decode reduced typical growth, but the ClickHouse daemon still exceeds the unchanged ceiling on the cold first unbounded sorted page. `catalog.get` still reads the full stored row during the scan. Spec 031 stays Draft. Composer is assigned to finish bounding that scan on the ClickHouse daemon without raising the ceiling or adding warmup.

## Independent verification of catalog-key sorted-scan RSS fix

Composer reported the remaining ClickHouse cold sorted-scan RSS gap closed. That report is not proof. Source now walks catalog keys without `catalog.get` when the sorted scan needs only `_id`, sparse-decodes other sort/filter paths without touching unneeded payload fields, and reloads full documents only for the returned page. `PlannerEngine` now shares one execution-record deque. `planner_smoke` passed 2/2.

Independent default cargo-test daemon sha256 `1f8d22b817432ba0b50ec8224c06287c747871c7df4f8076c3e86d1ee914a524`:
- `mongodb_find_first_page_bounded` passed
- `mongodb_find_unbounded_sorted_cold_first_page_bounded` passed 8/8
- Cold `_id` sort live probe 16/16 under 3072 KiB, max 2928 KiB, full values on the returned page (`/tmp/ss-031/ind-mongo-sorted-rss-fix2/default-cold.json`)
- Filter `n>=30` sort `n:-1` returned 39..35 with full values

Independent ClickHouse cargo-test daemon sha256 `46156913444bbd87a54b6a539234d97ed9093fe0f63baba92e36fccf9b099de4`:
- `mongodb_find` 2/2 passed
- `mongodb_find_unbounded_sorted_cold_first_page_bounded` passed 8/8
- Cold `_id` sort live probe 16/16 under 3072 KiB, max 3008 KiB (`/tmp/ss-031/ind-mongo-sorted-rss-fix2/ch-cold-id.json`)
- Cold sort on `n` live probe 8/8 under 3072 KiB, max 2976 KiB, first row `n=39` with full values (`/tmp/ss-031/ind-mongo-sorted-rss-fix2/ch-cold-n.json`)

The earlier ClickHouse 3184 KiB cold-test failure was not reproducible after this change. The 3072 KiB ceiling was not raised. Full Spec 031 regression is next. Spec 031 stays Draft.

## Full regression after MongoDB sorted-scan RSS fix

`/tmp/ss-031/verify-final.sh` stopped at `FAILED:D031_LIM`. The wrapper shell exit was 0 because the command ended with `echo VERIFY_EXIT:$?`; `VERIFY_EXIT` was 1. Default credentials passed 20. Later suites were not run.

Default `operational_cluster_limits` failed with 64 passed and 1 failed on `s3_list_multipart_uploads_first_page_bounded_memory`. Coordinator RSS grew 3248 KiB, from 110336 to 113584, against the unchanged 2192 KiB ceiling. `mongodb_find_first_page_bounded`, `mongodb_find_unbounded_sorted_cold_first_page_bounded`, and `s3_list_multipart_uploads_honors_max_uploads` passed. Failure preserved in `/tmp/ss-031/verify-final-d031-lim-mpu-rss-fail.log` and `/tmp/ss-031/final-D031_LIM-mpu-rss-fail.log`.

Independent investigation on default cargo-test daemon sha256 `1f8d22b817432ba0b50ec8224c06287c747871c7df4f8076c3e86d1ee914a524`:
- Isolated `s3_list_multipart_uploads_first_page_bounded_memory` failed 8/8, RSS growth 3264–3328 KiB (`/tmp/ss-031/ind-mpu-rss-d031/run-*.log`)
- Live probe of 6000 uploads, `max-uploads=10`, returned 10 uploads and `IsTruncated=true`, but RSS grew 3360 KiB on 3/3 cycles (`/tmp/ss-031/ind-mpu-rss-d031/live.json`)

The previous green matrix recorded this MPU RSS test as passed. The Mongo sorted-scan change replaced per-engine `VecDeque::with_capacity(1024)` with process-wide `shared_records()`. S3 creates a new `PlannerEngine` per query, and ListMultipartUploads issues one point get per persisted upload. Those records now remain after each short-lived engine drops. Maps to FR-027. The 2192 KiB ceiling was not raised. Spec 031 stays Draft. Composer is assigned to stop short-lived engines from retaining query records across the ListMultipartUploads walk, without raising the ceiling or undoing the Mongo cold-scan RSS fix.

## Independent verification of per-engine query-record RSS fix

Composer reported the ListMultipartUploads RSS regression closed. That report is not proof. Source restored a per-engine execution-record deque and left the Mongo catalog-key sorted scan in place. MPU ceiling stayed 2192 KiB. MongoDB ceiling stayed 3072 KiB.

Independent default cargo-test daemon sha256 `7c1676bce67077842e2dbd72fc8556eae5bc46f639807338420f36962c72438a`:
- `s3_list_multipart_uploads_first_page_bounded_memory` passed 8/8
- `s3_list_multipart_uploads_honors_max_uploads` passed
- Live 6000-upload first page returned 10 uploads, `IsTruncated=true`, RSS growth 192–208 KiB on 3/3 cycles (`/tmp/ss-031/ind-mpu-rss-fix/live.json`)
- Continuation walk of 12 uploads returned every key (`/tmp/ss-031/ind-mpu-rss-fix/walk.json`)
- Mongo cold first-page live probe 8/8 under 3072 KiB, max 2864 KiB (`/tmp/ss-031/ind-mpu-rss-fix/mongo-cold.json`)

Independent ClickHouse cargo-test daemon sha256 `f826f7b4acd00da61338dc7ea90fbd98edde38018a0183a58dbb0244b19c3c66`:
- MPU RSS and max-uploads tests passed
- Mongo cold first-page test passed 8/8
- Mongo cold first-page live probe 8/8 under 3072 KiB, max 2912 KiB (`/tmp/ss-031/ind-mpu-rss-fix/ch-mongo-cold.json`)

The earlier 3248–3360 KiB MPU RSS failure was not reproducible after this change. Full Spec 031 regression is next. Spec 031 stays Draft.

## Full regression after per-engine query-record RSS fix

`/tmp/ss-031/verify-final.sh` finished with `FINAL_DONE`. The wrapper shell exit was 0 and `VERIFY_EXIT` was 0. Per-suite logs, not the wrapper exit alone:

- Default credentials 20, limits 65, transport 6, all 0 failed (`/tmp/ss-031/final-D031_CRED.log`, `final-D031_LIM.log`, `final-D031_TR.log`)
- ClickHouse credentials 23, limits 75, transport 8, all 0 failed (`/tmp/ss-031/final-C031_CRED.log`, `final-C031_LIM.log`, `final-C031_TR.log`)
- Parent commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five-process 8, all 0 failed
- `commit_path_guard` 4 passed
- Default conformance 566 passed across 256 binaries; complete-product conformance 1966 passed across 256 binaries

Named passes in both limits suites: `mongodb_find_first_page_bounded`, `mongodb_find_unbounded_sorted_cold_first_page_bounded`, `s3_list_multipart_uploads_first_page_bounded_memory`, `s3_list_multipart_uploads_honors_max_uploads`, `cassandra_select_limit_bounded_after_restart`. Restore included `postgresql_qualified_table_row_survives_two_restarts` and `restore_acknowledged_values_onto_fresh_data_directory`.

This green matrix is not a convergence decision. Spec 031 stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

Frozen cargo-test daemons for the next reviews:

- `/tmp/ss-031/review-bin/spacestoraged` sha256 `7c1676bce67077842e2dbd72fc8556eae5bc46f639807338420f36962c72438a`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` sha256 `f826f7b4acd00da61338dc7ea90fbd98edde38018a0183a58dbb0244b19c3c66`

These hashes match the independently verified MPU RSS and Mongo cold-scan binaries. Source still emits the last returned ListMultipartUploads row as the exclusive continuation marker, keeps catalog-key / sparse Mongo sorted scans, and stores query records per `PlannerEngine`.

## Grok 4.7 high security review after MPU RSS fix

Report: `/tmp/ss-031/reviews/security-after-mpu-rss.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged.

Independent inspection of `/tmp/ss-031/reviews/security-probe-mpu-rss/results.json` found 247 recorded cases, all `ok`, including production lab-default refusal, TLS PostgreSQL SCRAM `SELECT 1`, hidden S3 GET/COPYOBJECT 404 with `leaked: false`, ListMultipartUploads walk of `k00`…`k11`, and delayed apply after drop `placement_generation_changed`. Converted-handler `replace_rows(` remains absent. No Critical, High, or Medium security finding was reproduced. Coverage and operations reviews are still running. Spec 031 stays Draft.

## Grok 4.7 high coverage assessment after MPU RSS fix

Report: `/tmp/ss-031/reviews/coverage-after-mpu-rss.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged.

Independent inspection of `/tmp/ss-031/coverage-after-mpu-rss/results.json` and `followup.json`:
- ListMultipartUploads walk of `k00`…`k11` was complete, with page-1 `NextKeyMarker=k01`. A second boot walk of `k00`…`k05` was also complete.
- Cold unbounded sorted first-page RSS stayed under 3072 KiB on 24/24 samples, max 2960 KiB, no warmup.
- ListMultipartUploads first-page RSS of 6000 uploads stayed under 2192 KiB on 3/3 cycles, deltas 176/192/240 KiB.
- Cassandra restart LIMIT RSS stayed under 4736 KiB on 8/8 cycles, deltas 1776–1904 KiB, no warmup. A green RSS pass does not close the intermittent reopen window.
- PostgreSQL row survived two restarts and a fresh data-directory copy. Cassandra partial UPDATE/INSERT and CRC reopen held.

No new mandatory live-path gap was reproduced on this frozen pair. Spec/quickstart/plan text remains stale. T133 remains unchecked. Operations review is still running. Spec 031 stays Draft.

## Grok 4.7 high operations review after MPU RSS fix

Report: `/tmp/ss-031/reviews/operations-after-mpu-rss.md`. Verdict **NOT CONVERGED**. Frozen hashes independently rechecked and unchanged.

Independent inspection of `/tmp/ss-031/reviews/ops-probe-mpu-rss/results.json`:
- Encoded ListMultipartUploads walk of `obj/00`…`obj/11` was complete. Page 1 `NextKeyMarker=obj/01`. Same-key walk returned every `(key, upload_id)`.
- Cold Mongo unbounded sorted first-page RSS stayed under 3072 KiB: default max 2928 KiB, ClickHouse max 2912 KiB, full 128 KiB values, no warmup.
- Cold ListMultipartUploads first-page RSS stayed under 2192 KiB, deltas 240/224/192 KiB.
- Cassandra restart LIMIT RSS stayed under 4736 KiB on 8/8 cycles, max 1920 KiB, no warmup. Recorded `pass: false` on that probe is from concurrent review daemons, not a ceiling breach. A green RSS pass does not close the intermittent reopen window.
- PostgreSQL `pg-row` survived two restarts and a fresh data-directory copy.
- `mongo_find_first_page` and DeleteBucket recorded `pass: false` only because another review daemon was running; RSS deltas were 896 KiB and 32 KiB against the unchanged ceilings.
- The unencoded continuation helper `page2_status: 403` is a probe incident. The encoded walk returned 200 and listed every upload.

No new mandatory live-path gap was reproduced. Spec 031 stays Draft.

## Combined review decision after MPU RSS fix

Security, coverage, and operations reviews all concluded **NOT CONVERGED**. Spec 031 stays Draft. `docs/production-readiness.md` stays NOT PRODUCTION READY.

No new mandatory live-path FR/INV/SC gap was reproduced on frozen daemons `7c1676bc…` / `f826f7b4…`. Remaining campaign gates: stale `spec.md` / `quickstart.md` / `plan.md` text, T133 unchecked, and the standing rule that a green Cassandra restart LIMIT RSS pass does not by itself close the intermittent reopen window. Composer is assigned to reconcile the stale spec artifacts without marking 031 converged, checking T133, or changing production readiness.

## Independent inspection of reconciled Spec 031 docs

Composer reported the stale docs reconciled. That report is not proof. Parent inspection:

- `spec.md` remains **Status: Draft**. Verification status now records that MongoDB unpageable find returns `not_supported:find_page_shape` and Prometheus live parse uses `self.max_request_bytes`. Source confirms both. Historical restore and suite-failure records were kept. Latest matrix counts match `/tmp/ss-031/final-*.log`.
- `quickstart.md` now quotes safety 9, credentials 20/23, limits 65/75, transport 6/8. Named tests added to the limits table and SC-018 index exist in the current test files. Default limits 65 and ClickHouse limits 75 match the last green suite results.
- `plan.md` INV-008 note now names FR-027 idle coverage on the remaining shipped listeners and does not claim production readiness.
- `tasks.md` T133 remains `[ ]`.
- `docs/production-readiness.md` remains **NOT PRODUCTION READY**.

Docs reconciliation holds. Spec 031 stays Draft. T133 is still the close-out gate.

## Formal Spec 031 decision (2026-12-31)

**Decision: CONVERGED** for `specs/031-cluster-safety-limits`.

**Production readiness: NOT PRODUCTION READY.** `docs/production-readiness.md` is unchanged. Spec 031 convergence is not a product production-readiness verdict. Do not commit.

Frozen review daemons, rechecked 2026-12-31 08:07:
- `/tmp/ss-031/review-bin/spacestoraged` `7c1676bce67077842e2dbd72fc8556eae5bc46f639807338420f36962c72438a`
- `/tmp/ss-031/review-bin/spacestoraged-clickhouse` `f826f7b4acd00da61338dc7ea90fbd98edde38018a0183a58dbb0244b19c3c66`

No `crates/**/*.rs` file is newer than the frozen default daemon. Later edits were Spec 031 docs only.

The latest Grok 4.7 high reviews concluded **NOT CONVERGED** because they were instructed not to re-run the full matrix, T133 was unchecked, `spec.md` was Draft, and production readiness is a separate decision. Those reviews also recorded **no new mandatory live-path gap**. Parent inspection does not treat the review verdict line as a substitute for the matrix, TLS, restore, or live-path evidence below.

### TLS matrix

Layer: **client-to-tenant-listener TLS**. Internode TLS is a separate SC-010 path and was not used as tenant-auth proof.

Process tests in the last green matrix:
- `/tmp/ss-031/final-D031_TR.log`: `production_profile_tls_tenant_auth_pg_cassandra_mongodb` passed; suite 6/6
- `/tmp/ss-031/final-C031_TR.log`: `production_profile_tls_tenant_auth_clickhouse` and `clickhouse_hello_empty_password_refused` passed; suite 8/8

Independent live probe on the frozen daemons (`/tmp/ss-031/reviews/security-after-mpu-rss.md`, `/tmp/ss-031/reviews/security-probe-mpu-rss/results.json`):

| Listener | Handshake | Untrusted cert | Plaintext client | Absent principal | Provisioned native auth | Lab default | Disable |
| --- | --- | --- | --- | --- | --- | --- | --- |
| PostgreSQL SCRAM | TLSv1.3 | refused | refused | `28P01 unknown user` | `SELECT 1` | `demo`/`demo` refused | next login `28P01` |
| Cassandra SASL | TLSv1.3 | refused | refused | incorrect username/password | READY | `cassandra`/`cassandra` refused | next query unauthenticated |
| MongoDB SCRAM-SHA-256 | TLSv1.3 | refused | refused | AuthenticationFailed | ping ok | `demo`/`demo` refused | next ping unauthorized |
| ClickHouse native | TLSv1.3 | refused | refused | Hello exception | Hello success | `demo`/`demo` refused | Hello refused |
| ClickHouse HTTP | TLSv1.3 | refused | refused | 403 / 516 | `SELECT 1` 200 | `demo`/`demo` 403 | 403 after disable |

### Restore failure analysis

Both early failures are retained:
1. `/tmp/ss-031/verify-phase15.log`: `restore_acknowledged_values_onto_fresh_data_directory` failed `postgres INSERT must ack` with empty tag `""`. The PostgreSQL test client returned Ok on `ErrorResponse`, so the empty tag hid the SQL error. Immediate rerun passed. This was test-observability plus a possible backend error, not a dismissed flake.
2. After the client surfaced backend errors, `/tmp/ss-031/restore-repro.log` failed `INSERT` with `XX000 placement_generation_changed`. Cause: `CREATE TABLE` committed, then `INSERT` raced follower placement projection. Replica apply now waits briefly for placement. CREATE TABLE and INSERT assert `error.is_none()`. Ten restore reruns passed after that wait.

Later reproducible defect, also retained:
- After the partial INSERT fix, `/tmp/ss-031/verify-final.sh` stopped at RESTORE. `restore_acknowledged_values_onto_fresh_data_directory` failed `restored postgres row missing: SELECT 0`. Immediate rerun failed the same assertion.
- Independent probe on daemon `13e2ae1b…`: `pg-row` survived the first restart, then disappeared on the second restart and on a fresh data-directory copy, while WAL and `versions.jsonl` still contained the row.
- Cause: PostgreSQL `demo.t` was parsed as container name `demo.t` instead of namespace `demo` table `t`.
- After the fix, live SELECT returned `pg-row` on the source, after two restarts, and after a fresh data-directory copy. The restore assertion was not weakened.

Last green matrix restore: `/tmp/ss-031/final-RESTORE.log` 3/3, including `postgresql_qualified_table_row_survives_two_restarts` and `restore_acknowledged_values_onto_fresh_data_directory`. Coverage and operations reviews independently re-probed two-restart and fresh-copy durability on the frozen daemon.

### Review findings and dispositions

Latest frozen-pair reviews, independently inspected:
- Security `/tmp/ss-031/reviews/security-after-mpu-rss.md`: 247/247 live cases held. No Critical, High, or Medium security finding reproduced. Hidden `.webdav_locks` listing, direct access, and copy-source refusal held. Converted-handler `replace_rows(` absent.
- Coverage `/tmp/ss-031/reviews/coverage-after-mpu-rss.md`: previous ListMultipartUploads continuation skip held closed. No new mandatory live-path gap.
- Operations `/tmp/ss-031/reviews/operations-after-mpu-rss.md`: previous High continuation skip not reproducible. No new mandatory live-path gap.

Campaign findings independently reproduced, then fixed and re-verified, not closed by reclassification:
- TLS tenant-auth coverage gaps for PostgreSQL, Cassandra, MongoDB, ClickHouse native/HTTP: closed by process tests and live TLS matrix.
- Idle deadlines reset by partial bytes; WebDAV MOVE aborted by idle; minute `idle_timeout` ignored; stalled PUT body not closed: closed and live-probed.
- MongoDB unbounded find / sorted scan / getMore `max_result` / cold sorted first-page RSS: closed. Ceiling remains 3072 KiB.
- Cassandra SELECT LIMIT materialization; restart LIMIT RSS; partial UPDATE/INSERT column loss; CRC reopen: closed. Restart LIMIT ceiling remains 4736 KiB. Last matrix passed `cassandra_select_limit_bounded_after_restart` on default and ClickHouse. Coverage 8/8 max 1904 KiB and operations 8/8 max 1920 KiB, first LIMIT, no warmup. Partial UPDATE/INSERT process tests passed. A single green pass was not treated as proof; the repeated first-read evidence is.
- S3 ListMultipartUploads full-set listing, continuation skip, and first-page RSS: closed. Ceiling remains 2192 KiB.
- Hidden `.webdav_locks` listing/direct/copy-source: closed.
- FR-027 COPY/MOVE, lock listing, DeleteBucket pagination; partial COPY 207: closed.
- Converted-handler `replace_rows(`: closed; `commit_path_guard` 4/4.
- PostgreSQL restore row loss: closed as above.

Documented limitations, not silent 031 scope, remain: S3 `exec_opts` principal/access-key, resident catalog/search indexes, namespace `container_count_complete` false, OpenSearch aggregations, MongoDB 1 MiB 026 caps, Docker three-node lab configs without `production_profile`.

### Exact commands and last green results

```bash
cd /Users/g.kashintsev/devel/myrepo/spacestorage/server
bash /tmp/ss-031/verify-final.sh
```

Judged from `FINAL_DONE` plus per-suite logs, not the wrapper exit:
- Default 031: credentials 20, limits 65, transport 6
- ClickHouse 031: credentials 23, limits 75, transport 8
- Parent: commit 45, data 3, raft 2, cli 3, drain 5, definitions 4, restore 3, safety 9, five 8
- `commit_path_guard` 4
- Default conformance 566; complete-product 1966

RSS ceilings unchanged: Cassandra restart LIMIT 4736 KiB, MongoDB first page 3072 KiB, S3 list/MPU 2192 KiB.

T133 close-out evidence is now recorded: remaining operations-review listener-limit findings were closed and independently re-verified, the full regression passed, and fresh Grok 4.7 high reviews ran. Composer is assigned to check T133 and set `spec.md` Status to Converged, without editing `docs/production-readiness.md` or committing.

## Independent inspection of converged ledger

Composer reported T133 checked and `spec.md` Status set to Converged. That report is not proof. Parent inspection:

- `spec.md` line 7 is `**Status**: Converged (2026-12-31)`.
- Verification status records Spec 031 converged, T133 checked, and `docs/production-readiness.md` still **NOT PRODUCTION READY**.
- Historical restore and suite-failure records remain.
- `tasks.md` T133 is `[X]` with the close-out note. No unchecked tasks remain.
- `docs/production-readiness.md` is unchanged, still **NOT PRODUCTION READY**, mtime 2026-12-21.
- No `crates/**/*.rs` file is newer than the frozen review daemon.

Spec 031 is converged. The product is not production-ready. The working tree stays uncommitted.

## Next concrete actions

None for Spec 031. Do not commit unless the user explicitly authorizes it. Do not mark production readiness READY.

## Resume commands

```bash
cd /Users/g.kashintsev/devel/myrepo/spacestorage/server
# affected suites
cargo test -p spacestoraged --offline --test operational_cluster_limits -- --test-threads=1
cargo test -p spacestoraged --offline --features clickhouse --test operational_cluster_limits -- --test-threads=1
cargo test -p spacestoraged --offline --test operational_cluster_transport -- --test-threads=1
cargo test -p spacestoraged --offline --features clickhouse --test operational_cluster_transport -- --test-threads=1
cargo test -p spacestoraged --offline --test operational_cluster_safety -- --test-threads=1
cargo test -p spacestoraged --offline --test operational_cluster_restore -- --test-threads=1
# TLS matrix
cargo test -p spacestoraged --offline --test operational_cluster_transport production_profile_tls_tenant_auth_pg_cassandra_mongodb -- --exact --nocapture
cargo test -p spacestoraged --offline --features clickhouse --test operational_cluster_transport production_profile_tls_tenant_auth_clickhouse -- --exact --nocapture
```
