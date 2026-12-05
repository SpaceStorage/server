//! Columnar analytical storage core (`025` W0).
//!
//! W0 fixes the vocabulary: part states, the order-preserving key encoder, the
//! safe-domain min/max predicate, manifest value types and the frozen footer
//! magic bytes. No I/O exists at this wave.

pub mod catalog;
pub mod engine;
pub mod format;
pub mod observability;
pub mod system;
pub mod error;
pub mod exec;
pub mod failpoint;
pub mod index;
pub mod manifest;
pub mod memtable;
pub mod merge;
pub mod part;
pub mod plain;
pub mod recovery;
pub mod wal;
