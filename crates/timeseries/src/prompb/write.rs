//! prompb `WriteRequest` message set (021 FR-070; T090/T100).
//!
//! The messages stock Prometheus sends over remote write, decoded by the
//! in-house wire codec in [`super::wire`]. No `prost`, no codegen.
//!
//! ## Mapping to the engine
//!
//! [`WriteRequest::to_append_args`] is the **only** conversion point: labels
//! become [`Labels`], a sample becomes [`Sample::float`] (the pinned stale bit
//! pattern becomes [`SampleValue::Stale`], every other NaN stays a value), and an
//! exemplar is attached to the sample carrying its timestamp.
//!
//! Native histograms are carried on the wire by this codec and materialise as the
//! additive `histogram` value kind (`021` US7); the container's declared value
//! domain decides whether the write is accepted, and a histogram on a scalar
//! field is refused by name. Silently dropping a histogram is exactly what
//! FR-070 forbids.

use bytes::Bytes;

use crate::error::TimeseriesError;
use crate::model::sample::Sample as EngineSample;
use crate::model::sample::SampleValue;
use crate::model::series::Labels;
use crate::{AppendArgs, AppendSeries};

use super::wire::{
    Message, WIRE_TYPE_FIXED64, WIRE_TYPE_LEN, WIRE_TYPE_VARINT, WireError, WireReader, WireWriter,
};

/// One prompb label pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub name: String,
    pub value: String,
}

impl Message for Label {
    fn encode(&self, writer: &mut WireWriter) {
        writer.write_string(1, &self.name);
        writer.write_string(2, &self.value);
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut name = String::new();
        let mut value = String::new();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    name = reader.read_string(field)?;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    value = reader.read_string(field)?;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(Self { name, value })
    }
}

/// One prompb sample: a `double` value and an `int64` timestamp in ms.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub value: f64,
    pub timestamp: i64,
}

impl Message for Sample {
    fn encode(&self, writer: &mut WireWriter) {
        writer.write_double(1, self.value);
        writer.write_int64(2, self.timestamp);
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut value = 0.0f64;
        let mut timestamp = 0i64;
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_FIXED64, wire_type)?;
                    value = reader.read_double()?;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    timestamp = reader.read_varint()? as i64;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(Self { value, timestamp })
    }
}

/// One prompb exemplar: labels, a `double` value and a timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct Exemplar {
    pub labels: Vec<Label>,
    pub value: f64,
    pub timestamp: i64,
}

impl Message for Exemplar {
    fn encode(&self, writer: &mut WireWriter) {
        for label in &self.labels {
            writer.write_message(1, label);
        }
        writer.write_double(2, self.value);
        writer.write_int64(3, self.timestamp);
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut labels = Vec::new();
        let mut value = 0.0f64;
        let mut timestamp = 0i64;
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    labels.push(Label::decode(&mut WireReader::from_slice(payload))?);
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_FIXED64, wire_type)?;
                    value = reader.read_double()?;
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    timestamp = reader.read_varint()? as i64;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(Self {
            labels,
            value,
            timestamp,
        })
    }
}

/// The prompb `BucketSpan` of a native histogram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BucketSpan {
    pub offset: i32,
    pub length: u32,
}

impl Message for BucketSpan {
    fn encode(&self, writer: &mut WireWriter) {
        writer.write_sint32(1, self.offset);
        if self.length != 0 {
            writer.write_uint(2, u64::from(self.length));
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut span = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    span.offset = reader.read_sint32()?;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    span.length = reader.read_varint()? as u32;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(span)
    }
}

/// One prompb native histogram (`021` US7). Carried faithfully and materialised
/// by the ingest path as [`crate::model::sample::SampleValue::Histogram`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Histogram {
    pub count: u64,
    pub sum: f64,
    pub schema: i32,
    pub zero_threshold: f64,
    pub zero_count: u64,
    pub negative_spans: Vec<BucketSpan>,
    pub negative_deltas: Vec<i64>,
    pub negative_counts: Vec<f64>,
    pub positive_spans: Vec<BucketSpan>,
    pub positive_deltas: Vec<i64>,
    pub positive_counts: Vec<f64>,
    /// The sample timestamp in UTC milliseconds (prompb field 15).
    pub timestamp: i64,
}

