//! Pure LWW apply for one key. No I/O: the caller appends the WAL only on [`ApplyOutcome::Applied`].

use crate::record::ReplicationRecord;
use serde::{Deserialize, Serialize};
use spacestorage_clocks::{HlcCompareError, HlcStamp};
use spacestorage_types::{IdempotencyToken, StorageModeChoice};
use std::cmp::Ordering;
use uuid::Uuid;

/// Version stored per key. `tombstone` is the delete bit; `value` is empty then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionedValue {
    pub op_id: Uuid,
    pub container_id: Uuid,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub tombstone: bool,
    pub hlc: HlcStamp,
    pub storage_mode: StorageModeChoice,
    pub domain: String,
    pub placement_generation: u64,
    pub idempotency: Option<IdempotencyToken>,
}

impl VersionedValue {
    pub fn from_record(record: &ReplicationRecord) -> Self {
        Self {
            op_id: record.op_id(),
            container_id: record.container_id(),
            key: record.key().to_vec(),
            value: record.value().to_vec(),
            tombstone: record.tombstone(),
            hlc: record.hlc().clone(),
            storage_mode: record.storage_mode(),
            domain: record.domain().to_string(),
            placement_generation: record.placement_generation(),
            idempotency: record.idempotency(),
        }
    }

    /// Body equality ignores `op_id` (the idempotency key is compared separately)
    /// and `placement_generation` (placement metadata, not client body): a
    /// drain/rebalance copy re-stamps a row under the current placement
    /// generation while keeping the same `op_id` and body.
    pub fn same_body(&self, other: &Self) -> bool {
        self.container_id == other.container_id
            && self.key == other.key
            && self.value == other.value
            && self.tombstone == other.tombstone
            && self.hlc == other.hlc
            && self.storage_mode == other.storage_mode
            && self.domain == other.domain
            && self.idempotency == other.idempotency
    }

