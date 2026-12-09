//! Sample, typed sample values, histogram, exemplar and stale marker (021
//! FR-021/FR-119; data-model §4).
//!
//! The value of a sample is **typed**: a write names the kind it carries and the
//! engine refuses it when that kind does not fit the field's declared
//! `ValueDomain`, naming both the field and the constraint (`003` FR-043). Nothing
//! is stored on a refusal.
//!
//! [`SampleValue::Stale`] is the Prometheus stale marker, stored and never
//! returned or aggregated (`021` FR-119). On the wire it is the float bit pattern
//! `0x7ff0_0000_0000_0002`, which is a NaN; [`SampleValue::from_f64`] recognises
//! exactly that pattern and every other NaN stays a plain `F64` NaN.

use spacestorage_types::ValueDomain;

use crate::error::TimeseriesError;

/// The Prometheus stale-marker bit pattern (`021` FR-119).
pub const STALE_NAN_BITS: u64 = 0x7ff0_0000_0000_0002;

/// A native histogram payload (021 data-model §4; materialised in Phase 11).
#[derive(Debug, Clone, PartialEq)]
pub struct Histogram {
    pub count: u64,
    pub sum: f64,
    pub schema: i32,
    pub zero_threshold: f64,
    pub zero_count: u64,
    pub positive_spans: Vec<(i32, u32)>,
    pub positive_deltas: Vec<i64>,
    pub negative_spans: Vec<(i32, u32)>,
    pub negative_deltas: Vec<i64>,
}

impl Histogram {
    /// A histogram with a count and sum and no buckets — the stub a client may
    /// send before bucketed materialisation lands.
    pub fn new(count: u64, sum: f64) -> Self {
        Self {
            count,
            sum,
            schema: 0,
            zero_threshold: 0.0,
            zero_count: 0,
            positive_spans: Vec::new(),
            positive_deltas: Vec::new(),
            negative_spans: Vec::new(),
            negative_deltas: Vec::new(),
        }
    }

    /// The exponential bucket boundary `2^(index / 2^schema)` (`021` US7).
    ///
    /// Bucket `index` on the positive side covers
    /// `(bound(index), bound(index + 1)]`; on the negative side it covers
    /// `[-bound(index + 1), -bound(index))`.
    pub fn bound(index: i32, schema: i32) -> f64 {
        2f64.powf(f64::from(index) * 2f64.powi(-schema))
    }

    /// Decode one side's spans plus delta-encoded counts into
    /// `(bucket_index, absolute_count)` pairs, in span order.
    fn side_counts(spans: &[(i32, u32)], deltas: &[i64]) -> Vec<(i32, u64)> {
        let mut decoded: Vec<(i32, u64)> = Vec::new();
        let mut running: i64 = 0;
        for (offset, length) in spans {
            for step in 0..*length {
                let index = offset.saturating_add(step as i32);
                running = running.saturating_add(deltas.get(decoded.len()).copied().unwrap_or(0));
                decoded.push((index, running.max(0) as u64));
            }
        }
        decoded
    }

    /// The histogram as ascending **cumulative** `(upper_bound, count)` buckets —
    /// the shape the classic `histogram_*` helpers consume (`021` T183/T187).
    ///
    /// Negative buckets contribute their (negative) upper edge, the zero bucket
    /// its `zero_threshold`, and a positive bucket its upper edge. The declared
    /// [`Self::count`] is authoritative, so a client that omits buckets still
    /// yields a total.
    pub fn cumulative_buckets(&self) -> Vec<(f64, f64)> {
        let scale = 2f64.powi(-self.schema);
        let mut buckets: Vec<(f64, u64)> = Vec::new();
        for (index, count) in Self::side_counts(&self.negative_spans, &self.negative_deltas) {
            buckets.push((-2f64.powf(f64::from(index) * scale), count));
        }
        if self.zero_count > 0 {
            buckets.push((self.zero_threshold, self.zero_count));
        }
        for (index, count) in Self::side_counts(&self.positive_spans, &self.positive_deltas) {
            buckets.push((2f64.powf((f64::from(index) + 1.0) * scale), count));
        }
        buckets.sort_by(|left, right| left.0.total_cmp(&right.0));

        let mut cumulative = 0u64;
        let mut out: Vec<(f64, f64)> = Vec::with_capacity(buckets.len());
        for (bound, count) in buckets {
            cumulative = cumulative.saturating_add(count);
            out.push((bound, cumulative as f64));
        }
        let total = self.count as f64;
        match out.last_mut() {
            Some(last) if last.1 < total => last.1 = total,
            Some(_) => {}
            None if total > 0.0 => out.push((f64::INFINITY, total)),
            None => {}
        }
        out
    }

