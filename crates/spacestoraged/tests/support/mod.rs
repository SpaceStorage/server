//! Shared helpers for `spacestoraged` process tests.
//!
//! Integration tests pull this in with `#[path = "support/mod.rs"]`. Cargo does
//! not build this directory as its own test binary.

pub mod cassandra;
pub mod cluster;
pub mod postgresql;
pub mod redis;
pub mod s3;
pub mod tls;
pub mod webdav;
pub mod mongodb;
