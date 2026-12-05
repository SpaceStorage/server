//! W1 type-name productions (`contracts/chsql-ast.md` §3.2).
//!
//! A type outside the 13 W1 names is refused `48` **by name** — never parsed as
//! `String`, which would silently accept data the storage cannot encode.

use crate::ast::TypeName;
use crate::refusal::{ClickHouseError, BAD_ARGUMENTS, NOT_IMPLEMENTED, SYNTAX_ERROR};
use crate::token::TokenKind;

use super::Parser;

/// Types that ClickHouse knows and W1 does not implement. Listing them keeps the
/// refusal message exact (`48`, names the type) instead of a generic syntax
/// error.
const REFUSED_TYPES: &[&str] = &[
    "FLOAT32",
    "BOOL",
    "BOOLEAN",
    "UUID",
    "DECIMAL",
    "DECIMAL32",
    "DECIMAL64",
    "DECIMAL128",
    "DECIMAL256",
    "ENUM8",
    "ENUM16",
    "IPV4",
    "IPV6",
    "DATE32",
    "DATETIME64",
    "NULLABLE",
    "LOWCARDINALITY",
    "ARRAY",
    "TUPLE",
    "MAP",
    "NESTED",
    "JSON",
    "VARIANT",
    "DYNAMIC",
    "AGGREGATEFUNCTION",
    "SIMPLEAGGREGATEFUNCTION",
    "INTERVAL",
];

/// Largest accepted `FixedString(N)` (`contracts/chsql-ast.md` §3.2).
pub(crate) const FIXED_STRING_MAX: i128 = 65_535;

pub(crate) fn parse_type(parser: &mut Parser) -> Result<TypeName, ClickHouseError> {
    let token = parser.peek().clone();
    if !matches!(
        token.kind,
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
    ) {
        return Err(parser.expected("a type name"));
    }
    parser.bump();
    let upper = token.text.to_ascii_uppercase();

    let ty = match upper.as_str() {
        "UINT8" => TypeName::UInt8,
        "UINT16" => TypeName::UInt16,
        "UINT32" => TypeName::UInt32,
        "UINT64" => TypeName::UInt64,
        "INT8" => TypeName::Int8,
        "INT16" => TypeName::Int16,
        "INT32" => TypeName::Int32,
        "INT64" => TypeName::Int64,
        "FLOAT64" => TypeName::Float64,
        "STRING" => TypeName::String,
        "DATE" => TypeName::Date,
        "DATETIME" => TypeName::DateTime,
        "FIXEDSTRING" => return parse_fixed_string(parser, token.span),
        _ if REFUSED_TYPES.contains(&upper.as_str()) => {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("type {} is not implemented", token.text),
                token.span,
            ));
        }
        _ => {
            return Err(ClickHouseError::at(
                NOT_IMPLEMENTED,
                format!("type {} is not implemented", token.text),
                token.span,
            ));
        }
    };
    Ok(ty)
}

fn parse_fixed_string(
    parser: &mut Parser,
    name_span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after FixedString")?;
    let token = parser.peek().clone();
    if token.kind != TokenKind::Integer {
        // A non-integer argument is a syntax error, not a bad argument value.
        return Err(ClickHouseError::at(
            SYNTAX_ERROR,
            "FixedString length must be an integer",
            token.span,
        ));
    }
    parser.bump();
    let len = crate::lexer::parse_integer(&token.text).ok_or_else(|| {
        ClickHouseError::at(BAD_ARGUMENTS, "FixedString length is out of range", token.span)
    })?;
    if len <= 0 {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("FixedString({len}) must be at least 1"),
            token.span,
        ));
    }
    if len > FIXED_STRING_MAX {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("FixedString({len}) exceeds the maximum 65535"),
            token.span,
        ));
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after the FixedString length")?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(TypeName::FixedString(len as u64))
}
