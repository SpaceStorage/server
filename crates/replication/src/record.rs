//! Leaderless replication frames: `ReplicationPut` / `ReplicationDelete` (and read).

use serde::{Deserialize, Serialize};
use spacestorage_clocks::HlcStamp;
use spacestorage_types::{ExpectedVersion, IdempotencyToken, StorageModeChoice};
use uuid::Uuid;

/// One durable catalog mutation. `Delete` is a tombstone; `value` is empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplicationRecord {
    Put {
        op_id: Uuid,
        container_id: Uuid,
        key: Vec<u8>,
        value: Vec<u8>,
        hlc: HlcStamp,
        storage_mode: StorageModeChoice,
        domain: String,
        placement_generation: u64,
        /// Carried for phase 9's de-duplication. `None` on every pre-`030` frame.
        #[serde(default)]
        idempotency: Option<IdempotencyToken>,
        /// Carried for phase 9's compare. `None` on every pre-`030` frame.
        #[serde(default)]
        expected: Option<ExpectedVersion>,
    },
    Delete {
        op_id: Uuid,
        container_id: Uuid,
        key: Vec<u8>,
        hlc: HlcStamp,
        storage_mode: StorageModeChoice,
        domain: String,
        placement_generation: u64,
        #[serde(default)]
        idempotency: Option<IdempotencyToken>,
        #[serde(default)]
        expected: Option<ExpectedVersion>,
    },
}

/// Wire frame. `Read` carries no new HLC; a repair resends the winner record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplicationFrame {
    Put {
        op_id: Uuid,
        container_id: Uuid,
        key: Vec<u8>,
        value: Vec<u8>,
        hlc: HlcStamp,
        storage_mode: StorageModeChoice,
        domain: String,
        placement_generation: u64,
        /// Additive (`030` T023): an old frame decodes with `None` and a new one
        /// round-trips. The de-duplication semantics land in phase 9 (T091).
        #[serde(default)]
        idempotency: Option<IdempotencyToken>,
        /// Additive (`030` T023): the compare semantics land in phase 9 (T098).
        #[serde(default)]
        expected: Option<ExpectedVersion>,
    },
    Delete {
        op_id: Uuid,
        container_id: Uuid,
        key: Vec<u8>,
        hlc: HlcStamp,
        storage_mode: StorageModeChoice,
        domain: String,
        placement_generation: u64,
        #[serde(default)]
        idempotency: Option<IdempotencyToken>,
        #[serde(default)]
        expected: Option<ExpectedVersion>,
    },
    Read {
        container_id: Uuid,
        key: Vec<u8>,
        domain: String,
        placement_generation: u64,
    },
    Inventory {
        container_id: Uuid,
        domain: String,
        placement_generation: u64,
    },
}

/// `Inventory` response rows (byte-copy contract).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryRow {
    pub op_id: Uuid,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub tombstone: bool,
    pub hlc: HlcStamp,
    pub storage_mode: StorageModeChoice,
    pub domain: String,
    pub placement_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryResponse {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub rows: Vec<InventoryRow>,
}

impl ReplicationRecord {
    pub fn op_id(&self) -> Uuid {
        match self {
            Self::Put { op_id, .. } | Self::Delete { op_id, .. } => *op_id,
        }
    }

    pub fn container_id(&self) -> Uuid {
        match self {
            Self::Put { container_id, .. } | Self::Delete { container_id, .. } => *container_id,
        }
    }

    pub fn key(&self) -> &[u8] {
        match self {
            Self::Put { key, .. } | Self::Delete { key, .. } => key,
        }
    }

    pub fn hlc(&self) -> &HlcStamp {
        match self {
            Self::Put { hlc, .. } | Self::Delete { hlc, .. } => hlc,
        }
    }

    pub fn storage_mode(&self) -> StorageModeChoice {
        match self {
            Self::Put { storage_mode, .. } | Self::Delete { storage_mode, .. } => *storage_mode,
        }
    }

