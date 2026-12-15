//! Source-domain log, leaderless apply, and durable quorum (012).

pub mod accept;
pub mod apply;
pub mod coordinator;
pub mod fence;
pub mod follower;
pub mod record;
pub mod source_log;
pub mod stream;

pub use accept::{DurableAccept, ReplicationApply};
pub use apply::{ApplyError, ApplyOutcome, VersionedValue, apply_record};
pub use coordinator::{
    QuorumCoordinator, QuorumError, ReadReport, ReplicaAck, ReplicaTarget, WriteOutcome, WriteReport,
    coordinate_read, coordinate_read_pinned, coordinate_write, coordinate_write_pinned,
    dial_replica, dial_replica_raw,
};
pub use record::{InventoryResponse, InventoryRow, ReplicationFrame, ReplicationRecord};
pub use source_log::{SourceLog, SourceLogError, SourceLogPosition};
