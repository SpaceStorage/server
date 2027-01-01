# Feature Specification: Production Release Gate

**Feature Branch**: `044-production-release-gate`

**Created**: 2027-01-01

**Status**: Draft

**Input**: Intent `.specify/intent/33-production-release-gate.md`. Builds the repeatable evidence and automation that decides whether a specific build may be called production-ready. On 2027-01-01 `docs/production-readiness.md` remains **NOT PRODUCTION READY**; drafting and implementing this feature MUST NOT change that verdict until a dated go/no-go produced by this gate passes sign-off.

## Scope Note

Nothing today runs tests on pull requests or release tags, advertises every protocol equally, or owns the production-readiness verdict. Features `032`–`043` each defer declaring production readiness. This feature adds the **gate**: required automation, published support tiers, chaos and client evidence, supply-chain checks, operator starter observability, an audit-finding register, and the **sole** workflow allowed to update `docs/production-readiness.md`.

Acceptance for rolling upgrade, soak, and stock-client evidence uses **independent** `spacestoraged` processes (same spawn pattern as `028` / `029` / `031` / `042`: `CARGO_BIN_EXE_spacestoraged`, distinct data directories and ports). In-process labs, hand-written protocol clients, and unit tests are necessary and are **not** substitutes for those process proofs.

**Milestones**

| Milestone | Name | Dependency | Delivers |
| --- | --- | --- | --- |
| **M1** | CI slice | None; MAY land first | Mandatory tests on every pull request and release tag; documented fast / full / scheduled suite split; dependency vulnerability and license checks; release checksums and bill of materials; scheduled network-parser fuzzing; production-profile enforcement in CI where applicable |
| **M2** | Sign-off gate | Every feature a **Supported** surface needs from `032`–`043` (as applicable to that surface) MUST be green | Support-tier inventory and promotion evidence; live rolling upgrade; soak with chaos; stock-client matrix over TLS; recorded sizing limits; starter alerts and dashboard; audit-finding register; dated go/no-go record and verdict update authority |

The gate **verifies** `032`–`043`; it does **not** implement durable snapshot restore (`032`), commit-path encryption (`033`), tenant authorization (`034`), production clients and packaging (`035`), binary keys and lifecycle (`036`), multiprocess engine durability (`037`), membership lifecycle (`038`), operator security hardening (`039`), recovery runbooks (`040`), compaction and disk-full policy (`041`), data-path correctness (`042`), scalable durable storage (`043`), or other behavior those specs own. Smaller production scope is an operator choice via **support tiers** (Supported / Experimental / Refused), not a separate product gate.

Every catalog-backed protocol and engine surface starts **Experimental** and is promoted to **Supported** only when named gate evidence exists for that surface. The first promotion candidate set is **Redis**, **S3**, and **PostgreSQL document rows** on a **three-node** cluster; the full product uses the same gate and tiers later. **Refused** surfaces are not offered.

**Production profile** for gate acceptance matches `031`: provisioned tenant principals, fail-closed listeners, TLS on tenant and internode paths unless an explicit documented lab override (off in production packaging). Gate tests MUST inject credentials; they MUST NOT rely on silent lab default logins.

**Builds on**

- Release profile, conformance harness, and complete-product feature flags — `016`
- Mixed-version compatibility window — `015`
- Production profile, credentials, TLS, and resource limits — `031`
- Operational cluster and restore baselines — `028`, `029`
- Production-readiness remediation features the gate verifies — `032` durable snapshot restore; `033` commit-path encryption at rest; `034` tenant authorization completeness; `035` production clients and operations; `036` storage lifecycle and binary keys; `037` multiprocess engine and time-series durability; `038` cluster membership lifecycle; `039` operator security hardening; `040` operator recovery runbooks; `041` storage compaction and disk full; `042` data-path correctness; `043` scalable durable storage (each as applicable per Supported surface)

**Delivers**