    /// The observation count (`histogram_count`).
    pub fn observations(&self) -> f64 {
        self.count as f64
    }

    /// The canonical JSON form used by the append/range payloads and the query
    /// API (`021` US7). Buckets are rendered as spans plus delta-encoded counts,
    /// exactly as they are stored, so a client reads back what it wrote.
    pub fn to_json(&self) -> serde_json::Value {
        let spans = |spans: &[(i32, u32)]| {
            spans
                .iter()
                .map(|(offset, length)| serde_json::json!({ "offset": offset, "length": length }))
                .collect::<Vec<_>>()
        };
        serde_json::json!({
            "count": self.count,
            "sum": self.sum,
            "schema": self.schema,
            "zero_threshold": self.zero_threshold,
            "zero_count": self.zero_count,
            "positive_spans": spans(&self.positive_spans),
            "positive_deltas": self.positive_deltas,
            "negative_spans": spans(&self.negative_spans),
            "negative_deltas": self.negative_deltas,
        })
    }
}

/// One typed sample value (`021` data-model §4).
///
/// The two wide payloads — a string value and a native histogram — are stored
/// out of line, so the enum is **16 bytes** and a plain float row never carries
/// a 24-byte string fat pointer or the histogram's four bucket `Vec`s. That is
/// what keeps [`Sample`] inside the pinned row budget (`021` T223): the
/// `ts-perf-v1` fixture is 4,423,680 float rows and 240 MiB ÷ 4,423,680 =
/// 56.9 B/row, so the float row must not inherit the histogram layout.
/// `Box<String>` rather than `Box<str>`: a `Box<str>` is a two-word fat pointer
/// (16 B) and would push the enum back to 24 B.
#[derive(Debug, Clone)]
pub enum SampleValue {
    /// The default float domain (`021` FR-021).
    F64(f64),
    /// A schema-declared integer value field.
    I64(i64),
    /// A schema-declared boolean value field.
    Bool(bool),
    /// A schema-declared string value field (out of line, `021` T223).
    Str(Box<String>),
    /// A native histogram (`021` US7), out of line (`021` T223).
    Histogram(Box<Histogram>),
    /// The Prometheus stale marker: stored, never returned or aggregated.
    Stale,
}

impl SampleValue {
    /// A string value, out of line (`021` T223).
    pub fn string(value: impl Into<String>) -> Self {
        Self::Str(Box::new(value.into()))
    }

    /// A native histogram value, out of line (`021` T223).
    pub fn histogram_value(histogram: Histogram) -> Self {
        Self::Histogram(Box::new(histogram))
    }

