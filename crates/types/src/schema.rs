use std::sync::Arc;

use crate::error::TypeError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueDomain {
    Bool,
    Int32,
    Int64,
    Uint64,
    Float32,
    Float64,
    Utf8,
    Bytes,
    Uuid,
    Timestamp,
    Jsonb,
    Null,
    /// Additive native-histogram value domain (`021` FR-021/US7). A histogram
    /// value is accepted only here, and a scalar value is never accepted on this
    /// domain; the structured encoding is owned by the `histogram` data kind
    /// (`021` T186).
    Histogram,
    /// Additive vector domain (020 FR-003). Dimension is validated on every write
    /// and search; an in-place dimension/metric change is refused and points at the
    /// `010` data-transformation job (FR-004).
    Vector {
        dims: u32,
        metric: VectorMetric,
        datatype: VectorDatatype,
        /// Idempotent per-named-vector `cosine` preprocessing (FR-032).
        cosine_preprocessing: bool,
    },
    /// Additive columnar domains (`025`). `UInt64`, `Int32`, `Int64`, `Float64`
    /// and `Bytes`/`Utf8` already exist above; these are the ClickHouse widths
    /// and time types the analytical engine adds.
    Int8,
    Int16,
    Uint8,
    Uint16,
    Uint32,
    /// Days since 1970-01-01.
    Date,
    /// Seconds since the Unix epoch, UTC.
    DateTime,
    /// Fixed-width byte string, already zero-padded on write.
    FixedString { len: u32 },
    /// `025` W3 additive scalar inventory (`FR-CH-041`). These are new domains,
    /// never a parallel type hierarchy: every consumer matches `ValueDomain`.
    Int128,
    Int256,
    Uint128,
    Uint256,
    /// Days since 1970-01-01, `i32` (ClickHouse `Date32`).
    Date32,
    /// Scaled UTC instant plus the declared time zone (`FR-CH-043/171`).
    /// `precision` is the number of fractional decimal digits (`0..=9`).
    DateTime64 {
        precision: u8,
        timezone: Option<FixedTimeZone>,
    },
    /// Scaled integer coefficient plus `(precision, scale)` (`FR-CH-042`).
    Decimal { precision: u8, scale: u8 },
    /// `Enum8` / `Enum16`: the declared name↔value mapping is part of the type.
    Enum8 { mapping: Arc<EnumMapping> },
    Enum16 { mapping: Arc<EnumMapping> },
    Ipv4,
    Ipv6,
    Point,
    Ring,
    Polygon,
    MultiPolygon,
    /// `Nullable(T)` (`025` FR-CH-047): a null-bitmap wrapper over `T`'s domain.
    /// The wrapper is part of the column type tree, never a separate value kind;
    /// every consumer matches this variant and asks [`ValueDomain::nullable_inner`]
    /// for the storage domain.
    Nullable { inner: Box<ValueDomain> },
    /// `LowCardinality(T)` (`025` FR-CH-048): dictionary-encoded `T` with a
    /// declared cardinality bound. Like `Nullable`, it is a wrapper in the same
    /// type tree, not a second hierarchy.
    LowCardinality {
        inner: Box<ValueDomain>,
        max_dictionary: u32,
    },
    /// `Array(T)` (`025` FR-CH-049): an ordered, variable-length sequence of
    /// `inner`. `depth` is the number of composite levels from the root; the
    /// declared bound is [`MAX_COMPOSITE_TYPE_DEPTH`] and a deeper type is
    /// refused `36` at DDL, never partially flattened.
    Array {
        inner: Box<ValueDomain>,
        depth: u16,
    },
    /// `Tuple(T1, …)` (`025` FR-CH-050): fields in declaration order, with the
    /// declared name (if any) for each position. `nested` marks the
    /// array-of-tuples spelling a `Nested(...)` declaration produces; the value
    /// and storage representation is identical to `Tuple`.
    Tuple {
        fields: Vec<ValueDomain>,
        names: Vec<Option<String>>,
        depth: u16,
        nested: bool,
    },
    /// `Map(K, V)` (`025` FR-CH-051): key/value pairs with unique-key semantics,
    /// stored as `Array(Tuple(K, V))`.
    Map {
        key: Box<ValueDomain>,
        value: Box<ValueDomain>,
        depth: u16,
    },
    /// `JSON(...)` (`025` FR-CH-053/172): one bounded document kind. The declared
    /// budgets are part of the type, so `system.columns`/`DESCRIBE` spell them
    /// and the write path enforces the same numbers. `typed_paths` are the
    /// declared `JSON(a UInt32, …)` hints; every other path is dynamic and lives
    /// inside the declared path/type/depth budget. Exceeding a budget is a named
    /// `36` refusal, never a silent `String` spill.
    Json {
        typed_paths: Vec<(String, ValueDomain)>,
        max_dynamic_paths: u32,
        max_dynamic_types: u32,
        max_dynamic_depth: u16,
    },
    /// `Variant(T1, …)` (`025` FR-CH-053): a per-value type tag over the declared
    /// alternatives. A value that matches no declared type is refused; a declared
    /// list longer than [`MAX_VARIANT_TYPES`] is refused at DDL.
    Variant {
        types: Vec<ValueDomain>,
        max_types: u32,
    },
    /// `Dynamic([max_types = N])` (`025` FR-CH-053): a per-value type tag with a
    /// declared bound on the number of distinct value types. An unbounded
    /// `Dynamic` is never accepted; the default bound is
    /// [`DEFAULT_DYNAMIC_MAX_TYPES`].
    Dynamic { max_types: u32 },
    /// `AggregateFunction(func, [arg …])` (`025` FR-CH-054): a serialized
    /// aggregate state. The function and argument types are part of the type, so
    /// a state can only be merged by the matching function.
    AggregateFunction {
        function: String,
        args: Vec<ValueDomain>,
    },
    /// `SimpleAggregateFunction(func, T)` (`025` FR-CH-054): the plain `T` value
    /// plus the function the engine applies on merge.
    SimpleAggregateFunction {
        function: String,
        arg: Box<ValueDomain>,
    },
}

