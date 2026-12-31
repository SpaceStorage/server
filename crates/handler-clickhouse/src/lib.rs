//! ClickHouse native + HTTP HandlersComplete (CRUD/WHERE; GROUP BY → not-supported until CP).

#[cfg(feature = "clickhouse")]
mod chsql_bridge;
mod auth;
mod cityhash102;
mod dispatch;
mod http;
mod namespace_admin;
mod native;
mod sql;
mod timeseries;
mod vector;

pub use cityhash102::{city_hash128, clickhouse_block_checksum};
pub use auth::ClickHouseAuth;
pub use dispatch::{ClickHouseReply, SessionState, WireException, clickhouse_name, dispatch};
pub use http::{ClickHouseHttpHandler, IdentityRefresh};
pub use native::ClickHouseNativeHandler;
pub use sql::execute_sql_async;
/// `025` W0 wiring: the `021` classifier the new front end must defer to, plus
/// the statement vocabulary it returns, exposed so conformance can prove
/// `chsql` is never reached by a `starts_with`/`contains` guess.
pub use sql::{ChStatement, StatementRoute, classify_timeseries, route_statement};
pub use timeseries::emit_timeseries_type_op;
pub use vector::emit_vector_type_op;

pub const WIRE_VERSION_NATIVE: &str = "native";
pub const WIRE_VERSION_HTTP: &str = "HTTP";
pub const HANDLER_NAME_NATIVE: &str = "clickhouse";
pub const HANDLER_NAME_HTTP: &str = "clickhouse-http";
