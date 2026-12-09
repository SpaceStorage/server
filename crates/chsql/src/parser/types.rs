//! Shared ClickHouse type-name production (T169, `contracts/chsql-ast.md` §3.2).
//!
//! Every surface that names a type — DDL, `CAST`, `ARRAY JOIN`, format headers
//! and native type names — goes through this one parser. A type outside the W3
//! inventory is refused `48` **by name**; it is never parsed as `String`, which
//! would silently accept data the storage cannot encode.

use std::sync::Arc;

use spacestorage_types::{
    EnumMapping, FixedTimeZone, AGGREGATE_STATE_FUNCTIONS, DEFAULT_DYNAMIC_MAX_TYPES,
    DEFAULT_JSON_MAX_DYNAMIC_DEPTH, DEFAULT_JSON_MAX_DYNAMIC_PATHS,
    DEFAULT_JSON_MAX_DYNAMIC_TYPES, MAX_COMPOSITE_TYPE_DEPTH, MAX_DECIMAL_PRECISION,
    MAX_VARIANT_TYPES, SIMPLE_AGGREGATE_FUNCTIONS,
};

use crate::ast::TypeName;
use crate::refusal::{ClickHouseError, BAD_ARGUMENTS, NOT_IMPLEMENTED, SYNTAX_ERROR};
use crate::token::TokenKind;

use super::Parser;

/// Types ClickHouse knows that W3 still refuses. Listing them keeps the refusal
/// message exact (`48`, names the type) instead of a generic syntax error.
const REFUSED_TYPES: &[&str] = &["INTERVAL"];

/// Largest accepted `FixedString(N)`.
pub(crate) const FIXED_STRING_MAX: i128 = 65_535;

pub(crate) fn parse_type(parser: &mut Parser) -> Result<TypeName, ClickHouseError> {
    parse_type_at(parser, 0)
}

/// Parse a type name from standalone text (`CAST(x, 'UInt8')`,
/// `accurateCast(x, 'Decimal(9, 2)')`, `025` FR-CH-057). The text is lexed with
/// the same lexer, so every surface agrees on spelling.
pub(crate) fn parse_type_text(
    text: &str,
    span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    let tokens = crate::lexer::lex(text)?;
    let mut parser = Parser::from_tokens(tokens);
    let ty = parse_type(&mut parser).map_err(|mut error| {
        // The type text is a string literal's *contents*, so its inner spans are
        // offsets into `text`, not into the statement. Point the refusal at the
        // literal instead of at an unrelated part of the query.
        error.span = Some(span);
        error
    })?;
    parser.expect_eof().map_err(|mut error| {
        error.span = Some(span);
        error
    })?;
    Ok(ty)
}