impl Message for Histogram {
    fn encode(&self, writer: &mut WireWriter) {
        if self.count != 0 {
            writer.write_uint(1, self.count);
        }
        if self.sum != 0.0 {
            writer.write_double(2, self.sum);
        }
        if self.schema != 0 {
            writer.write_sint32(3, self.schema);
        }
        if self.zero_threshold != 0.0 {
            writer.write_double(4, self.zero_threshold);
        }
        if self.zero_count != 0 {
            writer.write_uint(5, self.zero_count);
        }
        for span in &self.negative_spans {
            writer.write_message(6, span);
        }
        writer.write_packed_sint64s(7, &self.negative_deltas);
        writer.write_packed_doubles(8, &self.negative_counts);
        for span in &self.positive_spans {
            writer.write_message(9, span);
        }
        writer.write_packed_sint64s(10, &self.positive_deltas);
        writer.write_packed_doubles(11, &self.positive_counts);
        if self.timestamp != 0 {
            writer.write_int64(15, self.timestamp);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut histogram = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    histogram.count = reader.read_varint()?;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_FIXED64, wire_type)?;
                    histogram.sum = reader.read_double()?;
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    histogram.schema = reader.read_sint32()?;
                }
                4 => {
                    reader.expect(field, WIRE_TYPE_FIXED64, wire_type)?;
                    histogram.zero_threshold = reader.read_double()?;
                }
                5 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    histogram.zero_count = reader.read_varint()?;
                }
                6 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    histogram
                        .negative_spans
                        .push(BucketSpan::decode(&mut WireReader::from_slice(payload))?);
                }
                7 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    histogram
                        .negative_deltas
                        .extend(WireWriter::read_packed_sint64s(payload)?);
                }
                8 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    histogram
                        .negative_counts
                        .extend(WireWriter::read_packed_doubles(payload)?);
                }
                9 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    histogram
                        .positive_spans
                        .push(BucketSpan::decode(&mut WireReader::from_slice(payload))?);
                }
                10 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    histogram
                        .positive_deltas
                        .extend(WireWriter::read_packed_sint64s(payload)?);
                }
                11 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    histogram
                        .positive_counts
                        .extend(WireWriter::read_packed_doubles(payload)?);
                }
                15 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    histogram.timestamp = reader.read_varint()? as i64;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(histogram)
    }
}

/// One prompb `TimeSeries`: labels, samples, exemplars and histograms.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TimeSeries {
    pub labels: Vec<Label>,
    pub samples: Vec<Sample>,
    pub exemplars: Vec<Exemplar>,
    pub histograms: Vec<Histogram>,
}

impl Message for TimeSeries {
    fn encode(&self, writer: &mut WireWriter) {
        for label in &self.labels {
            writer.write_message(1, label);
        }
        for sample in &self.samples {
            writer.write_message(2, sample);
        }
        for exemplar in &self.exemplars {
            writer.write_message(3, exemplar);
        }
        for histogram in &self.histograms {
            writer.write_message(4, histogram);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut series = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    series
                        .labels
                        .push(Label::decode(&mut WireReader::from_slice(payload))?);
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    series
                        .samples
                        .push(Sample::decode(&mut WireReader::from_slice(payload))?);
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    series
                        .exemplars
                        .push(Exemplar::decode(&mut WireReader::from_slice(payload))?);
                }
                4 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    series
                        .histograms
                        .push(Histogram::decode(&mut WireReader::from_slice(payload))?);
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(series)
    }
}

/// The prompb metadata type enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetricMetadataType {
    #[default]
    Unknown = 0,
    Counter = 1,
    Gauge = 2,
    Histogram = 3,
    GaugeHistogram = 4,
    Summary = 5,
    Info = 6,
    StateSet = 7,
    Untyped = 8,
}

impl MetricMetadataType {
    pub fn from_i32(value: i32) -> Option<Self> {
        Some(match value {
            0 => Self::Unknown,
            1 => Self::Counter,
            2 => Self::Gauge,
            3 => Self::Histogram,
            4 => Self::GaugeHistogram,
            5 => Self::Summary,
            6 => Self::Info,
            7 => Self::StateSet,
            8 => Self::Untyped,
            _ => return None,
        })
    }

    /// The `/api/v1/metadata` `type` string, as Prometheus renders it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
            Self::GaugeHistogram => "gaugehistogram",
            Self::Summary => "summary",
            Self::Info => "info",
            Self::StateSet => "stateset",
            Self::Untyped => "untyped",
        }
    }
}

