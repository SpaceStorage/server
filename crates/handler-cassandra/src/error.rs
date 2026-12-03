//! Cassandra subsystem errors.
//!
//! Every failure surfaced to a CQL client carries the native-protocol error
//! code Cassandra uses for that condition, so the wire layer can encode a
//! faithful `ERROR` frame instead of collapsing everything into a server error.

use crate::schema::SchemaError;

/// Native protocol error codes (Cassandra `ProtocolException` constants).
pub mod codes {
    pub const SERVER_ERROR: i32 = 0x0000;
    /// Framing/negotiation failures (Cassandra `ProtocolException`).
    pub const PROTOCOL_ERROR: i32 = 0x000A;
    pub const BAD_CREDENTIALS: i32 = 0x0100;
    pub const UNAVAILABLE: i32 = 0x1000;
    pub const OVERLOADED: i32 = 0x1001;
    pub const IS_BOOTSTRAPPING: i32 = 0x1002;
    pub const TRUNCATE_ERROR: i32 = 0x1003;
    pub const WRITE_TIMEOUT: i32 = 0x1100;
    pub const READ_TIMEOUT: i32 = 0x1200;
    pub const READ_FAILURE: i32 = 0x1300;
    pub const FUNCTION_FAILURE: i32 = 0x1400;
    pub const WRITE_FAILURE: i32 = 0x1500;
    pub const SYNTAX_ERROR: i32 = 0x2000;
    pub const UNAUTHORIZED: i32 = 0x2100;
    pub const INVALID: i32 = 0x2200;
    pub const CONFIG_ERROR: i32 = 0x2300;
    pub const ALREADY_EXISTS: i32 = 0x2400;
    pub const UNPREPARED: i32 = 0x2500;
}

/// Result alias used across the Cassandra subsystem.
pub type Result<T> = std::result::Result<T, CassandraError>;

#[derive(Debug, Clone, PartialEq)]
pub enum CassandraError {
    /// Durable storage or commit-log failure.
    Storage(String),
    /// Schema registry failure (already exists, not found, invalid definition).
    Schema(SchemaError),
    /// Statement is syntactically valid but semantically wrong for this schema.
    Invalid(String),
    /// Parser failure.
    Syntax(String),
    /// Consistency level cannot be satisfied by the current replica set.
    Unavailable {
        consistency: String,
        required: u32,
        alive: u32,
    },
    /// A write timed out waiting for acknowledgements.
    WriteTimeout {
        consistency: String,
        received: u32,
        block_for: u32,
        write_type: String,
    },
    /// A read timed out waiting for responses.
    ReadTimeout {
        consistency: String,
        received: u32,
        block_for: u32,
        data_present: bool,
    },
    /// Compare-and-set failed; the `IF` condition did not hold.
    ConditionalFailed(String),
    /// Prepared statement id is unknown to this node.
    Unprepared(Vec<u8>),
    /// Bad credentials for the configured authenticator.
    BadCredentials(String),
    /// Role lacks permission for the requested operation.
    Unauthorized(String),
    /// Unsupported feature or value.
    Unsupported(String),
    /// Node is bootstrapping / not ready.
    Bootstrapping(String),
    /// Coordination node overloaded.
    Overloaded(String),
    /// Protocol-level framing / version error.
    Protocol(String),
}

impl CassandraError {
    /// Native protocol error code for this error.
    pub fn code(&self) -> i32 {
        use codes::*;
        match self {
            Self::Storage(_) => SERVER_ERROR,
            Self::Schema(SchemaError::KeyspaceExists(_) | SchemaError::TableExists(..)) => ALREADY_EXISTS,
            Self::Schema(SchemaError::IndexExists(_) | SchemaError::ViewExists(_)) => ALREADY_EXISTS,
            Self::Schema(_) => INVALID,
            Self::Invalid(_) | Self::ConditionalFailed(_) => INVALID,
            Self::Syntax(_) => SYNTAX_ERROR,
            Self::Unavailable { .. } => UNAVAILABLE,
            Self::WriteTimeout { .. } => WRITE_TIMEOUT,
            Self::ReadTimeout { .. } => READ_TIMEOUT,
            Self::Unprepared(_) => UNPREPARED,
            Self::BadCredentials(_) => BAD_CREDENTIALS,
            Self::Unauthorized(_) => UNAUTHORIZED,
            Self::Unsupported(_) => INVALID,
            Self::Bootstrapping(_) => IS_BOOTSTRAPPING,
            Self::Overloaded(_) => OVERLOADED,
            Self::Protocol(_) => PROTOCOL_ERROR,
        }
    }

    pub fn storage(msg: impl Into<String>) -> Self {
        Self::Storage(msg.into())
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }

    pub fn unsupported(msg: impl Into<String>) -> Self {
        Self::Unsupported(msg.into())
    }
}

impl std::fmt::Display for CassandraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(m) => write!(f, "storage error: {m}"),
            Self::Schema(e) => write!(f, "{e}"),
            Self::Invalid(m) => write!(f, "{m}"),
            Self::Syntax(m) => write!(f, "line 1:0 {m}"),
            Self::Unavailable {
                consistency,
                required,
                alive,
            } => write!(
                f,
                "Cannot achieve consistency level {consistency}: required {required}, alive {alive}"
            ),
            Self::WriteTimeout {
                consistency,
                received,
                block_for,
                write_type,
            } => write!(
                f,
                "Operation timed out - received only {received} responses ({write_type}, CL {consistency}, block_for {block_for})"
            ),
            Self::ReadTimeout {
                consistency,
                received,
                block_for,
                ..
            } => write!(
                f,
                "Operation timed out - received only {received} responses (CL {consistency}, block_for {block_for})"
            ),
            Self::ConditionalFailed(m) => write!(f, "{m}"),
            Self::Unprepared(id) => write!(f, "Prepared query with ID {} not found", hex(id)),
            Self::BadCredentials(m) => write!(f, "Provided username/password is incorrect: {m}"),
            Self::Unauthorized(m) => write!(f, "User has no permission: {m}"),
            Self::Unsupported(m) => write!(f, "Unsupported: {m}"),
            Self::Bootstrapping(m) => write!(f, "node is bootstrapping: {m}"),
            Self::Overloaded(m) => write!(f, "coordinator overloaded: {m}"),
            Self::Protocol(m) => write!(f, "protocol error: {m}"),
        }
    }
}

impl std::error::Error for CassandraError {}

impl From<SchemaError> for CassandraError {
    fn from(e: SchemaError) -> Self {
        Self::Schema(e)
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_errors_map_to_cassandra_codes() {
        let e: CassandraError = SchemaError::TableExists("ks".into(), "t".into()).into();
        assert_eq!(e.code(), codes::ALREADY_EXISTS);
        let e: CassandraError = SchemaError::TableNotFound("ks".into(), "t".into()).into();
        assert_eq!(e.code(), codes::INVALID);
        assert_eq!(CassandraError::Syntax("x".into()).code(), codes::SYNTAX_ERROR);
        assert_eq!(
            CassandraError::Protocol("bad version".into()).code(),
            codes::PROTOCOL_ERROR
        );
        assert_eq!(
            CassandraError::Unprepared(vec![1, 2]).to_string(),
            "Prepared query with ID 0102 not found"
        );
    }
}