/// One recursive production. `depth` is the number of composite levels already
/// opened; a new composite level past [`MAX_COMPOSITE_TYPE_DEPTH`] is refused
/// `36` by name (`025` FR-CH-049–052).
fn parse_type_at(parser: &mut Parser, depth: u16) -> Result<TypeName, ClickHouseError> {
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
        "ARRAY" => {
            check_depth(parser, depth, "Array", token.span)?;
            parse_composite_one(parser, token.span, depth, "Array", TypeName::Array)?
        }
        "TUPLE" => {
            check_depth(parser, depth, "Tuple", token.span)?;
            parse_tuple(parser, token.span, depth)?
        }
        "MAP" => {
            check_depth(parser, depth, "Map", token.span)?;
            parse_map(parser, token.span, depth)?
        }
        "NESTED" => {
            // `Nested(...)` is `Array(Tuple(...))` with named fields; it consumes
            // two composite levels (the array and the tuple).
            check_depth(parser, depth.saturating_add(1), "Nested", token.span)?;
            parse_nested(parser, token.span, depth)?
        }
        "UINT8" => TypeName::UInt8,
        "UINT16" => TypeName::UInt16,
        "UINT32" => TypeName::UInt32,
        "UINT64" => TypeName::UInt64,
        "UINT128" => TypeName::UInt128,
        "UINT256" => TypeName::UInt256,
        "INT8" => TypeName::Int8,
        "INT16" => TypeName::Int16,
        "INT32" => TypeName::Int32,
        "INT64" => TypeName::Int64,
        "INT128" => TypeName::Int128,
        "INT256" => TypeName::Int256,
        "FLOAT32" => TypeName::Float32,
        "FLOAT64" => TypeName::Float64,
        "BOOL" | "BOOLEAN" => TypeName::Bool,
        "STRING" => TypeName::String,
        "UUID" => TypeName::Uuid,
        "DATE" => TypeName::Date,
        "DATE32" => TypeName::Date32,
        "DATETIME" => parse_datetime(parser, token.span)?,
        "DATETIME64" => parse_datetime64(parser, token.span)?,
        "DECIMAL" => parse_decimal(parser, None, token.span)?,
        "DECIMAL32" => parse_decimal(parser, Some(9), token.span)?,
        "DECIMAL64" => parse_decimal(parser, Some(18), token.span)?,
        "DECIMAL128" => parse_decimal(parser, Some(38), token.span)?,
        "DECIMAL256" => parse_decimal(parser, Some(76), token.span)?,
        "FIXEDSTRING" => return parse_fixed_string(parser, token.span),
        "ENUM8" => parse_enum(parser, true, token.span)?,
        "ENUM16" => parse_enum(parser, false, token.span)?,
        "ENUM" => parse_enum(parser, true, token.span)?,
        "IPV4" => TypeName::Ipv4,
        "IPV6" => TypeName::Ipv6,
        "POINT" => TypeName::Point,
        "RING" => TypeName::Ring,
        "POLYGON" => TypeName::Polygon,
        "MULTIPOLYGON" => TypeName::MultiPolygon,
        "NULLABLE" => parse_wrapper(parser, token.span, "Nullable", TypeName::Nullable, depth)?,
        "LOWCARDINALITY" => {
            parse_wrapper(parser, token.span, "LowCardinality", TypeName::LowCardinality, depth)?
        }
        "JSON" => parse_json(parser, token.span, depth)?,
        "VARIANT" => {
            check_depth(parser, depth, "Variant", token.span)?;
            parse_variant(parser, token.span, depth)?
        }
        "DYNAMIC" => parse_dynamic(parser, token.span)?,
        "AGGREGATEFUNCTION" => parse_aggregate_function(parser, token.span, depth)?,
        "SIMPLEAGGREGATEFUNCTION" => parse_simple_aggregate_function(parser, token.span, depth)?,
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

fn parse_wrapper(
    parser: &mut Parser,
    name_span: crate::span::Span,
    name: &str,
    wrap: fn(Box<TypeName>) -> TypeName,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, &format!("'(' after {name}"))?;
    let inner = parse_type_at(parser, depth)?;
    let close = parser.expect_kind(TokenKind::RParen, &format!("')' after {name}(...)"))?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(wrap(Box::new(inner)))
}

fn check_depth(
    parser: &Parser,
    depth: u16,
    name: &str,
    span: crate::span::Span,
) -> Result<(), ClickHouseError> {
    if depth >= MAX_COMPOSITE_TYPE_DEPTH {
        return Err(ClickHouseError::bad_arguments(
            format!(
                "type {name} nests deeper than the declared maximum of {MAX_COMPOSITE_TYPE_DEPTH} composite levels"
            ),
            span,
        ));
    }
    let _ = parser;
    Ok(())
}

/// `Array(T)`: one inner type in the same recursive production.
fn parse_composite_one(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
    name: &str,
    wrap: fn(Box<TypeName>) -> TypeName,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, &format!("'(' after {name}"))?;
    let inner = parse_type_at(parser, depth.saturating_add(1))?;
    let close = parser.expect_kind(TokenKind::RParen, &format!("')' after {name}(...)"))?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(wrap(Box::new(inner)))
}

/// Whether `token` can start a type name (and is therefore not a field name).
fn is_type_word(token: &crate::token::Token) -> bool {
    matches!(
        token.kind,
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::Keyword(_)
    )
}

