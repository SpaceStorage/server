//! CQL (Cassandra) type system, hosted in the product's common type crate.
//!
//! This module is the **single** definition of CQL type identity, validation,
//! ordering, CQL-literal parsing and Cassandra binary encoding. The Cassandra
//! engine, the native-protocol layer, the system-schema tables and the
//! administration API all use it; no second type hierarchy exists.
//!
//! Notes on the representation:
//!
//! * [`CqlType`] is the declared type. `frozen<...>` is preserved as its own
//!   constructor because Cassandra treats atomicity as part of schema identity,
//!   while value bytes are shared with the inner type.
//! * [`CqlValue`] is a typed value. Collections are normalised (`set` and `map`
//!   are sorted and deduplicated) so comparison is stable and matches the
//!   storage ordering used by the engine.
//! * `decimal`/`varint` use a small sign+magnitude big integer, so no
//!   precision is lost and no external bignum dependency is introduced.

use std::cmp::Ordering;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors raised while parsing a declared CQL type.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CqlTypeError {
    #[error("unknown CQL type `{0}`")]
    Unknown(String),
    #[error("malformed CQL type `{0}`")]
    Malformed(String),
    #[error("unknown user-defined type `{0}`")]
    UnknownUdt(String),
}

/// Errors raised while validating or decoding a CQL value.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CqlValueError {
    #[error("type mismatch: expected {expected}, got {got}")]
    TypeMismatch { expected: String, got: String },
    #[error("invalid literal for {ty}: {literal}")]
    InvalidLiteral { ty: String, literal: String },
    #[error("cannot decode {ty}: {reason}")]
    Decode { ty: String, reason: String },
    #[error("cannot encode {ty}: {reason}")]
    Encode { ty: String, reason: String },
    #[error("value is out of range for {0}")]
    OutOfRange(String),
    #[error("null element inside a non-frozen collection")]
    NullElement,
}

// ---------------------------------------------------------------------------
// Declared type
// ---------------------------------------------------------------------------

/// A declared CQL type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CqlType {
    Ascii,
    Bigint,
    Blob,
    Boolean,
    Counter,
    Date,
    Decimal,
    Double,
    Duration,
    Float,
    Inet,
    Int,
    Smallint,
    Text,
    Time,
    Timestamp,
    Timeuuid,
    Tinyint,
    Uuid,
    Varint,
    List(Box<CqlType>),
    Set(Box<CqlType>),
    Map(Box<CqlType>, Box<CqlType>),
    Tuple(Vec<CqlType>),
    Udt {
        keyspace: String,
        name: String,
        fields: Vec<(String, CqlType)>,
    },
    Frozen(Box<CqlType>),
}

impl CqlType {
    /// Parse a CQL type declaration, including nested collections, tuples,
    /// `frozen<...>` and quoted user-defined type names.
    pub fn parse(input: &str) -> Result<Self, CqlTypeError> {
        let mut p = TypeParser::new(input);
        let ty = p.parse_type()?;
        p.skip_ws();
        if !p.eof() {
            return Err(CqlTypeError::Malformed(input.trim().to_string()));
        }
        Ok(ty)
    }

    /// Parse a type whose UDT names were already resolved by the caller.
    pub fn parse_with(
        input: &str,
        resolve: &dyn Fn(&str) -> Option<Self>,
    ) -> Result<Self, CqlTypeError> {
        let ty = Self::parse(input)?;
        ty.resolve_udts(resolve)
    }