- Mandatory automated test execution on every pull request and every release tag before merge or publication
- Published support-tier inventory with production-profile enforcement (Experimental refused unless operator opts in per surface)
- Live rolling upgrade from the previous published release (or the plan-documented baseline build when none exists) to the candidate under sustained client load, with a documented rollback limit
- Soak under mixed load with process kills, network partition, and slow or full disk, asserting zero loss of acknowledged writes
- Stock-client matrix per Supported surface over TLS with provisioned principals
- Recorded sizing and throughput limits using the method from `043` FR-012 / intent `32`
- Dependency vulnerability and license checks, release artifact checksums, bill of materials, and scheduled fuzzing of network-facing parsers
- Starter Prometheus alert rules and a dashboard covering golden signals for a Supported three-node cluster
- A register of open audit findings, each closed or accepted by name with reason
- A dated go/no-go record for a specific build, and sole authority to change `docs/production-readiness.md` when sign-off passes

## User Scenarios & Testing *(mandatory)*

### User Story 1 — Every change and release is tested before it ships (Priority: P1, Milestone M1)

A maintainer opens a pull request or publishes a release tag. Required suites run automatically. Fast suites gate day-to-day merges; full suites gate release tags; scheduled suites cover long-running and fuzz work. A failing required check blocks merge or release publication.

**Why this priority**: Untested builds currently ship from CI that only packages artifacts.

**Independent Test**: Open a PR with a deliberate failing gate test; observe merge blocked. Push a release tag; observe publication blocked on full-suite failure. Confirm `plan.md` documents which tests belong to fast, full, and scheduled tiers.

**Acceptance Scenarios**:

1. **Given** a pull request, **When** the fast required suite completes green, **Then** merge is allowed; **When** any required fast test fails, **Then** merge is blocked.
2. **Given** a release tag, **When** the full required suite completes green, **Then** release publication proceeds; **When** any required full test fails, **Then** publication is blocked.
3. **Given** the scheduled tier, **When** the calendar trigger fires, **Then** extended suites (including fuzz and long soak subsets defined in plan) run and failures are reported with the same visibility as PR failures.
4. **Given** `plan.md`, **When** a maintainer audits suite membership, **Then** every required gate and conformance test appears in at least one of fast, full, or scheduled; fast is the pull-request subset; full is the release-tag superset that includes every fast test plus any full-only tests; scheduled holds long-running, fuzz, and soak work; no required test is unassigned; a test MAY be listed in both fast and full with documented expected duration bounds per tier.

---

### User Story 2 — Support tiers and production profile refuse Experimental surfaces (Priority: P1, Milestone M2)

An operator reads the published inventory. Each protocol and engine lists Supported, Experimental, or Refused. Under production profile, Experimental surfaces refuse client sessions unless the operator explicitly opts in to that surface. Supported surfaces require every sign-off check applicable to that surface.

**Why this priority**: README today implies parity where evidence differs.

**Independent Test**: Boot three-process cluster under production profile; connect to an Experimental surface without opt-in → named refusal; enable per-surface opt-in → session allowed; Supported surface with green evidence → allowed without opt-in.

**Acceptance Scenarios**:

1. **Given** the tier inventory in README and operator docs, **When** a surface has no promotion evidence, **Then** it is labeled Experimental everywhere it is advertised.
2. **Given** production profile and no opt-in for an Experimental surface, **When** a client connects, **Then** the server refuses by name before serving data.
3. **Given** production profile and explicit per-surface Experimental opt-in, **When** a client connects to that Experimental surface, **Then** the session is allowed and startup logs record the opt-in.
4. **Given** a surface promoted to Supported, **When** an operator audits the inventory, **Then** named gate artifacts (upgrade, soak, stock clients, sizing, applicable `032`–`043` conformance) are linked for that surface.

---

### User Story 3 — Rolling upgrade from N to N+1 under load (Priority: P1, Milestone M2)

An operator upgrades a running cluster from the baseline build to the candidate build one member at a time while stock or gate clients keep issuing reads and writes. The baseline is the previous published release when one exists; otherwise sign-off records that no prior published release exists and uses the last tagged build named in `plan.md` (or fails closed if `plan.md` names none). After upgrade, every acknowledged write from before and during upgrade remains readable. Rollback beyond the documented limit is refused by name.

**Why this priority**: `015` allows mixed versions but no live cluster proof exists.

