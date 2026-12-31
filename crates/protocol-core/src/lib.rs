//! Shared protocol driver toolkit (feature `002`).
//!
//! Handlers depend on this crate for signature detection, session state, and
//! thin HTTP request-line helpers. Storage/engine crates MUST NOT depend here.

pub mod errors;
pub mod handshake;
pub mod http;
pub mod info;
pub mod lease;
pub mod namespace;
pub mod options;
pub mod session;
pub mod signature;
pub mod stats;
pub mod timeseries;
pub mod vector;

pub use errors::{MismatchRefusal, ProtocolCoreError};
pub use handshake::{
    default_timeout, peek_signature, peek_signature_bounded, DEFAULT_HANDSHAKE_PEEK_BYTES,
};
pub use http::{HttpRequestLine, parse_http_request_line, split_target};
pub use info::{NodeInfoProvider, NodeInfoSnapshot, StandaloneNodeInfo};
pub use lease::{StreamLeaseError, StreamLeaseProvider};
pub use namespace::{
    BoundNamespace, NAMESPACE_HEADER, NAMESPACE_QUERY_PARAM, NamespaceBindingError,
    NamespaceSource, bind_credential_namespace, namespace_source,
};
pub use session::{ClientSession, SessionCloseReason, SessionState};
pub use signature::{
    DEFAULT_HANDSHAKE_TIMEOUT, ProtocolFamily, SignatureError, SignatureMatch, detect_signature,
    expect_signature,
};
pub use timeseries::{
    CassandraConsistency, LoweredTimeseriesOp, Matcher as TimeseriesMatcher, TimeseriesAppendArgs,
    TimeseriesAppendRow, TimeseriesDeleteArgs, TimeseriesQueryArgs, TimeseriesTypeOp,
    lower_timeseries_typeop, matchers_from_labels,
};
pub use vector::{
    DialectElementRefusal, KnnArgs, LoweredVectorOp, VectorTypeOp, lower_vector_typeop,
};