    /// The string payload, when this is a string value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(value) => Some(value.as_str()),
            _ => None,
        }
    }

    /// The histogram payload, when this is a native histogram.
    pub fn histogram(&self) -> Option<&Histogram> {
        match self {
            Self::Histogram(histogram) => Some(histogram),
            _ => None,
        }
    }

    /// The canonical kind name used by error messages and the wire encoding.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::F64(_) => "f64",
            Self::I64(_) => "i64",
            Self::Bool(_) => "bool",
            Self::Str(_) => "str",
            Self::Histogram(_) => "histogram",
            Self::Stale => "stale",
        }
    }

    /// Recognise the stale marker; every other value (including other NaNs) is a
    /// plain value.
    pub fn from_f64(value: f64) -> Self {
        if value.to_bits() == STALE_NAN_BITS {
            Self::Stale
        } else {
            Self::F64(value)
        }
    }

    /// The stale marker as a value.
    pub fn stale_marker() -> Self {
        Self::Stale
    }

    /// Whether this is the stale marker.
    pub fn is_stale(&self) -> bool {
        matches!(self, Self::Stale)
    }

    /// The value as `f64` when it can be represented without loss for the range
    /// and aggregate paths; `None` for `Str`/`Bool`/`Histogram`/`Stale`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::F64(value) => Some(*value),
            Self::I64(value) => Some(*value as f64),
            Self::Stale => None,
            _ => None,
        }
    }

    /// Whether this kind is stored by the declared domain (`003` FR-043).
    ///
    /// `Stale` is only valid on the float value field (`021` FR-119/data-model
    /// §4) and is never produced by a normal write path.
    pub fn fits_domain(&self, domain: ValueDomain) -> bool {
        match domain {
            ValueDomain::Float64 | ValueDomain::Float32 => {
                matches!(self, Self::F64(_) | Self::Stale)
            }
            ValueDomain::Int64 | ValueDomain::Int32 | ValueDomain::Timestamp => {
                matches!(self, Self::I64(_))
            }
            ValueDomain::Uint64 => matches!(self, Self::I64(value) if *value >= 0),
            ValueDomain::Bool => matches!(self, Self::Bool(_)),
            ValueDomain::Utf8 => matches!(self, Self::Str(_)),
            // The additive native-histogram domain (`021` US7) accepts only a
            // histogram value; a scalar written there and a histogram written to
            // a scalar field are both refused by name.
            ValueDomain::Histogram => matches!(self, Self::Histogram(_)),
            _ => false,
        }
    }

    /// Validate this value against the declared domain, naming the field and the
    /// constraint (`003` FR-043).
    pub fn validate(&self, field: &str, domain: ValueDomain) -> Result<(), TimeseriesError> {
        if self.fits_domain(domain.clone()) {
            Ok(())
        } else {
            Err(TimeseriesError::ValueDomainMismatch {
                field: field.to_string(),
                domain: domain_name(domain.clone()).to_string(),
                value_kind: self.kind().to_string(),
            })
        }
    }
}

/// A stable name for a `ValueDomain`, used by refusal messages.
pub fn domain_name(domain: ValueDomain) -> &'static str {
    match domain {
        ValueDomain::Bool => "bool",
        ValueDomain::Int32 => "int32",
        ValueDomain::Int64 => "int64",
        ValueDomain::Uint64 => "uint64",
        ValueDomain::Float32 => "float32",
        ValueDomain::Float64 => "float64",
        ValueDomain::Utf8 => "utf8",
        ValueDomain::Bytes => "bytes",
        ValueDomain::Uuid => "uuid",
        ValueDomain::Timestamp => "timestamp",
        ValueDomain::Jsonb => "jsonb",
        ValueDomain::Null => "null",
        ValueDomain::Histogram => "histogram",
        ValueDomain::Vector { .. } => "vector",
        ValueDomain::Int8 => "int8",
        ValueDomain::Int16 => "int16",
        ValueDomain::Uint8 => "uint8",
        ValueDomain::Uint16 => "uint16",
        ValueDomain::Uint32 => "uint32",
        ValueDomain::Date => "date",
        ValueDomain::DateTime => "datetime",
        ValueDomain::FixedString { .. } => "fixed_string",
        ValueDomain::Int128 => "int128",
        ValueDomain::Int256 => "int256",
        ValueDomain::Uint128 => "uint128",
        ValueDomain::Uint256 => "uint256",
        ValueDomain::Date32 => "date32",
        ValueDomain::DateTime64 { .. } => "datetime64",
        ValueDomain::Decimal { .. } => "decimal",
        ValueDomain::Enum8 { .. } => "enum8",
        ValueDomain::Enum16 { .. } => "enum16",
        ValueDomain::Ipv4 => "ipv4",
        ValueDomain::Ipv6 => "ipv6",
        ValueDomain::Point => "point",
        ValueDomain::Ring => "ring",
        ValueDomain::Polygon => "polygon",
        ValueDomain::MultiPolygon => "multipolygon",
        ValueDomain::Nullable { .. } => "nullable",
        ValueDomain::LowCardinality { .. } => "low_cardinality",
        ValueDomain::Array { .. } => "array",
        ValueDomain::Tuple { .. } => "tuple",
        ValueDomain::Map { .. } => "map",
        ValueDomain::Json { .. } => "json",
        ValueDomain::Variant { .. } => "variant",
        ValueDomain::Dynamic { .. } => "dynamic",
        ValueDomain::AggregateFunction { .. } => "aggregate_function",
        ValueDomain::SimpleAggregateFunction { .. } => "simple_aggregate_function",
    }
}