/// The declared nesting bound for `Array`/`Tuple`/`Map`/`Nested` (`025`
/// FR-CH-049–052, spec §"Refusals", FR-CH-256). A type nested deeper is refused
/// `36` by name at DDL; the same bound is listed in `system.settings`.
pub const MAX_COMPOSITE_TYPE_DEPTH: u16 = 16;

/// The default dictionary bound for a declared `LowCardinality(T)` when the
/// table does not override it (`025` FR-CH-048). Exceeding it refuses the write
/// with a named `36` rather than silently promoting the column mid-part.
pub const DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY: u32 = 65_536;

/// Declared `JSON` budget defaults (`025` FR-CH-053/172). A `JSON` column is
/// always bounded; these are the values `system.settings` advertises and the
/// numbers the write path enforces unless the DDL declares its own.
pub const DEFAULT_JSON_MAX_DYNAMIC_PATHS: u32 = 1_024;
pub const DEFAULT_JSON_MAX_DYNAMIC_TYPES: u32 = 32;
pub const DEFAULT_JSON_MAX_DYNAMIC_DEPTH: u16 = 16;

/// ClickHouse caps a `Variant` at 255 alternatives; the same bound is enforced
/// here (`025` FR-CH-053).
pub const MAX_VARIANT_TYPES: u32 = 255;

/// The default declared type bound for `Dynamic` (`025` FR-CH-053).
pub const DEFAULT_DYNAMIC_MAX_TYPES: u32 = 32;

/// Version prefix of the aggregate-state payload (`025` FR-CH-054). A state
/// written by an older build stays readable because the version is part of the
/// bytes.
pub const AGGREGATE_STATE_CODEC_VERSION: u8 = 1;

/// Every aggregate function whose state can be stored in an
/// `AggregateFunction(…)` column (`025` FR-CH-054). The list is exactly the set
/// `crates/columnar` executes; anything else is refused by name.
pub const AGGREGATE_STATE_FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "any",
    "anyLast",
    "uniq",
    "uniqExact",
    "argMin",
    "argMax",
    "quantile",
    "median",
    "stddevPop",
    "varPop",
    "groupArray",
];

/// The subset of [`AGGREGATE_STATE_FUNCTIONS`] whose merge is a plain combine
/// over one stored value, and is therefore legal in a
/// `SimpleAggregateFunction(func, T)` (`025` FR-CH-054). ClickHouse has the same
/// restriction: `avg`/`uniq`/quantile need a multi-field state and are refused.
pub const SIMPLE_AGGREGATE_FUNCTIONS: &[&str] = &["sum", "min", "max", "any", "anyLast"];


impl ValueDomain {
    /// Whether this type is a `Nullable(T)` wrapper.
    pub fn is_nullable(&self) -> bool {
        matches!(self, Self::Nullable { .. })
    }

    /// Whether this type is a composite (`Array`/`Tuple`/`Map`/`JSON`/`Variant`/`Dynamic`).
    pub fn is_composite(&self) -> bool {
        matches!(
            self,
            Self::Array { .. }
                | Self::Tuple { .. }
                | Self::Map { .. }
                | Self::Json { .. }
                | Self::Variant { .. }
                | Self::Dynamic { .. }
        )
    }