    pub fn domain(&self) -> &str {
        match self {
            Self::Put { domain, .. } | Self::Delete { domain, .. } => domain,
        }
    }

    pub fn placement_generation(&self) -> u64 {
        match self {
            Self::Put {
                placement_generation,
                ..
            }
            | Self::Delete {
                placement_generation,
                ..
            } => *placement_generation,
        }
    }

    pub fn tombstone(&self) -> bool {
        matches!(self, Self::Delete { .. })
    }

    pub fn idempotency(&self) -> Option<IdempotencyToken> {
        match self {
            Self::Put { idempotency, .. } | Self::Delete { idempotency, .. } => *idempotency,
        }
    }

    pub fn value(&self) -> &[u8] {
        match self {
            Self::Put { value, .. } => value,
            Self::Delete { .. } => b"",
        }
    }

    pub fn to_frame(&self) -> ReplicationFrame {
        match self {
            Self::Put {
                op_id,
                container_id,
                key,
                value,
                hlc,
                storage_mode,
                domain,
                placement_generation,
                idempotency,
                expected,
            } => ReplicationFrame::Put {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                value: value.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
                idempotency: *idempotency,
                expected: expected.clone(),
            },
            Self::Delete {
                op_id,
                container_id,
                key,
                hlc,
                storage_mode,
                domain,
                placement_generation,
                idempotency,
                expected,
            } => ReplicationFrame::Delete {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
                idempotency: *idempotency,
                expected: expected.clone(),
            },
        }
    }
}

