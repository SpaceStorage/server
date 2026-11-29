//! WebDAV RFC 4918 class 1+2 handler (complete product).

mod auth;
mod collections;
mod dispatch;
mod handler;
mod locks;
mod props;
mod report;
mod router;
mod stream;
mod vector;
mod xml;

pub use dispatch::{
    ObjectStream, SessionState, WebDavBody, WebDavReply, WebDavRequest, dispatch,
};
pub use auth::{DEMO_PASS, DEMO_USER, WebDavCredential, WebDavCredentialStore};
pub use handler::{WebDavHandler, WebDavProtocol};
pub use report::CANONICAL_CONTENT_TYPE;
pub use vector::emit_vector_type_op;

pub const WIRE_VERSION: &str = "RFC4918";
pub const HANDLER_NAME: &str = "webdav";