/// One prompb `MetricMetadata` entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetricMetadata {
    pub metric_type: MetricMetadataType,
    pub metric_family_name: String,
    pub help: String,
    pub unit: String,
}

impl Message for MetricMetadata {
    fn encode(&self, writer: &mut WireWriter) {
        if self.metric_type != MetricMetadataType::Unknown {
            writer.write_enum(1, self.metric_type as i32);
        }
        writer.write_string(2, &self.metric_family_name);
        writer.write_string(4, &self.help);
        writer.write_string(5, &self.unit);
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut metadata = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    let raw = reader.read_varint()? as i32;
                    // An unknown enum value is metadata, never a hard failure.
                    metadata.metric_type =
                        MetricMetadataType::from_i32(raw).unwrap_or(MetricMetadataType::Unknown);
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    metadata.metric_family_name = reader.read_string(field)?;
                }
                4 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    metadata.help = reader.read_string(field)?;
                }
                5 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    metadata.unit = reader.read_string(field)?;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(metadata)
    }
}

/// The prompb `WriteRequest`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WriteRequest {
    pub timeseries: Vec<TimeSeries>,
    pub metadata: Vec<MetricMetadata>,
}

impl Message for WriteRequest {
    fn encode(&self, writer: &mut WireWriter) {
        for series in &self.timeseries {
            writer.write_message(1, series);
        }
        for metadata in &self.metadata {
            writer.write_message(3, metadata);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut request = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    request
                        .timeseries
                        .push(TimeSeries::decode(&mut WireReader::from_slice(payload))?);
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    request
                        .metadata
                        .push(MetricMetadata::decode(&mut WireReader::from_slice(
                            payload,
                        ))?);
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(request)
    }
}

impl WriteRequest {
    /// Decode a complete remote-write body.
    pub fn from_bytes(bytes: &Bytes) -> Result<Self, WireError> {
        Self::decode_bytes(bytes)
    }

    /// The distinct label sets of this request, in declaration order. Routing
    /// evaluates them per series (`021` FR-117).
    pub fn series_labels(&self) -> Result<Vec<Labels>, TimeseriesError> {
        self.timeseries.iter().map(TimeSeries::to_labels).collect()
    }

    /// Map the request onto the engine's `append` arguments (`021` FR-060).
    ///
    /// A native histogram becomes a histogram sample, an exemplar rides on the
    /// sample carrying its timestamp, and the container's declared domain decides
    /// whether the engine accepts the value (`021` US7).
    pub fn to_append_args(&self) -> Result<AppendArgs, TimeseriesError> {
        let mut series = Vec::with_capacity(self.timeseries.len());
        for entry in &self.timeseries {
            series.push(entry.to_append_series()?);
        }
        Ok(AppendArgs::new(series))
    }

    /// The metadata for one metric family, if the request carried it.
    pub fn metadata_for(&self, metric: &str) -> Option<&MetricMetadata> {
        self.metadata
            .iter()
            .find(|entry| entry.metric_family_name == metric)
    }
}

impl TimeSeries {
    /// The canonical label set, refusing an invalid name and a duplicate label.
    pub fn to_labels(&self) -> Result<Labels, TimeseriesError> {
        Labels::new(
            self.labels
                .iter()
                .map(|label| (label.name.clone(), label.value.clone())),
        )
    }

    /// One `TimeSeries` as an `append` series.
    ///
    /// Samples and native histograms both become engine samples; a histogram is
    /// the additive `histogram` value kind, so the container's declared value
    /// domain decides whether it is accepted (`021` US7). An exemplar is attached
    /// to the sample carrying its timestamp.
    pub fn to_append_series(&self) -> Result<AppendSeries, TimeseriesError> {
        let labels = self.to_labels()?;
        let mut samples: Vec<EngineSample> = self
            .samples
            .iter()
            .map(|sample| EngineSample::float(sample.timestamp, sample.value))
            .collect();
        for histogram in &self.histograms {
            samples.push(EngineSample::new(
                histogram.timestamp,
                SampleValue::histogram_value(histogram.to_engine()),
            ));
        }
        samples.sort_by_key(|sample| sample.ts);
        for exemplar in &self.exemplars {
            let exemplar_labels = Labels::new(
                exemplar
                    .labels
                    .iter()
                    .map(|label| (label.name.clone(), label.value.clone())),
            )?;
            let target = samples
                .iter_mut()
                .find(|sample| sample.ts == exemplar.timestamp);
            let Some(target) = target else {
                // An exemplar without its sample cannot be attached to a value;
                // refusing names it instead of storing a floating exemplar.
                return Err(TimeseriesError::DialectUnsupported {
                    dialect: "prometheus".into(),
                    element: format!(
                        "exemplar at ts={} with no sample in the same series",
                        exemplar.timestamp
                    ),
                });
            };
            let trace_id = exemplar
                .labels
                .iter()
                .find(|label| label.name == "trace_id")
                .map(|label| label.value.clone());
            target.exemplar = Some(Box::new(crate::model::sample::Exemplar {
                labels: exemplar_labels,
                ts: exemplar.timestamp,
                value: exemplar.value,
                trace_id,
            }));
        }
        AppendSeries::new(labels, samples)
    }