    pub fn to_record(&self) -> ReplicationRecord {
        if self.tombstone {
            ReplicationRecord::Delete {
                op_id: self.op_id,
                container_id: self.container_id,
                key: self.key.clone(),
                hlc: self.hlc.clone(),
                storage_mode: self.storage_mode,
                domain: self.domain.clone(),
                placement_generation: self.placement_generation,
                idempotency: self.idempotency,
                expected: None,
            }
        } else {
            ReplicationRecord::Put {
                op_id: self.op_id,
                container_id: self.container_id,
                key: self.key.clone(),
                value: self.value.clone(),
                hlc: self.hlc.clone(),
                storage_mode: self.storage_mode,
                domain: self.domain.clone(),
                placement_generation: self.placement_generation,
                idempotency: self.idempotency,
                expected: None,
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied(VersionedValue),
    Duplicate,
    /// Same client token as the stored version but different encoded bytes or tombstone bit.
    IdempotencyConflict,
    RejectedConflict,
    StaleNoop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    CrossDomain,
}

impl From<HlcCompareError> for ApplyError {
    fn from(value: HlcCompareError) -> Self {
        match value {
            HlcCompareError::CrossDomain => Self::CrossDomain,
        }
    }
}

/// Compare `(physical, logical, node_id, op_id)`.
pub fn version_ord(
    stored: &VersionedValue,
    incoming: &VersionedValue,
) -> Result<Ordering, ApplyError> {
    let hlc = stored.hlc.compare(&incoming.hlc)?;
    Ok(hlc.then(stored.op_id.cmp(&incoming.op_id)))
}

/// Decide whether `incoming` appends. Pure: no fsync, no clock tick.
pub fn apply_record(
    stored: Option<&VersionedValue>,
    incoming: &ReplicationRecord,
) -> Result<ApplyOutcome, ApplyError> {
    let incoming_version = VersionedValue::from_record(incoming);
    let Some(stored) = stored else {
        return Ok(ApplyOutcome::Applied(incoming_version));
    };
    if let (Some(in_tok), Some(st_tok)) = (incoming.idempotency(), stored.idempotency) {
        if in_tok == st_tok {
            return if stored.container_id == incoming_version.container_id
                && stored.key == incoming_version.key
                && stored.value == incoming_version.value
                && stored.tombstone == incoming_version.tombstone
            {
                Ok(ApplyOutcome::Duplicate)
            } else {
                Ok(ApplyOutcome::IdempotencyConflict)
            };
        }
    }
    if stored.op_id == incoming_version.op_id {
        return if stored.same_body(&incoming_version) {
            Ok(ApplyOutcome::Duplicate)
        } else {
            Ok(ApplyOutcome::RejectedConflict)
        };
    }
    match version_ord(stored, &incoming_version)? {
        Ordering::Greater | Ordering::Equal => Ok(ApplyOutcome::StaleNoop),
        Ordering::Less => Ok(ApplyOutcome::Applied(incoming_version)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::StorageModeChoice;

    fn stamp(physical: u64, logical: u32, node: u128) -> HlcStamp {
        HlcStamp {
            domain_id: "lab".into(),
            physical_micros: physical,
            logical,
            node_id: Uuid::from_u128(node),
        }
    }

    fn put(op: u128, physical: u64, value: &[u8]) -> ReplicationRecord {
        ReplicationRecord::Put {
            op_id: Uuid::from_u128(op),
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            value: value.to_vec(),
            hlc: stamp(physical, 0, 1),
            storage_mode: StorageModeChoice::Persistent,
            domain: "lab".into(),
            placement_generation: 1,
            idempotency: None,
            expected: None,
        }
    }

    fn delete(op: u128, physical: u64) -> ReplicationRecord {
        ReplicationRecord::Delete {
            op_id: Uuid::from_u128(op),
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            hlc: stamp(physical, 0, 1),
            storage_mode: StorageModeChoice::Persistent,
            domain: "lab".into(),
            placement_generation: 1,
            idempotency: None,
            expected: None,
        }
    }

    #[test]
    fn first_put_applies() {
        let incoming = put(1, 10, b"v");
        match apply_record(None, &incoming).unwrap() {
            ApplyOutcome::Applied(v) => {
                assert!(!v.tombstone);
                assert_eq!(v.value, b"v");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn same_op_same_body_is_duplicate() {
        let incoming = put(1, 10, b"v");
        let stored = VersionedValue::from_record(&incoming);
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::Duplicate
        );
    }

    #[test]
    fn same_op_same_body_restamped_generation_is_duplicate() {
        let stored = VersionedValue::from_record(&put(1, 10, b"v"));
        let mut incoming = put(1, 10, b"v");
        if let ReplicationRecord::Put {
            placement_generation,
            ..
        } = &mut incoming
        {
            *placement_generation = 2;
        }
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::Duplicate
        );
    }

    #[test]
    fn same_op_different_body_conflicts() {
        let stored = VersionedValue::from_record(&put(1, 10, b"v"));
        let incoming = put(1, 99, b"other");
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::RejectedConflict
        );
    }

    #[test]
    fn older_hlc_is_stale_noop() {
        let stored = VersionedValue::from_record(&put(2, 50, b"new"));
        let incoming = put(1, 10, b"old");
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::StaleNoop
        );
    }

    #[test]
    fn newer_hlc_applies() {
        let stored = VersionedValue::from_record(&put(1, 10, b"old"));
        let incoming = put(2, 50, b"new");
        match apply_record(Some(&stored), &incoming).unwrap() {
            ApplyOutcome::Applied(v) => assert_eq!(v.value, b"new"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn equal_hlc_breaks_ties_on_op_id() {
        let mut older = put(1, 10, b"a");
        let mut newer = put(2, 10, b"b");
        if let ReplicationRecord::Put { hlc, .. } = &mut older {
            hlc.node_id = Uuid::from_u128(7);
        }
        if let ReplicationRecord::Put { hlc, .. } = &mut newer {
            hlc.node_id = Uuid::from_u128(7);
        }
        let stored = VersionedValue::from_record(&newer);
        assert_eq!(
            apply_record(Some(&stored), &older).unwrap(),
            ApplyOutcome::StaleNoop
        );
        let stored = VersionedValue::from_record(&older);
        assert!(matches!(
            apply_record(Some(&stored), &newer).unwrap(),
            ApplyOutcome::Applied(_)
        ));
    }

    #[test]
    fn logical_and_node_id_order_before_op_id() {
        let mut low = put(9, 10, b"a");
        let mut high = put(1, 10, b"b");
        if let ReplicationRecord::Put { hlc, .. } = &mut low {
            hlc.logical = 1;
            hlc.node_id = Uuid::from_u128(2);
        }
        if let ReplicationRecord::Put { hlc, .. } = &mut high {
            hlc.logical = 2;
            hlc.node_id = Uuid::from_u128(1);
        }
        let stored = VersionedValue::from_record(&low);
        assert!(matches!(
            apply_record(Some(&stored), &high).unwrap(),
            ApplyOutcome::Applied(_)
        ));
    }

    #[test]
    fn older_put_after_delete_is_stale() {
        let stored = VersionedValue::from_record(&delete(2, 80));
        assert!(stored.tombstone);
        let incoming = put(3, 10, b"resurrect-too-late");
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::StaleNoop
        );
    }

    #[test]
    fn newer_put_after_delete_applies() {
        let stored = VersionedValue::from_record(&delete(2, 10));
        let incoming = put(3, 80, b"alive");
        match apply_record(Some(&stored), &incoming).unwrap() {
            ApplyOutcome::Applied(v) => {
                assert!(!v.tombstone);
                assert_eq!(v.value, b"alive");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn delete_tombstone_newer_than_put() {
        let stored = VersionedValue::from_record(&put(1, 10, b"v"));
        let incoming = delete(4, 20);
        match apply_record(Some(&stored), &incoming).unwrap() {
            ApplyOutcome::Applied(v) => {
                assert!(v.tombstone);
                assert!(v.value.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn same_op_put_versus_delete_conflicts() {
        let stored = VersionedValue::from_record(&put(1, 10, b"v"));
        let incoming = delete(1, 10);
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::RejectedConflict
        );
    }

    #[test]
    fn cross_domain_errors() {
        let stored = VersionedValue::from_record(&put(1, 10, b"v"));
        let mut incoming = put(2, 20, b"x");
        if let ReplicationRecord::Put { hlc, .. } = &mut incoming {
            hlc.domain_id = "other".into();
        }
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap_err(),
            ApplyError::CrossDomain
        );
    }

    /// Fold a log the way replay does: append only on `Applied`.
    fn fold_log(log: &[ReplicationRecord]) -> (Option<VersionedValue>, Vec<Uuid>) {
        let mut stored = None;
        let mut appended = Vec::new();
        for record in log {
            match apply_record(stored.as_ref(), record).unwrap() {
                ApplyOutcome::Applied(v) => {
                    appended.push(v.op_id);
                    stored = Some(v);
                }
                ApplyOutcome::Duplicate
                | ApplyOutcome::StaleNoop
                | ApplyOutcome::RejectedConflict
                | ApplyOutcome::IdempotencyConflict => {}
            }
        }
        (stored, appended)
    }

    fn put_with_token(
        op: u128,
        physical: u64,
        value: &[u8],
        token: IdempotencyToken,
    ) -> ReplicationRecord {
        let mut record = put(op, physical, value);
        if let ReplicationRecord::Put {
            idempotency, ..
        } = &mut record
        {
            *idempotency = Some(token);
        }
        record
    }

    #[test]
    fn same_token_and_body_replays_stored_op_id() {
        let token = IdempotencyToken::from_bytes([7; 16]);
        let stored = {
            let first = put_with_token(1, 10, b"v", token);
            let mut version = VersionedValue::from_record(&first);
            version.idempotency = Some(token);
            version
        };
        let retry = put_with_token(2, 99, b"v", token);
        assert_eq!(
            apply_record(Some(&stored), &retry).unwrap(),
            ApplyOutcome::Duplicate
        );
        assert_eq!(stored.op_id, Uuid::from_u128(1));
    }

    #[test]
    fn same_token_different_bytes_is_idempotency_conflict() {
        let token = IdempotencyToken::from_bytes([8; 16]);
        let stored = {
            let first = put_with_token(1, 10, b"v", token);
            let mut version = VersionedValue::from_record(&first);
            version.idempotency = Some(token);
            version
        };
        let conflict = put_with_token(2, 99, b"other", token);
        assert_eq!(
            apply_record(Some(&stored), &conflict).unwrap(),
            ApplyOutcome::IdempotencyConflict
        );
    }

    #[test]
    fn same_op_id_different_token_is_op_id_conflict() {
        let token_a = IdempotencyToken::from_bytes([1; 16]);
        let token_b = IdempotencyToken::from_bytes([2; 16]);
        let stored = {
            let first = put_with_token(1, 10, b"v", token_a);
            let mut version = VersionedValue::from_record(&first);
            version.idempotency = Some(token_a);
            version
        };
        let incoming = put_with_token(1, 10, b"v", token_b);
        assert_eq!(
            apply_record(Some(&stored), &incoming).unwrap(),
            ApplyOutcome::RejectedConflict
        );
    }

    #[test]
    fn fold_keeps_winner_when_older_record_follows() {
        // The older put is the record compaction would drop. File order must not resurrect it.
        let log = vec![
            put(3, 30, b"v3"),
            put(1, 10, b"v1"),
            delete(2, 20),
            put(3, 30, b"v3"),
        ];
        let (stored, appended) = fold_log(&log);
        let stored = stored.unwrap();
        assert_eq!(stored.op_id, Uuid::from_u128(3));
        assert_eq!(stored.value, b"v3");
        assert!(!stored.tombstone);
        assert_eq!(appended, vec![Uuid::from_u128(3)]);
    }

    #[test]
    fn repair_of_older_version_does_not_append_and_duplicate_is_noop() {
        let log = vec![put(3, 30, b"v3"), put(2, 20, b"v2"), put(3, 30, b"v3")];
        let (stored, appended) = fold_log(&log);
        let stored = stored.unwrap();
        assert_eq!(stored.value, b"v3");
        assert_eq!(stored.op_id, Uuid::from_u128(3));
        assert_eq!(appended, vec![Uuid::from_u128(3)]);
    }

    #[test]
    fn tombstone_survives_a_later_older_put_in_the_fold() {
        let log = vec![put(1, 10, b"v"), delete(4, 40), put(2, 20, b"late-old")];
        let (stored, appended) = fold_log(&log);
        let stored = stored.unwrap();
        assert!(stored.tombstone);
        assert_eq!(stored.op_id, Uuid::from_u128(4));
        assert_eq!(appended, vec![Uuid::from_u128(1), Uuid::from_u128(4)]);
    }
}
