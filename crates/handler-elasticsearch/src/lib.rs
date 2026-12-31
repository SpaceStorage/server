//! Elasticsearch HandlersComplete — document CRUD + MUST search (aggs deferred to CP).

mod dispatch;
mod handler;
pub mod http;
pub mod router;
pub mod routes;

pub use dispatch::{EsReply, SessionState, dispatch};
pub use router::{route, HttpRequest};
pub use handler::{ElasticsearchHandler, IdentityRefresh};

pub const WIRE_VERSION: &str = "HTTP/1.1";
pub const HANDLER_NAME: &str = "elasticsearch";
