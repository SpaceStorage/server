//! Isolation refusal bodies (027 data-model.md).

use spacestorage_admin_proto::ErrorBody;

pub const MSG_NAMESPACE: &str = "You do not have access to this namespace.";
pub const MSG_SECTION: &str = "This section is not available for your scope.";

pub fn isolation_forbidden_namespace() -> ErrorBody {
    ErrorBody {
        code: "forbidden".into(),
        message: MSG_NAMESPACE.into(),
        details: serde_json::json!({}),
    }
}

pub fn isolation_forbidden_section() -> ErrorBody {
    ErrorBody {
        code: "forbidden".into(),
        message: MSG_SECTION.into(),
        details: serde_json::json!({}),
    }
}
