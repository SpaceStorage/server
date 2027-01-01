# Intent 22 — Encryption at rest on the live commit path

**Proposed spec:** `033-commit-path-encryption-at-rest`

## Problem

Containers can declare encryption, WAL helpers can encrypt when given a data key, and boot restore can decrypt. The live commit path writes WAL and version-log payloads with no data key. A stolen disk or copied data directory yields tenant payloads even when the container declared encryption.

## Outcome

When a container declares encryption, acknowledged persistent writes store ciphertext in WAL and version-log payloads. Restart without the key refuses or marks the container unavailable by name. Restart with the key returns plaintext. Unencrypted containers remain an explicit operator choice. Encrypted backup and restore require the specified key refs and, after intent 21, restore ciphertext through the durable restore path.

## In scope

- Live commit-path encryption using the container data key
- Version-log payload protection consistent with WAL
- Restart, key-missing, and stolen-media tests that inspect durable bytes
- Backup/restore of encrypted containers with specified key refs
- Encryption MUST NOT weaken durable-ack semantics

## Out of scope

- Confidential computing / enclaves
- Rewriting historical plaintext under a new key (transform/`010`)
- Changing the opt-in nature of encryption
- Writing new ciphers for the ClickHouse, OpenSearch, vector, or time-series engines. Honest behavior is in scope: declaring encryption for a container whose engine does not encrypt on the running node is refused by name, never accepted and stored as plaintext
- Snapshot restore durability itself (intent 21)
