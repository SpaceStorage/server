//! Persist container row deletes through DriveWal (`013`↔`026` seam).
//!
//! A delete record carries the raw row key as its payload — the same shape
//! [`crate::restore`] applies with `ContentStore::delete` — so restore and the
//! live in-memory row store agree after a reboot.

use crate::error::StorageError;
use crate::wal::{DriveWal, WalRecordType};
use spacestorage_types::{StorageModeChoice, WriteAck};
use uuid::Uuid;

/// Synchronous durable delete for the catalog durable hook.
///
/// Mirrors [`crate::kv_put::put_durable_blocking`]: append + fsync on the
/// calling (blocking) thread, no runtime timer or `Handle::block_on` bridging,
/// so it is safe while the caller holds the catalog `std::sync::RwLock`.
pub fn delete_durable_blocking(
    wal: &DriveWal,
    container_id: Uuid,
    stamp: u64,
    key: &[u8],
    mode: StorageModeChoice,
) -> Result<(u64, WriteAck), StorageError> {
    let ack = wal.append_durable_blocking(
        container_id,
        stamp,
        WalRecordType::Delete,
        key.to_vec(),
        None,
    )?;
    let labelled = WriteAck::from_wal(
        ack.replica.clone(),
        ack.drive_id.clone(),
        ack.lsn,
        ack.kind,
        mode,
        wal.durable_lsn(),
        "",
    );
    Ok((ack.lsn, labelled))
}