**Independent Test**: Three (or plan-documented) independent `spacestoraged` processes; load generator during rolling replace of binaries; verify acked keys; attempt rollback past documented N−1 boundary; exercise first-candidate path with plan baseline when no prior published release.

**Acceptance Scenarios**:

1. **Given** cluster at release **N** (or plan baseline **N** when no prior published release) with sustained mixed read/write load, **When** each member is upgraded sequentially to **N+1**, **Then** no acknowledged write is lost and clients receive only named refusals or successes per `015` mixed-version rules.
2. **Given** upgrade complete, **When** clients read keys acknowledged before upgrade began, **Then** values match pre-upgrade observations.
3. **Given** the documented rollback limit (default: downgrade to **N** only while cluster never committed metadata requiring **N+1**; exact rule in `plan.md`), **When** an operator attempts rollback past that limit, **Then** the product refuses by name with the limit cited.
4. **Given** no previous published release for the first Supported candidate, **When** sign-off runs, **Then** the go/no-go record states that fact and names the `plan.md` baseline tag used; **When** `plan.md` names no baseline tag, **Then** rolling-upgrade sign-off fails closed and upgrade is not skipped.

---

### User Story 4 — Soak survives kills, partition, and disk pressure (Priority: P1, Milestone M2)

An operator runs a soak harness for at least the plan-documented continuous duration (default **4 hours** at sign-off; scheduled tier MAY use a shorter smoke bound documented separately). The harness injects process kills, a network partition between members, and slow or full disk on one data path. After healing, no acknowledged write from the soak window is missing.

**Why this priority**: No sustained-load corruption signal exists today.

**Independent Test**: Independent processes, replication factor 3, mixed workload; chaos schedule per plan; inventory all client-acknowledged writes at end; compare to reads at `QUORUM` or surface-appropriate strong read.

**Acceptance Scenarios**:

1. **Given** soak started and clients recording acknowledgements, **When** a member receives `SIGKILL` during load, **Then** after cluster heals within plan-documented heal bound, every recorded ack remains readable.
2. **Given** a network partition isolating one member, **When** writers on the majority side continue, **Then** no ack on the majority side is lost after partition heals; minority-side ambiguous outcomes are excluded from the ack inventory per `004` rules.
3. **Given** slow-fsync or full-disk injection on one drive path, **When** the condition clears, **Then** no prior acknowledged durable write is missing and new writes either ack durably or fail by name without silent loss.
4. **Given** soak duration below the plan-documented minimum, **When** sign-off is requested, **Then** the gate test fails.

---

### User Story 5 — Stock clients over TLS with provisioned principals (Priority: P1, Milestone M2)

For each Supported surface, the gate runs documented stock client commands (not hand-written drivers) over TLS against a production-profile cluster with provisioned principals. Every command in the matrix succeeds or refuses by name as the stock client expects.

**Why this priority**: Hand-written clients hid defects such as PostgreSQL login failure.

**Independent Test**: Matrix artifact per surface: client binary name, version, TLS flags, principal provisioning steps, and pass/fail criteria.

**Acceptance Scenarios**:

1. **Given** Supported Redis with production profile and TLS, **When** the stock `redis-cli` matrix runs, **Then** every case passes or documents a named refusal consistent with tier claims.
2. **Given** Supported PostgreSQL document rows with TLS, **When** the stock `psql` matrix runs, **Then** login, simple DML, and commit/rollback cases behave as documented.
3. **Given** Supported S3 with TLS, **When** the stock S3 client matrix runs (e.g. `aws` CLI or documented equivalent), **Then** put/get/list cases pass over HTTPS with provisioned credentials.
4. **Given** an Experimental surface, **When** the stock-client matrix is not required for promotion, **Then** tier docs state Experimental and omit Supported-level matrix promises.

---

### User Story 6 — Recorded sizing limits for operators (Priority: P2, Milestone M2)

A maintainer publishes recorded limits—dataset size, memory, throughput, restart time, client count, hardware notes—using the same method as `043` FR-012. Operators can size deployments from published artifacts without re-running ad hoc benchmarks.

**Why this priority**: Intent `32` / `043` define how to record; the gate makes publication mandatory for Supported surfaces.