/// `Tuple(T1, T2)` / `Tuple(name T1, name T2)`. A field name is the first of two
/// adjacent type words; a type name followed by `,`/`)` is unnamed.
fn parse_tuple(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Tuple")?;
    let mut fields = Vec::new();
    let mut names = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            let current = parser.peek().clone();
            let next = parser.peek_n(1).clone();
            let named = is_type_word(&current) && is_type_word(&next) && !is_punctuation(&next);
            if named {
                parser.bump();
                names.push(Some(current.text.clone()));
            } else {
                names.push(None);
            }
            fields.push(parse_type_at(parser, depth.saturating_add(1))?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after Tuple(...)")?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(TypeName::Tuple(fields, names))
}

fn is_punctuation(token: &crate::token::Token) -> bool {
    matches!(
        token.kind,
        TokenKind::Comma | TokenKind::RParen | TokenKind::LParen
    )
}

fn parse_map(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Map")?;
    let key = parse_type_at(parser, depth.saturating_add(1))?;
    parser.expect_kind(TokenKind::Comma, "',' between Map key and value")?;
    let value = parse_type_at(parser, depth.saturating_add(1))?;
    let close = parser.expect_kind(TokenKind::RParen, "')' after Map(K, V)")?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(TypeName::Map(Box::new(key), Box::new(value)))
}

fn parse_nested(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Nested")?;
    let mut fields = Vec::new();
    if parser.peek().kind != TokenKind::RParen {
        loop {
            let name = parser.expect_ident("a Nested field name")?;
            let ty = parse_type_at(parser, depth.saturating_add(2))?;
            fields.push((name.name, ty));
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after Nested(...)")?;
    let _ = name_span.join(open.span).join(close.span);
    if fields.is_empty() {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "Nested(...) needs at least one named field",
            name_span,
        ));
    }
    Ok(TypeName::Nested(fields))
}

fn parse_json(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    check_depth(parser, depth, "JSON", name_span)?;
    let mut typed_paths = Vec::new();
    let mut max_dynamic_paths = DEFAULT_JSON_MAX_DYNAMIC_PATHS;
    let mut max_dynamic_types = DEFAULT_JSON_MAX_DYNAMIC_TYPES;
    let mut max_dynamic_depth = DEFAULT_JSON_MAX_DYNAMIC_DEPTH;
    if parser.peek().kind != TokenKind::LParen {
        return Ok(TypeName::Json {
            typed_paths,
            max_dynamic_paths,
            max_dynamic_types,
            max_dynamic_depth,
        });
    }
    let open = parser.expect_kind(TokenKind::LParen, "'(' after JSON")?;
    if parser.peek().kind != TokenKind::RParen {
        loop {
            let current = parser.peek().clone();
            let next = parser.peek_n(1).clone();
            if is_type_word(&current) && next.kind == TokenKind::Eq {
                parser.bump();
                parser.bump();
                let value = parse_unsigned(parser, "JSON option")?;
                match current.text.to_ascii_lowercase().as_str() {
                    "max_dynamic_paths" => {
                        max_dynamic_paths = u32::try_from(value)
                            .ok()
                            .filter(|value| *value > 0)
                            .ok_or_else(|| {
                                ClickHouseError::at(
                                    BAD_ARGUMENTS,
                                    "JSON max_dynamic_paths must be a positive UInt32",
                                    current.span,
                                )
                            })?
                    }
                    "max_dynamic_types" => {
                        max_dynamic_types = u32::try_from(value)
                            .ok()
                            .filter(|value| *value > 0)
                            .ok_or_else(|| {
                                ClickHouseError::at(
                                    BAD_ARGUMENTS,
                                    "JSON max_dynamic_types must be a positive UInt32",
                                    current.span,
                                )
                            })?
                    }
                    "max_dynamic_depth" => {
                        max_dynamic_depth = u16::try_from(value)
                            .ok()
                            .filter(|value| *value > 0)
                            .ok_or_else(|| {
                                ClickHouseError::at(
                                    BAD_ARGUMENTS,
                                    "JSON max_dynamic_depth must be a positive UInt16",
                                    current.span,
                                )
                            })?
                    }
                    other => {
                        return Err(ClickHouseError::at(
                            BAD_ARGUMENTS,
                            format!("JSON option {other} is not implemented"),
                            current.span,
                        ))
                    }
                }
            } else {
                let path = parser.expect_ident("a JSON typed path name")?;
                let ty = parse_type_at(parser, depth.saturating_add(1))?;
                if typed_paths.iter().any(|(existing, _)| existing == &path.name) {
                    return Err(ClickHouseError::at(
                        BAD_ARGUMENTS,
                        format!("JSON typed path {} is declared twice", path.name),
                        path.span,
                    ));
                }
                typed_paths.push((path.name, ty));
            }
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after JSON(...)")?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(TypeName::Json {
        typed_paths,
        max_dynamic_paths,
        max_dynamic_types,
        max_dynamic_depth,
    })
}

fn parse_variant(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Variant")?;
    let mut types = Vec::new();
    if parser.peek().kind == TokenKind::RParen {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            "Variant(...) needs at least one alternative type",
            name_span,
        ));
    }
    loop {
        types.push(parse_type_at(parser, depth.saturating_add(1))?);
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after Variant(...)")?;
    let _ = name_span.join(open.span).join(close.span);
    if types.len() as u32 > MAX_VARIANT_TYPES {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!(
                "Variant(...) has {} alternatives; the declared maximum is {MAX_VARIANT_TYPES}",
                types.len()
            ),
            name_span,
        ));
    }
    Ok(TypeName::Variant(types))
}