    /// The declared nesting depth of this type. Scalars and wrappers are `0`;
    /// each composite level adds one.
    pub fn composite_depth(&self) -> u16 {
        match self {
            Self::Array { depth, .. }
            | Self::Tuple { depth, .. }
            | Self::Map { depth, .. } => *depth,
            Self::Json { .. } | Self::Variant { .. } | Self::Dynamic { .. } => 1,
            Self::Nullable { inner }
            | Self::LowCardinality { inner, .. }
            | Self::SimpleAggregateFunction { arg: inner, .. } => inner.composite_depth(),
            Self::AggregateFunction { args, .. } => args
                .iter()
                .map(ValueDomain::composite_depth)
                .max()
                .unwrap_or(0),
            // Scalars, enums, IP/geo types: no composite nesting.
            _ => 0,
        }
    }

    /// The inner domain of a `Nullable(T)`, or `self` for a plain type.
    pub fn nullable_inner(&self) -> &ValueDomain {
        match self {
            Self::Nullable { inner } => inner,
            other => other,
        }
    }

    /// Strip every wrapper (`Nullable`, `LowCardinality`) and return the storage
    /// domain that has a plain codec.
    pub fn base_domain(&self) -> &ValueDomain {
        let mut current = self;
        loop {
            match current {
                Self::Nullable { inner }
                | Self::LowCardinality { inner, .. }
                | Self::SimpleAggregateFunction { arg: inner, .. } => current = inner,
                other => return other,
            }
        }
    }

    /// `Nullable(inner)` unless `inner` is already nullable.
    pub fn wrap_nullable(inner: ValueDomain) -> ValueDomain {
        if inner.is_nullable() {
            inner
        } else {
            Self::Nullable {
                inner: Box::new(inner),
            }
        }
    }

    /// Normalise `LowCardinality(Nullable(T))` to `Nullable(LowCardinality(T))`
    /// so null handling is always the outermost wrapper. The two spellings are
    /// semantically identical; the declared spelling is preserved by the DDL
    /// renderer through [`ValueDomain::clickhouse_type_name`] only when it was
    /// already in the canonical order.
    pub fn normalize(self) -> ValueDomain {
        match self {
            Self::LowCardinality {
                inner,
                max_dictionary,
            } => match *inner {
                Self::Nullable { inner: value } => Self::Nullable {
                    inner: Box::new(Self::LowCardinality {
                        inner: value,
                        max_dictionary,
                    }),
                },
                other => Self::LowCardinality {
                    inner: Box::new(other.normalize()),
                    max_dictionary,
                },
            },
            Self::Nullable { inner } => Self::Nullable {
                inner: Box::new(inner.normalize()),
            },
            Self::Array { inner, depth } => Self::Array {
                inner: Box::new(inner.normalize()),
                depth,
            },
            Self::Tuple {
                fields,
                names,
                depth,
                nested,
            } => Self::Tuple {
                fields: fields.into_iter().map(ValueDomain::normalize).collect(),
                names,
                depth,
                nested,
            },
            Self::Map { key, value, depth } => Self::Map {
                key: Box::new(key.normalize()),
                value: Box::new(value.normalize()),
                depth,
            },
            Self::Json {
                typed_paths,
                max_dynamic_paths,
                max_dynamic_types,
                max_dynamic_depth,
            } => Self::Json {
                typed_paths: typed_paths
                    .into_iter()
                    .map(|(path, domain)| (path, domain.normalize()))
                    .collect(),
                max_dynamic_paths,
                max_dynamic_types,
                max_dynamic_depth,
            },
            Self::Variant { types, max_types } => Self::Variant {
                types: types.into_iter().map(ValueDomain::normalize).collect(),
                max_types,
            },
            Self::SimpleAggregateFunction { function, arg } => Self::SimpleAggregateFunction {
                function,
                arg: Box::new(arg.normalize()),
            },
            Self::AggregateFunction { function, args } => Self::AggregateFunction {
                function,
                args: args.into_iter().map(ValueDomain::normalize).collect(),
            },
            other => other,
        }
    }

    /// The dictionary bound of a `LowCardinality(T)`, or `None`.
    pub fn dictionary_bound(&self) -> Option<u32> {
        match self.nullable_inner() {
            Self::LowCardinality { max_dictionary, .. } => Some(*max_dictionary),
            _ => None,
        }
    }
}

