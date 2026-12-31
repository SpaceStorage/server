//! SpaceStorage nginx-style configuration crate (no Tokio).

pub mod ast;
pub mod error;
pub mod lexer;
pub mod limits;
pub mod model;
pub mod parser;
pub mod reload_class;
pub mod resolve;
pub mod validate;

pub use error::{ConfigError, ErrorCode};
pub use limits::ProtocolLimitSettings;
pub use model::{
    BUILTIN_BUFFERS, ClickhouseDecl, ClickhouseDurability, ClickhouseReadConsistency, ExternalKmsDecl,
    NodeConfig, buffer_spec, DEFAULT_CLICKHOUSE_IDLE_TIMEOUT, DEFAULT_CLICKHOUSE_MAX_BODY_BYTES,
    DEFAULT_POSTGRESQL_IDLE_TIMEOUT, DEFAULT_POSTGRESQL_MAX_MESSAGE_BYTES,
    DEFAULT_REDIS_IDLE_TIMEOUT, DEFAULT_REDIS_MAX_FRAME_BYTES, DEFAULT_S3_IDLE_TIMEOUT,
    DEFAULT_S3_MAX_REQUEST_BYTES, DEFAULT_WEBDAV_IDLE_TIMEOUT, DEFAULT_WEBDAV_MAX_REQUEST_BYTES,
    DEFAULT_CASSANDRA_IDLE_TIMEOUT, DEFAULT_CASSANDRA_MAX_FRAME_BYTES,
    DEFAULT_MONGODB_IDLE_TIMEOUT, DEFAULT_OPENSEARCH_IDLE_TIMEOUT,
};
pub use reload_class::{ConfigDiff, ReloadClass};
pub use validate::{ValidateOptions, parse_validate};

/// `namespace { quota { … } }` is accepted when this is true.
pub const TENANCY_QUOTAS: bool = cfg!(feature = "tenancy-quotas");

use std::path::Path;

/// Parse a config file to AST then resolve+validate.
pub fn load_file(
    path: &Path,
    overrides: &[String],
    handler_names: &[&str],
    opts: ValidateOptions,
) -> Result<(NodeConfig, Vec<ConfigError>), Vec<ConfigError>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        vec![ConfigError::simple(
            path.display().to_string(),
            0,
            0,
            "file",
            ErrorCode::Syntax,
            format!("cannot read config: {e}"),
        )]
    })?;
    parse_validate(&text, path, overrides, handler_names, opts)
}
