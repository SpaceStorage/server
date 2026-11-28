//! WebDAV RFC 4918 subset (HandlersComplete).

mod auth;
mod dispatch;
mod handler;
mod vector;

pub use dispatch::{SessionState, WebDavReply, dispatch};
pub use handler::WebDavHandler;
pub use vector::emit_vector_type_op;

pub const WIRE_VERSION: &str = "RFC4918";
pub const HANDLER_NAME: &str = "webdav";