**Independent Test**: Run documented benchmark harness; artifact fields match `043` acceptance; gate fails if artifact missing for a Supported surface at sign-off.

**Acceptance Scenarios**:

1. **Given** the recorded method from `043`, **When** sign-off runs for a Supported surface, **Then** a versioned artifact exists with hardware description, client counts, durability policy, and measured ratios or limits.
2. **Given** a new release candidate, **When** sizing artifacts regress beyond plan-documented tolerance against the prior Supported release, **Then** sign-off fails unless the inventory documents a deliberate change with operator-visible release notes.

---

### User Story 7 — Supply-chain and hostile-input checks (Priority: P1, Milestone M1)

Every merge and release runs dependency vulnerability and license policy checks. Published releases include checksums and a bill of materials. Network-facing parsers are fuzzed on a schedule; new crashes block the scheduled tier until triaged or waived by named audit acceptance.

**Why this priority**: No automated supply-chain or parser fuzz gate exists.

**Independent Test**: Introduce a disallowed license or failing advisory in a test branch → CI fails; release pipeline emits checksum file and BOM; fuzz job reproduces a crash → scheduled pipeline red.

**Acceptance Scenarios**:

1. **Given** a pull request, **When** vulnerability policy or license check fails, **Then** merge is blocked.
2. **Given** a release tag, **When** artifacts are published, **Then** checksums and BOM accompany binaries and gate tests verify checksums match.
3. **Given** the scheduled fuzz tier, **When** a parser crash is found, **Then** the job fails until fixed or registered as an accepted finding in the audit register with reason.
4. **Given** `plan.md`, **When** fuzz schedule is inspected, **Then** a maximum interval between fuzz runs is documented and CI fails if exceeded.

---

### User Story 8 — Starter operator observability (Priority: P2, Milestone M2)

An operator importing the shipped starter rules and dashboard sees golden-signal panels and alerts for a Supported three-node cluster: availability, error rate, latency, and saturation proxies for request paths and durability/sync stalls.

**Why this priority**: Operators need a baseline before custom Grafana work.

**Independent Test**: Import starter pack against a running cluster; fire alert rules using documented test hooks; all panels receive data.

**Acceptance Scenarios**:

1. **Given** a Supported cluster exposing metrics per `031`, **When** the starter dashboard is imported, **Then** all panels display non-empty series within plan-documented scrape window.
2. **Given** injected error-rate or durability-stall fixture, **When** evaluation interval elapses, **Then** at least one starter alert fires and documents remediation text.

---

### User Story 9 — Audit finding register (Priority: P2, Milestone M2)

Every open audit finding appears in a register, including items from `docs/production-readiness.md`, `docs/production-readiness-assessment-2026-12-31.md`, `docs/production-readiness-adversarial-review-2026-12-31.md`, the 2027-01-01 production-readiness review, and the named smaller findings from intent `33`: log sinks parsed and never started; Kafka ingest without SASL; MongoDB updates that collect every match; liveness endpoint that always returns success. Each entry is **Closed** with evidence link or **Accepted** with named reason and risk owner. Sign-off fails while any **Open** entry lacks disposition.

**Why this priority**: Smaller findings today have no closure owner.

**Independent Test**: Register file in repo; sign-off script scans for Open without Closed/Accepted; register enumerates review sources above and intent `33` named findings by id.

**Acceptance Scenarios**:

1. **Given** a listed audit finding from any required source, **When** sign-off runs, **Then** the register shows Closed or Accepted by name, not Open.
2. **Given** Accepted disposition, **When** an operator reads the entry, **Then** reason, scope, and whether external penetration test or certification was performed (or explicitly not) are recorded.
3. **Given** intent `33` named examples, **When** the register is audited, **Then** each appears as its own entry (log sinks parsed and never started; Kafka ingest without SASL; MongoDB updates that collect every match; liveness always success) with Closed or Accepted disposition.

---

### User Story 10 — Dated go/no-go and verdict authority (Priority: P1, Milestone M2)

A release manager runs the sign-off workflow for build id **B**. It emits a dated go/no-go record listing suite results, tier inventory, artifact hashes, and register state. **Go** is the only action permitted to set `docs/production-readiness.md` to production-ready for **B**; **No-go** leaves the verdict unchanged.

