//! The one function registry (`025` T172, FR-CH-167–183/219).
//!
//! Every consumer reads this table:
//!
//! - `chsql::sema` resolves a parsed call, validates its arity/argument classes
//!   and infers the declared result domain here;
//! - `chsql::lower` copies the canonical name and the inferred domain into the
//!   relational IR;
//! - `columnar::exec::functions` dispatches the implementation by [`Impl`], the
//!   registry's own identifier — there is no second `match name`;
//! - `columnar::system` renders `system.functions` from [`all`] and
//!   [`system_rows`], so a function that is implemented is listed and one that
//!   is not cannot appear.
//!
//! A name that is not in this table is refused `46 UNKNOWN_FUNCTION` by the
//! binder. Nothing is silently approximated: a family member that is not listed
//! is absent, not aliased to a neighbour.

use spacestorage_types::ValueDomain;

fn is_numeric_domain(domain: &ValueDomain) -> bool {
    matches!(
        domain,
        ValueDomain::Int8
            | ValueDomain::Int16
            | ValueDomain::Int32
            | ValueDomain::Int64
            | ValueDomain::Int128
            | ValueDomain::Int256
            | ValueDomain::Uint8
            | ValueDomain::Uint16
            | ValueDomain::Uint32
            | ValueDomain::Uint64
            | ValueDomain::Uint128
            | ValueDomain::Uint256
            | ValueDomain::Float32
            | ValueDomain::Float64
            | ValueDomain::Decimal { .. }
            | ValueDomain::Bool
    )
}

/// What a registry row is used as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionKind {
    Scalar,
    Aggregate,
    TableFunction,
}

/// The implementation selector. The executor matches on this value, never on a
/// name string, so canonicalisation happens once in [`lookup`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Impl {
    // -- array ------------------------------------------------------------
    Length,
    Empty,
    NotEmpty,
    Has,
    HasAll,
    HasAny,
    IndexOf,
    CountEqual,
    ArrayConcat,
    ArraySlice,
    ArrayReverse,
    ArraySort,
    ArrayReverseSort,
    ArrayDistinct,
    ArrayEnumerate,
    ArrayPopBack,
    ArrayPopFront,
    ArrayPushBack,
    ArrayPushFront,
    Range,
    // -- string -----------------------------------------------------------
    LengthUtf8,
    Lower,
    LowerUtf8,
    Upper,
    UpperUtf8,
    Concat,
    ConcatWithSeparator,
    Substring,
    Position,
    PositionUtf8,
    Trim,
    TrimLeft,
    TrimRight,
    ReplaceAll,
    ReplaceOne,
    SplitByChar,
    SplitByString,
    StartsWith,
    EndsWith,
    Like,
    NotLike,
    RegexMatch,
    Extract,
    Repeat,
    Reverse,
    ToString,
    // -- date/time --------------------------------------------------------
    ToYear,
    ToQuarter,
    ToMonth,
    ToDayOfMonth,
    ToDayOfWeek,
    ToDayOfYear,
    ToHour,
    ToMinute,
    ToSecond,
    ToUnixTimestamp,
    ToYYYYMM,
    ToYYYYMMDD,
    ToYYYYMMDDhhmmss,
    ToStartOfYear,
    ToStartOfQuarter,
    ToStartOfMonth,
    ToStartOfWeek,
    ToStartOfDay,
    ToStartOfHour,
    ToStartOfMinute,
    ToMonday,
    ToDate,
    ToDate32,
    ToDateTime,
    ToDateTime64,
    DateAdd,
    DateSub,
    AddDays,
    AddWeeks,
    AddMonths,
    AddQuarters,
    AddYears,
    AddHours,
    AddMinutes,
    AddSeconds,
    SubtractDays,
    SubtractWeeks,
    SubtractMonths,
    SubtractQuarters,
    SubtractYears,
    SubtractHours,
    SubtractMinutes,
    SubtractSeconds,
    Now,
    Today,
    Timezone,
    ToTimeZone,
    FormatDateTime,
    ParseDateTimeBestEffort,
    // -- math -------------------------------------------------------------
    Abs,
    Round,
    Floor,
    Ceil,
    Trunc,
    Exp,
    Exp2,
    Exp10,
    Log,
    Log2,
    Log10,
    Ln,
    Sqrt,
    Cbrt,
    Pow,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    Sinh,
    Cosh,
    Tanh,
    Pi,
    E,
    Sign,
    Greatest,
    Least,
    IntDiv,
    IntDivOrZero,
    Modulo,
    IsFinite,
    IsInfinite,
    IsNaN,
    Degrees,
    Radians,
    // -- conditional ------------------------------------------------------
    If,
    MultiIf,
    NullIf,
    IfNull,
    Coalesce,
    IsNull,
    IsNotNull,
    ToNullable,
    AssumeNotNull,
    IsZero,
    IsNotZero,
    // -- encoding / hash --------------------------------------------------
    Hex,
    Unhex,
    Base64Encode,
    Base64Decode,
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    CityHash64,
    SipHash64,
    XxHash64,
    Crc32,
    // -- bitwise ----------------------------------------------------------
    BitAnd,
    BitOr,
    BitXor,
    BitNot,
    BitShiftLeft,
    BitShiftRight,
    BitCount,
    BitTest,
    BitTestAll,
    BitTestAny,
    // -- IP ---------------------------------------------------------------
    ToIPv4,
    ToIPv6,
    IPv4NumToString,
    IPv4StringToNum,
    IPv6NumToString,
    IPv6StringToNum,
    IsIPv4String,
    IsIPv6String,
    IPv4ToIPv6,
    IPv4CIDRToRange,
    IsIPAddressInRange,
    // -- geo --------------------------------------------------------------
    PointInPolygon,
    PointInEllipses,
    GreatCircleDistance,
    // -- JSON (FR-CH-172) -------------------------------------------------
    JsonHas,
    JsonLength,
    JsonType,
    JsonExtractString,
    JsonExtractInt,
    JsonExtractUInt,
    JsonExtractFloat,
    JsonExtractBool,
    JsonExtractRaw,
    JsonExtractKeys,
    JsonExtractArrayRaw,
    // -- info -------------------------------------------------------------
    Version,
    CurrentDatabase,
    CurrentUser,
    HostName,
    Uptime,
}

