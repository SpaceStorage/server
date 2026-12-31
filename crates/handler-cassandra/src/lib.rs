//! Cassandra HandlersComplete dialect — CQL DML/DDL over catalog IR (classify-gated).

pub mod ast;
pub mod auth;
pub mod cluster;
mod committed_schema;
mod cql;
mod dispatch;
pub mod engine;
pub mod events;
pub mod error;
pub mod exec;
pub mod framing;
pub mod frame;
pub mod idempotency;
mod handler;
pub mod keys;
pub mod lexer;
pub mod native;
pub mod parser;
pub mod schema;
pub mod store;
pub mod system;
pub mod trace;
mod timeseries;
mod vector;

pub use error::{CassandraError, Result as CassandraResult};

pub use dispatch::{CassandraReply, SessionState, dispatch, dispatch_async, dispatch_cql};
pub use handler::{CassandraHandler, IdentityRefresh};
pub use timeseries::emit_timeseries_type_op;
pub use vector::emit_vector_type_op;

/// CQL native frame codec (integration / wire conformance tests).
#[doc(hidden)]
pub mod wire {
    pub use crate::frame::*;
}

pub const WIRE_VERSION: &str = "v4";
pub const HANDLER_NAME: &str = "cassandra";