impl ValueDomain {
    /// Stable report spelling used by refusal messages and the columnar matrix.
    pub fn report_name(&self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int32 => "int32",
            Self::Int64 => "int64",
            Self::Uint64 => "uint64",
            Self::Float32 => "float32",
            Self::Float64 => "float64",
            Self::Utf8 => "utf8",
            Self::Bytes => "bytes",
            Self::Uuid => "uuid",
            Self::Timestamp => "timestamp",
            Self::Jsonb => "jsonb",
            Self::Null => "null",
            Self::Histogram => "histogram",
            Self::Vector { .. } => "vector",
            Self::Int8 => "int8",
            Self::Int16 => "int16",
            Self::Uint8 => "uint8",
            Self::Uint16 => "uint16",
            Self::Uint32 => "uint32",
            Self::Date => "date",
            Self::DateTime => "datetime",
            Self::FixedString { .. } => "fixed_string",
            Self::Int128 => "int128",
            Self::Int256 => "int256",
            Self::Uint128 => "uint128",
            Self::Uint256 => "uint256",
            Self::Date32 => "date32",
            Self::DateTime64 { .. } => "datetime64",
            Self::Decimal { .. } => "decimal",
            Self::Enum8 { .. } => "enum8",
            Self::Enum16 { .. } => "enum16",
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
            Self::Point => "point",
            Self::Ring => "ring",
            Self::Polygon => "polygon",
            Self::MultiPolygon => "multipolygon",
            Self::Nullable { .. } => "nullable",
            Self::LowCardinality { .. } => "low_cardinality",
            Self::Array { .. } => "array",
            Self::Tuple { .. } => "tuple",
            Self::Map { .. } => "map",
            Self::Json { .. } => "json",
            Self::Variant { .. } => "variant",
            Self::Dynamic { .. } => "dynamic",
            Self::AggregateFunction { .. } => "aggregate_function",
            Self::SimpleAggregateFunction { .. } => "simple_aggregate_function",
        }
    }

    /// The one ClickHouse spelling used by DDL rendering, `system.columns`,
    /// `toTypeName`, `DESCRIBE` and format headers (`FR-CH-058`, T169).
    pub fn clickhouse_type_name(&self) -> String {
        match self {
            Self::Uint8 => "UInt8".into(),
            Self::Uint16 => "UInt16".into(),
            Self::Uint32 => "UInt32".into(),
            Self::Uint64 => "UInt64".into(),
            Self::Uint128 => "UInt128".into(),
            Self::Uint256 => "UInt256".into(),
            Self::Int8 => "Int8".into(),
            Self::Int16 => "Int16".into(),
            Self::Int32 => "Int32".into(),
            Self::Int64 => "Int64".into(),
            Self::Int128 => "Int128".into(),
            Self::Int256 => "Int256".into(),
            Self::Float32 => "Float32".into(),
            Self::Float64 => "Float64".into(),
            Self::Bool => "Bool".into(),
            Self::Utf8 => "String".into(),
            Self::Bytes => "String".into(),
            Self::Uuid => "UUID".into(),
            Self::FixedString { len } => format!("FixedString({len})"),
            Self::Date => "Date".into(),
            Self::Date32 => "Date32".into(),
            Self::DateTime => "DateTime".into(),
            Self::DateTime64 {
                precision,
                timezone: None,
            } => format!("DateTime64({precision})"),
            Self::DateTime64 {
                precision,
                timezone: Some(timezone),
            } => format!("DateTime64({precision}, '{}')", timezone.name()),
            Self::Decimal { precision, scale } => format!("Decimal({precision}, {scale})"),
            Self::Enum8 { mapping } => format!("Enum8({})", mapping.body()),
            Self::Enum16 { mapping } => format!("Enum16({})", mapping.body()),
            Self::Ipv4 => "IPv4".into(),
            Self::Ipv6 => "IPv6".into(),
            Self::Point => "Point".into(),
            Self::Ring => "Ring".into(),
            Self::Polygon => "Polygon".into(),
            Self::MultiPolygon => "MultiPolygon".into(),
            Self::Nullable { inner } => format!("Nullable({})", inner.clickhouse_type_name()),
            Self::LowCardinality { inner, .. } => {
                format!("LowCardinality({})", inner.clickhouse_type_name())
            }
            // `Nested(...)` is the documented spelling of an array of named
            // tuples; there is no separate value representation.
            Self::Array { inner, .. } => match &**inner {
                Self::Tuple {
                    fields,
                    names,
                    nested,
                    ..
                } => {
                    let body = fields
                        .iter()
                        .zip(names)
                        .map(|(field, name)| match name {
                            Some(name) => format!("{name} {}", field.clickhouse_type_name()),
                            None => field.clickhouse_type_name(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    if *nested {
                        format!("Nested({body})")
                    } else {
                        format!("Array(Tuple({body}))")
                    }
                }
                other => format!("Array({})", other.clickhouse_type_name()),
            },
            Self::Tuple {
                fields, names, ..
            } => {
                let body = fields
                    .iter()
                    .zip(names)
                    .map(|(field, name)| match name {
                        Some(name) => format!("{name} {}", field.clickhouse_type_name()),
                        None => field.clickhouse_type_name(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("Tuple({body})")
            }
            Self::Map { key, value, .. } => format!(
                "Map({}, {})",
                key.clickhouse_type_name(),
                value.clickhouse_type_name()
            ),
            Self::Json {
                typed_paths,
                max_dynamic_paths,
                max_dynamic_types,
                max_dynamic_depth,
            } => {
                let mut parts = vec![
                    format!("max_dynamic_paths={max_dynamic_paths}"),
                    format!("max_dynamic_types={max_dynamic_types}"),
                    format!("max_dynamic_depth={max_dynamic_depth}"),
                ];
                parts.extend(
                    typed_paths
                        .iter()
                        .map(|(path, domain)| format!("{path} {}", domain.clickhouse_type_name())),
                );
                format!("JSON({})", parts.join(", "))
            }
            Self::Variant { types, .. } => format!(
                "Variant({})",
                types
                    .iter()
                    .map(ValueDomain::clickhouse_type_name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Dynamic { max_types } => {
                if *max_types == DEFAULT_DYNAMIC_MAX_TYPES {
                    "Dynamic".into()
                } else {
                    format!("Dynamic(max_types={max_types})")
                }
            }
            Self::AggregateFunction { function, args } => format!(
                "AggregateFunction({function}{})",
                if args.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", {}",
                        args.iter()
                            .map(ValueDomain::clickhouse_type_name)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            ),
            Self::SimpleAggregateFunction { function, arg } => format!(
                "SimpleAggregateFunction({function}, {})",
                arg.clickhouse_type_name()
            ),
            other => other.report_name().into(),
        }
    }
}

impl ValueDomain {
    /// First-binary widening lattice subset (FR-017b); the W3 scalar families
    /// widen only to their own print type, never lossy.
    pub fn widens_to(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        match (self, other) {
            (Self::Nullable { inner: left }, Self::Nullable { inner: right }) => {
                left.widens_to(right)
            }
            (
                Self::LowCardinality {
                    inner: left,
                    max_dictionary: left_bound,
                },
                Self::LowCardinality {
                    inner: right,
                    max_dictionary: right_bound,
                },
            ) => left.widens_to(right) && left_bound <= right_bound,
            (Self::Array { inner: left, .. }, Self::Array { inner: right, .. }) => {
                left.widens_to(right)
            }
            (
                Self::Tuple {
                    fields: left, ..
                },
                Self::Tuple {
                    fields: right, ..
                },
            ) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| left.widens_to(right))
            }
            (
                Self::Map {
                    key: left_key,
                    value: left_value,
                    ..
                },
                Self::Map {
                    key: right_key,
                    value: right_value,
                    ..
                },
            ) => left_key.widens_to(right_key) && left_value.widens_to(right_value),
            _ => matches!(
                (self, other),
                (Self::Int32, Self::Int64)
                    | (Self::Float32, Self::Float64)
                    | (Self::Int8, Self::Int16)
                    | (Self::Int16, Self::Int32)
                    | (Self::Int64, Self::Int128)
                    | (Self::Int128, Self::Int256)
                    | (Self::Uint8, Self::Uint16)
                    | (Self::Uint16, Self::Uint32)
                    | (Self::Uint32, Self::Uint64)
                    | (Self::Uint64, Self::Uint128)
                    | (Self::Uint128, Self::Uint256)
            ),
        }
    }
}

/// A fixed time-zone offset accepted by `DateTime64` (`FR-CH-043`).
///
/// The documented policy is the one `ttl_timezone` already uses: `UTC` or a
/// fixed `±HH:MM` offset. A named IANA zone needs a full tz database, so it is
/// refused by name instead of being silently treated as UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FixedTimeZone {
    offset_minutes: i16,
    utc_label: bool,
}

impl FixedTimeZone {
    pub const UTC: Self = Self {
        offset_minutes: 0,
        utc_label: true,
    };

    /// Parse `UTC` or `±HH:MM` (`+03:00`). `None` names an unsupported zone.
    pub fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("UTC") {
            return Some(Self::UTC);
        }
        let bytes = value.as_bytes();
        if bytes.len() == 6
            && (bytes[0] == b'+' || bytes[0] == b'-')
            && bytes[3] == b':'
            && bytes[1..3].iter().all(u8::is_ascii_digit)
            && bytes[4..6].iter().all(u8::is_ascii_digit)
        {
            let hours: i16 = value[1..3].parse().ok()?;
            let minutes: i16 = value[4..6].parse().ok()?;
            if hours <= 23 && minutes <= 59 {
                let total = hours * 60 + minutes;
                return Some(Self {
                    offset_minutes: if bytes[0] == b'-' { -total } else { total },
                    utc_label: false,
                });
            }
        }
        None
    }

    pub fn offset_minutes(self) -> i16 {
        self.offset_minutes
    }

    /// The declared spelling: `UTC` or `+HH:MM` / `-HH:MM`.
    pub fn name(self) -> String {
        if self.utc_label {
            return "UTC".into();
        }
        let sign = if self.offset_minutes < 0 { '-' } else { '+' };
        let total = self.offset_minutes.unsigned_abs();
        format!("{sign}{:02}:{:02}", total / 60, total % 60)
    }
}

impl From<FixedTimeZone> for String {
    fn from(value: FixedTimeZone) -> Self {
        value.name()
    }
}

impl TryFrom<String> for FixedTimeZone {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or_else(|| format!("unsupported time zone {value}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumEntry {
    pub name: String,
    pub value: i16,
}

/// Declared `Enum8`/`Enum16` name↔value mapping (`FR-CH-044`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumMapping {
    entries: Vec<EnumEntry>,
}

impl EnumMapping {
    /// Validate and order entries by value. `enum8` selects the 8-bit range.
    pub fn new(enum8: bool, entries: Vec<(String, i16)>) -> Result<Self, TypeError> {
        if entries.is_empty() {
            return Err(TypeError::Msg("an Enum needs at least one value".into()));
        }
        let valid = if enum8 {
            i16::from(i8::MIN)..=i16::from(i8::MAX)
        } else {
            i16::MIN..=i16::MAX
        };
        let mut seen_names = std::collections::BTreeSet::new();
        let mut seen_values = std::collections::BTreeSet::new();
        for (name, value) in &entries {
            if !valid.contains(value) {
                return Err(TypeError::Msg(format!(
                    "Enum{} value {value} for {name:?} is out of range",
                    if enum8 { 8 } else { 16 }
                )));
            }
            if !seen_names.insert(name.clone()) {
                return Err(TypeError::Msg(format!("duplicate Enum name {name:?}")));
            }
            if !seen_values.insert(*value) {
                return Err(TypeError::Msg(format!("duplicate Enum value {value}")));
            }
        }
        let mut entries: Vec<EnumEntry> = entries
            .into_iter()
            .map(|(name, value)| EnumEntry { name, value })
            .collect();
        entries.sort_by_key(|entry| entry.value);
        Ok(Self { entries })
    }

    /// Assign values to bare names: numbered from `1` by default (ClickHouse's
    /// rule), or consecutively after an explicit first value.
    pub fn with_names(enum8: bool, names: Vec<String>) -> Result<Self, TypeError> {
        let entries = names
            .into_iter()
            .enumerate()
            .map(|(index, name)| (name, (index as i16) + 1))
            .collect();
        Self::new(enum8, entries)
    }

    pub fn entries(&self) -> &[EnumEntry] {
        &self.entries
    }

    pub fn name_for(&self, value: i16) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.value == value)
            .map(|entry| entry.name.as_str())
    }

    pub fn value_for(&self, name: &str) -> Option<i16> {
        self.entries
            .iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.value)
    }

    /// Exact ClickHouse type body: `'a' = 1, 'b' = 2`.
    pub fn body(&self) -> String {
        self.entries
            .iter()
            .map(|entry| format!("'{}' = {}", entry.name, entry.value))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The implicit default: the entry with the lowest value.
    pub fn default_value(&self) -> i16 {
        self.entries.first().map(|entry| entry.value).unwrap_or(0)
    }
}

/// Vector dimension limits (020 FR-021): `1..=65536`.
pub const VECTOR_MIN_DIMS: u32 = 1;
pub const VECTOR_MAX_DIMS: u32 = 65536;

/// Distance metric for a vector domain (020 FR-030/FR-031). Aliases are normalised
/// on parse: `l2` ≡ `euclid`, `inner_product` ≡ `dot`, `l1` ≡ `manhattan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorMetric {
    Cosine,
    Euclid,
    Dot,
    Manhattan,
}

/// Score ordering derived from a metric — clients never guess (FR-031).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScoreOrder {
    /// `cosine` / `dot` — a larger score is a better match.
    LargerBetter,
    /// `euclid` / `manhattan` — a smaller score is a better match.
    SmallerBetter,
}