    /// Build a prompb series from the engine's read result.
    ///
    /// Float samples go to `samples`, histogram samples to `histograms`, and every
    /// stored exemplar to `exemplars` — so a read-back is the same request shape a
    /// client wrote (`021` US7).
    pub fn from_engine(labels: &Labels, samples: &[EngineSample]) -> Self {
        let mut prompb_samples = Vec::new();
        let mut histograms = Vec::new();
        let mut exemplars = Vec::new();
        for sample in samples {
            match &sample.value {
                SampleValue::Histogram(histogram) => {
                    histograms.push(Histogram::from_engine(histogram, sample.ts));
                }
                _ => {
                    if let Some(value) = sample.as_f64() {
                        prompb_samples.push(Sample {
                            value,
                            timestamp: sample.ts,
                        });
                    }
                }
            }
            if let Some(exemplar) = &sample.exemplar {
                let mut labels: Vec<Label> = exemplar
                    .labels
                    .iter()
                    .map(|(name, value)| Label {
                        name: name.to_string(),
                        value: value.to_string(),
                    })
                    .collect();
                if let Some(trace_id) = &exemplar.trace_id {
                    if !labels.iter().any(|label| label.name == "trace_id") {
                        labels.push(Label {
                            name: "trace_id".into(),
                            value: trace_id.clone(),
                        });
                    }
                }
                exemplars.push(Exemplar {
                    labels,
                    value: exemplar.value,
                    timestamp: exemplar.ts,
                });
            }
        }
        Self {
            labels: labels
                .to_map()
                .into_iter()
                .map(|(name, value)| Label { name, value })
                .collect(),
            samples: prompb_samples,
            exemplars,
            histograms,
        }
    }
}

impl Histogram {
    /// The engine value this wire histogram carries (`021` US7).
    ///
    /// The wire may send absolute per-bucket `*_counts` instead of deltas; those
    /// are converted to the delta form the engine stores, so the stored shape is
    /// one and a read-back emits deltas unchanged.
    pub fn to_engine(&self) -> crate::model::sample::Histogram {
        crate::model::sample::Histogram {
            count: self.count,
            sum: self.sum,
            schema: self.schema,
            zero_threshold: self.zero_threshold,
            zero_count: self.zero_count,
            positive_spans: spans(&self.positive_spans),
            positive_deltas: deltas(&self.positive_counts, &self.positive_deltas),
            negative_spans: spans(&self.negative_spans),
            negative_deltas: deltas(&self.negative_counts, &self.negative_deltas),
        }
    }