/// The expected class of one positional argument. A function with fewer entries
/// than arguments repeats its last entry for the remaining arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgClass {
    Any,
    String,
    Numeric,
    Integer,
    Array,
    DateLike,
    Ip,
    Geo,
    Bool,
    Json,
}

impl ArgClass {
    pub fn accepts(self, domain: &ValueDomain) -> bool {
        let base = domain.base_domain();
        match self {
            Self::Any => true,
            Self::String => matches!(
                base,
                ValueDomain::Utf8
                    | ValueDomain::Bytes
                    | ValueDomain::FixedString { .. }
                    | ValueDomain::Enum8 { .. }
                    | ValueDomain::Enum16 { .. }
            ),
            Self::Numeric => matches!(
                base,
                ValueDomain::Int8
                    | ValueDomain::Int16
                    | ValueDomain::Int32
                    | ValueDomain::Int64
                    | ValueDomain::Int128
                    | ValueDomain::Int256
                    | ValueDomain::Uint8
                    | ValueDomain::Uint16
                    | ValueDomain::Uint32
                    | ValueDomain::Uint64
                    | ValueDomain::Uint128
                    | ValueDomain::Uint256
                    | ValueDomain::Float32
                    | ValueDomain::Float64
                    | ValueDomain::Decimal { .. }
                    | ValueDomain::Bool
            ),
            Self::Integer => matches!(
                base,
                ValueDomain::Int8
                    | ValueDomain::Int16
                    | ValueDomain::Int32
                    | ValueDomain::Int64
                    | ValueDomain::Int128
                    | ValueDomain::Int256
                    | ValueDomain::Uint8
                    | ValueDomain::Uint16
                    | ValueDomain::Uint32
                    | ValueDomain::Uint64
                    | ValueDomain::Uint128
                    | ValueDomain::Uint256
                    | ValueDomain::Bool
            ),
            Self::Array => matches!(base, ValueDomain::Array { .. }),
            Self::DateLike => matches!(
                base,
                ValueDomain::Date
                    | ValueDomain::Date32
                    | ValueDomain::DateTime
                    | ValueDomain::DateTime64 { .. }
                    | ValueDomain::Timestamp
            ),
            Self::Ip => matches!(base, ValueDomain::Ipv4 | ValueDomain::Ipv6),
            Self::Geo => matches!(
                base,
                ValueDomain::Point
                    | ValueDomain::Ring
                    | ValueDomain::Polygon
                    | ValueDomain::MultiPolygon
            ),
            Self::Bool => matches!(base, ValueDomain::Bool | ValueDomain::Uint8),
            Self::Json => matches!(base, ValueDomain::Json { .. }),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "Any",
            Self::String => "String",
            Self::Numeric => "numeric",
            Self::Integer => "integer",
            Self::Array => "Array",
            Self::DateLike => "Date/DateTime",
            Self::Ip => "IPv4/IPv6",
            Self::Geo => "geo",
            Self::Bool => "Bool",
            Self::Json => "JSON",
        }
    }
}

/// The declared result-domain rule. `index` values refer to argument positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnRule {
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Int8,
    Int64,
    Float64,
    Utf8,
    FixedString(u32),
    Date,
    Date32,
    DateTime,
    DateTime64 { precision: u8 },
    IPv4,
    IPv6,
    Point,
    TupleIPv4Range,
    /// Same domain as argument `index` (wrappers preserved).
    SameAs(usize),
    /// `Array(arg[index])`.
    ArrayOf(usize),
    /// `Array(UInt64)`.
    ArrayOfUInt64,
    /// `Array(String)`.
    ArrayOfString,
    /// `Nullable(arg[index])`.
    NullableOf(usize),
    /// `Date` for a date input, `DateTime` for a datetime input.
    DateOrDateTime(usize),
    /// Always `Date`, from a date or datetime argument.
    DateFrom(usize),
    /// The wide type of arguments `a` and `b`.
    Wider(usize, usize),
    /// The wide type of every argument.
    WiderAll,
}

/// One registry row.
#[derive(Debug, Clone, Copy)]
pub struct FunctionDef {
    /// The canonical spelling.
    pub name: &'static str,
    pub kind: FunctionKind,
    pub implementation: Impl,
    pub min_args: u8,
    pub max_args: Option<u8>,
    pub args: &'static [ArgClass],
    pub ret: ReturnRule,
    /// `Some(canonical)` for an alias row; the alias behaves exactly like the
    /// canonical function.
    pub alias_of: Option<&'static str>,
}

impl FunctionDef {
    pub fn is_variadic(&self) -> bool {
        self.max_args.is_none()
    }

    pub fn arg_class(&self, index: usize) -> ArgClass {
        self.args
            .get(index)
            .or_else(|| self.args.last())
            .copied()
            .unwrap_or(ArgClass::Any)
    }

    /// Validate arity and argument classes, then infer the declared result.
    pub fn infer(&self, args: &[ValueDomain]) -> Result<ValueDomain, String> {
        if let Some(error) = self.check_arity(args.len()) {
            return Err(error);
        }
        if let Some(error) = self.check_args(args) {
            return Err(error);
        }
        if let Some(error) = self.check_json_path(args) {
            return Err(error);
        }
        Ok(self.return_domain(args))
    }

    /// `Some(message)` when the argument count is outside the declared range.
    pub fn check_arity(&self, count: usize) -> Option<String> {
        if count < self.min_args as usize {
            return Some(format!(
                "{} needs at least {} argument(s), got {count}",
                self.name, self.min_args
            ));
        }
        if let Some(max) = self.max_args {
            if count > max as usize {
                return Some(format!(
                    "{} takes at most {max} argument(s), got {count}",
                    self.name
                ));
            }
        }
        None
    }

    /// `Some(message)` when one argument is outside its declared class.
    pub fn check_args(&self, args: &[ValueDomain]) -> Option<String> {
        for (index, domain) in args.iter().enumerate() {
            let class = self.arg_class(index);
            if !class.accepts(domain) {
                return Some(format!(
                    "{} argument {} must be {}, got {}",
                    self.name,
                    index + 1,
                    class.label(),
                    domain.report_name()
                ));
            }
        }
        None
    }