impl PartialEq for SampleValue {
    /// Exact equality: two floats are equal when their bit patterns are equal, so
    /// a stored `-0.0` is not silently mistaken for `0.0` and a NaN round-trips.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::F64(left), Self::F64(right)) => left.to_bits() == right.to_bits(),
            (Self::I64(left), Self::I64(right)) => left == right,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Str(left), Self::Str(right)) => left == right,
            (Self::Histogram(left), Self::Histogram(right)) => left == right,
            (Self::Stale, Self::Stale) => true,
            _ => false,
        }
    }
}

impl Eq for SampleValue {}

/// A trace exemplar attached to a sample (`021` US7; stored only when the
/// container opts in).
#[derive(Debug, Clone, PartialEq)]
pub struct Exemplar {
    pub labels: crate::model::series::Labels,
    pub ts: i64,
    pub value: f64,
    pub trace_id: Option<String>,
}

impl Exemplar {
    /// The canonical JSON form (`021` US7/T184): labels, timestamp, value and the
    /// trace id when one was carried.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "labels": self.labels.to_map(),
            "ts": { "$t": self.ts },
            "value": self.value,
            "trace_id": self.trace_id,
        })
    }
}

/// The `expires_at` sentinel meaning "this row never expires" (`021` T223).
///
/// `Option<i64>` is 16 bytes because `i64` has no niche, and the row budget is
/// 56 bytes; the part writer has always encoded `i64::MAX` as "no expiry", so the
/// in-memory row uses the same sentinel through [`Sample::expires_at`].
pub const NO_EXPIRY_MS: i64 = i64::MAX;

/// One appended/stored sample (`021` data-model §4).
///
/// Layout (`021` T223): `ts` 8 + `value` 16 + `ordinal` 8 + boxed `exemplar` 8 +
/// packed `expires_at_ms` 8 = **48 bytes**. A plain float row carries neither the
/// histogram payload nor the exemplar inline.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// UTC milliseconds — the primary ordering key within a series.
    pub ts: i64,
    pub value: SampleValue,
    /// The WAL LSN that made this sample durable; doubles as the dedup ordinal
    /// (`021` R6). `0` before the write is assigned an ordinal.
    pub ordinal: u64,
    pub exemplar: Option<Box<Exemplar>>,
    /// Absolute expiry (UTC ms) of the CQL-style per-row TTL, or [`NO_EXPIRY_MS`]
    /// when the row never expires (`021` FR-054). Read it through
    /// [`Sample::expires_at`]: a row with `expires_at <= now` is not returned by
    /// any read path and is removed by the TTL expiry pass.
    expires_at_ms: i64,
}

impl Sample {
    /// A sample with no ordinal yet (the append path assigns the WAL LSN).
    pub fn new(ts: i64, value: SampleValue) -> Self {
        Self {
            ts,
            value,
            ordinal: 0,
            exemplar: None,
            expires_at_ms: NO_EXPIRY_MS,
        }
    }

    /// A float sample; the stale bit pattern becomes [`SampleValue::Stale`].
    pub fn float(ts: i64, value: f64) -> Self {
        Self::new(ts, SampleValue::from_f64(value))
    }

    pub fn with_ordinal(mut self, ordinal: u64) -> Self {
        self.ordinal = ordinal;
        self
    }