    /// Resolve user-defined type references by name (the parser records them
    /// with empty field lists). Used by the schema registry.
    pub fn resolve_udts(
        self,
        resolve: &dyn Fn(&str) -> Option<Self>,
    ) -> Result<Self, CqlTypeError> {
        Ok(match self {
            CqlType::List(t) => CqlType::List(Box::new(t.resolve_udts(resolve)?)),
            CqlType::Set(t) => CqlType::Set(Box::new(t.resolve_udts(resolve)?)),
            CqlType::Map(k, v) => CqlType::Map(
                Box::new(k.resolve_udts(resolve)?),
                Box::new(v.resolve_udts(resolve)?),
            ),
            CqlType::Tuple(ts) => CqlType::Tuple(
                ts.into_iter()
                    .map(|t| t.resolve_udts(resolve))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            CqlType::Frozen(t) => CqlType::Frozen(Box::new(t.resolve_udts(resolve)?)),
            CqlType::Udt {
                keyspace: _,
                name,
                fields,
            } if fields.is_empty() => {
                let bare = name.rsplit('.').next().unwrap_or(&name).to_string();
                resolve(&name)
                    .or_else(|| resolve(&bare))
                    .ok_or_else(|| CqlTypeError::UnknownUdt(name.clone()))?
            }
            other => other,
        })
    }

    /// Canonical CQL spelling (what `system_schema` and `DESCRIBE` emit).
    pub fn cql_name(&self) -> String {
        match self {
            CqlType::Ascii => "ascii".into(),
            CqlType::Bigint => "bigint".into(),
            CqlType::Blob => "blob".into(),
            CqlType::Boolean => "boolean".into(),
            CqlType::Counter => "counter".into(),
            CqlType::Date => "date".into(),
            CqlType::Decimal => "decimal".into(),
            CqlType::Double => "double".into(),
            CqlType::Duration => "duration".into(),
            CqlType::Float => "float".into(),
            CqlType::Inet => "inet".into(),
            CqlType::Int => "int".into(),
            CqlType::Smallint => "smallint".into(),
            CqlType::Text => "text".into(),
            CqlType::Time => "time".into(),
            CqlType::Timestamp => "timestamp".into(),
            CqlType::Timeuuid => "timeuuid".into(),
            CqlType::Tinyint => "tinyint".into(),
            CqlType::Uuid => "uuid".into(),
            CqlType::Varint => "varint".into(),
            CqlType::List(t) => format!("list<{}>", t.cql_name()),
            CqlType::Set(t) => format!("set<{}>", t.cql_name()),
            CqlType::Map(k, v) => format!("map<{}, {}>", k.cql_name(), v.cql_name()),
            CqlType::Tuple(ts) => {
                let inner: Vec<String> = ts.iter().map(CqlType::cql_name).collect();
                format!("tuple<{}>", inner.join(", "))
            }
            CqlType::Udt { name, .. } => name.clone(),
            CqlType::Frozen(t) => format!("frozen<{}>", t.cql_name()),
        }
    }

    /// The CQL `type` column of `system_schema.columns`.
    pub fn type_name(&self) -> String {
        match self {
            CqlType::Frozen(t) => t.type_name(),
            other => other.cql_name(),
        }
    }

    pub fn is_frozen(&self) -> bool {
        matches!(self, CqlType::Frozen(_))
    }

    /// Strip `frozen<>` for value handling.
    pub fn unfrozen(&self) -> &CqlType {
        match self {
            CqlType::Frozen(inner) => inner.unfrozen(),
            other => other,
        }
    }

    pub fn is_collection(&self) -> bool {
        matches!(
            self.unfrozen(),
            CqlType::List(_) | CqlType::Set(_) | CqlType::Map(_, _)
        )
    }

    pub fn is_counter(&self) -> bool {
        matches!(self, CqlType::Counter)
    }

    /// Types for which a `PRIMARY KEY` column is allowed.
    pub fn is_primary_key_eligible(&self) -> bool {
        !self.is_collection() && !matches!(self, CqlType::Counter | CqlType::Duration)
    }

    /// Types that `CREATE INDEX` can index.
    pub fn is_indexable(&self) -> bool {
        !matches!(
            self.unfrozen(),
            CqlType::Counter | CqlType::Duration | CqlType::List(_) | CqlType::Map(_, _)
        )
    }

    /// Cassandra's internal `type_id` used by the native protocol metadata.
    pub fn protocol_id(&self) -> Option<i16> {
        Some(match self.unfrozen() {
            CqlType::Ascii => 0x0001,
            CqlType::Bigint => 0x0002,
            CqlType::Blob => 0x0003,
            CqlType::Boolean => 0x0004,
            CqlType::Counter => 0x0005,
            CqlType::Decimal => 0x0006,
            CqlType::Double => 0x0007,
            CqlType::Float => 0x0008,
            CqlType::Int => 0x0009,
            // `0x000A` is the legacy Java text alias and is absent from the
            // published wire table; `text`/`varchar` is `0x000D`.
            CqlType::Text => 0x000D,
            CqlType::Timestamp => 0x000B,
            CqlType::Uuid => 0x000C,
            CqlType::Varint => 0x000E,
            CqlType::Timeuuid => 0x000F,
            CqlType::Inet => 0x0010,
            CqlType::Date => 0x0011,
            CqlType::Time => 0x0012,
            CqlType::Smallint => 0x0013,
            CqlType::Tinyint => 0x0014,
            CqlType::Duration => 0x0015,
            CqlType::List(_) => 0x0020,
            CqlType::Map(_, _) => 0x0021,
            CqlType::Set(_) => 0x0022,
            CqlType::Udt { .. } => 0x0030,
            CqlType::Tuple(_) => 0x0031,
            _ => return None,
        })
    }

    /// CQL literal syntax for a value of this type (used by `DESCRIBE` and the
    /// data explorer). Strings are single-quoted with `''` escaping.
    pub fn format_value(&self, v: &CqlValue) -> String {
        v.to_cql_literal()
    }
}

const SCALARS: &[&str] = &[
    "ascii",
    "bigint",
    "blob",
    "boolean",
    "counter",
    "date",
    "decimal",
    "double",
    "duration",
    "float",
    "inet",
    "int",
    "smallint",
    "text",
    "time",
    "timestamp",
    "timeuuid",
    "tinyint",
    "uuid",
    "varchar",
    "varint",
];

fn normalized_type_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

struct TypeParser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> TypeParser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s: s.as_bytes(),
            i: 0,
        }
    }

    fn eof(&self) -> bool {
        self.i >= self.s.len()
    }

    fn skip_ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.i += 1;
        Some(b)
    }

    fn expect(&mut self, want: u8) -> Result<(), CqlTypeError> {
        self.skip_ws();
        if self.peek() == Some(want) {
            self.i += 1;
            Ok(())
        } else {
            Err(CqlTypeError::Malformed(
                String::from_utf8_lossy(self.s).into(),
            ))
        }
    }

    fn identifier(&mut self) -> Result<String, CqlTypeError> {
        self.skip_ws();
        if self.peek() == Some(b'"') {
            self.i += 1;
            let mut out = String::new();
            loop {
                match self.bump() {
                    Some(b'"') => {
                        if self.peek() == Some(b'"') {
                            self.i += 1;
                            out.push('"');
                        } else {
                            return Ok(out);
                        }
                    }
                    Some(b) => out.push(b as char),
                    None => {
                        return Err(CqlTypeError::Malformed(
                            String::from_utf8_lossy(self.s).into(),
                        ));
                    }
                }
            }
        }
        let start = self.i;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
                self.i += 1;
            } else {
                break;
            }
        }
        if start == self.i {
            return Err(CqlTypeError::Malformed(
                String::from_utf8_lossy(self.s).into(),
            ));
        }
        Ok(String::from_utf8_lossy(&self.s[start..self.i]).into())
    }

    fn parse_type(&mut self) -> Result<CqlType, CqlTypeError> {
        self.skip_ws();
        let name = self.identifier()?;
        self.skip_ws();
        if matches!(name.as_str(), "list" | "set") {
            self.expect(b'<')?;
            let inner = self.parse_type()?;
            self.expect(b'>')?;
            return Ok(if name == "list" {
                CqlType::List(Box::new(inner))
            } else {
                CqlType::Set(Box::new(inner))
            });
        }
        if name == "map" {
            self.expect(b'<')?;
            let k = self.parse_type()?;
            self.expect(b',')?;
            let v = self.parse_type()?;
            self.expect(b'>')?;
            return Ok(CqlType::Map(Box::new(k), Box::new(v)));
        }
        if name == "tuple" {
            self.expect(b'<')?;
            let mut items = Vec::new();
            loop {
                items.push(self.parse_type()?);
                self.skip_ws();
                if self.peek() == Some(b',') {
                    self.i += 1;
                } else {
                    break;
                }
            }
            self.expect(b'>')?;
            return Ok(CqlType::Tuple(items));
        }
        if name == "frozen" {
            self.expect(b'<')?;
            let inner = self.parse_type()?;
            self.expect(b'>')?;
            return Ok(CqlType::Frozen(Box::new(inner)));
        }
        let lowered = normalized_type_name(&name);
        let ty = match lowered.as_str() {
            "ascii" => CqlType::Ascii,
            "bigint" => CqlType::Bigint,
            "blob" => CqlType::Blob,
            "boolean" => CqlType::Boolean,
            "counter" => CqlType::Counter,
            "date" => CqlType::Date,
            "decimal" => CqlType::Decimal,
            "double" => CqlType::Double,
            "duration" => CqlType::Duration,
            "float" => CqlType::Float,
            "inet" => CqlType::Inet,
            "int" => CqlType::Int,
            "smallint" => CqlType::Smallint,
            "text" | "varchar" => CqlType::Text,
            "time" => CqlType::Time,
            "timestamp" => CqlType::Timestamp,
            "timeuuid" => CqlType::Timeuuid,
            "tinyint" => CqlType::Tinyint,
            "uuid" => CqlType::Uuid,
            "varint" => CqlType::Varint,
            _ => {
                // A user-defined type reference; its fields are resolved by the
                // schema registry (`resolve_udts`), not by the parser.
                return Ok(CqlType::Udt {
                    keyspace: String::new(),
                    name,
                    fields: Vec::new(),
                });
            }
        };
        Ok(ty)
    }
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// A typed CQL value. `None` at the call sites represents `null`.
#[derive(Debug, Clone, PartialEq)]
pub enum CqlValue {
    Ascii(String),
    Bigint(i64),
    Blob(Vec<u8>),
    Boolean(bool),
    Counter(i64),
    /// Days since the Unix epoch, offset by 2^31 (Cassandra `date`).
    Date(u32),
    Decimal(CqlDecimal),
    Double(f64),
    Duration(CqlDuration),
    Float(f32),
    Inet(IpAddr),
    Int(i32),
    Smallint(i16),
    Text(String),
    /// Nanoseconds since midnight.
    Time(i64),
    /// Milliseconds since the Unix epoch.
    Timestamp(i64),
    Timeuuid(u128),
    Tinyint(i8),
    Uuid(u128),
    Varint(BigInt),
    List(Vec<CqlValue>),
    Set(Vec<CqlValue>),
    Map(Vec<(CqlValue, CqlValue)>),
    Tuple(Vec<Option<CqlValue>>),
    Udt(Vec<(String, Option<CqlValue>)>),
}

/// A decimal as an unscaled integer plus a scale (`value = unscaled * 10^-scale`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CqlDecimal {
    pub scale: i32,
    pub unscaled: BigInt,
}

/// A CQL duration: months, days and nanoseconds, kept separate by definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CqlDuration {
    pub months: i32,
    pub days: i32,
    pub nanos: i64,
}

/// Minimal sign+magnitude big integer, enough for `varint` and `decimal`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct BigInt {
    negative: bool,
    /// Big-endian magnitude, no leading zero bytes; empty means zero.
    magnitude: Vec<u8>,
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.negative, other.negative) {
            (false, true) => return Ordering::Greater,
            (true, false) => return Ordering::Less,
            _ => {}
        }
        let mag = cmp_magnitude(&self.magnitude, &other.magnitude);
        if self.negative { mag.reverse() } else { mag }
    }
}

fn cmp_magnitude(a: &[u8], b: &[u8]) -> Ordering {
    match a.len().cmp(&b.len()) {
        Ordering::Equal => a.cmp(b),
        other => other,
    }
}

impl BigInt {
    pub fn zero() -> Self {
        Self::default()
    }

    pub fn from_i64(v: i64) -> Self {
        let negative = v < 0;
        let mag = v.unsigned_abs();
        let mut magnitude = mag.to_be_bytes().to_vec();
        while magnitude.first() == Some(&0) {
            magnitude.remove(0);
        }
        Self {
            negative: negative && mag != 0,
            magnitude,
        }
    }

    pub fn is_zero(&self) -> bool {
        self.magnitude.is_empty()
    }

    pub fn is_negative(&self) -> bool {
        self.negative
    }

    pub fn magnitude(&self) -> &[u8] {
        &self.magnitude
    }

