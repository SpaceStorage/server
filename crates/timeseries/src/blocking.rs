//! The blocking-pool seam moved to `crates/storage` (`025` T044).
//!
//! `crates/timeseries` re-exports it so every `021` path and test keeps its
//! `crate::blocking::{SeamLog, offload, observe}` spelling. The implementation
//! lives once in [`spacestorage_storage::blocking`]; this module adds only the
//! `StorageError → EngineError` bridge the time-series call sites use with `?`.

pub use spacestorage_storage::blocking::{
    BlockingSeam, ExecContext, SeamLog, observe, observe_site, offload,
};

use crate::EngineError;

impl From<spacestorage_storage::StorageError> for EngineError {
    fn from(error: spacestorage_storage::StorageError) -> Self {
        Self::Storage(error.to_string())
    }
}