impl ScoreOrder {
    /// Canonical machine name emitted on output (FR-031).
    pub fn canonical(self) -> &'static str {
        match self {
            Self::LargerBetter => "larger_better",
            Self::SmallerBetter => "smaller_better",
        }
    }
}

/// Canonical-name comparison, so a result can be asserted against the emitted
/// string form (`larger_better` / `smaller_better`) directly (FR-031).
impl PartialEq<&str> for ScoreOrder {
    fn eq(&self, other: &&str) -> bool {
        self.canonical() == *other
    }
}

impl VectorMetric {
    /// Canonical machine name emitted on output (FR-005).
    pub fn canonical(self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::Euclid => "euclid",
            Self::Dot => "dot",
            Self::Manhattan => "manhattan",
        }
    }

    /// Alias-normalising parse (FR-030). `l2`/`inner_product`/`l1` are accepted.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "cosine" => Some(Self::Cosine),
            "euclid" | "l2" => Some(Self::Euclid),
            "dot" | "inner_product" => Some(Self::Dot),
            "manhattan" | "l1" => Some(Self::Manhattan),
            _ => None,
        }
    }

    /// Larger-better for `cosine`/`dot`, smaller-better for `euclid`/`manhattan`.
    pub fn score_order(self) -> ScoreOrder {
        match self {
            Self::Cosine | Self::Dot => ScoreOrder::LargerBetter,
            Self::Euclid | Self::Manhattan => ScoreOrder::SmallerBetter,
        }
    }
}

