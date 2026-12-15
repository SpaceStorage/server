# Specification Quality Checklist: Unified Durable Commit Path

**Purpose**: Validate specification completeness and quality before proceeding to planning
**Created**: 2026-12-14
**Feature**: [spec.md](../spec.md)

## Content Quality

- [x] No implementation details (languages, frameworks, APIs)
- [x] Focused on user value and business needs
- [x] Written for non-technical stakeholders
- [x] All mandatory sections completed

## Requirement Completeness

- [x] No [NEEDS CLARIFICATION] markers remain — FR-026 was the only marker and is now a written rule (key-level leadership from the control plane); zero markers remain after the 2026-12-14 clarify session
- [x] Requirements are testable and unambiguous
- [x] Success criteria are measurable
- [x] Success criteria are technology-agnostic (no implementation details)
- [x] All acceptance scenarios are defined
- [x] Edge cases are identified
- [x] Scope is clearly bounded
- [x] Dependencies and assumptions identified

## Feature Readiness

- [x] All functional requirements have clear acceptance criteria
- [x] User scenarios cover primary flows
- [x] Feature meets measurable outcomes defined in Success Criteria
- [x] No implementation details leak into specification

## Notes

- **Repo-style override (deliberate).** This repository specifies at the level of
  named contracts, metric series, headers, and error names — see
  `specs/028-operational-cluster/spec.md` and
  `specs/029-replica-drain-rebalance/spec.md`. The first three Content Quality
  items and the "technology-agnostic success criteria" item are therefore
  satisfied in the repo's sense, not in the generic business-stakeholder sense:
  no language or framework is mandated, but crate-independent contract names,
  wire headers, and error codes are named on purpose because they are the
  product surface being fixed. This was an explicit instruction for `030`.
- **The former FR-026 marker is resolved (2026-12-14 clarify session).** Mutable
  collection values are mutated only under key-level leadership from the control
  plane; a non-leader forwards or refuses by name, and whole-key last-writer-wins
  is the documented, lossy interim until leadership routing is live. The same
  session fixed three more decisions: the synchronous catalog durable-put hook
  performs no persistent write in production and returns `commit_requires_async`
  (only the definition cache stays synchronous); level arithmetic is over the
  committed replica view with an explicit durable/non-durable split, so `QUORUM`
  of one eligible replica is the local apply and memory replicas count zero
  durable acknowledgements; and the `expected`-version compare is wired only for
  Cassandra LWT and Redis `NX`/`XX`, with S3/WebDAV conditional headers, MongoDB
  `findAndModify`, and PostgreSQL conditional forms refused by name. Sections
  touched: Clarifications (new), FR-003, FR-009, FR-013, FR-015, FR-017, FR-023,
  FR-026, CC-001, Edge Cases, Key Entities (Commit request), Delivers (Milestone 4),
  SC-007, What this delivery ships, What stays deferred, Assumptions.
- **Every other decision from the input brief and `docs/unified-commit-path-plan.md` §4**
  is encoded as a requirement or an assumption, not reopened as a question.
- **Review-gate revision (2026-12-14, three corrections only).**
  (1) User Story 1 scenario 5 no longer claims a universal cross-protocol
  encoding; it now states the datatype-owned canonical unit and limits
  cross-protocol access to types with a single encoding.
  (2) The idempotency contract is now one rule in FR-007, User Story 2
  scenarios 1–2 and preamble, Edge Cases, Key Entities, SC-003, Assumptions and
  [What stays deferred](../spec.md#what-stays-deferred): the record is the current
  committed version's token, replay holds only while no newer version exists, and
  a superseded token becomes a new operation that can overwrite the newer value.
  The previous "no rule may resurrect the older bytes" claim and the
  contradiction with the superseded-token rule are removed.
  (3) SC-008 now names the `os_regression_fence_suites_are_unchanged` pin for
  `ts_matrix_audit.rs` as a gate repair, so the conformance gate is explicit
  about the known red.
  FR-026, the deferred-engine scope, and all other requirements are unchanged.
- **Acceptance is process-level only.** Every scenario names independent
  `spacestoraged` processes and a kill/restart step. No in-process lab is
  acceptance, matching `028` and `029`.
- **Deferred set is explicit.** [What stays deferred](../spec.md#what-stays-deferred)
  carries decisions 10, the idempotency-token-history limitation, the two new
  rows from the clarify session (conditional wires beyond Cassandra LWT and Redis
  `NX`/`XX`; element-granular commit keys while leadership routing is not yet
  live), the `009` ledger rows this feature does not touch, and the
  ClickHouse/OpenSearch/vector/timeseries mount point.
- **Validation iterations**: 3 (initial write; the three review-gate
  corrections above; the four clarify answers of 2026-12-14). Requirements,
  scenarios, success criteria, scope, and assumptions are consistent after
  iteration 3, and no `[NEEDS CLARIFICATION]` marker remains.
