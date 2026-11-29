//! ClickHouse native + HTTP HandlersComplete (CRUD/WHERE; GROUP BY → not-supported until CP).

mod cityhash102;
mod dispatch;
mod http;
mod namespace_admin;
mod native;
mod sql;
mod timeseries;
mod vector;

pub use cityhash102::{city_hash128, clickhouse_block_checksum};
pub use dispatch::{ClickHouseReply, SessionState, dispatch};
pub use http::ClickHouseHttpHandler;
pub use native::ClickHouseNativeHandler;
pub use sql::execute_sql_async;
pub use timeseries::emit_timeseries_type_op;
pub use vector::emit_vector_type_op;

pub const WIRE_VERSION_NATIVE: &str = "native";
pub const WIRE_VERSION_HTTP: &str = "HTTP";
pub const HANDLER_NAME_NATIVE: &str = "clickhouse";
pub const HANDLER_NAME_HTTP: &str = "clickhouse-http";