    pub fn with_exemplar(mut self, exemplar: Exemplar) -> Self {
        self.exemplar = Some(Box::new(exemplar));
        self
    }

    /// Attach an absolute expiry (`021` TTL, `021` FR-054).
    pub fn with_expiry(mut self, expires_at: i64) -> Self {
        self.expires_at_ms = expires_at;
        self
    }

    /// The absolute per-row TTL expiry, or `None` when the row never expires.
    pub fn expires_at(&self) -> Option<i64> {
        (self.expires_at_ms != NO_EXPIRY_MS).then_some(self.expires_at_ms)
    }

    /// Set (or clear) the absolute per-row TTL expiry.
    pub fn set_expires_at(&mut self, expires_at: Option<i64>) {
        self.expires_at_ms = expires_at.unwrap_or(NO_EXPIRY_MS);
    }

    /// Whether this row has expired at `now`.
    pub fn is_expired(&self, now: i64) -> bool {
        self.expires_at()
            .is_some_and(|expires_at| expires_at <= now)
    }

    /// Whether this sample is the stale marker.
    pub fn is_stale(&self) -> bool {
        self.value.is_stale()
    }

    /// The value as `f64` when representable.
    pub fn as_f64(&self) -> Option<f64> {
        self.value.as_f64()
    }