    /// `FR-CH-172`: a JSON path deeper than the first argument's declared
    /// `max_dynamic_depth` is refused by name rather than guessed. This is a
    /// scalar-host check at bind time; the value path in the executor never
    /// descends past the same bound.
    pub fn check_json_path(&self, args: &[ValueDomain]) -> Option<String> {
        if !matches!(
            self.name,
            "JSONHas"
                | "JSONLength"
                | "JSONType"
                | "JSONExtractString"
                | "JSONExtractInt"
                | "JSONExtractUInt"
                | "JSONExtractFloat"
                | "JSONExtractBool"
                | "JSONExtractRaw"
                | "JSONExtractKeys"
                | "JSONExtractArrayRaw"
        ) {
            return None;
        }
        let depth = match args.first().map(ValueDomain::base_domain) {
            Some(ValueDomain::Json {
                max_dynamic_depth, ..
            }) => usize::from(*max_dynamic_depth),
            _ => return None,
        };
        let path = args.len().saturating_sub(1);
        if path > depth {
            return Some(format!(
                "{} path has {path} segment(s), beyond the declared JSON depth {depth}",
                self.name
            ));
        }
        None
    }

    pub fn return_domain(&self, args: &[ValueDomain]) -> ValueDomain {
        use ValueDomain as V;
        match self.ret {
            ReturnRule::UInt8 => V::Uint8,
            ReturnRule::UInt16 => V::Uint16,
            ReturnRule::UInt32 => V::Uint32,
            ReturnRule::UInt64 => V::Uint64,
            ReturnRule::Int8 => V::Int8,
            ReturnRule::Int64 => V::Int64,
            ReturnRule::Float64 => V::Float64,
            ReturnRule::Utf8 => V::Utf8,
            ReturnRule::FixedString(len) => V::FixedString { len },
            ReturnRule::Date => V::Date,
            ReturnRule::Date32 => V::Date32,
            ReturnRule::DateTime => V::DateTime,
            ReturnRule::DateTime64 { precision } => V::DateTime64 {
                precision,
                timezone: None,
            },
            ReturnRule::IPv4 => V::Ipv4,
            ReturnRule::IPv6 => V::Ipv6,
            ReturnRule::Point => V::Point,
            ReturnRule::TupleIPv4Range => V::Tuple {
                fields: vec![V::Ipv4, V::Ipv4],
                names: vec![None, None],
                depth: 1,
                nested: false,
            },
            ReturnRule::SameAs(index) => args
                .get(index)
                .cloned()
                .unwrap_or(V::Uint64),
            ReturnRule::ArrayOf(index) => array_of(
                args.get(index)
                    .cloned()
                    .unwrap_or(V::Uint64),
            ),
            ReturnRule::ArrayOfUInt64 => array_of(V::Uint64),
            ReturnRule::ArrayOfString => array_of(V::Utf8),
            ReturnRule::NullableOf(index) => V::wrap_nullable(
                args.get(index)
                    .cloned()
                    .unwrap_or(V::Uint64),
            ),
            ReturnRule::DateOrDateTime(index) => {
                let domain = args.get(index).cloned().unwrap_or(V::DateTime);
                match domain.base_domain() {
                    V::Date | V::Date32 => V::Date,
                    _ => V::DateTime,
                }
            }
            ReturnRule::DateFrom(index) => {
                let domain = args.get(index).cloned().unwrap_or(V::Date);
                match domain.base_domain() {
                    V::DateTime | V::DateTime64 { .. } => V::Date,
                    _ => V::Date,
                }
            }
            ReturnRule::Wider(a, b) => wider(
                args.get(a).cloned().unwrap_or(V::Uint64),
                args.get(b).cloned().unwrap_or(V::Uint64),
            ),
            ReturnRule::WiderAll => args
                .iter()
                .cloned()
                .reduce(wider)
                .unwrap_or(V::Uint64),
        }
    }
}

/// `Array(inner)` with a real depth.
pub fn array_of(inner: ValueDomain) -> ValueDomain {
    match inner {
        ValueDomain::Array { inner, depth } => ValueDomain::Array {
            inner,
            depth: depth.saturating_add(1),
        },
        other => ValueDomain::Array {
            inner: Box::new(other),
            depth: 1,
        },
    }
}

/// A small, honest numeric widening used by `if`/`coalesce`/`greatest`: equal
/// domains stay, a float wins, signed beats unsigned, and `Nullable` is kept.
pub fn wider(left: ValueDomain, right: ValueDomain) -> ValueDomain {
    use ValueDomain as V;
    if left == right {
        return left;
    }
    if matches!(left, V::Nullable { .. }) || matches!(right, V::Nullable { .. }) {
        let l = left.nullable_inner().clone();
        let r = right.nullable_inner().clone();
        return V::wrap_nullable(wider(l, r));
    }
    let float = matches!(left.base_domain(), V::Float64 | V::Float32)
        || matches!(right.base_domain(), V::Float64 | V::Float32);
    if float {
        return V::Float64;
    }
    let signed = matches!(
        left.base_domain(),
        V::Int8 | V::Int16 | V::Int32 | V::Int64 | V::Int128 | V::Int256
    ) || matches!(
        right.base_domain(),
        V::Int8 | V::Int16 | V::Int32 | V::Int64 | V::Int128 | V::Int256
    );
    let numeric = is_numeric_domain(left.base_domain()) && is_numeric_domain(right.base_domain());
    if numeric {
        return if signed { V::Int64 } else { V::Uint64 };
    }
    // Non-numeric mismatch: keep the left spelling; the executor reports a real
    // type error if the two values cannot be reconciled at runtime.
    left
}

// A compact row constructor keeps the table readable and the columns in one
// place. `$args` repeats its last class for extra arguments.
macro_rules! def {
    ($name:literal, $kind:ident, $imp:ident, $min:literal, $max:expr, [$($arg:ident),*], $ret:expr) => {
        FunctionDef {
            name: $name,
            kind: FunctionKind::$kind,
            implementation: Impl::$imp,
            min_args: $min,
            max_args: $max,
            args: &[$(ArgClass::$arg),*],
            ret: $ret,
            alias_of: None,
        }
    };
    ($name:literal, $target:literal) => {
        FunctionDef {
            name: $name,
            kind: FunctionKind::Scalar,
            implementation: Impl::Length,
            min_args: 0,
            max_args: None,
            args: &[ArgClass::Any],
            ret: ReturnRule::UInt64,
            alias_of: Some($target),
        }
    };
}

