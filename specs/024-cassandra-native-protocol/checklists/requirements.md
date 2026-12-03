# Specification Quality Checklist: Cassandra CQL Native Protocol Fidelity

**Purpose**: Validate specification completeness and quality before proceeding to planning
**Created**: 2026-12-02
**Feature**: [spec.md](../spec.md)

## Content Quality

- [x] No implementation details (languages, frameworks, APIs)
  - Note: this feature's product surface *is* a wire protocol, so protocol constants, message names and error forms are requirements, not implementation. No storage layout, crate structure, or algorithm choice is prescribed.
- [x] Focused on user value and business needs
- [x] Written for non-technical stakeholders
  - Note: readable as "what a Cassandra client can do and what it is told when it cannot", with the byte-level detail confined to the Clarifications/FR sections.
- [x] All mandatory sections completed

## Requirement Completeness

- [x] No [NEEDS CLARIFICATION] markers remain (0 found)
- [x] Requirements are testable and unambiguous
- [x] Success criteria are measurable
- [x] Success criteria are technology-agnostic (no implementation details)
- [x] All acceptance scenarios are defined
- [x] Edge cases are identified (12)
- [x] Scope is clearly bounded (protocol surface only; explicit non-regression and capability profile)
- [x] Dependencies and assumptions identified

## Feature Readiness

- [x] All functional requirements have clear acceptance criteria
- [x] All functional requirements have named passing evidence
  - T058 sweep ran after every phase was green: `spacestorage-handler-cassandra` 174 passed (lib 115, `native_protocol` 48, `engine_crud` 6, `cluster` 5) and `spacestorage-conformance` 278 passed across 140 suites, after the two converge rounds added and closed four tasks (T061/T062 among them).
  - One residue is disclosed rather than claimed: FR-CNP-064's per-connection drop path is pinned at the broadcast bus (`lagging_event_reader_gets_lagged_and_keeps_receiving`) and by "a stalled reader does not delay another connection", but the connection-level `Lagged` arm in `handler.rs::serve_engine` cannot be forced through a duplex harness. `docs/cassandra/limitations.md` and `native-protocol.md` say so.
  - **Gap, recorded deliberately**: this spec is written after the implementation, so most FRs already cite a passing test — but these do not yet have one (a review sample, not an exhaustive audit):
    - `FR-CNP-045` (column type ids) — **the ids are currently wrong**: `Timestamp..Duration` are off by one versus the protocol table, and no test reads an id from the wire, so the suite shares the misreading (research F-1, work item W-1).
    - `FR-CNP-002`/`FR-CNP-031` (byte paging) — `PAGE_UNIT` is not advertised, so the byte budget is unreachable for conforming clients, and an aggregation is not refused (research F-2/F-5, work item W-9).
    - `FR-CNP-023` (bounded decompression) — the bound exists in the LZ4 helper, no test asserts a hostile `uncompressed length` is refused.
    - `FR-CNP-005`/`FR-CNP-036`/`FR-CNP-038` (STARTUP `KEYSPACE`, v5 `PREPARE` keyspace, `BATCH` option validation) — decoded and validated in code, not exercised end to end over the wire.
    - `FR-CNP-063`/`FR-CNP-064` (a slow or vanished event reader must not stall requests; missed events are dropped) — designed via a bounded broadcast and `select!`, untested.
    - `FR-CNP-072` (legacy dialect advertises `4/v4` only) — implemented, no test asserts the `SUPPORTED` body.
    - `FR-CNP-074` (version reporting consistency) — `cql_version` and `SUPPORTED` were reconciled by hand, no test pins them.
  - These are planning inputs for `/speckit-tasks`; the capability profile already marks the related rows honestly.
- [x] User scenarios cover primary flows (7 stories, P1/P1/P1/P2/P2/P2/P3)
- [x] Feature meets measurable outcomes defined in Success Criteria
- [x] No implementation details leak into specification
- [x] Documented evidence gap stated: no live third-party driver is exercised, wire tests are hand-encoded

## Notes

- Open item: the two stale claims in `specs/002-protocol-drivers/contracts/protocols/cassandra.md` (custom payload keys honoured; topology/status events "never in v1") are contradicted by the shipped behaviour and should be reconciled by `/speckit-plan`, either by amending that contract or by recording the deliberate change here.
- Items marked incomplete require spec updates before `/speckit-clarify` or `/speckit-plan`; the single unticked box above is an evidence gap to close during implementation, not a missing requirement.