/// Stored vector element type (020 FR-021). `packed` is an index/search
/// representation, never a stored canonical datatype (R32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorDatatype {
    Float32,
    Float16,
    Uint8,
}

impl VectorDatatype {
    pub fn canonical(self) -> &'static str {
        match self {
            Self::Float32 => "float32",
            Self::Float16 => "float16",
            Self::Uint8 => "uint8",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "float32" | "f32" => Some(Self::Float32),
            "float16" | "f16" => Some(Self::Float16),
            "uint8" | "u8" => Some(Self::Uint8),
            _ => None,
        }
    }
}

/// Validate a vector field definition (FR-021/FR-025). A dimension outside
/// `1..=65536` is refused naming the constraint and the field; nothing is stored.
pub fn validate_vector_field(
    field: &str,
    dims: u32,
    _metric: VectorMetric,
    _datatype: VectorDatatype,
) -> Result<(), TypeError> {
    if !(VECTOR_MIN_DIMS..=VECTOR_MAX_DIMS).contains(&dims) {
        return Err(TypeError::VectorDimensionOutOfRange {
            field: field.to_string(),
            dims,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub domain: ValueDomain,
    pub nullable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerSchema {
    pub fields: Vec<Field>,
}

/// Accept additive / widening schema changes; refuse drop/rename/narrow (FR-017b).
/// An in-place dimension or metric change on a `Vector` field is refused with a
/// `010` transform pointer (FR-004).
pub fn is_additive_schema_change(
    from: &ContainerSchema,
    to: &ContainerSchema,
) -> Result<(), TypeError> {
    for prev in &from.fields {
        let Some(next) = to.fields.iter().find(|f| f.name == prev.name) else {
            return Err(TypeError::IncompatibleSchemaChange);
        };
        if prev.domain == next.domain {
            // identical domain — additive
        } else if let (
            ValueDomain::Vector {
                dims: prev_dims,
                metric: prev_metric,
                ..
            },
            ValueDomain::Vector {
                dims: next_dims,
                metric: next_metric,
                ..
            },
        ) = (prev.domain.clone(), next.domain.clone())
        {
            if prev_dims != next_dims {
                return Err(TypeError::VectorFieldChangeRefused {
                    field: prev.name.clone(),
                    kind: "dimension",
                });
            }
            if prev_metric != next_metric {
                return Err(TypeError::VectorFieldChangeRefused {
                    field: prev.name.clone(),
                    kind: "metric",
                });
            }
            if !prev.domain.widens_to(&next.domain) {
                return Err(TypeError::IncompatibleSchemaChange);
            }
        } else if !prev.domain.widens_to(&next.domain) {
            return Err(TypeError::IncompatibleSchemaChange);
        }
        // nullable → non-null is a narrowing refuse
        if prev.nullable && !next.nullable {
            return Err(TypeError::IncompatibleSchemaChange);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vector_field(
        name: &str,
        dims: u32,
        metric: VectorMetric,
        datatype: VectorDatatype,
    ) -> Field {
        Field {
            name: name.into(),
            domain: ValueDomain::Vector {
                dims,
                metric,
                datatype,
                cosine_preprocessing: false,
            },
            nullable: true,
        }
    }

    /// T009 (FR-003/FR-004; SC-003): dims `1..=65536` accepted, out-of-range refused.
    #[test]
    fn vector_dims_range_accepted_and_out_of_range_refused() {
        assert!(
            validate_vector_field("v", 1, VectorMetric::Cosine, VectorDatatype::Float32).is_ok()
        );
        assert!(
            validate_vector_field("v", 65536, VectorMetric::Euclid, VectorDatatype::Float16)
                .is_ok()
        );
        let low = validate_vector_field("v", 0, VectorMetric::Cosine, VectorDatatype::Float32)
            .unwrap_err();
        assert!(low.to_string().contains("v"), "{low}");
        assert!(low.to_string().contains("65536"), "{low}");
        let high = validate_vector_field("v", 65537, VectorMetric::Cosine, VectorDatatype::Float32)
            .unwrap_err();
        assert!(high.to_string().contains("65537"), "{high}");
    }

    /// T009 (FR-030): metric aliases normalise to the canonical id.
    #[test]
    fn metric_aliases_normalise_and_score_order() {
        for (raw, want) in [
            ("cosine", VectorMetric::Cosine),
            ("euclid", VectorMetric::Euclid),
            ("l2", VectorMetric::Euclid),
            ("dot", VectorMetric::Dot),
            ("inner_product", VectorMetric::Dot),
            ("manhattan", VectorMetric::Manhattan),
            ("l1", VectorMetric::Manhattan),
            ("  L2 ", VectorMetric::Euclid),
        ] {
            assert_eq!(VectorMetric::parse(raw), Some(want), "alias {raw}");
        }
        assert_eq!(VectorMetric::parse("hamming"), None);
        assert_eq!(VectorMetric::Cosine.score_order(), ScoreOrder::LargerBetter);
        assert_eq!(VectorMetric::Dot.score_order(), ScoreOrder::LargerBetter);
        assert_eq!(
            VectorMetric::Euclid.score_order(),
            ScoreOrder::SmallerBetter
        );
        assert_eq!(
            VectorMetric::Manhattan.score_order(),
            ScoreOrder::SmallerBetter
        );
    }

    /// T009 (FR-021): datatype ids accepted.
    #[test]
    fn datatype_parse_accepts_registered_ids() {
        assert_eq!(
            VectorDatatype::parse("float32"),
            Some(VectorDatatype::Float32)
        );
        assert_eq!(
            VectorDatatype::parse("float16"),
            Some(VectorDatatype::Float16)
        );
        assert_eq!(VectorDatatype::parse("uint8"), Some(VectorDatatype::Uint8));
        assert_eq!(VectorDatatype::parse("float64"), None);
    }

    /// T009 (FR-004): in-place dimension/metric change is refused naming the field
    /// and pointing at the `010` transform.
    #[test]
    fn in_place_vector_dim_or_metric_change_refused_with_010_pointer() {
        let before = ContainerSchema {
            fields: vec![
                vector_field(
                    "embedding",
                    768,
                    VectorMetric::Cosine,
                    VectorDatatype::Float32,
                ),
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
            ],
        };
        let dim_changed = ContainerSchema {
            fields: vec![
                vector_field(
                    "embedding",
                    512,
                    VectorMetric::Cosine,
                    VectorDatatype::Float32,
                ),
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
            ],
        };
        let err = is_additive_schema_change(&before, &dim_changed).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("embedding"), "{msg}");
        assert!(msg.contains("dimension"), "{msg}");
        assert!(msg.contains("010"), "{msg}");

        let metric_changed = ContainerSchema {
            fields: vec![
                vector_field(
                    "embedding",
                    768,
                    VectorMetric::Euclid,
                    VectorDatatype::Float32,
                ),
                Field {
                    name: "id".into(),
                    domain: ValueDomain::Uuid,
                    nullable: false,
                },
            ],
        };
        let err = is_additive_schema_change(&before, &metric_changed).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("embedding"), "{msg}");
        assert!(msg.contains("metric"), "{msg}");
        assert!(msg.contains("010"), "{msg}");

        // Identical vector field is additive (accepted).
        assert!(is_additive_schema_change(&before, &before.clone()).is_ok());
    }

    /// The existing widening lattice is unchanged by the additive vector variant.
    #[test]
    fn widening_lattice_unchanged() {
        assert!(ValueDomain::Int32.widens_to(&ValueDomain::Int64));
        assert!(ValueDomain::Float32.widens_to(&ValueDomain::Float64));
        assert!(!ValueDomain::Int64.widens_to(&ValueDomain::Int32));
        assert!(
            !ValueDomain::Vector {
                dims: 4,
                metric: VectorMetric::Cosine,
                datatype: VectorDatatype::Float32,
                cosine_preprocessing: false,
            }
            .widens_to(&ValueDomain::Vector {
                dims: 8,
                metric: VectorMetric::Cosine,
                datatype: VectorDatatype::Float32,
                cosine_preprocessing: false,
            })
        );
    }

    /// T024: every additive columnar domain has a stable report spelling. The
    /// expected names are written out so a rename fails this test.
    #[test]
    fn columnar_domains_have_stable_report_names() {
        assert_eq!(ValueDomain::Int8.report_name(), "int8");
        assert_eq!(ValueDomain::Int16.report_name(), "int16");
        assert_eq!(ValueDomain::Uint8.report_name(), "uint8");
        assert_eq!(ValueDomain::Uint16.report_name(), "uint16");
        assert_eq!(ValueDomain::Uint32.report_name(), "uint32");
        assert_eq!(ValueDomain::Date.report_name(), "date");
        assert_eq!(ValueDomain::DateTime.report_name(), "datetime");
        assert_eq!(
            ValueDomain::FixedString { len: 16 }.report_name(),
            "fixed_string"
        );
        // Existing spellings are unchanged.
        assert_eq!(ValueDomain::Uint64.report_name(), "uint64");
        assert_eq!(ValueDomain::Utf8.report_name(), "utf8");
    }
}