**Why this priority**: No owner may change the verdict today; this workflow is the sole authority.

**Independent Test**: Sign-off with intentional missing evidence → no-go and verdict file unchanged; full evidence → go updates verdict with date, build id, and links.

**Acceptance Scenarios**:

1. **Given** incomplete sign-off evidence, **When** the workflow runs, **Then** outcome is no-go and `docs/production-readiness.md` is unchanged.
2. **Given** complete sign-off evidence for build **B**, **When** the workflow runs, **Then** a dated go record is written and `docs/production-readiness.md` names **B**, date, Supported surfaces, and links to artifacts.
3. **Given** this spec in Draft or partial implementation, **When** no successful sign-off has run, **Then** humans and automation MUST NOT edit `docs/production-readiness.md` to claim production readiness except through this workflow.

### Edge Cases

- Required CI workflow disabled or bypassed → sign-off MUST fail even if local tests pass.
- Promoting a surface to Supported while another required spec for that surface is red → sign-off MUST fail.
- Mixed cluster during upgrade where `015` forbids an operation → named refusal is success; silent data loss is failure.
- Soak inventory excludes clients that received timeout/unknown; ack-only inventory matches `042` mixed-ack rules.
- No previous published release for first Supported candidate → upgrade evidence cites `plan.md` baseline tag in go/no-go record; missing baseline tag fails sign-off (no silent skip).
- External penetration test or certification not performed → sign-off MAY still go if register records “not performed” and Accepted risk entries; claiming certification occurred without evidence MUST fail sign-off.
- Scheduled fuzz or soak misses calendar window → scheduled tier fails until backfilled or waived via Accepted register entry.

## Requirements *(mandatory)*

### Functional Requirements