fn parse_dynamic(
    parser: &mut Parser,
    name_span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    if parser.peek().kind != TokenKind::LParen {
        return Ok(TypeName::Dynamic {
            max_types: DEFAULT_DYNAMIC_MAX_TYPES,
        });
    }
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Dynamic")?;
    let mut max_types = DEFAULT_DYNAMIC_MAX_TYPES;
    if parser.peek().kind != TokenKind::RParen {
        let current = parser.peek().clone();
        if is_type_word(&current) && parser.peek_n(1).kind == TokenKind::Eq {
            parser.bump();
            parser.bump();
            if !current.text.eq_ignore_ascii_case("max_types") {
                return Err(ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!("Dynamic option {} is not implemented", current.text),
                    current.span,
                ));
            }
            let value = parse_unsigned(parser, "Dynamic max_types")?;
            max_types = u32::try_from(value)
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    ClickHouseError::at(
                        BAD_ARGUMENTS,
                        "Dynamic max_types must be a positive UInt32",
                        current.span,
                    )
                })?;
        } else {
            let value = parse_unsigned(parser, "Dynamic max_types")?;
            max_types = u32::try_from(value)
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    ClickHouseError::at(
                        BAD_ARGUMENTS,
                        "Dynamic max_types must be a positive UInt32",
                        current.span,
                    )
                })?;
        }
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after Dynamic")?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(TypeName::Dynamic { max_types })
}

fn parse_aggregate_function(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after AggregateFunction")?;
    let function = parse_state_function(parser, AGGREGATE_STATE_FUNCTIONS, false)?;
    let mut args = Vec::new();
    if parser.peek().kind == TokenKind::Comma {
        parser.bump();
        if parser.peek().kind == TokenKind::RParen {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                format!("AggregateFunction({function}) needs an argument type after ','"),
                name_span,
            ));
        }
        loop {
            args.push(parse_type_at(parser, depth.saturating_add(1))?);
            if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                continue;
            }
            break;
        }
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after AggregateFunction(...)")?;
    let _ = name_span.join(open.span).join(close.span);
    validate_state_arity(parser, &function, args.len(), name_span)?;
    Ok(TypeName::AggregateFunction { function, args })
}

