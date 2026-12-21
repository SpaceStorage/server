//! MongoDB error documents — the named refusal vocabulary.
//!
//! Every refusal is `{ ok: 0, errmsg, code, codeName }` and `errmsg` always
//! contains the refused name (`contracts/refusals.md`). A request field that is
//! not on a named refusal list is accepted and ignored (FR-MDB-006).

use bson::{Bson, Document, doc};

/// Success code (`ok: 1`).
pub const OK: i32 = 0;
pub const PROTOCOL_ERROR: i32 = 17;
pub const AUTHENTICATION_FAILED: i32 = 18;
pub const NAMESPACE_NOT_FOUND: i32 = 26;
pub const CURSOR_NOT_FOUND: i32 = 43;
pub const NAMESPACE_EXISTS: i32 = 48;
pub const MAX_TIME_MS_EXPIRED: i32 = 50;
pub const COMMAND_NOT_FOUND: i32 = 59;
pub const TOO_MANY_CONNECTIONS: i32 = 71;
pub const INVALID_NAMESPACE: i32 = 73;
pub const UNSATISFIABLE_WRITE_CONCERN: i32 = 100;
pub const COMMAND_NOT_SUPPORTED: i32 = 115;
pub const MECHANISM_UNAVAILABLE: i32 = 334;
pub const DUPLICATE_KEY: i32 = 11000;
pub const BSON_OBJECT_TOO_LARGE: i32 = 10334;
pub const RESULT_TOO_LARGE: i32 = 10335;
pub const LOCATION_40324: i32 = 40324;

/// Codes that are limited/duplicate related and use a dedicated numeric code.
fn code_name(code: i32) -> &'static str {
    match code {
        OK => "OK",
        PROTOCOL_ERROR => "ProtocolError",
        AUTHENTICATION_FAILED => "AuthenticationFailed",
        NAMESPACE_NOT_FOUND => "NamespaceNotFound",
        CURSOR_NOT_FOUND => "CursorNotFound",
        NAMESPACE_EXISTS => "NamespaceExists",
        MAX_TIME_MS_EXPIRED => "MaxTimeMSExpired",
        COMMAND_NOT_FOUND => "CommandNotFound",
        TOO_MANY_CONNECTIONS => "TooManyConnections",
        INVALID_NAMESPACE => "InvalidNamespace",
        UNSATISFIABLE_WRITE_CONCERN => "UnsatisfiableWriteConcern",
        189 => "NotEnoughReplicas",
        COMMAND_NOT_SUPPORTED => "CommandNotSupported",
        MECHANISM_UNAVAILABLE => "MechanismUnavailable",
        DUPLICATE_KEY => "DuplicateKey",
        BSON_OBJECT_TOO_LARGE => "BSONObjectTooLarge",
        RESULT_TOO_LARGE => "ResultTooLarge",
        LOCATION_40324 => "Location40324",
        _ => "Error",
    }
}

/// A refusal in wire form. `extra` fields (e.g. `keyValue`) are appended to the
/// document after `ok`/`errmsg`/`code`/`codeName`.
#[derive(Debug, Clone, PartialEq)]
pub struct MongoError {
    pub code: i32,
    pub code_name: &'static str,
    pub errmsg: String,
    pub extra: Vec<(String, Bson)>,
}

impl std::fmt::Display for MongoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.code_name, self.code, self.errmsg)
    }
}

impl std::error::Error for MongoError {}

impl MongoError {
    pub fn new(code: i32, errmsg: impl Into<String>) -> Self {
        Self {
            code,
            code_name: code_name(code),
            errmsg: errmsg.into(),
            extra: Vec::new(),
        }
    }

    pub fn with_field(mut self, name: impl Into<String>, value: Bson) -> Self {
        self.extra.push((name.into(), value));
        self
    }

    /// `not_supported:<name>` — command, stage, operator, index option,
    /// mechanism, opcode, flag (code 115 unless a more specific code applies).
    pub fn not_supported(name: &str) -> Self {
        Self::new(COMMAND_NOT_SUPPORTED, format!("not_supported:{name}"))
    }

    /// `not_supported:<name>` with a caller-chosen code (mechanism = 334,
    /// operator/stage = 40324, protocol = 17).
    pub fn not_supported_with_code(code: i32, name: &str) -> Self {
        Self::new(code, format!("not_supported:{name}"))
    }

    pub fn mechanism(name: &str) -> Self {
        Self::new(
            MECHANISM_UNAVAILABLE,
            format!("not_supported:{name}"),
        )
    }

    pub fn operator(name: &str) -> Self {
        Self::new(LOCATION_40324, format!("not_supported:{name}"))
    }

    pub fn protocol(name: &str) -> Self {
        Self::new(PROTOCOL_ERROR, format!("not_supported:{name}"))
    }

    pub fn protocol_mismatch() -> Self {
        Self::new(PROTOCOL_ERROR, "protocol_mismatch")
    }

