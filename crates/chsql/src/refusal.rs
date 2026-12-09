//! The one ClickHouse error vocabulary (`contracts/wire-refusals.md` §2).
//!
//! Every refusal the front end can produce is a [`ClickHouseError`] with a code
//! from [`CODE_TABLE`]. Both transports render the same value, so the numeric
//! code and the symbolic name can never drift apart. A refusal message contains
//! the identifier and the clause/type name — never the whole SQL text, a path or
//! a secret.

use crate::span::Span;
use std::fmt;

/// `BAD_ARGUMENTS` — limit/offset, `FixedString(N)`, setting value, INSERT columns.
pub const BAD_ARGUMENTS: u32 = 36;
/// `UNKNOWN_FUNCTION` — a function outside the implemented registry.
pub const UNKNOWN_FUNCTION: u32 = 46;
/// `UNKNOWN_IDENTIFIER` — unknown column or alias.
pub const UNKNOWN_IDENTIFIER: u32 = 47;
/// `NOT_IMPLEMENTED` — unsupported statement/clause/type/engine/format.
pub const NOT_IMPLEMENTED: u32 = 48;
/// `TYPE_MISMATCH` — incompatible domains; a non-date partition column.
pub const TYPE_MISMATCH: u32 = 53;
/// `TABLE_ALREADY_EXISTS` — `CREATE` without `IF NOT EXISTS`.
pub const TABLE_ALREADY_EXISTS: u32 = 57;
/// `UNKNOWN_TABLE` — unknown table or `system.*` name.
pub const UNKNOWN_TABLE: u32 = 60;
/// `SYNTAX_ERROR` — lexer/parser error, trailing tokens.
pub const SYNTAX_ERROR: u32 = 62;
/// `ARGUMENT_OUT_OF_BOUND` — an explicit cast whose value does not fit.
pub const ARGUMENT_OUT_OF_BOUND: u32 = 69;
/// `UNKNOWN_DATABASE` — unknown SQL database.
pub const UNKNOWN_DATABASE: u32 = 81;
/// `TIMEOUT_EXCEEDED` — unsatisfiable read consistency, query deadline.
pub const TIMEOUT_EXCEEDED: u32 = 159;
/// `QUOTA_EXCEEDED` — tenancy quota.
pub const QUOTA_EXCEEDED: u32 = 201;
/// `TOO_MANY_SIMULTANEOUS_QUERIES` — admission concurrency.
pub const TOO_MANY_SIMULTANEOUS_QUERIES: u32 = 202;
/// `MEMORY_LIMIT_EXCEEDED` — memtable/sort/format buffer budget.
pub const MEMORY_LIMIT_EXCEEDED: u32 = 241;
/// `NOT_ENOUGH_SPACE` — drive full / WAL write failure.
pub const NOT_ENOUGH_SPACE: u32 = 243;
/// `ACCESS_DENIED` — `014` RBAC denial.
pub const ACCESS_DENIED: u32 = 497;
/// `POCO_EXCEPTION` — internal invariant violation.
pub const POCO_EXCEPTION: u32 = 1000;

/// The complete W1 code/name table, in numeric order.
pub const CODE_TABLE: &[(u32, &str)] = &[
    (36, "BAD_ARGUMENTS"),
    (46, "UNKNOWN_FUNCTION"),
    (47, "UNKNOWN_IDENTIFIER"),
    (48, "NOT_IMPLEMENTED"),
    (53, "TYPE_MISMATCH"),
    (57, "TABLE_ALREADY_EXISTS"),
    (60, "UNKNOWN_TABLE"),
    (62, "SYNTAX_ERROR"),
    (69, "ARGUMENT_OUT_OF_BOUND"),
    (81, "UNKNOWN_DATABASE"),
    (159, "TIMEOUT_EXCEEDED"),
    (201, "QUOTA_EXCEEDED"),
    (202, "TOO_MANY_SIMULTANEOUS_QUERIES"),
    (241, "MEMORY_LIMIT_EXCEEDED"),
    (243, "NOT_ENOUGH_SPACE"),
    (497, "ACCESS_DENIED"),
    (1000, "POCO_EXCEPTION"),
];

/// The documented name for a numeric code, or `None` for a code outside the
/// W1 vocabulary (which is itself a defect, never a silent 1000).
pub fn name_for(code: u32) -> Option<&'static str> {
    CODE_TABLE
        .iter()
        .find(|(candidate, _)| *candidate == code)
        .map(|(_, name)| *name)
}

/// A refusal or internal error crossing the `chsql` boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickHouseError {
    pub code: u32,
    pub name: &'static str,
    pub message: String,
    pub span: Option<Span>,
    /// Always empty in W1; kept so the wire shape does not change later.
    pub nested: Vec<ClickHouseError>,
}

impl ClickHouseError {
    /// Build an error from a code in [`CODE_TABLE`]. A code outside the table is
    /// an internal defect and is reported as `1000 POCO_EXCEPTION` with a fixed
    /// message — never as a guessed name.
    pub fn new(code: u32, message: impl Into<String>) -> Self {
        match name_for(code) {
            Some(name) => Self {
                code,
                name,
                message: message.into(),
                span: None,
                nested: Vec::new(),
            },
            None => Self {
                code: POCO_EXCEPTION,
                name: "POCO_EXCEPTION",
                message: "internal error".into(),
                span: None,
                nested: Vec::new(),
            },
        }
    }