    /// Build from decimal digit text (`-123`, `+045`) at the given validation
    /// level; leading zeros are normalised away.
    pub fn parse_decimal(s: &str) -> Result<Self, CqlValueError> {
        let t = s.trim();
        if t.is_empty() {
            return Err(CqlValueError::InvalidLiteral {
                ty: "varint".into(),
                literal: s.into(),
            });
        }
        let (neg, digits) = match t.as_bytes()[0] {
            b'-' => (true, &t[1..]),
            b'+' => (false, &t[1..]),
            _ => (false, t),
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CqlValueError::InvalidLiteral {
                ty: "varint".into(),
                literal: s.into(),
            });
        }
        let magnitude = decimal_digits_to_magnitude(digits);
        Ok(Self {
            negative: neg && !magnitude.is_empty(),
            magnitude,
        })
    }

    /// Multiply the magnitude by a small factor (used to align decimal scales).
    pub fn mul_small(&mut self, factor: u32) {
        if factor == 0 || self.is_zero() {
            self.magnitude.clear();
            self.negative = false;
            return;
        }
        if factor == 1 {
            return;
        }
        let mut carry: u64 = 0;
        for byte in self.magnitude.iter_mut().rev() {
            let v = *byte as u64 * factor as u64 + carry;
            *byte = (v & 0xFF) as u8;
            carry = v >> 8;
        }
        while carry > 0 {
            self.magnitude.insert(0, (carry & 0xFF) as u8);
            carry >>= 8;
        }
        self.normalize();
    }

    fn normalize(&mut self) {
        while self.magnitude.first() == Some(&0) {
            self.magnitude.remove(0);
        }
        if self.magnitude.is_empty() {
            self.negative = false;
        }
    }

    /// Divide the magnitude by a small divisor, returning the remainder.
    pub fn div_rem_small(&mut self, divisor: u32) -> u32 {
        debug_assert!(divisor != 0);
        let mut rem: u64 = 0;
        for byte in self.magnitude.iter_mut() {
            let cur = (rem << 8) | *byte as u64;
            *byte = (cur / divisor as u64) as u8;
            rem = cur % divisor as u64;
        }
        self.normalize();
        rem as u32
    }

    /// Minimal two's-complement big-endian encoding (Cassandra `varint`).
    pub fn to_twos_complement(&self) -> Vec<u8> {
        if self.is_zero() {
            return vec![0];
        }
        let mut bytes = self.magnitude.clone();
        // Ensure the sign bit is representable.
        if bytes[0] & 0x80 != 0 {
            bytes.insert(0, 0);
        }
        if self.negative {
            for b in bytes.iter_mut() {
                *b = !*b;
            }
            let mut carry = 1u16;
            for b in bytes.iter_mut().rev() {
                let v = *b as u16 + carry;
                *b = (v & 0xFF) as u8;
                carry = v >> 8;
            }
            // Strip redundant leading 0xFF while the next byte keeps the sign.
            while bytes.len() > 1 && bytes[0] == 0xFF && bytes[1] & 0x80 != 0 {
                bytes.remove(0);
            }
        } else {
            while bytes.len() > 1 && bytes[0] == 0 && bytes[1] & 0x80 == 0 {
                bytes.remove(0);
            }
        }
        bytes
    }

    pub fn from_twos_complement(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self::default();
        }
        if bytes[0] & 0x80 == 0 {
            let mut magnitude = bytes.to_vec();
            while magnitude.first() == Some(&0) {
                magnitude.remove(0);
            }
            return Self {
                negative: false,
                magnitude,
            };
        }
        // Negative: magnitude = two's complement negation.
        let mut mag = bytes.to_vec();
        for b in mag.iter_mut() {
            *b = !*b;
        }
        let mut carry = 1u16;
        for b in mag.iter_mut().rev() {
            let v = *b as u16 + carry;
            *b = (v & 0xFF) as u8;
            carry = v >> 8;
        }
        while mag.first() == Some(&0) {
            mag.remove(0);
        }
        Self {
            negative: !mag.is_empty(),
            magnitude: mag,
        }
    }

    pub fn to_decimal_string(&self) -> String {
        if self.is_zero() {
            return "0".into();
        }
        let mut digits: Vec<u8> = self.magnitude.clone();
        let mut out = Vec::new();
        while !digits.is_empty() {
            let mut rem: u32 = 0;
            let mut next = Vec::with_capacity(digits.len());
            for b in digits {
                let cur = rem * 256 + b as u32;
                let q = cur / 10;
                rem = cur % 10;
                if !(next.is_empty() && q == 0) {
                    next.push(q as u8);
                }
            }
            out.push(b'0' + rem as u8);
            digits = next;
            if digits.iter().all(|d| *d == 0) {
                digits.clear();
            }
        }
        out.reverse();
        let mut s = String::from_utf8(out).expect("ascii digits");
        if self.negative {
            s.insert(0, '-');
        }
        s
    }
}

fn decimal_digits_to_magnitude(digits: &str) -> Vec<u8> {
    let mut mag: Vec<u8> = Vec::new();
    for ch in digits.bytes() {
        let digit = (ch - b'0') as u32;
        // mag = mag * 10 + digit
        let mut carry = digit;
        for b in mag.iter_mut().rev() {
            let v = *b as u32 * 10 + carry;
            *b = (v & 0xFF) as u8;
            carry = v >> 8;
        }
        while carry > 0 {
            mag.insert(0, (carry & 0xFF) as u8);
            carry >>= 8;
        }
    }
    while mag.first() == Some(&0) {
        mag.remove(0);
    }
    mag
}

impl CqlDecimal {
    pub fn new(scale: i32, unscaled: BigInt) -> Self {
        Self { scale, unscaled }
    }

    pub fn parse(s: &str) -> Result<Self, CqlValueError> {
        let t = s.trim();
        let (mantissa, exp) = match t.find(['e', 'E']) {
            Some(idx) => {
                let e: i32 = t[idx + 1..]
                    .parse()
                    .map_err(|_| CqlValueError::InvalidLiteral {
                        ty: "decimal".into(),
                        literal: s.into(),
                    })?;
                (&t[..idx], e)
            }
            None => (t, 0),
        };
        let (int_part, frac_part) = match mantissa.find('.') {
            Some(idx) => (&mantissa[..idx], &mantissa[idx + 1..]),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return Err(CqlValueError::InvalidLiteral {
                ty: "decimal".into(),
                literal: s.into(),
            });
        }
        let digits: String = format!("{int_part}{frac_part}");
        let unscaled = BigInt::parse_decimal(&digits)?;
        let scale = frac_part.len() as i32 - exp;
        Ok(Self { scale, unscaled })
    }

    /// Strip trailing zeros so equal values have one representation. This is
    /// what makes the order-preserving key encoding canonical.
    pub fn normalized(&self) -> Self {
        let mut unscaled = self.unscaled.clone();
        let mut scale = self.scale;
        if !unscaled.is_zero() {
            loop {
                let mut probe = unscaled.clone();
                if probe.div_rem_small(10) != 0 || probe.is_zero() {
                    break;
                }
                unscaled = probe;
                scale -= 1;
            }
        }
        Self { scale, unscaled }
    }

    pub fn to_string(&self) -> String {
        let digits = self.unscaled.to_decimal_string();
        let neg = digits.starts_with('-');
        let digits = if neg { &digits[1..] } else { digits.as_str() };
        let scale = self.scale.max(0) as usize;
        let mut body = if scale == 0 {
            digits.to_string()
        } else if digits.len() <= scale {
            format!("0.{}{}", "0".repeat(scale - digits.len()), digits)
        } else {
            let split = digits.len() - scale;
            format!("{}.{}", &digits[..split], &digits[split..])
        };
        if self.scale < 0 {
            body.push_str(&"0".repeat((-self.scale) as usize));
        }
        if neg { format!("-{body}") } else { body }
    }

    fn cmp_value(&self, other: &Self) -> Ordering {
        if self.scale == other.scale {
            return self.unscaled.cmp(&other.unscaled);
        }
        let (mut a, mut b) = (self.unscaled.clone(), other.unscaled.clone());
        // Bring the value with the smaller scale up to the larger one.
        if self.scale < other.scale {
            for _ in 0..(other.scale - self.scale) {
                a.mul_small(10);
            }
        } else {
            for _ in 0..(self.scale - other.scale) {
                b.mul_small(10);
            }
        }
        a.cmp(&b)
    }
}

impl CqlValue {
    /// The declared type this value belongs to (frozen wrappers excluded).
    pub fn type_of(&self) -> CqlType {
        match self {
            CqlValue::Ascii(_) => CqlType::Ascii,
            CqlValue::Bigint(_) => CqlType::Bigint,
            CqlValue::Blob(_) => CqlType::Blob,
            CqlValue::Boolean(_) => CqlType::Boolean,
            CqlValue::Counter(_) => CqlType::Counter,
            CqlValue::Date(_) => CqlType::Date,
            CqlValue::Decimal(_) => CqlType::Decimal,
            CqlValue::Double(_) => CqlType::Double,
            CqlValue::Duration(_) => CqlType::Duration,
            CqlValue::Float(_) => CqlType::Float,
            CqlValue::Inet(_) => CqlType::Inet,
            CqlValue::Int(_) => CqlType::Int,
            CqlValue::Smallint(_) => CqlType::Smallint,
            CqlValue::Text(_) => CqlType::Text,
            CqlValue::Time(_) => CqlType::Time,
            CqlValue::Timestamp(_) => CqlType::Timestamp,
            CqlValue::Timeuuid(_) => CqlType::Timeuuid,
            CqlValue::Tinyint(_) => CqlType::Tinyint,
            CqlValue::Uuid(_) => CqlType::Uuid,
            CqlValue::Varint(_) => CqlType::Varint,
            CqlValue::List(_) => CqlType::List(Box::new(CqlType::Text)),
            CqlValue::Set(_) => CqlType::Set(Box::new(CqlType::Text)),
            CqlValue::Map(_) => CqlType::Map(Box::new(CqlType::Text), Box::new(CqlType::Text)),
            CqlValue::Tuple(items) => CqlType::Tuple(
                items
                    .iter()
                    .map(|v| v.as_ref().map(CqlValue::type_of).unwrap_or(CqlType::Blob))
                    .collect(),
            ),
            CqlValue::Udt(fields) => CqlType::Udt {
                keyspace: String::new(),
                name: String::new(),
                fields: fields
                    .iter()
                    .map(|(n, v)| {
                        (
                            n.clone(),
                            v.as_ref().map(CqlValue::type_of).unwrap_or(CqlType::Blob),
                        )
                    })
                    .collect(),
            },
        }
    }