- **FR-001**: Every pull request MUST run the documented **fast** required test suite before merge; failures MUST block merge.
- **FR-002**: Every release tag MUST run the documented **full** required test suite before publication (including every test in the **fast** tier plus any full-only tests); failures MUST block publication.
- **FR-003**: `plan.md` MUST list suite membership for **fast**, **full**, and **scheduled** tiers with expected duration bounds per tier. **Fast** is the pull-request subset. **Full** runs on release tags and MUST include every **fast** test plus any full-only tests. **Scheduled** holds long-running, fuzz, and soak work not required on every pull request or tag. Every required gate and conformance test MUST appear in at least one tier; no required test MAY be unassigned. A test MAY be listed in both **fast** and **full**.
- **FR-004**: The **scheduled** tier MUST run on a documented calendar cadence and MUST include network-parser fuzzing and any soak subset not in full tier; failures MUST surface with the same visibility as PR failures.
- **FR-005**: A published **support-tier inventory** MUST label every protocol and engine surface Supported, Experimental, or Refused in README and operator docs.
- **FR-006**: Every surface MUST start Experimental until promotion evidence exists; promotion to Supported MUST require linked gate artifacts for that surface.
- **FR-007**: Under production profile, Experimental surfaces MUST refuse sessions unless the operator sets an explicit per-surface opt-in; opt-in MUST be logged at startup.
- **FR-008**: Supported surfaces MUST pass every sign-off check applicable to that surface, including applicable `032`–`043` conformance profiles.
- **FR-009**: Refused surfaces MUST NOT be offered on production packaging listeners.
- **FR-010**: Rolling upgrade acceptance MUST use independent `spacestoraged` processes and MUST upgrade to the candidate under sustained client load from the **previous published release** when one exists. When no previous published release exists, sign-off MUST record that fact in the go/no-go evidence and MUST use the last tagged build named in `plan.md` as baseline **N**; if `plan.md` names no baseline tag, rolling-upgrade sign-off MUST fail closed. Upgrade MUST verify no acknowledged write loss across the window; it MUST NOT be silently skipped.
- **FR-011**: `plan.md` MUST document the rollback limit for mixed-version clusters; gate tests MUST demonstrate refusal when rollback is attempted past that limit.
- **FR-012**: Soak acceptance MUST use independent processes, replication factor **3** minimum (or higher when a Supported surface requires `042` five-process proof), MUST run at least the plan-documented continuous duration, and MUST inject process kill, network partition, and slow or full disk scenarios.
- **FR-013**: After soak chaos and healing within plan-documented bounds, every client-acknowledged write in the soak inventory MUST remain readable; the soak gate test MUST fail if duration or heal bounds are exceeded.
- **FR-014**: For each Supported surface, a **stock-client matrix** MUST run over TLS on a production-profile cluster with provisioned principals (no silent lab defaults per `031`).
- **FR-015**: Stock-client matrices MUST use documented stock binaries and versions; hand-written gate clients MUST NOT satisfy FR-014.
- **FR-016**: Sign-off MUST publish sizing/limit artifacts per the recorded method in `043` FR-012 for each Supported surface.
- **FR-017**: Every pull request and release MUST run dependency **vulnerability** and **license** policy checks; failures MUST block merge or publication.
- **FR-018**: Published releases MUST ship **checksums** and a **bill of materials**; gate tests MUST verify checksums for published artifacts.
- **FR-019**: Scheduled fuzzing MUST cover network-facing protocol parsers; new uncategorized crashes MUST fail the scheduled tier until fixed or Accepted in the audit register.
- **FR-020**: `plan.md` MUST record maximum interval between fuzz runs; automation MUST fail if the interval is exceeded without backfill or Accepted waiver.
- **FR-021**: The feature MUST ship **starter Prometheus alert rules** and a **dashboard** for Supported three-node cluster golden signals.
- **FR-022**: An **audit-finding register** MUST list every open audit finding, including items from `docs/production-readiness.md`, `docs/production-readiness-assessment-2026-12-31.md`, `docs/production-readiness-adversarial-review-2026-12-31.md`, the 2027-01-01 production-readiness review, and intent `33` named findings (log sinks parsed and never started; Kafka ingest without SASL; MongoDB updates that collect every match; liveness endpoint always returns success). Sign-off MUST fail while any entry is Open.
- **FR-023**: Each register entry MUST be Closed with evidence or Accepted with named reason; external penetration test or certification status MUST be recorded honestly.
- **FR-024**: Sign-off MUST emit a **dated go/no-go record** for a specific build id linking suite results, tiers, checksums, and register state.
- **FR-025**: Updating `docs/production-readiness.md` to a production-ready verdict MUST occur only through successful **go** sign-off for that build; no other path MAY change the verdict.
- **FR-026**: This feature MUST NOT implement behavior owned by `032`–`043`; it MUST invoke their tests and evidence as gate inputs.
- **FR-027**: Smaller production scope MUST be expressed via support tiers and opt-in, not via a separate gate or skipped checks for Supported surfaces.
- **FR-028**: First promotion candidate surfaces default to Redis, S3, and PostgreSQL document rows on three nodes; additional surfaces follow the same promotion rules without relaxing Supported requirements.
- **FR-029**: M1 (CI slice) MUST be deliverable without waiting for `032`–`043` completion; M2 (sign-off) MUST depend on applicable `032`–`043` features being green per Supported surface.
- **FR-030**: Implementing this spec MUST NOT set `docs/production-readiness.md` to production-ready until FR-024 go sign-off runs with complete evidence.

### Non-Functional Requirements

- **NFR-001**: Fast-tier required suites MUST complete within the duration bound recorded in `plan.md` on reference CI hardware, or PR throughput is considered failing the gate design.
- **NFR-002**: Full-tier required suites MUST complete within the duration bound recorded in `plan.md` or release cadence MUST be blocked until suites are split or optimized.
- **NFR-003**: Soak continuous duration, post-chaos heal time bound, rolling-upgrade cluster size, and fuzz maximum interval MUST be recorded in `plan.md`; gate tests MUST fail when actual durations exceed documented bounds.
- **NFR-004**: Gate automation MUST run durable I/O and fsync work on blocking pools per constitution II; soak and upgrade harnesses MUST NOT block request worker threads on fsync.

### Key Entities