    pub fn at(code: u32, message: impl Into<String>, span: Span) -> Self {
        let mut error = Self::new(code, message);
        error.span = Some(span);
        error
    }

    /// `48 NOT_IMPLEMENTED`, naming the construct (`contracts/chsql-ast.md` §3.1).
    pub fn not_implemented(construct: impl fmt::Display, span: Span) -> Self {
        Self::at(
            NOT_IMPLEMENTED,
            format!("{construct} is not implemented"),
            span,
        )
    }

    pub fn syntax(message: impl fmt::Display, span: Span) -> Self {
        Self::at(SYNTAX_ERROR, message.to_string(), span)
    }

    pub fn bad_arguments(message: impl fmt::Display, span: Span) -> Self {
        Self::at(BAD_ARGUMENTS, message.to_string(), span)
    }

    pub fn unknown_identifier(name: &str, span: Span) -> Self {
        Self::at(UNKNOWN_IDENTIFIER, format!("unknown column {name}"), span)
    }

    pub fn unknown_table(name: &str, span: Option<Span>) -> Self {
        let mut error = Self::new(UNKNOWN_TABLE, format!("unknown table {name}"));
        error.span = span;
        error
    }

    pub fn unknown_database(name: &str, span: Span) -> Self {
        Self::at(UNKNOWN_DATABASE, format!("unknown database {name}"), span)
    }

    pub fn unknown_function(name: &str, span: Span) -> Self {
        Self::at(UNKNOWN_FUNCTION, format!("unknown function {name}"), span)
    }

    pub fn type_mismatch(left: &str, right: &str, span: Span) -> Self {
        Self::at(
            TYPE_MISMATCH,
            format!("type mismatch {left} and {right}"),
            span,
        )
    }

    /// An internal invariant violation: logged with its real cause by the
    /// caller, returned to the client as a fixed `1000` message.
    pub fn internal() -> Self {
        Self::new(POCO_EXCEPTION, "internal error")
    }

    /// `at position N` text fragment used in the message (the native packet has
    /// no span field, `contracts/wire-refusals.md` §2 rule 2).
    pub fn position_suffix(&self) -> String {
        match self.span {
            Some(span) => format!(" at position {}", span.start),
            None => String::new(),
        }
    }
}

impl fmt::Display for ClickHouseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Code: {}. {}: {}", self.code, self.name, self.message)
    }
}

impl std::error::Error for ClickHouseError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// T001: every numeric code maps to exactly the documented name, and two
    /// different codes never share a name. This is the test that fixes the wire
    /// vocabulary before any other module can raise an error.
    #[test]
    fn error_codes_match_the_wire_table() {
        // The documented table (contracts/wire-refusals.md §2), written out
        // independently of CODE_TABLE so a typo in either side fails.
        let documented: &[(u32, &str)] = &[
            (36, "BAD_ARGUMENTS"),
            (46, "UNKNOWN_FUNCTION"),
            (47, "UNKNOWN_IDENTIFIER"),
            (48, "NOT_IMPLEMENTED"),
            (53, "TYPE_MISMATCH"),
            (57, "TABLE_ALREADY_EXISTS"),
            (60, "UNKNOWN_TABLE"),
            (62, "SYNTAX_ERROR"),
            (69, "ARGUMENT_OUT_OF_BOUND"),
            (81, "UNKNOWN_DATABASE"),
            (159, "TIMEOUT_EXCEEDED"),
            (201, "QUOTA_EXCEEDED"),
            (202, "TOO_MANY_SIMULTANEOUS_QUERIES"),
            (241, "MEMORY_LIMIT_EXCEEDED"),
            (243, "NOT_ENOUGH_SPACE"),
            (497, "ACCESS_DENIED"),
            (1000, "POCO_EXCEPTION"),
        ];
        assert_eq!(CODE_TABLE, documented);
        assert_eq!(CODE_TABLE.len(), 17);

        let mut names = HashSet::new();
        for &(code, name) in documented {
            assert_eq!(name_for(code), Some(name), "code {code}");
            assert!(names.insert(name), "two codes share the name {name}");
            let error = ClickHouseError::new(code, "x");
            assert_eq!(error.code, code);
            assert_eq!(error.name, name);
        }
        assert_eq!(name_for(42), None);
        assert_eq!(
            ClickHouseError::new(42, "should be internal").code,
            POCO_EXCEPTION
        );
    }

    #[test]
    fn refusal_messages_name_the_construct_and_carry_the_span() {
        let err = ClickHouseError::not_implemented("GROUP BY", Span::new(7, 9));
        assert_eq!(err.code, NOT_IMPLEMENTED);
        assert!(err.message.contains("GROUP BY"), "{}", err.message);
        assert_eq!(err.position_suffix(), " at position 7");
        assert_eq!(err.to_string(), "Code: 48. NOT_IMPLEMENTED: GROUP BY is not implemented");
    }
}