    /// Validate this value against a declared type, normalising collections.
    pub fn validate(&mut self, ty: &CqlType) -> Result<(), CqlValueError> {
        let ty = ty.unfrozen();
        match (ty, &mut *self) {
            (CqlType::Ascii, CqlValue::Ascii(s)) => {
                if !s.is_ascii() {
                    return Err(CqlValueError::InvalidLiteral {
                        ty: "ascii".into(),
                        literal: s.clone(),
                    });
                }
            }
            (CqlType::Text, CqlValue::Text(_)) => {}
            (CqlType::Bigint, CqlValue::Bigint(_))
            | (CqlType::Boolean, CqlValue::Boolean(_))
            | (CqlType::Blob, CqlValue::Blob(_))
            | (CqlType::Date, CqlValue::Date(_))
            | (CqlType::Decimal, CqlValue::Decimal(_))
            | (CqlType::Double, CqlValue::Double(_))
            | (CqlType::Duration, CqlValue::Duration(_))
            | (CqlType::Float, CqlValue::Float(_))
            | (CqlType::Inet, CqlValue::Inet(_))
            | (CqlType::Int, CqlValue::Int(_))
            | (CqlType::Smallint, CqlValue::Smallint(_))
            | (CqlType::Time, CqlValue::Time(_))
            | (CqlType::Timestamp, CqlValue::Timestamp(_))
            | (CqlType::Timeuuid, CqlValue::Timeuuid(_))
            | (CqlType::Tinyint, CqlValue::Tinyint(_))
            | (CqlType::Uuid, CqlValue::Uuid(_))
            | (CqlType::Varint, CqlValue::Varint(_)) => {}
            (CqlType::Counter, CqlValue::Counter(_)) => {}
            (CqlType::Time, CqlValue::Timestamp(n)) => {
                if !(0..86_400_000_000_000).contains(n) {
                    return Err(CqlValueError::OutOfRange("time".into()));
                }
            }
            (CqlType::List(elem), CqlValue::List(items)) => {
                for v in items.iter_mut() {
                    v.validate(elem)?;
                }
            }
            (CqlType::Set(elem), CqlValue::Set(items)) => {
                for v in items.iter_mut() {
                    v.validate(elem)?;
                }
                items.sort_by(CqlValue::cmp_total);
                items.dedup_by(|a, b| a.cmp_total(b) == Ordering::Equal);
            }
            (CqlType::Map(kt, vt), CqlValue::Map(entries)) => {
                for (k, v) in entries.iter_mut() {
                    k.validate(kt)?;
                    v.validate(vt)?;
                }
                entries.sort_by(|a, b| a.0.cmp_total(&b.0));
                entries.dedup_by(|a, b| a.0.cmp_total(&b.0) == Ordering::Equal);
            }
            (CqlType::Tuple(types), CqlValue::Tuple(items)) => {
                if items.len() != types.len() {
                    return Err(CqlValueError::TypeMismatch {
                        expected: ty.cql_name(),
                        got: format!("tuple with {} fields", items.len()),
                    });
                }
                for (v, t) in items.iter_mut().zip(types) {
                    if let Some(v) = v {
                        v.validate(t)?;
                    }
                }
            }
            (CqlType::Udt { fields, .. }, CqlValue::Udt(items)) => {
                for (name, value) in items.iter_mut() {
                    let Some((_, field_ty)) = fields.iter().find(|(n, _)| n == name) else {
                        return Err(CqlValueError::TypeMismatch {
                            expected: ty.cql_name(),
                            got: format!("unknown field `{name}`"),
                        });
                    };
                    if let Some(value) = value {
                        value.validate(field_ty)?;
                    }
                }
            }
            (declared, actual) => {
                return Err(CqlValueError::TypeMismatch {
                    expected: declared.cql_name(),
                    got: actual.type_of().cql_name(),
                });
            }
        }
        Ok(())
    }

    /// Cassandra binary encoding of the value (`None` bytes = null).
    pub fn encode(&self, ty: &CqlType) -> Result<Vec<u8>, CqlValueError> {
        let ty = ty.unfrozen();
        let mut out = Vec::new();
        self.encode_into(ty, &mut out)?;
        Ok(out)
    }

    fn encode_into(&self, ty: &CqlType, out: &mut Vec<u8>) -> Result<(), CqlValueError> {
        match (ty, self) {
            (CqlType::Ascii, CqlValue::Ascii(s)) => out.extend_from_slice(s.as_bytes()),
            (CqlType::Text, CqlValue::Text(s)) => out.extend_from_slice(s.as_bytes()),
            (CqlType::Blob, CqlValue::Blob(b)) => out.extend_from_slice(b),
            (CqlType::Boolean, CqlValue::Boolean(b)) => out.push(u8::from(*b)),
            (CqlType::Tinyint, CqlValue::Tinyint(v)) => out.push(*v as u8),
            (CqlType::Smallint, CqlValue::Smallint(v)) => out.extend_from_slice(&v.to_be_bytes()),
            (CqlType::Int, CqlValue::Int(v)) => out.extend_from_slice(&v.to_be_bytes()),
            (CqlType::Bigint, CqlValue::Bigint(v)) | (CqlType::Counter, CqlValue::Counter(v)) => {
                out.extend_from_slice(&v.to_be_bytes())
            }
            (CqlType::Float, CqlValue::Float(v)) => {
                out.extend_from_slice(&v.to_bits().to_be_bytes())
            }
            (CqlType::Double, CqlValue::Double(v)) => {
                out.extend_from_slice(&v.to_bits().to_be_bytes())
            }
            (CqlType::Timestamp, CqlValue::Timestamp(v)) => out.extend_from_slice(&v.to_be_bytes()),
            (CqlType::Time, CqlValue::Time(v)) => out.extend_from_slice(&v.to_be_bytes()),
            (CqlType::Date, CqlValue::Date(v)) => out.extend_from_slice(&v.to_be_bytes()),
            (CqlType::Uuid, CqlValue::Uuid(v)) | (CqlType::Timeuuid, CqlValue::Timeuuid(v)) => {
                out.extend_from_slice(&v.to_be_bytes())
            }
            (CqlType::Inet, CqlValue::Inet(ip)) => match ip {
                IpAddr::V4(v4) => out.extend_from_slice(&v4.octets()),
                IpAddr::V6(v6) => out.extend_from_slice(&v6.octets()),
            },
            (CqlType::Varint, CqlValue::Varint(v)) => {
                out.extend_from_slice(&v.to_twos_complement());
            }
            (CqlType::Decimal, CqlValue::Decimal(d)) => {
                out.extend_from_slice(&d.scale.to_be_bytes());
                out.extend_from_slice(&d.unscaled.to_twos_complement());
            }
            (CqlType::Duration, CqlValue::Duration(d)) => {
                write_vint(out, d.months as i64);
                write_vint(out, d.days as i64);
                write_vint(out, d.nanos);
            }
            (
                CqlType::List(elem) | CqlType::Set(elem),
                CqlValue::List(items) | CqlValue::Set(items),
            ) => {
                out.extend_from_slice(&(items.len() as i32).to_be_bytes());
                for item in items {
                    let mut buf = Vec::new();
                    item.encode_into(elem, &mut buf)?;
                    out.extend_from_slice(&(buf.len() as i32).to_be_bytes());
                    out.extend_from_slice(&buf);
                }
            }
            (CqlType::Map(kt, vt), CqlValue::Map(entries)) => {
                out.extend_from_slice(&(entries.len() as i32).to_be_bytes());
                for (k, v) in entries {
                    let mut kb = Vec::new();
                    k.encode_into(kt, &mut kb)?;
                    out.extend_from_slice(&(kb.len() as i32).to_be_bytes());
                    out.extend_from_slice(&kb);
                    let mut vb = Vec::new();
                    v.encode_into(vt, &mut vb)?;
                    out.extend_from_slice(&(vb.len() as i32).to_be_bytes());
                    out.extend_from_slice(&vb);
                }
            }
            (CqlType::Tuple(types), CqlValue::Tuple(items)) => {
                for (item, t) in items.iter().zip(types) {
                    match item {
                        Some(v) => {
                            let mut buf = Vec::new();
                            v.encode_into(t, &mut buf)?;
                            out.extend_from_slice(&(buf.len() as i32).to_be_bytes());
                            out.extend_from_slice(&buf);
                        }
                        None => out.extend_from_slice(&(-1i32).to_be_bytes()),
                    }
                }
            }
            (CqlType::Udt { fields, .. }, CqlValue::Udt(items)) => {
                for (name, t) in fields {
                    let value = items
                        .iter()
                        .find(|(n, _)| n == name)
                        .and_then(|(_, v)| v.clone());
                    match value {
                        Some(v) => {
                            let mut buf = Vec::new();
                            v.encode_into(t, &mut buf)?;
                            out.extend_from_slice(&(buf.len() as i32).to_be_bytes());
                            out.extend_from_slice(&buf);
                        }
                        None => out.extend_from_slice(&(-1i32).to_be_bytes()),
                    }
                }
            }
            (declared, actual) => {
                return Err(CqlValueError::TypeMismatch {
                    expected: declared.cql_name(),
                    got: actual.type_of().cql_name(),
                });
            }
        }
        Ok(())
    }