    /// Validate the value against the declared field domain.
    pub fn validate(&self, field: &str, domain: ValueDomain) -> Result<(), TimeseriesError> {
        self.value.validate(field, domain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stale_marker_is_the_pinned_bit_pattern_and_only_that_nan() {
        assert_eq!(STALE_NAN_BITS, 0x7ff0_0000_0000_0002);
        let stale = f64::from_bits(STALE_NAN_BITS);
        assert!(stale.is_nan());
        assert!(SampleValue::from_f64(stale).is_stale());
        // Any other NaN — including the quiet/negative variants — is a value.
        assert!(!SampleValue::from_f64(f64::NAN).is_stale());
        assert!(!SampleValue::from_f64(f64::from_bits(0x7ff8_0000_0000_0001)).is_stale());
    }

    #[test]
    fn float_values_round_trip_bit_exactly_including_negative_zero() {
        for value in [0.0f64, -0.0, 1.5, -2.25, f64::MIN, f64::MAX, f64::NAN] {
            let sample = Sample::float(7, value);
            assert_eq!(sample.as_f64().map(f64::to_bits), Some(value.to_bits()));
        }
        assert_eq!(SampleValue::F64(-0.0), SampleValue::F64(-0.0));
        assert_ne!(SampleValue::F64(-0.0), SampleValue::F64(0.0));
        assert_eq!(SampleValue::F64(f64::NAN), SampleValue::F64(f64::NAN));
    }

    #[test]
    fn the_domain_check_names_the_field_and_the_constraint() {
        let sample = Sample::new(1, SampleValue::string("nope"));
        let error = sample.validate("value", ValueDomain::Float64).unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.starts_with("value_domain_mismatch"), "{rendered}");
        assert!(rendered.contains("field=value"), "{rendered}");
        assert!(rendered.contains("domain=float64"), "{rendered}");
        assert!(rendered.contains("value_kind=str"), "{rendered}");

        // Every declared kind fits its domain.
        for (value, domain) in [
            (SampleValue::F64(1.0), ValueDomain::Float64),
            (SampleValue::I64(1), ValueDomain::Int64),
            (SampleValue::I64(0), ValueDomain::Uint64),
            (SampleValue::Bool(true), ValueDomain::Bool),
            (SampleValue::string("x"), ValueDomain::Utf8),
            (SampleValue::Stale, ValueDomain::Float64),
        ] {
            assert!(
                value.fits_domain(domain.clone()),
                "{:?} should fit {domain:?}",
                value
            );
        }
        // And the mismatches are refused.
        assert!(!SampleValue::I64(-1).fits_domain(ValueDomain::Uint64));
        assert!(!SampleValue::Bool(true).fits_domain(ValueDomain::Int64));
        assert!(!SampleValue::Stale.fits_domain(ValueDomain::Utf8));
        assert!(!SampleValue::F64(1.0).fits_domain(ValueDomain::Utf8));
    }

    #[test]
    fn an_exemplar_is_carried_on_the_sample_without_changing_the_value() {
        let labels = crate::model::series::Labels::new([
            ("trace".to_string(), "abc".to_string()),
            ("__name__".to_string(), "m".to_string()),
        ])
        .unwrap();
        let exemplar = Exemplar {
            labels,
            ts: 5,
            value: 2.0,
            trace_id: Some("0123456789abcdef".into()),
        };
        let sample = Sample::float(9, 1.0).with_exemplar(exemplar.clone());
        assert_eq!(sample.ordinal, 0);
        assert_eq!(sample.exemplar.as_deref(), Some(&exemplar));
        assert_eq!(sample.as_f64(), Some(1.0));
    }

    #[test]
    fn the_ordinal_is_the_write_ordinal_and_survives_construction() {
        let sample = Sample::float(1, 1.0).with_ordinal(42);
        assert_eq!(sample.ordinal, 42);
        assert_eq!(Sample::float(1, 1.0).ordinal, 0);
    }

    /// T223 (tasks.md §Pinned numeric ceilings, memory-mode overhead): the
    /// in-memory row carries a plain float sample without the histogram buckets
    /// or the exemplar inline. 240 MiB ÷ 4,423,680 `ts-perf-v1` samples = 56.9 B
    /// per sample, so the row is pinned at ≤ 56 B; the layout here is 48 B.
    #[test]
    fn t223_the_float_row_is_pinned_at_fifty_six_bytes() {
        assert_eq!(
            std::mem::size_of::<SampleValue>(),
            16,
            "a plain value must be 16 B (tag + f64), never the histogram's Vecs"
        );
        assert!(
            std::mem::size_of::<Sample>() <= 56,
            "Sample is {} B, over the pinned 56 B row budget",
            std::mem::size_of::<Sample>()
        );
        assert_eq!(
            std::mem::size_of::<Sample>(),
            48,
            "the documented layout (ts 8 + value 16 + ordinal 8 + exemplar 8 + expiry 8)"
        );
        // The exemplar is out of line: a row without one pays a pointer, not the
        // 64-byte labels + trace-id struct.
        let exemplar_free = Sample::float(0, 1.0);
        assert!(exemplar_free.exemplar.is_none());
        assert_eq!(exemplar_free.expires_at(), None);
    }

    /// T223/T054: the packed TTL sentinel round-trips and never collides with a
    /// genuine expiry, and a cleared expiry reads back as "never".
    #[test]
    fn t223_the_packed_per_row_ttl_round_trips() {
        let mut sample = Sample::float(1, 1.0);
        assert_eq!(sample.expires_at(), None);
        assert!(!sample.is_expired(i64::MAX));

        sample.set_expires_at(Some(5_000));
        assert_eq!(sample.expires_at(), Some(5_000));
        assert!(sample.is_expired(5_000));
        assert!(!sample.is_expired(4_999));

        sample.set_expires_at(None);
        assert_eq!(sample.expires_at(), None);
        assert_eq!(Sample::float(1, 1.0).with_expiry(7).expires_at(), Some(7));
    }

    /// T181 (US7.4; FR-021; data-model §4): a native histogram round-trips
    /// bit-exactly through the one value codec the WAL and the part value column
    /// share, including spans and delta-encoded counts.
    #[test]
    fn t181_a_native_histogram_round_trips_through_the_value_codec() {
        let histogram = Histogram {
            count: 9,
            sum: 42.5,
            schema: 2,
            zero_threshold: 0.001,
            zero_count: 1,
            positive_spans: vec![(0, 3), (4, 1)],
            positive_deltas: vec![2, 1, -1, 3],
            negative_spans: vec![(-2, 2)],
            negative_deltas: vec![1, 2],
        };
        let value = SampleValue::histogram_value(histogram.clone());
        assert_eq!(value.kind(), "histogram");

        let bytes = crate::wal::encode_sample_value(&value);
        let decoded = crate::wal::decode_sample_value(&bytes).expect("histogram decodes");
        assert_eq!(decoded, SampleValue::histogram_value(histogram.clone()));

        // The same value also survives a MemTable insert/read unchanged.
        use crate::memtable::{DEFAULT_MAX_AGE_MS, DedupOptions, MemTable};
        use crate::model::options::DedupRule;
        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        table
            .insert(
                1,
                10,
                value.clone(),
                1,
                DedupOptions {
                    enabled: true,
                    rule: DedupRule::LastWriteWins,
                },
            )
            .expect("a histogram is a stored sample");
        let stored = table.get(1, 10).expect("stored");
        assert_eq!(stored.value, value);
    }

    /// T181 (US7.4; FR-021): a histogram written to a non-histogram field is
    /// refused naming the field and the declared constraint, and stores nothing;
    /// the additive histogram domain accepts only a histogram.
    #[test]
    fn t181_a_histogram_on_a_non_histogram_field_is_refused_by_name() {
        let histogram = SampleValue::histogram_value(Histogram::new(3, 1.5));
        let error = histogram
            .validate("value", ValueDomain::Float64)
            .expect_err("a histogram does not fit float64");
        let rendered = error.to_string();
        assert!(rendered.starts_with("value_domain_mismatch"), "{rendered}");
        assert!(rendered.contains("field=value"), "{rendered}");
        assert!(rendered.contains("domain=float64"), "{rendered}");
        assert!(rendered.contains("value_kind=histogram"), "{rendered}");

        // The histogram domain is the only one that accepts it …
        assert!(histogram.fits_domain(ValueDomain::Histogram));
        // … and it accepts nothing else.
        for other in [
            SampleValue::F64(1.0),
            SampleValue::I64(1),
            SampleValue::Bool(true),
            SampleValue::string("x"),
            SampleValue::Stale,
        ] {
            assert!(
                !other.fits_domain(ValueDomain::Histogram),
                "{other:?} must not fit the histogram domain"
            );
        }
    }

    /// T181 (US7.4; FR-119; data-model §4): the stale marker stays valid only on
    /// the float field, never on the histogram or a scalar field.
    #[test]
    fn t181_stale_is_valid_only_on_the_float_field() {
        assert!(SampleValue::Stale.fits_domain(ValueDomain::Float64));
        assert!(SampleValue::Stale.fits_domain(ValueDomain::Float32));
        assert!(!SampleValue::Stale.fits_domain(ValueDomain::Histogram));
        for domain in [
            ValueDomain::Int64,
            ValueDomain::Int32,
            ValueDomain::Uint64,
            ValueDomain::Bool,
            ValueDomain::Utf8,
        ] {
            assert!(!SampleValue::Stale.fits_domain(domain.clone()), "{domain:?}");
        }
    }

    /// T181/T183: the bucket grid and the cumulative view the histogram helpers
    /// consume. `schema = 1` puts the upper edge of bucket `index` at
    /// `2^((index + 1) / 2)`; the delta counts are absolute per bucket, so the
    /// cumulative view is their running sum.
    #[test]
    fn t181_the_cumulative_bucket_view_matches_the_exponential_grid() {
        // Buckets 0,1,2 => (1, √2], (√2, 2], (2, 2√2]; counts 1,3,2.
        let histogram = Histogram {
            count: 6,
            sum: 15.0,
            schema: 1,
            zero_threshold: 0.0,
            zero_count: 0,
            positive_spans: vec![(0, 3)],
            positive_deltas: vec![1, 2, -1],
            negative_spans: Vec::new(),
            negative_deltas: Vec::new(),
        };
        let buckets = histogram.cumulative_buckets();
        assert_eq!(buckets.len(), 3);
        assert!(
            (buckets[0].0 - (2.0f64).powf(0.5)).abs() < 1e-9,
            "{buckets:?}"
        );
        assert_eq!(buckets[0].1, 1.0);
        assert!((buckets[1].0 - 2.0).abs() < 1e-9, "{buckets:?}");
        assert_eq!(buckets[1].1, 4.0);
        assert!(
            (buckets[2].0 - (2.0f64).powf(1.5)).abs() < 1e-9,
            "{buckets:?}"
        );
        assert_eq!(buckets[2].1, 6.0);
        assert_eq!(histogram.observations(), 6.0);

        // A negative bucket's bound is its numeric upper edge and precedes zero.
        let signed = Histogram {
            count: 3,
            sum: -3.0,
            schema: 0,
            zero_threshold: 0.5,
            zero_count: 1,
            positive_spans: vec![(0, 1)],
            positive_deltas: vec![1],
            negative_spans: vec![(0, 1)],
            negative_deltas: vec![1],
        };
        let buckets = signed.cumulative_buckets();
        let bounds: Vec<f64> = buckets.iter().map(|(bound, _)| *bound).collect();
        assert_eq!(bounds, vec![-1.0, 0.5, 2.0]);
        assert_eq!(
            buckets.iter().map(|(_, count)| *count).collect::<Vec<_>>(),
            vec![1.0, 2.0, 3.0]
        );
    }

    /// T117 (FR-119; R11): the marker is a **stored** sample — it occupies its
    /// timestamp's partition and is byte-accounted, so whole-partition retention
    /// drops it by time rather than by value kind (the WAL round-trip of the same
    /// value kind is `wal::tests::an_append_body_round_trips_every_sample_kind`)
    /// — and no ordinary write path produces it.
    #[test]
    fn the_stale_marker_is_stored_counted_and_never_produced_by_a_normal_write() {
        use crate::memtable::{DEFAULT_MAX_AGE_MS, DedupOptions, MemTable};
        use crate::model::options::DedupRule;

        let marker = Sample::new(1_700_000_000_000, SampleValue::stale_marker());
        assert!(marker.is_stale());
        assert_eq!(marker.as_f64(), None);

        // A normal float write — even a NaN or an infinity — never yields the
        // marker; only the pinned bit pattern does.
        for value in [0.0, 1.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!Sample::float(1, value).is_stale(), "{value}");
        }

        // The marker lives in the same partition grid as any value, so a
        // partition holding only markers is still a non-empty partition for
        // retention.
        let partition = crate::partition::Partition::for_timestamp(marker.ts, 86_400_000);
        assert!(partition.contains(marker.ts));

        let mut table = MemTable::new(1 << 20, DEFAULT_MAX_AGE_MS);
        table
            .insert(
                7,
                marker.ts,
                marker.value.clone(),
                1,
                DedupOptions {
                    enabled: true,
                    rule: DedupRule::LastWriteWins,
                },
            )
            .expect("a marker is inserted like any sample");
        assert_eq!(table.len(), 1, "a marker is a stored sample, not a hole");
        assert!(table.bytes() >= 16, "and it is byte-accounted");

        let flushed = table.flush(1).expect("a marker flushes into a run");
        let stored: Vec<_> = flushed
            .range(7, marker.ts, marker.ts.saturating_add(1))
            .collect();
        assert_eq!(stored.len(), 1);
        assert!(stored[0].is_stale(), "{stored:?}");
    }

    /// T027: `domain_name` has an explicit arm for every additive columnar
    /// domain, so a future domain cannot silently reuse a name.
    #[test]
    fn domain_name_covers_every_columnar_domain() {
        assert_eq!(domain_name(ValueDomain::Int8), "int8");
        assert_eq!(domain_name(ValueDomain::Int16), "int16");
        assert_eq!(domain_name(ValueDomain::Uint8), "uint8");
        assert_eq!(domain_name(ValueDomain::Uint16), "uint16");
        assert_eq!(domain_name(ValueDomain::Uint32), "uint32");
        assert_eq!(domain_name(ValueDomain::Date), "date");
        assert_eq!(domain_name(ValueDomain::DateTime), "datetime");
        assert_eq!(
            domain_name(ValueDomain::FixedString { len: 8 }),
            "fixed_string"
        );
        assert_eq!(domain_name(ValueDomain::Int64), "int64");
    }
}