macro_rules! alias {
    ($name:literal, $target:literal) => {
        FunctionDef {
            name: $name,
            kind: FunctionKind::Scalar,
            implementation: Impl::Length,
            min_args: 0,
            max_args: None,
            args: &[ArgClass::Any],
            ret: ReturnRule::UInt64,
            alias_of: Some($target),
        }
    };
}

static FUNCTIONS: &[FunctionDef] = &[
    // -- aggregate (FR-CH-167/168) ---------------------------------------
    def!("count", Aggregate, Length, 0, Some(1), [Any], ReturnRule::UInt64),
    def!("sum", Aggregate, Length, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("avg", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("min", Aggregate, Length, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("max", Aggregate, Length, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("any", Aggregate, Length, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("anyLast", Aggregate, Length, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("uniq", Aggregate, Length, 1, Some(1), [Any], ReturnRule::UInt64),
    def!("uniqExact", Aggregate, Length, 1, Some(1), [Any], ReturnRule::UInt64),
    def!("groupArray", Aggregate, Length, 1, Some(1), [Any], ReturnRule::ArrayOf(0)),
    def!("groupUniqArray", Aggregate, Length, 1, Some(1), [Any], ReturnRule::ArrayOf(0)),
    def!("argMin", Aggregate, Length, 2, Some(2), [Any, Any], ReturnRule::SameAs(0)),
    def!("argMax", Aggregate, Length, 2, Some(2), [Any, Any], ReturnRule::SameAs(0)),
    def!("quantile", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("quantileExact", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("quantileExactLow", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("quantileExactHigh", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("median", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("stddevPop", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("stddevSamp", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("varPop", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("varSamp", Aggregate, Length, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("covarPop", Aggregate, Length, 2, Some(2), [Numeric, Numeric], ReturnRule::Float64),
    def!("covarSamp", Aggregate, Length, 2, Some(2), [Numeric, Numeric], ReturnRule::Float64),
    def!("corr", Aggregate, Length, 2, Some(2), [Numeric, Numeric], ReturnRule::Float64),
    // -- array (FR-CH-169) ----------------------------------------------
    def!("length", Scalar, Length, 1, Some(1), [Any], ReturnRule::UInt64),
    def!("empty", Scalar, Empty, 1, Some(1), [Any], ReturnRule::UInt8),
    def!("notEmpty", Scalar, NotEmpty, 1, Some(1), [Any], ReturnRule::UInt8),
    def!("has", Scalar, Has, 2, Some(2), [Array, Any], ReturnRule::UInt8),
    def!("hasAll", Scalar, HasAll, 2, Some(2), [Array, Array], ReturnRule::UInt8),
    def!("hasAny", Scalar, HasAny, 2, Some(2), [Array, Array], ReturnRule::UInt8),
    def!("indexOf", Scalar, IndexOf, 2, Some(2), [Array, Any], ReturnRule::UInt64),
    def!("countEqual", Scalar, CountEqual, 2, Some(2), [Array, Any], ReturnRule::UInt64),
    def!("arrayConcat", Scalar, ArrayConcat, 1, None, [Array], ReturnRule::SameAs(0)),
    def!("arraySlice", Scalar, ArraySlice, 2, Some(3), [Array, Integer, Integer], ReturnRule::SameAs(0)),
    def!("arrayReverse", Scalar, ArrayReverse, 1, Some(1), [Array], ReturnRule::SameAs(0)),
    def!("arraySort", Scalar, ArraySort, 1, Some(1), [Array], ReturnRule::SameAs(0)),
    def!("arrayReverseSort", Scalar, ArrayReverseSort, 1, Some(1), [Array], ReturnRule::SameAs(0)),
    def!("arrayDistinct", Scalar, ArrayDistinct, 1, Some(1), [Array], ReturnRule::SameAs(0)),
    def!("arrayEnumerate", Scalar, ArrayEnumerate, 1, Some(1), [Array], ReturnRule::ArrayOfUInt64),
    def!("arrayPopBack", Scalar, ArrayPopBack, 1, Some(1), [Array], ReturnRule::SameAs(0)),
    def!("arrayPopFront", Scalar, ArrayPopFront, 1, Some(1), [Array], ReturnRule::SameAs(0)),
    def!("arrayPushBack", Scalar, ArrayPushBack, 2, Some(2), [Array, Any], ReturnRule::SameAs(0)),
    def!("arrayPushFront", Scalar, ArrayPushFront, 2, Some(2), [Array, Any], ReturnRule::SameAs(0)),
    def!("range", Scalar, Range, 1, Some(3), [Integer, Integer, Integer], ReturnRule::ArrayOfUInt64),
    // -- string (FR-CH-170) ---------------------------------------------
    def!("lengthUTF8", Scalar, LengthUtf8, 1, Some(1), [String], ReturnRule::UInt64),
    def!("lower", Scalar, Lower, 1, Some(1), [String], ReturnRule::Utf8),
    def!("lowerUTF8", Scalar, LowerUtf8, 1, Some(1), [String], ReturnRule::Utf8),
    def!("upper", Scalar, Upper, 1, Some(1), [String], ReturnRule::Utf8),
    def!("upperUTF8", Scalar, UpperUtf8, 1, Some(1), [String], ReturnRule::Utf8),
    def!("concat", Scalar, Concat, 1, None, [Any], ReturnRule::Utf8),
    def!("concatWithSeparator", Scalar, ConcatWithSeparator, 2, None, [Any], ReturnRule::Utf8),
    def!("substring", Scalar, Substring, 2, Some(3), [String, Integer, Integer], ReturnRule::Utf8),
    def!("position", Scalar, Position, 2, Some(2), [String, String], ReturnRule::UInt64),
    def!("positionUTF8", Scalar, PositionUtf8, 2, Some(2), [String, String], ReturnRule::UInt64),
    def!("trim", Scalar, Trim, 1, Some(1), [String], ReturnRule::Utf8),
    def!("trimBoth", Scalar, Trim, 1, Some(1), [String], ReturnRule::Utf8),
    def!("trimLeft", Scalar, TrimLeft, 1, Some(1), [String], ReturnRule::Utf8),
    def!("trimRight", Scalar, TrimRight, 1, Some(1), [String], ReturnRule::Utf8),
    def!("replaceAll", Scalar, ReplaceAll, 3, Some(3), [String, String, String], ReturnRule::Utf8),
    def!("replaceOne", Scalar, ReplaceOne, 3, Some(3), [String, String, String], ReturnRule::Utf8),
    def!("splitByChar", Scalar, SplitByChar, 2, Some(2), [String, String], ReturnRule::ArrayOfString),
    def!("splitByString", Scalar, SplitByString, 2, Some(2), [String, String], ReturnRule::ArrayOfString),
    def!("startsWith", Scalar, StartsWith, 2, Some(2), [String, String], ReturnRule::UInt8),
    def!("endsWith", Scalar, EndsWith, 2, Some(2), [String, String], ReturnRule::UInt8),
    def!("like", Scalar, Like, 2, Some(2), [String, String], ReturnRule::UInt8),
    def!("notLike", Scalar, NotLike, 2, Some(2), [String, String], ReturnRule::UInt8),
    def!("match", Scalar, RegexMatch, 2, Some(2), [String, String], ReturnRule::UInt8),
    def!("extract", Scalar, Extract, 2, Some(2), [String, String], ReturnRule::Utf8),
    def!("repeat", Scalar, Repeat, 2, Some(2), [String, Integer], ReturnRule::Utf8),
    def!("reverse", Scalar, Reverse, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("toString", Scalar, ToString, 1, Some(1), [Any], ReturnRule::Utf8),
    // -- date/time (FR-CH-171) ------------------------------------------
    def!("toYear", Scalar, ToYear, 1, Some(1), [DateLike], ReturnRule::UInt16),
    def!("toQuarter", Scalar, ToQuarter, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toMonth", Scalar, ToMonth, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toDayOfMonth", Scalar, ToDayOfMonth, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toDayOfWeek", Scalar, ToDayOfWeek, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toDayOfYear", Scalar, ToDayOfYear, 1, Some(1), [DateLike], ReturnRule::UInt16),
    def!("toHour", Scalar, ToHour, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toMinute", Scalar, ToMinute, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toSecond", Scalar, ToSecond, 1, Some(1), [DateLike], ReturnRule::UInt8),
    def!("toUnixTimestamp", Scalar, ToUnixTimestamp, 1, Some(1), [DateLike], ReturnRule::UInt32),
    def!("toYYYYMM", Scalar, ToYYYYMM, 1, Some(1), [DateLike], ReturnRule::UInt32),
    def!("toYYYYMMDD", Scalar, ToYYYYMMDD, 1, Some(1), [DateLike], ReturnRule::UInt32),
    def!("toYYYYMMDDhhmmss", Scalar, ToYYYYMMDDhhmmss, 1, Some(1), [DateLike], ReturnRule::UInt64),
    def!("toStartOfYear", Scalar, ToStartOfYear, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toStartOfQuarter", Scalar, ToStartOfQuarter, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toStartOfMonth", Scalar, ToStartOfMonth, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toStartOfWeek", Scalar, ToStartOfWeek, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toStartOfDay", Scalar, ToStartOfDay, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toStartOfHour", Scalar, ToStartOfHour, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toStartOfMinute", Scalar, ToStartOfMinute, 1, Some(1), [DateLike], ReturnRule::DateOrDateTime(0)),
    def!("toMonday", Scalar, ToMonday, 1, Some(1), [DateLike], ReturnRule::DateFrom(0)),
    def!("toDate", Scalar, ToDate, 1, Some(1), [Any], ReturnRule::Date),
    def!("toDate32", Scalar, ToDate32, 1, Some(1), [Any], ReturnRule::Date32),
    def!("toDateTime", Scalar, ToDateTime, 1, Some(2), [Any, Any], ReturnRule::DateTime),
    def!("toDateTime64", Scalar, ToDateTime64, 1, Some(3), [Any, Any, Any], ReturnRule::DateTime64 { precision: 3 }),
    def!("dateAdd", Scalar, DateAdd, 3, Some(3), [String, Integer, DateLike], ReturnRule::DateOrDateTime(2)),
    def!("dateSub", Scalar, DateSub, 3, Some(3), [String, Integer, DateLike], ReturnRule::DateOrDateTime(2)),
    def!("addDays", Scalar, AddDays, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addWeeks", Scalar, AddWeeks, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addMonths", Scalar, AddMonths, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addQuarters", Scalar, AddQuarters, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addYears", Scalar, AddYears, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addHours", Scalar, AddHours, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addMinutes", Scalar, AddMinutes, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("addSeconds", Scalar, AddSeconds, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractDays", Scalar, SubtractDays, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractWeeks", Scalar, SubtractWeeks, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractMonths", Scalar, SubtractMonths, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractQuarters", Scalar, SubtractQuarters, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractYears", Scalar, SubtractYears, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractHours", Scalar, SubtractHours, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractMinutes", Scalar, SubtractMinutes, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("subtractSeconds", Scalar, SubtractSeconds, 2, Some(2), [Integer, DateLike], ReturnRule::DateOrDateTime(1)),
    def!("now", Scalar, Now, 0, Some(1), [Any], ReturnRule::DateTime),
    def!("today", Scalar, Today, 0, Some(0), [], ReturnRule::Date),
    def!("timezone", Scalar, Timezone, 0, Some(0), [], ReturnRule::Utf8),
    def!("toTimeZone", Scalar, ToTimeZone, 2, Some(2), [DateLike, String], ReturnRule::DateTime),
    def!("formatDateTime", Scalar, FormatDateTime, 2, Some(3), [DateLike, String, String], ReturnRule::Utf8),
    def!("parseDateTimeBestEffort", Scalar, ParseDateTimeBestEffort, 1, Some(1), [String], ReturnRule::DateTime),
    // -- math (FR-CH-173) -----------------------------------------------
    def!("abs", Scalar, Abs, 1, Some(1), [Numeric], ReturnRule::SameAs(0)),
    def!("round", Scalar, Round, 1, Some(2), [Numeric, Integer], ReturnRule::SameAs(0)),
    def!("floor", Scalar, Floor, 1, Some(1), [Numeric], ReturnRule::SameAs(0)),
    def!("ceil", Scalar, Ceil, 1, Some(1), [Numeric], ReturnRule::SameAs(0)),
    def!("trunc", Scalar, Trunc, 1, Some(1), [Numeric], ReturnRule::SameAs(0)),
    def!("exp", Scalar, Exp, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("exp2", Scalar, Exp2, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("exp10", Scalar, Exp10, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("log", Scalar, Log, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("ln", Scalar, Ln, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("log2", Scalar, Log2, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("log10", Scalar, Log10, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("sqrt", Scalar, Sqrt, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("cbrt", Scalar, Cbrt, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("pow", Scalar, Pow, 2, Some(2), [Numeric, Numeric], ReturnRule::Float64),
    def!("sin", Scalar, Sin, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("cos", Scalar, Cos, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("tan", Scalar, Tan, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("asin", Scalar, Asin, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("acos", Scalar, Acos, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("atan", Scalar, Atan, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("atan2", Scalar, Atan2, 2, Some(2), [Numeric, Numeric], ReturnRule::Float64),
    def!("sinh", Scalar, Sinh, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("cosh", Scalar, Cosh, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("tanh", Scalar, Tanh, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("pi", Scalar, Pi, 0, Some(0), [], ReturnRule::Float64),
    def!("e", Scalar, E, 0, Some(0), [], ReturnRule::Float64),
    def!("sign", Scalar, Sign, 1, Some(1), [Numeric], ReturnRule::Int8),
    def!("greatest", Scalar, Greatest, 1, None, [Numeric], ReturnRule::WiderAll),
    def!("least", Scalar, Least, 1, None, [Numeric], ReturnRule::WiderAll),
    def!("intDiv", Scalar, IntDiv, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("intDivOrZero", Scalar, IntDivOrZero, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("modulo", Scalar, Modulo, 2, Some(2), [Numeric, Numeric], ReturnRule::SameAs(0)),
    def!("isFinite", Scalar, IsFinite, 1, Some(1), [Numeric], ReturnRule::UInt8),
    def!("isInfinite", Scalar, IsInfinite, 1, Some(1), [Numeric], ReturnRule::UInt8),
    def!("isNaN", Scalar, IsNaN, 1, Some(1), [Numeric], ReturnRule::UInt8),
    def!("degrees", Scalar, Degrees, 1, Some(1), [Numeric], ReturnRule::Float64),
    def!("radians", Scalar, Radians, 1, Some(1), [Numeric], ReturnRule::Float64),
    // -- conditional (FR-CH-174) ----------------------------------------
    def!("if", Scalar, If, 3, Some(3), [Bool, Any, Any], ReturnRule::Wider(1, 2)),
    def!("multiIf", Scalar, MultiIf, 3, None, [Any], ReturnRule::WiderAll),
    def!("nullIf", Scalar, NullIf, 2, Some(2), [Any, Any], ReturnRule::SameAs(0)),
    def!("ifNull", Scalar, IfNull, 2, Some(2), [Any, Any], ReturnRule::Wider(0, 1)),
    def!("coalesce", Scalar, Coalesce, 1, None, [Any], ReturnRule::WiderAll),
    def!("isNull", Scalar, IsNull, 1, Some(1), [Any], ReturnRule::UInt8),
    def!("isNotNull", Scalar, IsNotNull, 1, Some(1), [Any], ReturnRule::UInt8),
    def!("toNullable", Scalar, ToNullable, 1, Some(1), [Any], ReturnRule::NullableOf(0)),
    def!("assumeNotNull", Scalar, AssumeNotNull, 1, Some(1), [Any], ReturnRule::SameAs(0)),
    def!("isZero", Scalar, IsZero, 1, Some(1), [Numeric], ReturnRule::UInt8),
    def!("isNotZero", Scalar, IsNotZero, 1, Some(1), [Numeric], ReturnRule::UInt8),
    // -- encoding / hash (FR-CH-175) ------------------------------------
    def!("hex", Scalar, Hex, 1, Some(1), [Any], ReturnRule::Utf8),
    def!("unhex", Scalar, Unhex, 1, Some(1), [String], ReturnRule::Utf8),
    def!("base64Encode", Scalar, Base64Encode, 1, Some(1), [String], ReturnRule::Utf8),
    def!("base64Decode", Scalar, Base64Decode, 1, Some(1), [String], ReturnRule::Utf8),
    def!("MD5", Scalar, Md5, 1, Some(1), [Any], ReturnRule::FixedString(16)),
    def!("SHA1", Scalar, Sha1, 1, Some(1), [Any], ReturnRule::FixedString(20)),
    def!("SHA224", Scalar, Sha224, 1, Some(1), [Any], ReturnRule::FixedString(28)),
    def!("SHA256", Scalar, Sha256, 1, Some(1), [Any], ReturnRule::FixedString(32)),
    def!("SHA384", Scalar, Sha384, 1, Some(1), [Any], ReturnRule::FixedString(48)),
    def!("SHA512", Scalar, Sha512, 1, Some(1), [Any], ReturnRule::FixedString(64)),
    def!("cityHash64", Scalar, CityHash64, 1, None, [Any], ReturnRule::UInt64),
    def!("sipHash64", Scalar, SipHash64, 1, None, [Any], ReturnRule::UInt64),
    def!("xxHash64", Scalar, XxHash64, 1, None, [Any], ReturnRule::UInt64),
    def!("crc32", Scalar, Crc32, 1, Some(1), [Any], ReturnRule::UInt32),
    // -- bitwise (FR-CH-176) --------------------------------------------
    def!("bitAnd", Scalar, BitAnd, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("bitOr", Scalar, BitOr, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("bitXor", Scalar, BitXor, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("bitNot", Scalar, BitNot, 1, Some(1), [Integer], ReturnRule::SameAs(0)),
    def!("bitShiftLeft", Scalar, BitShiftLeft, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("bitShiftRight", Scalar, BitShiftRight, 2, Some(2), [Integer, Integer], ReturnRule::SameAs(0)),
    def!("bitCount", Scalar, BitCount, 1, Some(1), [Integer], ReturnRule::UInt8),
    def!("bitTest", Scalar, BitTest, 2, Some(2), [Integer, Integer], ReturnRule::UInt8),
    def!("bitTestAll", Scalar, BitTestAll, 2, None, [Integer], ReturnRule::UInt8),
    def!("bitTestAny", Scalar, BitTestAny, 2, None, [Integer], ReturnRule::UInt8),
    // -- IP (FR-CH-177) -------------------------------------------------
    def!("toIPv4", Scalar, ToIPv4, 1, Some(1), [Any], ReturnRule::IPv4),
    def!("toIPv6", Scalar, ToIPv6, 1, Some(1), [Any], ReturnRule::IPv6),
    def!("IPv4NumToString", Scalar, IPv4NumToString, 1, Some(1), [Integer], ReturnRule::Utf8),
    def!("IPv4StringToNum", Scalar, IPv4StringToNum, 1, Some(1), [String], ReturnRule::UInt32),
    def!("IPv6NumToString", Scalar, IPv6NumToString, 1, Some(1), [Ip], ReturnRule::Utf8),
    def!("IPv6StringToNum", Scalar, IPv6StringToNum, 1, Some(1), [String], ReturnRule::IPv6),
    def!("isIPv4String", Scalar, IsIPv4String, 1, Some(1), [String], ReturnRule::UInt8),
    def!("isIPv6String", Scalar, IsIPv6String, 1, Some(1), [String], ReturnRule::UInt8),
    def!("IPv4ToIPv6", Scalar, IPv4ToIPv6, 1, Some(1), [Ip], ReturnRule::IPv6),
    def!("IPv4CIDRToRange", Scalar, IPv4CIDRToRange, 2, Some(2), [Ip, Integer], ReturnRule::TupleIPv4Range),
    def!("isIPAddressInRange", Scalar, IsIPAddressInRange, 2, Some(2), [String, String], ReturnRule::UInt8),
    // -- geo (FR-CH-178) ------------------------------------------------
    def!("pointInPolygon", Scalar, PointInPolygon, 2, Some(2), [Geo, Geo], ReturnRule::UInt8),
    def!("pointInEllipses", Scalar, PointInEllipses, 2, None, [Geo], ReturnRule::UInt8),
    def!("greatCircleDistance", Scalar, GreatCircleDistance, 4, Some(4), [Numeric, Numeric, Numeric, Numeric], ReturnRule::Float64),
    // -- JSON (FR-CH-172) -----------------------------------------------
    def!("JSONHas", Scalar, JsonHas, 1, None, [Json, Any], ReturnRule::UInt8),
    def!("JSONLength", Scalar, JsonLength, 1, None, [Json, Any], ReturnRule::UInt64),
    def!("JSONType", Scalar, JsonType, 1, None, [Json, Any], ReturnRule::Utf8),
    def!("JSONExtractString", Scalar, JsonExtractString, 2, None, [Json, Any], ReturnRule::Utf8),
    def!("JSONExtractInt", Scalar, JsonExtractInt, 2, None, [Json, Any], ReturnRule::Int64),
    def!("JSONExtractUInt", Scalar, JsonExtractUInt, 2, None, [Json, Any], ReturnRule::UInt64),
    def!("JSONExtractFloat", Scalar, JsonExtractFloat, 2, None, [Json, Any], ReturnRule::Float64),
    def!("JSONExtractBool", Scalar, JsonExtractBool, 2, None, [Json, Any], ReturnRule::UInt8),
    def!("JSONExtractRaw", Scalar, JsonExtractRaw, 2, None, [Json, Any], ReturnRule::Utf8),
    def!("JSONExtractKeys", Scalar, JsonExtractKeys, 1, None, [Json, Any], ReturnRule::ArrayOfString),
    def!("JSONExtractArrayRaw", Scalar, JsonExtractArrayRaw, 2, None, [Json, Any], ReturnRule::ArrayOfString),
    // -- info (FR-CH-182) -----------------------------------------------
    def!("version", Scalar, Version, 0, Some(0), [], ReturnRule::Utf8),
    def!("currentDatabase", Scalar, CurrentDatabase, 0, Some(0), [], ReturnRule::Utf8),
    def!("currentUser", Scalar, CurrentUser, 0, Some(0), [], ReturnRule::Utf8),
    def!("hostName", Scalar, HostName, 0, Some(0), [], ReturnRule::Utf8),
    def!("uptime", Scalar, Uptime, 0, Some(0), [], ReturnRule::UInt32),
    // -- table functions (FR-CH-180) ------------------------------------
    def!("numbers", TableFunction, Length, 1, Some(3), [Any], ReturnRule::UInt64),
    def!("numbers_mt", TableFunction, Length, 1, Some(3), [Any], ReturnRule::UInt64),
    def!("values", TableFunction, Length, 1, None, [Any], ReturnRule::UInt64),
    def!("generateRandom", TableFunction, Length, 1, Some(2), [Any], ReturnRule::UInt64),
    // -- alias rows (system.functions alias_to) -------------------------
    alias!("ucase", "upper"),
    alias!("lcase", "lower"),
    alias!("substr", "substring"),
    alias!("replace", "replaceAll"),
    alias!("power", "pow"),
    alias!("truncate", "trunc"),
    alias!("ceiling", "ceil"),
    alias!("mod", "modulo"),
    alias!("toHex", "hex"),
    alias!("geoDistance", "greatCircleDistance"),
];

/// Canonical functions and aliases, in registry order.
pub fn all() -> &'static [FunctionDef] {
    FUNCTIONS
}

fn find_raw(name: &str) -> Option<&'static FunctionDef> {
    FUNCTIONS
        .iter()
        .find(|def| def.name.eq_ignore_ascii_case(name))
}

/// Resolve a name (case-insensitive, alias-aware) to the canonical definition.
pub fn lookup(name: &str) -> Option<&'static FunctionDef> {
    let def = find_raw(name)?;
    match def.alias_of {
        Some(target) => find_raw(target),
        None => Some(def),
    }
}

/// True when a name is a table function the build implements.
pub fn table_function(name: &str) -> Option<&'static FunctionDef> {
    lookup(name).filter(|def| def.kind == FunctionKind::TableFunction)
}

/// The external table-function escape hatches (`FR-CH-106`). Every name here is
/// refused `48` by name before a row is emitted; none is ever opened. The list
/// is the documented one plus ClickHouse's common spellings of the same
/// readers, so a near-miss is refused as "external", not as "unknown".
pub const EXTERNAL_TABLE_FUNCTIONS: &[&str] = &[
    "file",
    "url",
    "urlCluster",
    "s3",
    "s3Cluster",
    "hdfs",
    "hdfsCluster",
    "gcs",
    "azureBlobStorage",
    "jdbc",
    "mysql",
    "postgresql",
    "sqlite",
    "odbc",
    "mongodb",
    "redis",
    "remote",
    "remoteSecure",
    "cluster",
    "clusterAllReplicas",
    "input",
    "executable",
    "format",
    "deltaLake",
    "iceberg",
    "hudi",
];

/// The canonical spelling of an external table function, if `name` is one.
pub fn external_table_function(name: &str) -> Option<&'static str> {
    EXTERNAL_TABLE_FUNCTIONS
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
}

/// True when a name is an aggregate base the build implements (combinators are
/// stripped by the caller).
pub fn aggregate_base(name: &str) -> Option<&'static FunctionDef> {
    lookup(name).filter(|def| def.kind == FunctionKind::Aggregate)
}
pub fn canonical_aggregate_base(name: &str) -> Option<&'static str> {
    aggregate_base(name).map(|def| def.name)
}

/// The dictionary functions this build implements (`FR-CH-162/181`). They are
/// deliberately outside [`FUNCTIONS`]: their result domain depends on the
/// dictionary catalog, which the scalar registry cannot see. The binder
/// resolves them through [`TableResolver::resolve_dictionary`], and the
/// executor dispatches on [`DictionaryFunction`], never on a name string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictionaryFunction {
    /// `dictGet(dict, attr, key)`.
    Get,
    /// `dictGetOrDefault(dict, attr, key, default)`.
    GetOrDefault,
    /// `dictHas(dict, key)`.
    Has,
    /// `dictGetHierarchy(dict, key)` → `Array(key)`.
    GetHierarchy,
    /// `dictGetRoot(dict, key)`.
    GetRoot,
    /// `dictIsIn(dict, child, ancestor)`.
    IsIn,
}

impl DictionaryFunction {
    /// The canonical spelling and the function, when `name` is one of them.
    pub fn lookup(name: &str) -> Option<(&'static str, Self)> {
        const TABLE: &[(&str, DictionaryFunction)] = &[
            ("dictGet", DictionaryFunction::Get),
            ("dictGetOrDefault", DictionaryFunction::GetOrDefault),
            ("dictHas", DictionaryFunction::Has),
            ("dictGetHierarchy", DictionaryFunction::GetHierarchy),
            ("dictGetRoot", DictionaryFunction::GetRoot),
            ("dictIsIn", DictionaryFunction::IsIn),
        ];
        TABLE
            .iter()
            .copied()
            .find(|(canonical, _)| canonical.eq_ignore_ascii_case(name))
    }

    /// `(min_args, max_args)` of the documented signature. The `dict` and
    /// `attr` arguments are string literals; the rest are expressions.
    pub fn arity(self) -> (u8, u8) {
        match self {
            Self::Get => (3, 3),
            Self::GetOrDefault => (4, 4),
            Self::Has => (2, 2),
            Self::GetHierarchy => (2, 2),
            Self::GetRoot => (2, 2),
            Self::IsIn => (3, 3),
        }
    }
}

/// The canonical aggregate base spelling.

/// `system.functions` rows: `(name, is_aggregate, case_insensitive, alias_to)`.
///
/// Aggregate combinators (`-If`, `-Array`, `-State`, `-Merge`) are derived from
/// each registered base, so a name that executes is listed and a name that does
/// not cannot be invented here.
pub fn system_rows() -> Vec<(String, bool, bool, String)> {
    let mut rows = Vec::new();
    for def in FUNCTIONS {
        let is_aggregate = def.kind == FunctionKind::Aggregate;
        rows.push((
            def.name.to_string(),
            is_aggregate,
            true,
            def.alias_of.unwrap_or("").to_string(),
        ));
        if is_aggregate {
            for suffix in ["If", "Array", "ArrayIf", "State", "Merge"] {
                rows.push((format!("{}{suffix}", def.name), true, true, String::new()));
            }
        }
    }
    rows
}

/// The server build version, exposed by `version()`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_resolve_to_their_canonical_definition() {
        assert_eq!(lookup("UCASE").map(|def| def.name), Some("upper"));
        assert_eq!(lookup("substr").map(|def| def.name), Some("substring"));
        assert_eq!(lookup("length").map(|def| def.name), Some("length"));
    }

    #[test]
    fn known_function_arity_and_types_are_checked() {
        let length = lookup("length").unwrap();
        assert!(length.infer(&[ValueDomain::Utf8]).is_ok());
        assert!(length.infer(&[]).is_err());
        assert!(length.infer(&[ValueDomain::Utf8, ValueDomain::Utf8]).is_err());

        let has = lookup("has").unwrap();
        assert!(has
            .infer(&[
                array_of(ValueDomain::Uint64),
                ValueDomain::Uint64
            ])
            .is_ok());
        assert!(has
            .infer(&[ValueDomain::Uint64, ValueDomain::Uint64])
            .is_err());
    }

    #[test]
    fn return_domains_are_exact() {
        assert_eq!(
            lookup("length").unwrap().infer(&[ValueDomain::Utf8]).unwrap(),
            ValueDomain::Uint64
        );
        assert_eq!(
            lookup("MD5").unwrap().infer(&[ValueDomain::Utf8]).unwrap(),
            ValueDomain::FixedString { len: 16 }
        );
        assert_eq!(
            lookup("toDate").unwrap().infer(&[ValueDomain::DateTime]).unwrap(),
            ValueDomain::Date
        );
        assert_eq!(
            lookup("coalesce")
                .unwrap()
                .infer(&[ValueDomain::Uint64, ValueDomain::Int64])
                .unwrap(),
            ValueDomain::Int64
        );
    }

    #[test]
    fn unknown_names_are_absent() {
        assert!(lookup("url").is_none());
        assert!(lookup("dictGet").is_none());
        assert!(table_function("numbers").is_some());
        assert!(table_function("s3").is_none());
    }

    #[test]
    fn system_rows_include_implemented_names_and_combinators() {
        let rows = system_rows();
        assert!(rows.iter().any(|(name, _, _, _)| name == "length"));
        assert!(rows.iter().any(|(name, _, _, _)| name == "sumIf"));
        assert!(rows.iter().any(|(name, _, _, _)| name == "sumMerge"));
        assert!(!rows.iter().any(|(name, _, _, _)| name == "url"));
    }
}