    /// Decode from Cassandra binary form. `None` input is `null`.
    pub fn decode(ty: &CqlType, bytes: Option<&[u8]>) -> Result<Option<Self>, CqlValueError> {
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let ty = ty.unfrozen();
        let v = match ty {
            CqlType::Ascii => CqlValue::Ascii(String::from_utf8(bytes.to_vec()).map_err(|_| {
                CqlValueError::Decode {
                    ty: "ascii".into(),
                    reason: "not UTF-8".into(),
                }
            })?),
            CqlType::Text => CqlValue::Text(String::from_utf8(bytes.to_vec()).map_err(|_| {
                CqlValueError::Decode {
                    ty: "text".into(),
                    reason: "not UTF-8".into(),
                }
            })?),
            CqlType::Blob => CqlValue::Blob(bytes.to_vec()),
            CqlType::Boolean => CqlValue::Boolean(bytes.first().copied().unwrap_or(0) != 0),
            CqlType::Tinyint => CqlValue::Tinyint(bytes.first().copied().unwrap_or(0) as i8),
            CqlType::Smallint => CqlValue::Smallint(i16::from_be_bytes(fixed::<2>(ty, bytes)?)),
            CqlType::Int => CqlValue::Int(i32::from_be_bytes(fixed::<4>(ty, bytes)?)),
            CqlType::Bigint => CqlValue::Bigint(i64::from_be_bytes(fixed::<8>(ty, bytes)?)),
            CqlType::Counter => CqlValue::Counter(i64::from_be_bytes(fixed::<8>(ty, bytes)?)),
            CqlType::Float => {
                CqlValue::Float(f32::from_bits(u32::from_be_bytes(fixed::<4>(ty, bytes)?)))
            }
            CqlType::Double => {
                CqlValue::Double(f64::from_bits(u64::from_be_bytes(fixed::<8>(ty, bytes)?)))
            }
            CqlType::Timestamp => CqlValue::Timestamp(i64::from_be_bytes(fixed::<8>(ty, bytes)?)),
            CqlType::Time => CqlValue::Time(i64::from_be_bytes(fixed::<8>(ty, bytes)?)),
            CqlType::Date => CqlValue::Date(u32::from_be_bytes(fixed::<4>(ty, bytes)?)),
            CqlType::Uuid => CqlValue::Uuid(u128::from_be_bytes(fixed::<16>(ty, bytes)?)),
            CqlType::Timeuuid => CqlValue::Timeuuid(u128::from_be_bytes(fixed::<16>(ty, bytes)?)),
            CqlType::Inet => {
                let ip = match bytes.len() {
                    4 => IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])),
                    16 => {
                        let mut o = [0u8; 16];
                        o.copy_from_slice(bytes);
                        IpAddr::V6(Ipv6Addr::from(o))
                    }
                    _ => {
                        return Err(CqlValueError::Decode {
                            ty: "inet".into(),
                            reason: "length must be 4 or 16".into(),
                        });
                    }
                };
                CqlValue::Inet(ip)
            }
            CqlType::Varint => CqlValue::Varint(BigInt::from_twos_complement(bytes)),
            CqlType::Decimal => {
                if bytes.len() < 5 {
                    return Err(CqlValueError::Decode {
                        ty: "decimal".into(),
                        reason: "shorter than scale plus one byte".into(),
                    });
                }
                let scale = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                CqlValue::Decimal(CqlDecimal {
                    scale,
                    unscaled: BigInt::from_twos_complement(&bytes[4..]),
                })
            }
            CqlType::Duration => {
                let (months, rest) = read_vint(bytes)?;
                let (days, rest) = read_vint(rest)?;
                let (nanos, rest) = read_vint(rest)?;
                if !rest.is_empty() {
                    return Err(CqlValueError::Decode {
                        ty: "duration".into(),
                        reason: "trailing bytes".into(),
                    });
                }
                CqlValue::Duration(CqlDuration {
                    months: months as i32,
                    days: days as i32,
                    nanos,
                })
            }
            CqlType::List(elem) => CqlValue::List(decode_collection(bytes, elem, ty, false)?),
            CqlType::Set(elem) => CqlValue::Set(decode_collection(bytes, elem, ty, true)?),
            CqlType::Map(kt, vt) => {
                let mut entries = Vec::new();
                let (count, mut rest) = read_i32_prefix(ty, bytes)?;
                if count < 0 {
                    return Err(CqlValueError::Decode {
                        ty: ty.cql_name(),
                        reason: "negative map size".into(),
                    });
                }
                for _ in 0..count {
                    let (kb, next) = take_bytes(ty, rest)?;
                    rest = next;
                    let (vb, next) = take_bytes(ty, rest)?;
                    rest = next;
                    let k = CqlValue::decode(kt, kb)?.ok_or(CqlValueError::NullElement)?;
                    let v = CqlValue::decode(vt, vb)?.ok_or(CqlValueError::NullElement)?;
                    entries.push((k, v));
                }
                CqlValue::Map(entries)
            }
            CqlType::Tuple(types) => {
                let mut items = Vec::with_capacity(types.len());
                let mut rest = bytes;
                for t in types {
                    let (part, next) = take_bytes(ty, rest)?;
                    rest = next;
                    items.push(CqlValue::decode(t, part)?);
                }
                CqlValue::Tuple(items)
            }
            CqlType::Frozen(_) => unreachable!("frozen is stripped before decoding"),
            CqlType::Udt { fields, .. } => {
                let mut items = Vec::with_capacity(fields.len());
                let mut rest = bytes;
                for (name, t) in fields {
                    let (part, next) = take_bytes(ty, rest)?;
                    rest = next;
                    items.push((name.clone(), CqlValue::decode(t, part)?));
                }
                CqlValue::Udt(items)
            }
        };
        Ok(Some(v))
    }

    /// Total ordering used by the storage engine. Numbers order numerically,
    /// text lexicographically by UTF-8 bytes, collections element-wise. `NaN`
    /// sorts after every other float (Cassandra does not define NaN ordering for
    /// primary-key columns, so this is only the engine's tie-break).
    pub fn cmp_total(&self, other: &CqlValue) -> Ordering {
        match (self, other) {
            (CqlValue::Ascii(a), CqlValue::Ascii(b)) => a.cmp(b),
            (CqlValue::Text(a), CqlValue::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            (CqlValue::Blob(a), CqlValue::Blob(b)) => a.cmp(b),
            (CqlValue::Boolean(a), CqlValue::Boolean(b)) => a.cmp(b),
            (CqlValue::Tinyint(a), CqlValue::Tinyint(b)) => a.cmp(b),
            (CqlValue::Smallint(a), CqlValue::Smallint(b)) => a.cmp(b),
            (CqlValue::Int(a), CqlValue::Int(b)) => a.cmp(b),
            (CqlValue::Bigint(a), CqlValue::Bigint(b))
            | (CqlValue::Counter(a), CqlValue::Counter(b))
            | (CqlValue::Timestamp(a), CqlValue::Timestamp(b))
            | (CqlValue::Time(a), CqlValue::Time(b)) => a.cmp(b),
            (CqlValue::Date(a), CqlValue::Date(b)) => a.cmp(b),
            (CqlValue::Float(a), CqlValue::Float(b)) => total_f64(*a as f64, *b as f64),
            (CqlValue::Double(a), CqlValue::Double(b)) => total_f64(*a, *b),
            (CqlValue::Uuid(a), CqlValue::Uuid(b))
            | (CqlValue::Timeuuid(a), CqlValue::Timeuuid(b)) => a.cmp(b),
            (CqlValue::Inet(a), CqlValue::Inet(b)) => match (a, b) {
                (IpAddr::V4(x), IpAddr::V4(y)) => x.octets().cmp(&y.octets()),
                (IpAddr::V6(x), IpAddr::V6(y)) => x.octets().cmp(&y.octets()),
                (IpAddr::V4(_), IpAddr::V6(_)) => Ordering::Less,
                (IpAddr::V6(_), IpAddr::V4(_)) => Ordering::Greater,
            },
            (CqlValue::Varint(a), CqlValue::Varint(b)) => a.cmp(b),
            (CqlValue::Decimal(a), CqlValue::Decimal(b)) => a.cmp_value(b),
            (CqlValue::Duration(a), CqlValue::Duration(b)) => {
                (a.months, a.days, a.nanos).cmp(&(b.months, b.days, b.nanos))
            }
            (CqlValue::List(a), CqlValue::List(b)) | (CqlValue::Set(a), CqlValue::Set(b)) => {
                cmp_seq(a, b)
            }
            (CqlValue::Map(a), CqlValue::Map(b)) => {
                let a_seq: Vec<&CqlValue> = a.iter().map(|(k, _)| k).collect();
                let b_seq: Vec<&CqlValue> = b.iter().map(|(k, _)| k).collect();
                for (x, y) in a_seq.iter().zip(b_seq.iter()) {
                    match x.cmp_total(y) {
                        Ordering::Equal => {}
                        other => return other,
                    }
                }
                a_seq.len().cmp(&b_seq.len())
            }
            (CqlValue::Tuple(a), CqlValue::Tuple(b)) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    let ord = match (x, y) {
                        (Some(x), Some(y)) => x.cmp_total(y),
                        (None, None) => Ordering::Equal,
                        (None, Some(_)) => Ordering::Less,
                        (Some(_), None) => Ordering::Greater,
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.len().cmp(&b.len())
            }
            (CqlValue::Udt(a), CqlValue::Udt(b)) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    let ord = match (&x.1, &y.1) {
                        (Some(x), Some(y)) => x.cmp_total(y),
                        (None, None) => Ordering::Equal,
                        (None, Some(_)) => Ordering::Less,
                        (Some(_), None) => Ordering::Greater,
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.len().cmp(&b.len())
            }
            (a, b) => type_rank(a).cmp(&type_rank(b)),
        }
    }

    /// Parse a CQL literal (`'text'`, `42`, `0x00ff`, `{...}`, `(...)`, ...).
    pub fn parse_literal(ty: &CqlType, literal: &str) -> Result<Self, CqlValueError> {
        let t = literal.trim();
        let bad = || CqlValueError::InvalidLiteral {
            ty: ty.cql_name(),
            literal: literal.into(),
        };
        let mut v = match ty.unfrozen() {
            CqlType::Ascii | CqlType::Text => {
                let s = unquote(t).ok_or_else(bad)?;
                if matches!(ty.unfrozen(), CqlType::Ascii) {
                    CqlValue::Ascii(s)
                } else {
                    CqlValue::Text(s)
                }
            }
            CqlType::Blob => {
                let hex = t
                    .strip_prefix("0x")
                    .or_else(|| t.strip_prefix("0X"))
                    .ok_or_else(bad)?;
                if hex.len() % 2 != 0 {
                    return Err(bad());
                }
                let mut out = Vec::with_capacity(hex.len() / 2);
                for pair in hex.as_bytes().chunks(2) {
                    let s = std::str::from_utf8(pair).map_err(|_| bad())?;
                    out.push(u8::from_str_radix(s, 16).map_err(|_| bad())?);
                }
                CqlValue::Blob(out)
            }
            CqlType::Boolean => match t.to_ascii_lowercase().as_str() {
                "true" => CqlValue::Boolean(true),
                "false" => CqlValue::Boolean(false),
                _ => return Err(bad()),
            },
            CqlType::Tinyint => CqlValue::Tinyint(t.parse().map_err(|_| bad())?),
            CqlType::Smallint => CqlValue::Smallint(t.parse().map_err(|_| bad())?),
            CqlType::Int => CqlValue::Int(t.parse().map_err(|_| bad())?),
            CqlType::Bigint => CqlValue::Bigint(t.parse().map_err(|_| bad())?),
            CqlType::Counter => CqlValue::Counter(t.parse().map_err(|_| bad())?),
            CqlType::Float => CqlValue::Float(t.parse().map_err(|_| bad())?),
            CqlType::Double => CqlValue::Double(t.parse().map_err(|_| bad())?),
            CqlType::Timestamp => {
                let ms = if t.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                    t.parse::<i64>().map_err(|_| bad())?
                } else {
                    parse_iso8601_millis(&unquote(t).ok_or_else(bad)?).ok_or_else(bad)?
                };
                CqlValue::Timestamp(ms)
            }
            CqlType::Time => {
                let nanos = parse_time_nanos(t).ok_or_else(bad)?;
                CqlValue::Time(nanos)
            }
            CqlType::Date => {
                let v = if let Some(s) = unquote(t) {
                    let days = parse_date_days(&s).ok_or_else(bad)?;
                    (days as i64 + (1i64 << 31)) as u32
                } else {
                    t.parse::<u32>().map_err(|_| bad())?
                };
                CqlValue::Date(v)
            }
            CqlType::Uuid => {
                CqlValue::Uuid(parse_uuid(&unquote(t).unwrap_or_else(|| t.into())).ok_or_else(bad)?)
            }
            CqlType::Timeuuid => CqlValue::Timeuuid(
                parse_uuid(&unquote(t).unwrap_or_else(|| t.into())).ok_or_else(bad)?,
            ),
            CqlType::Inet => {
                let s = unquote(t).unwrap_or_else(|| t.to_string());
                CqlValue::Inet(s.parse::<IpAddr>().map_err(|_| bad())?)
            }
            CqlType::Varint => CqlValue::Varint(BigInt::parse_decimal(
                &unquote(t).unwrap_or_else(|| t.to_string()),
            )?),
            CqlType::Decimal => CqlValue::Decimal(CqlDecimal::parse(
                &unquote(t).unwrap_or_else(|| t.to_string()),
            )?),
            CqlType::Duration => CqlValue::Duration(parse_duration(t).ok_or_else(bad)?),
            CqlType::List(elem) => {
                let inner = strip_delims(t, '[', ']').ok_or_else(bad)?;
                let mut items = Vec::new();
                for part in split_top_level(inner, ',') {
                    if part.trim().is_empty() {
                        continue;
                    }
                    items.push(CqlValue::parse_literal(elem, part)?);
                }
                CqlValue::List(items)
            }
            CqlType::Set(elem) => {
                let inner = strip_delims(t, '{', '}').ok_or_else(bad)?;
                let mut items = Vec::new();
                for part in split_top_level(inner, ',') {
                    if part.trim().is_empty() {
                        continue;
                    }
                    items.push(CqlValue::parse_literal(elem, part)?);
                }
                CqlValue::Set(items)
            }
            CqlType::Map(kt, vt) => {
                let inner = strip_delims(t, '{', '}').ok_or_else(bad)?;
                let mut entries = Vec::new();
                for part in split_top_level(inner, ',') {
                    if part.trim().is_empty() {
                        continue;
                    }
                    let (k, v) = split_once_top_level(part, ':').ok_or_else(bad)?;
                    entries.push((
                        CqlValue::parse_literal(kt, k)?,
                        CqlValue::parse_literal(vt, v)?,
                    ));
                }
                CqlValue::Map(entries)
            }
            CqlType::Tuple(types) => {
                let inner = strip_delims(t, '(', ')').ok_or_else(bad)?;
                let parts: Vec<&str> = split_top_level(inner, ',');
                if parts.len() != types.len() {
                    return Err(bad());
                }
                let mut items = Vec::new();
                for (part, ty) in parts.iter().zip(types) {
                    if part.trim().eq_ignore_ascii_case("null") {
                        items.push(None);
                    } else {
                        items.push(Some(CqlValue::parse_literal(ty, part)?));
                    }
                }
                CqlValue::Tuple(items)
            }
            CqlType::Udt { fields, .. } => {
                let inner = strip_delims(t, '{', '}').ok_or_else(bad)?;
                let mut items: Vec<(String, Option<CqlValue>)> =
                    fields.iter().map(|(n, _)| (n.clone(), None)).collect();
                for part in split_top_level(inner, ',') {
                    if part.trim().is_empty() {
                        continue;
                    }
                    let (name, value) = split_once_top_level(part, ':').ok_or_else(bad)?;
                    let name = name.trim().trim_matches('"').to_string();
                    let Some((_, ty)) = fields.iter().find(|(n, _)| *n == name) else {
                        return Err(bad());
                    };
                    let idx = items.iter().position(|(n, _)| *n == name).unwrap();
                    items[idx].1 = if value.trim().eq_ignore_ascii_case("null") {
                        None
                    } else {
                        Some(CqlValue::parse_literal(ty, value)?)
                    };
                }
                CqlValue::Udt(items)
            }
            CqlType::Frozen(inner) => return CqlValue::parse_literal(inner, literal),
        };
        if t.eq_ignore_ascii_case("null") {
            return Err(bad());
        }
        v.validate(ty)?;
        Ok(v)
    }

    /// CQL literal form, quoting strings and blobs the way Cassandra prints them.
    pub fn to_cql_literal(&self) -> String {
        match self {
            CqlValue::Ascii(s) | CqlValue::Text(s) => format!("'{}'", s.replace('\'', "''")),
            CqlValue::Blob(b) => {
                let mut s = String::from("0x");
                for byte in b {
                    s.push_str(&format!("{byte:02x}"));
                }
                s
            }
            CqlValue::Boolean(v) => v.to_string(),
            CqlValue::Tinyint(v) => v.to_string(),
            CqlValue::Smallint(v) => v.to_string(),
            CqlValue::Int(v) => v.to_string(),
            CqlValue::Bigint(v) | CqlValue::Counter(v) => v.to_string(),
            CqlValue::Float(v) => v.to_string(),
            CqlValue::Double(v) => v.to_string(),
            CqlValue::Timestamp(v) => v.to_string(),
            CqlValue::Time(v) => format_time_nanos(*v),
            CqlValue::Date(v) => format_date_days(*v as i64 - (1i64 << 31)),
            CqlValue::Uuid(v) | CqlValue::Timeuuid(v) => format_uuid(*v),
            CqlValue::Inet(v) => v.to_string(),
            CqlValue::Varint(v) => v.to_decimal_string(),
            CqlValue::Decimal(v) => v.to_string(),
            CqlValue::Duration(d) => format_duration(*d),
            CqlValue::List(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(CqlValue::to_cql_literal)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            CqlValue::Set(items) => format!(
                "{{{}}}",
                items
                    .iter()
                    .map(CqlValue::to_cql_literal)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            CqlValue::Map(entries) => format!(
                "{{{}}}",
                entries
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k.to_cql_literal(), v.to_cql_literal()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            CqlValue::Tuple(items) => format!(
                "({})",
                items
                    .iter()
                    .map(|v| v
                        .as_ref()
                        .map(CqlValue::to_cql_literal)
                        .unwrap_or_else(|| "null".into()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            CqlValue::Udt(items) => format!(
                "{{{}}}",
                items
                    .iter()
                    .map(|(n, v)| format!(
                        "{}: {}",
                        n,
                        v.as_ref()
                            .map(CqlValue::to_cql_literal)
                            .unwrap_or_else(|| "null".into())
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

fn type_rank(v: &CqlValue) -> u8 {
    match v {
        CqlValue::Ascii(_) => 0,
        CqlValue::Text(_) => 1,
        CqlValue::Blob(_) => 2,
        CqlValue::Boolean(_) => 3,
        CqlValue::Tinyint(_) => 4,
        CqlValue::Smallint(_) => 5,
        CqlValue::Int(_) => 6,
        CqlValue::Bigint(_) => 7,
        CqlValue::Counter(_) => 8,
        CqlValue::Float(_) => 9,
        CqlValue::Double(_) => 10,
        CqlValue::Timestamp(_) => 11,
        CqlValue::Time(_) => 12,
        CqlValue::Date(_) => 13,
        CqlValue::Uuid(_) => 14,
        CqlValue::Timeuuid(_) => 15,
        CqlValue::Inet(_) => 16,
        CqlValue::Varint(_) => 17,
        CqlValue::Decimal(_) => 18,
        CqlValue::Duration(_) => 19,
        CqlValue::List(_) => 20,
        CqlValue::Set(_) => 21,
        CqlValue::Map(_) => 22,
        CqlValue::Tuple(_) => 23,
        CqlValue::Udt(_) => 24,
    }
}

fn total_f64(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

fn cmp_seq(a: &[CqlValue], b: &[CqlValue]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        match x.cmp_total(y) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    a.len().cmp(&b.len())
}

impl fmt::Display for CqlValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_cql_literal())
    }
}

// ---------------------------------------------------------------------------
// Binary helpers
// ---------------------------------------------------------------------------

fn fixed<const N: usize>(ty: &CqlType, bytes: &[u8]) -> Result<[u8; N], CqlValueError> {
    bytes.try_into().map_err(|_| CqlValueError::Decode {
        ty: ty.cql_name(),
        reason: format!("expected {N} bytes, got {}", bytes.len()),
    })
}

fn read_i32_prefix<'a>(ty: &CqlType, bytes: &'a [u8]) -> Result<(i32, &'a [u8]), CqlValueError> {
    if bytes.len() < 4 {
        return Err(CqlValueError::Decode {
            ty: ty.cql_name(),
            reason: "missing element count".into(),
        });
    }
    Ok((
        i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        &bytes[4..],
    ))
}

fn take_bytes<'a>(
    ty: &CqlType,
    bytes: &'a [u8],
) -> Result<(Option<&'a [u8]>, &'a [u8]), CqlValueError> {
    if bytes.len() < 4 {
        return Err(CqlValueError::Decode {
            ty: ty.cql_name(),
            reason: "missing element length".into(),
        });
    }
    let len = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let rest = &bytes[4..];
    if len < 0 {
        return Ok((None, rest));
    }
    let len = len as usize;
    if rest.len() < len {
        return Err(CqlValueError::Decode {
            ty: ty.cql_name(),
            reason: "truncated element".into(),
        });
    }
    Ok((Some(&rest[..len]), &rest[len..]))
}

fn decode_collection(
    bytes: &[u8],
    elem: &CqlType,
    ty: &CqlType,
    dedup: bool,
) -> Result<Vec<CqlValue>, CqlValueError> {
    let (count, mut rest) = read_i32_prefix(ty, bytes)?;
    if count < 0 {
        return Err(CqlValueError::Decode {
            ty: ty.cql_name(),
            reason: "negative collection size".into(),
        });
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let (part, next) = take_bytes(ty, rest)?;
        rest = next;
        out.push(CqlValue::decode(elem, part)?.ok_or(CqlValueError::NullElement)?);
    }
    if dedup {
        out.sort_by(CqlValue::cmp_total);
        out.dedup_by(|a, b| a.cmp_total(b) == Ordering::Equal);
    }
    Ok(out)
}

// Signed variable-length integers (Cassandra `duration` uses zigzag vints).
fn write_vint(out: &mut Vec<u8>, v: i64) {
    let zz = ((v << 1) ^ (v >> 63)) as u64;
    let mut buf = [0u8; 10];
    let mut i = 0;
    let mut x = zz;
    loop {
        let mut byte = (x & 0x7f) as u8;
        x >>= 7;
        if x != 0 {
            byte |= 0x80;
        }
        buf[i] = byte;
        i += 1;
        if x == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[..i]);
}

fn read_vint(bytes: &[u8]) -> Result<(i64, &[u8]), CqlValueError> {
    let mut result: u64 = 0;
    let mut shift = 0;
    for (i, byte) in bytes.iter().enumerate() {
        result |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            let v = ((result >> 1) as i64) ^ -((result & 1) as i64);
            return Ok((v, &bytes[i + 1..]));
        }
        shift += 7;
        if shift > 63 {
            break;
        }
    }
    Err(CqlValueError::Decode {
        ty: "duration".into(),
        reason: "bad vint".into(),
    })
}

// ---------------------------------------------------------------------------
// Literal text helpers
// ---------------------------------------------------------------------------

fn unquote(t: &str) -> Option<String> {
    let t = t.trim();
    if t.len() < 2 || !t.starts_with('\'') || !t.ends_with('\'') {
        return None;
    }
    let inner = &t[1..t.len() - 1];
    Some(inner.replace("''", "'"))
}

fn strip_delims(t: &str, open: char, close: char) -> Option<&str> {
    let t = t.trim();
    if t.starts_with(open) && t.ends_with(close) {
        Some(&t[open.len_utf8()..t.len() - close.len_utf8()])
    } else {
        None
    }
}

/// Split on `sep` only at nesting depth zero (collections, tuples, UDTs).
pub fn split_top_level(input: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut start = 0usize;
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 1;
                } else {
                    in_quote = false;
                }
            }
        } else {
            match b {
                b'\'' => in_quote = true,
                b'<' | b'[' | b'{' | b'(' => depth += 1,
                b'>' | b']' | b'}' | b')' => depth -= 1,
                _ if depth == 0 && b == sep as u8 => {
                    out.push(&input[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out.push(&input[start..]);
    out
}

pub fn split_once_top_level(input: &str, sep: char) -> Option<(&str, &str)> {
    let parts = split_top_level(input, sep);
    if parts.len() < 2 {
        return None;
    }
    let first = parts[0];
    let rest_start = first.len() + sep.len_utf8();
    Some((first, &input[rest_start..]))
}

/// Parse `YYYY-MM-DD` into days since 1970-01-01 (proleptic Gregorian).
pub fn parse_date_days(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, rest) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let mut it = rest.split('-');
    let mut year: i64 = it.next()?.parse().ok()?;
    let month: i64 = it.next()?.parse().ok()?;
    let day: i64 = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    if neg {
        year = -year;
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    // Reject dates the proleptic calendar normalises (2023-02-30).
    if civil_from_days(days) != (year, month, day) {
        return None;
    }
    Some(days)
}

/// Years-to-days conversion (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`].
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn format_date_days(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Format epoch milliseconds as Cassandra prints a `timestamp`
/// (`YYYY-MM-DD HH:MM:SS.mmm+0000`, UTC).
pub fn format_timestamp_millis(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    let secs = rem / 1000;
    let millis = rem % 1000;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{millis:03}+0000",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Parse a timestamp literal: epoch millis, ISO-8601 `YYYY-MM-DD[THH:MM:SS[.mmm]][Z]`.
pub fn parse_iso8601_millis(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date_part, time_part) = match s.find(['T', ' ']) {
        Some(idx) => (&s[..idx], Some(&s[idx + 1..])),
        None => (s, None),
    };
    let date_part = date_part.trim_end_matches('Z');
    let days = parse_date_days(date_part)?;
    let nanos = match time_part {
        Some(t) => parse_time_nanos(t.trim_end_matches('Z'))?,
        None => 0,
    };
    Some(days * 86_400_000 + nanos / 1_000_000)
}

/// Parse `HH:MM:SS[.fffffffff]` into nanoseconds since midnight.
pub fn parse_time_nanos(s: &str) -> Option<i64> {
    let s = s.trim();
    let mut it = s.split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let sec_part = it.next()?;
    if it.next().is_some() {
        return None;
    }
    let (sec, frac) = match sec_part.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (sec_part, None),
    };
    let sec: i64 = sec.parse().ok()?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..60).contains(&sec) {
        return None;
    }
    let mut nanos = 0i64;
    if let Some(frac) = frac {
        if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let padded = format!("{frac:0<9}");
        nanos = padded.parse().ok()?;
    }
    Some((h * 3600 + m * 60 + sec) * 1_000_000_000 + nanos)
}

pub fn format_time_nanos(nanos: i64) -> String {
    let secs = nanos / 1_000_000_000;
    let frac = nanos % 1_000_000_000;
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if frac == 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}.{frac:09}")
    }
}

pub fn parse_uuid(s: &str) -> Option<u128> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok()
}

pub fn format_uuid(v: u128) -> String {
    let hex = format!("{v:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Parse a CQL duration literal such as `1y2mo3d4h5m6s7ms8us9ns`.
pub fn parse_duration(s: &str) -> Option<CqlDuration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut d = CqlDuration::default();
    let mut num = String::new();
    let mut chars = s.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '-' {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        while let Some(next) = chars.peek() {
            if next.is_ascii_alphabetic() {
                unit.push(*next);
                chars.next();
            } else {
                break;
            }
        }
        let n: i64 = num.parse().ok()?;
        num.clear();
        any = true;
        match unit.as_str() {
            "y" => d.months += (n * 12) as i32,
            "mo" => d.months += n as i32,
            "w" => d.days += (n * 7) as i32,
            "d" => d.days += n as i32,
            "h" => d.nanos += n * 3_600_000_000_000,
            "m" => d.nanos += n * 60_000_000_000,
            "s" => d.nanos += n * 1_000_000_000,
            "ms" => d.nanos += n * 1_000_000,
            "us" | "µs" => d.nanos += n * 1_000,
            "ns" => d.nanos += n,
            _ => return None,
        }
    }
    if !num.is_empty() || !any {
        return None;
    }
    Some(d)
}

pub fn format_duration(d: CqlDuration) -> String {
    let mut out = String::new();
    let mut months = d.months;
    if months != 0 {
        let years = months / 12;
        months %= 12;
        if years != 0 {
            out.push_str(&format!("{years}y"));
        }
        if months != 0 {
            out.push_str(&format!("{months}mo"));
        }
    }
    if d.days != 0 {
        out.push_str(&format!("{}d", d.days));
    }
    let mut nanos = d.nanos;
    let units = [
        (3_600_000_000_000i64, "h"),
        (60_000_000_000, "m"),
        (1_000_000_000, "s"),
        (1_000_000, "ms"),
        (1_000, "us"),
        (1, "ns"),
    ];
    for (size, name) in units {
        if nanos.abs() >= size && size != 1 {
            let n = nanos / size;
            out.push_str(&format!("{n}{name}"));
            nanos %= size;
        }
    }
    if nanos != 0 {
        out.push_str(&format!("{nanos}ns"));
    }
    if out.is_empty() { "0s".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scalar_and_nested_types() {
        assert_eq!(CqlType::parse("int").unwrap(), CqlType::Int);
        assert_eq!(CqlType::parse("VARCHAR").unwrap(), CqlType::Text);
        assert_eq!(
            CqlType::parse("map<text, frozen<list<int>>>").unwrap(),
            CqlType::Map(
                Box::new(CqlType::Text),
                Box::new(CqlType::Frozen(Box::new(CqlType::List(Box::new(
                    CqlType::Int
                )))))
            )
        );
        assert_eq!(
            CqlType::parse("list<frozen<tuple<int, text>>>")
                .unwrap()
                .cql_name(),
            "list<frozen<tuple<int, text>>>"
        );
    }

    #[test]
    fn bigint_twos_complement_roundtrip() {
        for n in [
            0i64,
            1,
            -1,
            127,
            128,
            -128,
            -129,
            32767,
            -32768,
            i64::MAX,
            i64::MIN,
        ] {
            let b = BigInt::from_i64(n);
            let bytes = b.to_twos_complement();
            let back = BigInt::from_twos_complement(&bytes);
            assert_eq!(b, back, "n={n} bytes={bytes:?}");
            assert_eq!(b.to_decimal_string(), n.to_string());
        }
    }

    #[test]
    fn decimal_scale_alignment_compares_numerically() {
        let a = CqlDecimal::parse("1.5").unwrap();
        let b = CqlDecimal::parse("1.50").unwrap();
        assert_eq!(a.cmp_value(&b), Ordering::Equal);
        assert_eq!(
            CqlDecimal::parse("-2.25")
                .unwrap()
                .cmp_value(&CqlDecimal::parse("-2.5").unwrap()),
            Ordering::Greater
        );
        assert_eq!(CqlDecimal::parse("1e3").unwrap().to_string(), "1000");
    }

    #[test]
    fn value_encode_decode_roundtrip() {
        let cases = vec![
            (CqlType::Int, CqlValue::Int(-42)),
            (CqlType::Bigint, CqlValue::Bigint(i64::MIN)),
            (CqlType::Text, CqlValue::Text("héllo".into())),
            (CqlType::Timestamp, CqlValue::Timestamp(1_700_000_000_000)),
            (
                CqlType::Uuid,
                CqlValue::Uuid(0x0123456789abcdef0123456789abcdef),
            ),
            (
                CqlType::Inet,
                CqlValue::Inet("2001:db8::1".parse().unwrap()),
            ),
            (
                CqlType::Decimal,
                CqlValue::Decimal(CqlDecimal::parse("-12345.6789").unwrap()),
            ),
            (
                CqlType::Varint,
                CqlValue::Varint(BigInt::parse_decimal("123456789012345678901234567890").unwrap()),
            ),
            (
                CqlType::Duration,
                CqlValue::Duration(CqlDuration {
                    months: 14,
                    days: -3,
                    nanos: 3_600_000_000_000,
                }),
            ),
        ];
        for (ty, v) in cases {
            let bytes = v.encode(&ty).unwrap();
            let back = CqlValue::decode(&ty, Some(&bytes)).unwrap().unwrap();
            assert_eq!(v, back, "type {}", ty.cql_name());
        }
    }

    #[test]
    fn collection_literal_and_binary_roundtrip() {
        let ty = CqlType::parse("map<text, list<int>>").unwrap();
        let v = CqlValue::parse_literal(&ty, "{'a': [1, 2], 'b': []}").unwrap();
        let bytes = v.encode(&ty).unwrap();
        let back = CqlValue::decode(&ty, Some(&bytes)).unwrap().unwrap();
        assert_eq!(v, back);
        assert!(matches!(v, CqlValue::Map(ref e) if e.len() == 2));
    }

    #[test]
    fn set_is_sorted_and_deduplicated() {
        let ty = CqlType::parse("set<int>").unwrap();
        let mut v = CqlValue::parse_literal(&ty, "{3, 1, 2, 1}").unwrap();
        v.validate(&ty).unwrap();
        let CqlValue::Set(items) = v else { panic!() };
        assert_eq!(
            items,
            vec![CqlValue::Int(1), CqlValue::Int(2), CqlValue::Int(3)]
        );
    }

    #[test]
    fn date_and_timestamp_literals() {
        assert_eq!(
            format_date_days(parse_date_days("1970-01-01").unwrap()),
            "1970-01-01"
        );
        assert_eq!(
            format_date_days(parse_date_days("2024-02-29").unwrap()),
            "2024-02-29"
        );
        assert_eq!(
            parse_iso8601_millis("1970-01-01T00:00:01.500Z"),
            Some(1_500)
        );
        assert_eq!(
            parse_time_nanos("23:59:59.000000001"),
            Some(86_399_000_000_001)
        );
        assert_eq!(parse_date_days("2023-02-30"), None);
    }

    #[test]
    fn duration_literal_roundtrip() {
        let d = parse_duration("1y2mo3d4h").unwrap();
        assert_eq!(d.months, 14);
        assert_eq!(d.days, 3);
        assert_eq!(d.nanos, 4 * 3_600_000_000_000);
        assert_eq!(format_duration(d), "1y2mo3d4h");
    }

    #[test]
    fn validation_rejects_type_mismatch() {
        let ty = CqlType::Int;
        let mut v = CqlValue::Text("x".into());
        assert!(matches!(
            v.validate(&ty),
            Err(CqlValueError::TypeMismatch { .. })
        ));
    }
}