    pub fn authentication_failed() -> Self {
        Self::new(AUTHENTICATION_FAILED, "authentication_failed")
    }

    pub fn unauthorized(database: &str) -> Self {
        Self::new(13, format!("unauthorized:{database}"))
    }

    /// `limit_exceeded:<kind>` — `document`/`batch`/`key`/`query_text` are
    /// 10334, `result` is 10335.
    pub fn limit_exceeded(kind: &str) -> Self {
        let code = if kind == "result" {
            RESULT_TOO_LARGE
        } else {
            BSON_OBJECT_TOO_LARGE
        };
        Self::new(code, format!("limit_exceeded:{kind}"))
    }

    pub fn max_time_expired() -> Self {
        Self::new(MAX_TIME_MS_EXPIRED, "max_time_ms_expired")
    }

    pub fn cursor_not_found(id: i64) -> Self {
        Self::new(CURSOR_NOT_FOUND, format!("cursor_not_found:{id}"))
    }

    pub fn namespace_not_found(namespace: &str) -> Self {
        Self::new(
            NAMESPACE_NOT_FOUND,
            format!("namespace_not_found:{namespace}"),
        )
    }

    pub fn namespace_exists(namespace: &str) -> Self {
        Self::new(NAMESPACE_EXISTS, format!("namespace_exists:{namespace}"))
    }

    pub fn invalid_namespace(name: &str) -> Self {
        Self::new(INVALID_NAMESPACE, format!("invalid_namespace:{name}"))
    }

    pub fn quorum_unsatisfiable(what: &str) -> Self {
        Self::new(
            UNSATISFIABLE_WRITE_CONCERN,
            format!("quorum_unsatisfiable:{what}"),
        )
    }

    /// Explicit `w` above the durable replica count (`030` SC-004).
    pub fn not_enough_replicas() -> Self {
        Self {
            code: 189,
            code_name: "NotEnoughReplicas",
            errmsg: "not_enough_replicas".into(),
            extra: Vec::new(),
        }
    }

    pub fn schema_required(model: &str) -> Self {
        Self::new(COMMAND_NOT_SUPPORTED, format!("schema_required:{model}"))
    }

    /// `duplicate_key:<index>` with `keyValue` (implicit index name `_id_`).
    pub fn duplicate_key(index: &str, key_field: &str, key_value: Bson) -> Self {
        Self::new(DUPLICATE_KEY, format!("duplicate_key:{index}")).with_field(
            "keyValue",
            Bson::Document(doc! { key_field: key_value }),
        )
    }

    pub fn command_not_found() -> Self {
        Self::new(COMMAND_NOT_FOUND, "command_not_found")
    }

    /// Connection cap (`contracts/refusals.md` code 71).
    pub fn connection_limit(kind: &str) -> Self {
        Self::new(TOO_MANY_CONNECTIONS, format!("limit_exceeded:{kind}"))
    }

    /// A write error inside `writeErrors[]` carries `index` as well.
    pub fn with_index(mut self, index: u32) -> Self {
        self.extra.insert(0, ("index".into(), Bson::Int32(index as i32)));
        self
    }

    pub fn into_document(self) -> Document {
        let mut d = doc! {
            "ok": 0.0f64,
            "errmsg": self.errmsg,
            "code": self.code,
            "codeName": self.code_name,
        };
        for (k, v) in self.extra {
            d.insert(k, v);
        }
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_refusals_keep_the_name_in_errmsg() {
        let e = MongoError::not_supported("startTransaction");
        assert_eq!(e.code, COMMAND_NOT_SUPPORTED);
        assert_eq!(e.code_name, "CommandNotSupported");
        assert!(e.errmsg.contains("startTransaction"));

        let m = MongoError::mechanism("PLAIN");
        assert_eq!(m.code, MECHANISM_UNAVAILABLE);
        assert_eq!(m.errmsg, "not_supported:PLAIN");

        let op = MongoError::operator("$facet");
        assert_eq!(op.code, LOCATION_40324);

        let d = MongoError::limit_exceeded("result");
        assert_eq!(d.code, RESULT_TOO_LARGE);
        let d = MongoError::limit_exceeded("document");
        assert_eq!(d.code, BSON_OBJECT_TOO_LARGE);
    }

    #[test]
    fn duplicate_key_names_the_implicit_index_and_value() {
        let e = MongoError::duplicate_key("_id_", "_id", Bson::String("k".into()));
        assert_eq!(e.code, DUPLICATE_KEY);
        assert!(e.errmsg.contains("_id_"));
        let doc = e.into_document();
        assert_eq!(doc.get_i32("code").unwrap(), DUPLICATE_KEY);
        let kv = doc.get_document("keyValue").unwrap();
        assert_eq!(kv.get_str("_id").unwrap(), "k");
    }

    #[test]
    fn cursor_error_names_the_id() {
        let e = MongoError::cursor_not_found(42);
        assert_eq!(e.code, CURSOR_NOT_FOUND);
        assert_eq!(e.errmsg, "cursor_not_found:42");
    }
}