- **Support tier**: Supported, Experimental, or Refused classification for a protocol or engine surface with linked evidence.
- **Suite tier**: **Fast** (PR subset), **full** (release superset including all fast tests), and **scheduled** (long/fuzz/soak); membership MAY overlap fast and full; every required test MUST appear in at least one tier.
- **Gate evidence bundle**: Versioned artifacts for upgrade, soak, stock clients, sizing, checksums, BOM, and conformance outputs for one build id.
- **Go/no-go record**: Dated decision for build **B** with links to evidence; only **go** authorizes verdict change.
- **Audit register entry**: Finding id, disposition (Open/Closed/Accepted), reason, and optional external test status.

## Success Criteria *(mandatory)*

- **SC-001**: PR with deliberate failing fast-tier test is merge-blocked; green fast tier allows merge.
- **SC-002**: Release tag with failing full-tier test is publication-blocked; green full tier allows publication.
- **SC-003**: `plan.md` lists fast/full/scheduled membership: fast ⊆ full for release tags, scheduled holds long/fuzz/soak, every required test assigned to at least one tier (MAY be both fast and full), none unassigned.
- **SC-004**: Scheduled tier failure (fuzz crash or missed schedule per FR-020) is visible and blocks scheduled-green status until resolved.
- **SC-005**: Experimental surface on production profile without opt-in refuses sessions by name.
- **SC-006**: Supported surface promotion links upgrade, soak, stock-client, sizing, and applicable `032`–`043` artifacts.
- **SC-007**: Rolling-upgrade fixture: zero acknowledged write loss from baseline **N** to **N+1** under load on independent processes; first candidate without prior published release documents baseline tag from `plan.md` or fails closed.
- **SC-008**: Rollback-past-limit fixture: named refusal citing documented limit.
- **SC-009**: Soak fixture: kills, partition, and disk-pressure scenarios complete; ack inventory 100% readable after heal within plan bounds; duration below plan minimum fails the test.
- **SC-010**: Stock-client matrices for first candidate Supported surfaces pass over TLS with provisioned principals.
- **SC-011**: Sizing artifacts exist per `043` method for each Supported surface at sign-off.
- **SC-012**: Vulnerability or license policy failure blocks merge/release.
- **SC-013**: Published release checksum verification passes; BOM present.
- **SC-014**: Starter dashboard panels populate; injected fault triggers starter alert within plan-documented evaluation window.
- **SC-015**: Audit register has zero Open entries at sign-off; includes required review sources and intent `33` named findings; each Closed or Accepted by name; Accepted entries include reason.
- **SC-016**: Incomplete sign-off produces no-go without changing `docs/production-readiness.md`.
- **SC-017**: Complete sign-off go record updates `docs/production-readiness.md` with build id, date, and Supported surface list only through FR-025 workflow.

## Assumptions

- Default gate scope is **full product** with **support tiers**; operators narrow Supported surfaces via tier inventory, not a forked gate.
- First Supported candidate set: **Redis**, **S3**, **PostgreSQL document rows** on **three** independent `spacestoraged` members at RF **3**; surfaces that require `042` five-process proof use five members in their gate fixtures.
- Sign-off soak minimum continuous duration default **4 hours**; scheduled smoke soak MAY use a shorter bound documented separately in `plan.md`.
- Post-chaos heal bound, fast/full suite duration caps, fuzz maximum interval (default **7 days**), rollback rule text, and rolling-upgrade **baseline tag** when no prior published release exists are chosen in `plan.md` and enforced by failing tests when exceeded or missing.
- GitHub Actions (or equivalent project CI) hosts workflows; cargo drives test execution.
- Stock clients are operator-installed binaries named in the matrix artifacts; exact versions are pinned in `plan.md` / contracts.
- External penetration test or certification is optional; honesty in the register is mandatory.
- `docs/production-readiness.md` stays **NOT PRODUCTION READY** until SC-017 succeeds after M2 implementation.

## Out of Scope

- Implementing snapshot restore, encryption, compaction, data-path correctness, durable format, or other behavior owned by `032`–`043`
- Invoicing, one-command multi-node start, and `/ui/*` polish beyond what those specs own
- Feature parity with emulated databases as a release criterion
- Performing or requiring external penetration test or certification as a hard gate (record status only)
- Declaring PRODUCTION READY in this specify phase or changing `docs/production-readiness.md` now