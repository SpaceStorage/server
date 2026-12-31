# Intent 29 — Operator recovery runbooks and product inventory

**Proposed spec:** `040-operator-recovery-runbooks`

Split from intent 24 so stock-client and packaging fixes can land independently. Restore and replace runbooks wait until intents 21 and 27 land.

## Problem

There is no production bootstrap, join, failover, restore, upgrade, drain, or node-replace runbook. README still omits MongoDB and Prometheus from the protocol table and still names an older Rust toolchain than `rust-toolchain.toml`. Operators cannot follow written recovery procedures.

## Outcome

Written runbooks cover bootstrap, join, failover, snapshot restore, upgrade, drain, and node replace. Each runbook names the commands and the success check. README protocol inventory matches the shipped daemon. Documented toolchain matches the repository toolchain. Restore and replace procedures describe the verified behavior of intents 21 and 27, not the pre-fix defects.

## In scope

- Operator runbooks: bootstrap, join, failover, restore, upgrade, drain, replace
- Each runbook names a verification command
- README/protocol inventory matching the shipped daemon, including MongoDB and Prometheus
- Toolchain/docs version alignment
- Restore runbook after intent 21; replace runbook after intent 27

## Out of scope

- One-command multi-daemon orchestration
- Declaring PRODUCTION READY
- Implementing restore durability (intent 21)
- Implementing replace/decommission (intent 27)
- Stock `psql`, TLS PostgreSQL, CLI validate, and packaging (intent 24)