    /// The wire histogram for a stored engine value (`021` US7).
    pub fn from_engine(histogram: &crate::model::sample::Histogram, timestamp: i64) -> Self {
        Self {
            count: histogram.count,
            sum: histogram.sum,
            schema: histogram.schema,
            zero_threshold: histogram.zero_threshold,
            zero_count: histogram.zero_count,
            negative_spans: wire_spans(&histogram.negative_spans),
            negative_deltas: histogram.negative_deltas.clone(),
            negative_counts: Vec::new(),
            positive_spans: wire_spans(&histogram.positive_spans),
            positive_deltas: histogram.positive_deltas.clone(),
            positive_counts: Vec::new(),
            timestamp,
        }
    }
}

fn spans(spans: &[BucketSpan]) -> Vec<(i32, u32)> {
    spans
        .iter()
        .map(|span| (span.offset, span.length))
        .collect()
}

fn wire_spans(spans: &[(i32, u32)]) -> Vec<BucketSpan> {
    spans
        .iter()
        .map(|(offset, length)| BucketSpan {
            offset: *offset,
            length: *length,
        })
        .collect()
}

/// Use the sent deltas when present, otherwise convert absolute counts into the
/// delta form the engine stores.
fn deltas(counts: &[f64], deltas: &[i64]) -> Vec<i64> {
    if !deltas.is_empty() || counts.is_empty() {
        return deltas.to_vec();
    }
    let mut out = Vec::with_capacity(counts.len());
    let mut previous = 0i64;
    for count in counts {
        let absolute = if count.is_finite() {
            count.round() as i64
        } else {
            0
        };
        out.push(absolute - previous);
        previous = absolute;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::SampleValue;

    /// The hex fixtures are generated independently of this encoder by
    /// `tests/prompb/generate.py` and committed (`021` T090).
    fn fixture(name: &str) -> Bytes {
        let text = match name {
            "write_request" => include_str!("../../tests/prompb/write_request.hex"),
            other => panic!("unknown fixture {other}"),
        };
        Bytes::from(parse_hex(text))
    }

    fn parse_hex(text: &str) -> Vec<u8> {
        text.lines()
            .map(|line| line.split('#').next().unwrap_or(""))
            .flat_map(|line| line.split_whitespace())
            .map(|byte| u8::from_str_radix(byte, 16).expect("hex byte"))
            .collect()
    }

    /// The golden `WriteRequest`: two series, one exemplar, one metadata entry.
    fn golden_request() -> WriteRequest {
        WriteRequest {
            timeseries: vec![
                TimeSeries {
                    labels: vec![
                        Label {
                            name: "__name__".into(),
                            value: "http_requests_total".into(),
                        },
                        Label {
                            name: "host".into(),
                            value: "h1".into(),
                        },
                        Label {
                            name: "job".into(),
                            value: "api".into(),
                        },
                    ],
                    samples: vec![
                        Sample {
                            value: 1.5,
                            timestamp: 1_704_067_200_000,
                        },
                        Sample {
                            value: 2.25,
                            timestamp: 1_704_067_210_000,
                        },
                    ],
                    exemplars: vec![Exemplar {
                        labels: vec![Label {
                            name: "trace_id".into(),
                            value: "abc".into(),
                        }],
                        value: 2.25,
                        timestamp: 1_704_067_210_000,
                    }],
                    histograms: Vec::new(),
                },
                TimeSeries {
                    labels: vec![
                        Label {
                            name: "__name__".into(),
                            value: "up".into(),
                        },
                        Label {
                            name: "job".into(),
                            value: "node".into(),
                        },
                    ],
                    samples: vec![Sample {
                        value: 1.0,
                        timestamp: 1_704_067_200_000,
                    }],
                    exemplars: Vec::new(),
                    histograms: Vec::new(),
                },
            ],
            metadata: vec![MetricMetadata {
                metric_type: MetricMetadataType::Counter,
                metric_family_name: "http_requests_total".into(),
                help: "Total requests".into(),
                unit: "requests".into(),
            }],
        }
    }

    /// T090: the golden `WriteRequest` decodes from committed bytes field by
    /// field and re-encodes to the identical bytes.
    #[test]
    fn t090_write_request_roundtrips_against_the_golden_fixture() {
        let bytes = fixture("write_request");
        let decoded = WriteRequest::from_bytes(&bytes).expect("golden WriteRequest decodes");
        assert_eq!(decoded, golden_request());
        assert_eq!(
            decoded.encode_to_bytes(),
            bytes,
            "re-encoding must be stable"
        );

        // Every nested message survives on its own, too.
        let series = &decoded.timeseries[0];
        assert_eq!(
            series.to_labels().unwrap().metric_name(),
            Some("http_requests_total")
        );
        assert_eq!(series.samples.len(), 2);
        assert_eq!(series.exemplars.len(), 1);
        assert_eq!(series.exemplars[0].labels[0].name, "trace_id");
        assert_eq!(decoded.metadata[0].metric_type.as_str(), "counter");
        assert_eq!(
            decoded.metadata_for("http_requests_total"),
            Some(&decoded.metadata[0])
        );
        assert!(decoded.metadata_for("absent").is_none());
    }

    /// T090: a truncated body is a named decode error, never a panic and never
    /// a partially applied request.
    #[test]
    fn t090_a_truncated_write_request_is_refused() {
        let bytes = fixture("write_request");
        for cut in [1usize, 4, bytes.len() / 2, bytes.len() - 1] {
            let truncated = bytes.slice(..cut);
            let error = WriteRequest::from_bytes(&truncated).expect_err("must refuse");
            assert!(
                matches!(
                    error,
                    WireError::Truncated { .. } | WireError::LengthOverflow { .. }
                ),
                "cut {cut}: {error:?}"
            );
        }
    }

    /// T100: the append mapping recognises the stale marker, carries exemplars
    /// onto their sample and materialises a native histogram as a histogram.
    #[test]
    fn t100_write_request_maps_onto_the_engine_append_model() {
        let decoded = WriteRequest::from_bytes(&fixture("write_request")).unwrap();
        let args = decoded.to_append_args().expect("float request maps");
        assert_eq!(args.series.len(), 2);
        assert_eq!(
            args.series[0].labels.metric_name(),
            Some("http_requests_total")
        );
        assert_eq!(args.series[0].samples.len(), 2);
        assert_eq!(args.series[0].samples[0].value, SampleValue::F64(1.5));
        assert_eq!(args.series[0].samples[0].ts, 1_704_067_200_000);
        let exemplar = args.series[0].samples[1]
            .exemplar
            .as_ref()
            .expect("exemplar attached to its sample");
        assert_eq!(exemplar.value, 2.25);
        assert_eq!(exemplar.ts, 1_704_067_210_000);
        assert!(args.series[0].samples[0].exemplar.is_none());

        // The stale marker is a first-class ingest kind, not a NaN value.
        let stale = WriteRequest {
            timeseries: vec![TimeSeries {
                labels: vec![Label {
                    name: "__name__".into(),
                    value: "m".into(),
                }],
                samples: vec![Sample {
                    value: f64::from_bits(crate::model::sample::STALE_NAN_BITS),
                    timestamp: 10,
                }],
                ..Default::default()
            }],
            metadata: Vec::new(),
        };
        let args = stale.to_append_args().unwrap();
        assert!(args.series[0].samples[0].value.is_stale());

        // A native histogram is now a first-class ingest value (`021` US7): it
        // becomes a histogram sample carrying the wire metadata.
        let histogram = WriteRequest {
            timeseries: vec![TimeSeries {
                labels: vec![Label {
                    name: "__name__".into(),
                    value: "h".into(),
                }],
                histograms: vec![Histogram {
                    count: 3,
                    sum: 4.5,
                    timestamp: 42,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            metadata: Vec::new(),
        };
        let args = histogram.to_append_args().expect("histogram accepted");
        assert_eq!(args.series[0].samples.len(), 1);
        assert_eq!(args.series[0].samples[0].ts, 42);
        assert_eq!(
            args.series[0].samples[0].value.kind(),
            "histogram",
            "the wire histogram reaches the engine as a histogram value"
        );
    }

    /// T100: an exemplar whose sample is absent is refused naming it rather
    /// than stored detached.
    #[test]
    fn t100_a_detached_exemplar_is_refused() {
        let request = WriteRequest {
            timeseries: vec![TimeSeries {
                labels: vec![Label {
                    name: "__name__".into(),
                    value: "m".into(),
                }],
                samples: vec![Sample {
                    value: 1.0,
                    timestamp: 1,
                }],
                exemplars: vec![Exemplar {
                    labels: Vec::new(),
                    value: 1.0,
                    timestamp: 99,
                }],
                histograms: Vec::new(),
            }],
            metadata: Vec::new(),
        };
        let error = request.to_append_args().unwrap_err();
        assert!(error.to_string().contains("ts=99"), "{error}");
    }

    /// T090: every histogram field (spans, packed deltas, packed counts)
    /// round-trips, including negative and zero values.
    #[test]
    fn t090_histogram_carries_every_field_on_the_wire() {
        let histogram = Histogram {
            count: 9,
            sum: 12.5,
            schema: -1,
            zero_threshold: 0.001,
            zero_count: 2,
            negative_spans: vec![BucketSpan {
                offset: -2,
                length: 3,
            }],
            negative_deltas: vec![1, -2, 3],
            negative_counts: vec![1.0, 2.5],
            positive_spans: vec![BucketSpan {
                offset: 0,
                length: 2,
            }],
            positive_deltas: vec![-1, 4],
            positive_counts: vec![0.5, 1.5],
            timestamp: 1_704_067_210_000,
        };
        let bytes = histogram.encode_to_bytes();
        let decoded = Histogram::decode_bytes(&bytes).unwrap();
        assert_eq!(decoded, histogram);
    }
}