fn parse_simple_aggregate_function(
    parser: &mut Parser,
    name_span: crate::span::Span,
    depth: u16,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(
        TokenKind::LParen,
        "'(' after SimpleAggregateFunction",
    )?;
    let function = parse_state_function(parser, SIMPLE_AGGREGATE_FUNCTIONS, true)?;
    parser.expect_kind(
        TokenKind::Comma,
        "',' between the SimpleAggregateFunction name and its type",
    )?;
    let arg = parse_type_at(parser, depth.saturating_add(1))?;
    let close = parser.expect_kind(
        TokenKind::RParen,
        "')' after SimpleAggregateFunction(...)",
    )?;
    let _ = name_span.join(open.span).join(close.span);
    Ok(TypeName::SimpleAggregateFunction {
        function,
        arg: Box::new(arg),
    })
}

fn parse_state_function(
    parser: &mut Parser,
    supported: &[&str],
    simple: bool,
) -> Result<String, ClickHouseError> {
    let token = parser.peek().clone();
    if !is_type_word(&token) {
        return Err(parser.expected("an aggregate function name"));
    }
    parser.bump();
    let canonical = supported
        .iter()
        .find(|name| name.eq_ignore_ascii_case(&token.text))
        .copied();
    let Some(canonical) = canonical else {
        return Err(ClickHouseError::at(
            NOT_IMPLEMENTED,
            format!(
                "aggregate function {} is not implemented in {}",
                token.text,
                if simple {
                    "SimpleAggregateFunction"
                } else {
                    "AggregateFunction"
                }
            ),
            token.span,
        ));
    };
    Ok(canonical.to_string())
}

fn validate_state_arity(
    parser: &Parser,
    function: &str,
    len: usize,
    span: crate::span::Span,
) -> Result<(), ClickHouseError> {
    let _ = parser;
    let required = match function {
        "count" => 0,
        "argMin" | "argMax" => 2,
        _ => 1,
    };
    if function == "count" {
        if len != 0 {
            return Err(ClickHouseError::at(
                BAD_ARGUMENTS,
                "AggregateFunction(count) takes no argument type",
                span,
            ));
        }
        return Ok(());
    }
    if len != required {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!(
                "AggregateFunction({function}) needs {required} argument type(s), found {len}"
            ),
            span,
        ));
    }
    Ok(())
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

fn parse_datetime(
    parser: &mut Parser,
    span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    if parser.peek().kind != TokenKind::LParen {
        return Ok(TypeName::DateTime);
    }
    parser.bump();
    let zone = parse_timezone(parser)?;
    let close = parser.expect_kind(TokenKind::RParen, "')' after the DateTime time zone")?;
    let _ = span.join(close.span);
    // `DateTime` has no timezone slot in the additive domain; the declared zone is
    // validated here and `DateTime64` is the type that preserves it.
    let _ = zone;
    Ok(TypeName::DateTime)
}

fn parse_datetime64(
    parser: &mut Parser,
    span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after DateTime64")?;
    let precision = parse_unsigned(parser, "DateTime64 precision")?;
    if precision > 9 {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("DateTime64 precision {precision} is outside 0..=9"),
            span,
        ));
    }
    let timezone = if parser.peek().kind == TokenKind::Comma {
        parser.bump();
        Some(parse_timezone(parser)?)
    } else {
        None
    };
    let close = parser.expect_kind(TokenKind::RParen, "')' after DateTime64")?;
    let _ = span.join(open.span).join(close.span);
    Ok(TypeName::DateTime64 {
        precision: precision as u8,
        timezone,
    })
}

fn parse_timezone(parser: &mut Parser) -> Result<FixedTimeZone, ClickHouseError> {
    let token = parser.peek().clone();
    if token.kind != TokenKind::String {
        return Err(ClickHouseError::at(
            SYNTAX_ERROR,
            "a time zone must be a string literal",
            token.span,
        ));
    }
    parser.bump();
    FixedTimeZone::parse(&token.text).ok_or_else(|| {
        ClickHouseError::at(
            BAD_ARGUMENTS,
            format!(
                "time zone {} is not supported; use UTC or a fixed ±HH:MM offset",
                token.text
            ),
            token.span,
        )
    })
}

