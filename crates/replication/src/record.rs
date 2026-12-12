//! Leaderless replication frames: `ReplicationPut` / `ReplicationDelete` (and read).

use serde::{Deserialize, Serialize};
use spacestorage_clocks::HlcStamp;
use spacestorage_types::StorageModeChoice;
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
    },
    Delete {
        op_id: Uuid,
        container_id: Uuid,
        key: Vec<u8>,
        hlc: HlcStamp,
        storage_mode: StorageModeChoice,
        domain: String,
        placement_generation: u64,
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
    },
    Delete {
        op_id: Uuid,
        container_id: Uuid,
        key: Vec<u8>,
        hlc: HlcStamp,
        storage_mode: StorageModeChoice,
        domain: String,
        placement_generation: u64,
    },
    Read {
        container_id: Uuid,
        key: Vec<u8>,
        domain: String,
        placement_generation: u64,
    },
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
            } => ReplicationFrame::Put {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                value: value.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
            },
            Self::Delete {
                op_id,
                container_id,
                key,
                hlc,
                storage_mode,
                domain,
                placement_generation,
            } => ReplicationFrame::Delete {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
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
            } => Some(ReplicationRecord::Put {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                value: value.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
            }),
            Self::Delete {
                op_id,
                container_id,
                key,
                hlc,
                storage_mode,
                domain,
                placement_generation,
            } => Some(ReplicationRecord::Delete {
                op_id: *op_id,
                container_id: *container_id,
                key: key.clone(),
                hlc: hlc.clone(),
                storage_mode: *storage_mode,
                domain: domain.clone(),
                placement_generation: *placement_generation,
            }),
            Self::Read { .. } => None,
        }
    }
}