impl ReplicationFrame {
    pub fn record(&self) -> Option<ReplicationRecord> {
        match self {
            Self::Put {
                op_id,
                container_id,
                key,
                value,
                hlc,
                storage_mode,
                domain,
                placement_generation,
                idempotency,
                expected,
            } => Some(ReplicationRecord::Put {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                value: value.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
                idempotency: *idempotency,
                expected: expected.clone(),
            }),
            Self::Delete {
                op_id,
                container_id,
                key,
                hlc,
                storage_mode,
                domain,
                placement_generation,
                idempotency,
                expected,
            } => Some(ReplicationRecord::Delete {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
                idempotency: *idempotency,
                expected: expected.clone(),
            }),
            Self::Read { .. } | Self::Inventory { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::{ExpectedVersion, IdempotencyToken};

    /// A literal line written by the pre-`030` encoder: no `idempotency`, no
    /// `expected`. It must keep decoding, so a rolling upgrade cannot turn an
    /// in-flight frame into an error.
    const OLD_PUT_RECORD: &str = r#"{"kind":"put","op_id":"00000000-0000-0000-0000-00000000000a","container_id":"00000000-0000-0000-0000-0000000000b1","key":[107],"value":[118],"hlc":{"domain_id":"lab","physical_micros":1700000000000000,"logical":0,"node_id":"00000000-0000-0000-0000-000000000007"},"storage_mode":"Persistent","domain":"default","placement_generation":1}"#;

    const OLD_DELETE_RECORD: &str = r#"{"kind":"delete","op_id":"00000000-0000-0000-0000-00000000000a","container_id":"00000000-0000-0000-0000-0000000000b1","key":[107],"hlc":{"domain_id":"lab","physical_micros":1700000000000000,"logical":0,"node_id":"00000000-0000-0000-0000-000000000007"},"storage_mode":"Persistent","domain":"default","placement_generation":1}"#;

    fn stamp() -> HlcStamp {
        HlcStamp {
            domain_id: "lab".into(),
            physical_micros: 1_700_000_000_000_000,
            logical: 0,
            node_id: Uuid::from_u128(7),
        }
    }

    #[test]
    fn a_pre_change_put_record_decodes_with_no_token_and_no_expectation() {
        let record: ReplicationRecord = serde_json::from_str(OLD_PUT_RECORD).expect("old frame");
        match record {
            ReplicationRecord::Put {
                idempotency,
                expected,
                ..
            } => {
                assert_eq!(idempotency, None);
                assert_eq!(expected, None);
            }
            other => panic!("expected a put, got {other:?}"),
        }
    }

    #[test]
    fn a_pre_change_delete_record_decodes_with_no_token_and_no_expectation() {
        let record: ReplicationRecord = serde_json::from_str(OLD_DELETE_RECORD).expect("old frame");
        match record {
            ReplicationRecord::Delete {
                idempotency,
                expected,
                ..
            } => {
                assert_eq!(idempotency, None);
                assert_eq!(expected, None);
            }
            other => panic!("expected a delete, got {other:?}"),
        }
    }

    #[test]
    fn a_pre_change_frame_decodes_with_no_token_and_no_expectation() {
        for json in [OLD_PUT_RECORD, OLD_DELETE_RECORD] {
            let frame: ReplicationFrame = serde_json::from_str(json).expect("old frame");
            match frame {
                ReplicationFrame::Put {
                    idempotency,
                    expected,
                    ..
                }
                | ReplicationFrame::Delete {
                    idempotency,
                    expected,
                    ..
                } => {
                    assert_eq!(idempotency, None);
                    assert_eq!(expected, None);
                }
                other => panic!("expected a put or delete frame, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_frame_carrying_a_token_and_an_expectation_round_trips() {
        let token = IdempotencyToken::from_bytes([0x5a; 16]);
        let exact = ExpectedVersion::Exact {
            op_id: Uuid::from_u128(0xc0),
            hlc: stamp(),
        };
        let frames = vec![
            ReplicationFrame::Put {
                op_id: Uuid::from_u128(0xa),
                container_id: Uuid::from_u128(0xb1),
                key: b"k".to_vec(),
                value: b"v".to_vec(),
                hlc: stamp(),
                storage_mode: StorageModeChoice::Persistent,
                domain: "default".into(),
                placement_generation: 1,
                idempotency: Some(token),
                expected: Some(exact.clone()),
            },
            ReplicationFrame::Delete {
                op_id: Uuid::from_u128(0xa),
                container_id: Uuid::from_u128(0xb1),
                key: b"k".to_vec(),
                hlc: stamp(),
                storage_mode: StorageModeChoice::Persistent,
                domain: "default".into(),
                placement_generation: 1,
                idempotency: Some(token),
                expected: Some(exact.clone()),
            },
        ];
        for frame in frames {
            let json = serde_json::to_string(&frame).expect("serialize");
            let back: ReplicationFrame = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, frame, "a new frame round-trips");
        }

        let records = vec![
            ReplicationRecord::Put {
                op_id: Uuid::from_u128(0xa),
                container_id: Uuid::from_u128(0xb1),
                key: b"k".to_vec(),
                value: b"v".to_vec(),
                hlc: stamp(),
                storage_mode: StorageModeChoice::Persistent,
                domain: "default".into(),
                placement_generation: 1,
                idempotency: Some(token),
                expected: Some(exact.clone()),
            },
            ReplicationRecord::Delete {
                op_id: Uuid::from_u128(0xa),
                container_id: Uuid::from_u128(0xb1),
                key: b"k".to_vec(),
                hlc: stamp(),
                storage_mode: StorageModeChoice::Persistent,
                domain: "default".into(),
                placement_generation: 1,
                idempotency: Some(token),
                expected: Some(exact),
            },
        ];
        for record in records {
            let json = serde_json::to_string(&record).expect("serialize");
            let back: ReplicationRecord = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, record, "a new record round-trips");
        }
    }

    #[test]
    fn the_frame_extension_is_additive_only() {
        // The old fields keep their names and shapes: only the two `Option`
        // fields are new, and neither is required to decode.
        let frame: ReplicationFrame = serde_json::from_str(OLD_PUT_RECORD).expect("old frame");
        let json = serde_json::to_string(&frame).expect("serialize");
        let back: ReplicationFrame = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, frame);
    }
}