fn parse_decimal(
    parser: &mut Parser,
    fixed_precision: Option<u8>,
    span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Decimal")?;
    let first = parse_unsigned(parser, "Decimal argument")?;
    let (precision, scale) = match fixed_precision {
        // `Decimal32(S)` etc. carry only the scale.
        Some(precision) => (u128::from(precision), first),
        None => {
            let scale = if parser.peek().kind == TokenKind::Comma {
                parser.bump();
                parse_unsigned(parser, "Decimal scale")?
            } else {
                0
            };
            (first, scale)
        }
    };
    if precision == 0 || precision > u128::from(MAX_DECIMAL_PRECISION) {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("Decimal precision {precision} is outside 1..={MAX_DECIMAL_PRECISION}"),
            span,
        ));
    }
    if scale > precision {
        return Err(ClickHouseError::at(
            BAD_ARGUMENTS,
            format!("Decimal scale {scale} exceeds precision {precision}"),
            span,
        ));
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after Decimal")?;
    let _ = span.join(open.span).join(close.span);
    Ok(TypeName::Decimal {
        precision: precision as u8,
        scale: scale as u8,
    })
}

fn parse_enum(
    parser: &mut Parser,
    enum8: bool,
    span: crate::span::Span,
) -> Result<TypeName, ClickHouseError> {
    let open = parser.expect_kind(TokenKind::LParen, "'(' after Enum")?;
    let mut entries = Vec::new();
    let mut next = 1i16;
    loop {
        let token = parser.peek().clone();
        if token.kind != TokenKind::String {
            return Err(ClickHouseError::at(
                SYNTAX_ERROR,
                "Enum entries must be string names",
                token.span,
            ));
        }
        parser.bump();
        let value = if parser.peek().kind == TokenKind::Eq {
            parser.bump();
            let value = parse_signed(parser, "Enum value")?;
            let value = i16::try_from(value).map_err(|_| {
                ClickHouseError::at(
                    BAD_ARGUMENTS,
                    format!("Enum value {value} is outside i16"),
                    span,
                )
            })?;
            next = value.saturating_add(1);
            value
        } else {
            let value = next;
            next = next.saturating_add(1);
            value
        };
        entries.push((token.text, value));
        if parser.peek().kind == TokenKind::Comma {
            parser.bump();
            continue;
        }
        break;
    }
    let close = parser.expect_kind(TokenKind::RParen, "')' after Enum")?;
    let _ = span.join(open.span).join(close.span);
    let mapping = EnumMapping::new(enum8, entries).map_err(|error| {
        ClickHouseError::at(BAD_ARGUMENTS, error.to_string(), span)
    })?;
    Ok(if enum8 {
        TypeName::Enum8(Arc::new(mapping))
    } else {
        TypeName::Enum16(Arc::new(mapping))
    })
}

fn parse_unsigned(parser: &mut Parser, what: &str) -> Result<u128, ClickHouseError> {
    let token = parser.peek().clone();
    if token.kind != TokenKind::Integer {
        return Err(ClickHouseError::at(
            SYNTAX_ERROR,
            format!("{what} must be an integer"),
            token.span,
        ));
    }
    parser.bump();
    let value = crate::lexer::parse_integer(&token.text).ok_or_else(|| {
        ClickHouseError::at(BAD_ARGUMENTS, format!("{what} is out of range"), token.span)
    })?;
    u128::try_from(value).map_err(|_| {
        ClickHouseError::at(BAD_ARGUMENTS, format!("{what} must not be negative"), token.span)
    })
}

fn parse_signed(parser: &mut Parser, what: &str) -> Result<i128, ClickHouseError> {
    let negative = parser.peek().kind == TokenKind::Minus;
    if negative {
        parser.bump();
    }
    let token = parser.peek().clone();
    if token.kind != TokenKind::Integer {
        return Err(ClickHouseError::at(
            SYNTAX_ERROR,
            format!("{what} must be an integer"),
            token.span,
        ));
    }
    parser.bump();
    let value = crate::lexer::parse_integer(&token.text).ok_or_else(|| {
        ClickHouseError::at(BAD_ARGUMENTS, format!("{what} is out of range"), token.span)
    })?;
    Ok(if negative { -value } else { value })
}
