//! prompb `ReadRequest`/`ReadResponse` message set (021 FR-070; T090/T100).
//!
//! Remote read is the mirror of remote write: the client sends the queries it
//! wants (a matcher set plus a time range) and receives `QueryResult`s. The
//! handler fills the response through the engine's `range` and serialises it
//! here, so a partially satisfied request is simply never encoded (`021`
//! contracts/prometheus-http §7).

use bytes::Bytes;

use crate::RangeSeries;
use crate::error::TimeseriesError;
use crate::model::selector::{MatchOp, Matcher};
use crate::model::series::Labels;

use super::wire::{Message, WIRE_TYPE_LEN, WIRE_TYPE_VARINT, WireError, WireReader, WireWriter};
use super::write::{Label, TimeSeries};

/// The prompb matcher type enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatcherType {
    #[default]
    Eq = 0,
    Neq = 1,
    Re = 2,
    Nre = 3,
}

impl MatcherType {
    pub fn from_i32(value: i32) -> Option<Self> {
        Some(match value {
            0 => Self::Eq,
            1 => Self::Neq,
            2 => Self::Re,
            3 => Self::Nre,
            _ => return None,
        })
    }

    /// The engine's matcher operator.
    pub fn to_match_op(self) -> MatchOp {
        match self {
            Self::Eq => MatchOp::Eq,
            Self::Neq => MatchOp::NotEq,
            Self::Re => MatchOp::Regex,
            Self::Nre => MatchOp::NotRegex,
        }
    }

    /// The prompb id of an engine matcher operator.
    pub fn from_match_op(op: MatchOp) -> Self {
        match op {
            MatchOp::Eq => Self::Eq,
            MatchOp::NotEq => Self::Neq,
            MatchOp::Regex => Self::Re,
            MatchOp::NotRegex => Self::Nre,
        }
    }
}

/// One prompb `LabelMatcher`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelMatcher {
    pub matcher_type: MatcherType,
    pub name: String,
    pub value: String,
}

impl Message for LabelMatcher {
    fn encode(&self, writer: &mut WireWriter) {
        if self.matcher_type != MatcherType::Eq {
            writer.write_enum(1, self.matcher_type as i32);
        }
        writer.write_string(2, &self.name);
        writer.write_string(3, &self.value);
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut matcher = Self {
            matcher_type: MatcherType::Eq,
            name: String::new(),
            value: String::new(),
        };
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    let raw = reader.read_varint()? as i32;
                    matcher.matcher_type = MatcherType::from_i32(raw)
                        .ok_or(WireError::UnknownEnumValue { field, value: raw })?;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    matcher.name = reader.read_string(field)?;
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    matcher.value = reader.read_string(field)?;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(matcher)
    }
}

impl LabelMatcher {
    /// The engine matcher, validated by the same rules as a query selector.
    pub fn to_matcher(&self) -> Result<Matcher, TimeseriesError> {
        Matcher::new(
            self.name.clone(),
            self.matcher_type.to_match_op(),
            self.value.clone(),
        )
    }

    /// The Prometheus text form (`name="value"`, `name=~"regex"`), for refusals
    /// and for the `match[]` parameter.
    pub fn render(&self) -> String {
        let op = match self.matcher_type {
            MatcherType::Eq => "=",
            MatcherType::Neq => "!=",
            MatcherType::Re => "=~",
            MatcherType::Nre => "!~",
        };
        format!("{}{}\"{}\"", self.name, op, self.value)
    }
}

/// The prompb `ReadHints`. Carried for compatibility; the engine's step is the
/// query's own (`021` contracts/prometheus-http §2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadHints {
    pub step_ms: i64,
    pub func: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub grouping: Vec<String>,
    pub by: bool,
    pub range_ms: i64,
}

impl Message for ReadHints {
    fn encode(&self, writer: &mut WireWriter) {
        if self.step_ms != 0 {
            writer.write_int64(1, self.step_ms);
        }
        if !self.func.is_empty() {
            writer.write_string(2, &self.func);
        }
        if self.start_ms != 0 {
            writer.write_int64(3, self.start_ms);
        }
        if self.end_ms != 0 {
            writer.write_int64(4, self.end_ms);
        }
        for grouping in &self.grouping {
            writer.write_string(5, grouping);
        }
        if self.by {
            writer.write_bool(6, self.by);
        }
        if self.range_ms != 0 {
            writer.write_int64(7, self.range_ms);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut hints = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    hints.step_ms = reader.read_varint()? as i64;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    hints.func = reader.read_string(field)?;
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    hints.start_ms = reader.read_varint()? as i64;
                }
                4 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    hints.end_ms = reader.read_varint()? as i64;
                }
                5 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    hints.grouping.push(reader.read_string(field)?);
                }
                6 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    hints.by = reader.read_varint()? != 0;
                }
                7 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    hints.range_ms = reader.read_varint()? as i64;
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(hints)
    }
}

/// One prompb `Query`: matchers plus an inclusive time range.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    pub start_timestamp_ms: i64,
    pub end_timestamp_ms: i64,
    pub matchers: Vec<LabelMatcher>,
    pub hints: Option<ReadHints>,
}

impl Message for Query {
    fn encode(&self, writer: &mut WireWriter) {
        writer.write_int64(1, self.start_timestamp_ms);
        writer.write_int64(2, self.end_timestamp_ms);
        for matcher in &self.matchers {
            writer.write_message(3, matcher);
        }
        if let Some(hints) = &self.hints {
            writer.write_message(4, hints);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut query = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    query.start_timestamp_ms = reader.read_varint()? as i64;
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_VARINT, wire_type)?;
                    query.end_timestamp_ms = reader.read_varint()? as i64;
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    query
                        .matchers
                        .push(LabelMatcher::decode(&mut WireReader::from_slice(payload))?);
                }
                4 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    query.hints = Some(ReadHints::decode(&mut WireReader::from_slice(payload))?);
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(query)
    }
}

impl Query {
    /// The engine matchers for this query, validated.
    pub fn to_matchers(&self) -> Result<Vec<Matcher>, TimeseriesError> {
        self.matchers.iter().map(LabelMatcher::to_matcher).collect()
    }

    /// The `match[]` texts, for routing evaluation and for refusals.
    pub fn render_matchers(&self) -> Vec<String> {
        self.matchers.iter().map(LabelMatcher::render).collect()
    }

    /// Whether this query has at least one non-empty matcher — Prometheus
    /// refuses a matcher-less read because it would select every series.
    pub fn has_matchers(&self) -> bool {
        self.matchers.iter().any(|matcher| !matcher.name.is_empty())
    }
}

/// The prompb accepted response types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResponseType {
    #[default]
    Samples = 0,
    StreamedXorChunks = 1,
}

impl ResponseType {
    pub fn from_i32(value: i32) -> Option<Self> {
        Some(match value {
            0 => Self::Samples,
            1 => Self::StreamedXorChunks,
            _ => return None,
        })
    }
}

/// The prompb `ReadRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadRequest {
    pub queries: Vec<Query>,
    pub accepted_response_types: Vec<ResponseType>,
}

impl Message for ReadRequest {
    fn encode(&self, writer: &mut WireWriter) {
        for query in &self.queries {
            writer.write_message(1, query);
        }
        if !self.accepted_response_types.is_empty() {
            let mut packed = WireWriter::new();
            for response_type in &self.accepted_response_types {
                packed.write_varint(*response_type as u64);
            }
            writer.write_bytes(2, packed.as_slice());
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
                        .queries
                        .push(Query::decode(&mut WireReader::from_slice(payload))?);
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    let mut packed = WireReader::from_slice(payload);
                    while !packed.is_empty() {
                        let raw = packed.read_varint()? as i32;
                        if let Some(response_type) = ResponseType::from_i32(raw) {
                            request.accepted_response_types.push(response_type);
                        }
                    }
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(request)
    }
}

impl ReadRequest {
    /// Decode a complete remote-read body.
    pub fn from_bytes(bytes: &Bytes) -> Result<Self, WireError> {
        Self::decode_bytes(bytes)
    }

    /// Whether the client accepts the sample representation this build returns.
    /// An empty list means the default (`SAMPLES`), which stock Prometheus uses.
    pub fn accepts_samples(&self) -> bool {
        self.accepted_response_types.is_empty()
            || self
                .accepted_response_types
                .contains(&ResponseType::Samples)
    }
}

/// The prompb `QueryResult`: the series of one query.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueryResult {
    pub timeseries: Vec<TimeSeries>,
}

impl Message for QueryResult {
    fn encode(&self, writer: &mut WireWriter) {
        for series in &self.timeseries {
            writer.write_message(1, series);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut result = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    result
                        .timeseries
                        .push(TimeSeries::decode(&mut WireReader::from_slice(payload))?);
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(result)
    }
}

impl QueryResult {
    /// One engine range result, in ascending series order (`021` US2.2).
    pub fn from_range_series(series: &[RangeSeries]) -> Self {
        let mut ordered: Vec<&RangeSeries> = series.iter().collect();
        ordered.sort_by_key(|entry| entry.labels.canonical_key());
        Self {
            timeseries: ordered
                .into_iter()
                .map(|entry| {
                    let mut samples = entry.samples.clone();
                    samples.sort_by_key(|sample| sample.ts);
                    TimeSeries::from_engine(&entry.labels, &samples)
                })
                .collect(),
        }
    }
}

/// The prompb `ReadResponse`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReadResponse {
    pub results: Vec<QueryResult>,
}

impl Message for ReadResponse {
    fn encode(&self, writer: &mut WireWriter) {
        for result in &self.results {
            writer.write_message(1, result);
        }
    }

    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError> {
        let mut response = Self::default();
        while let Some((field, wire_type)) = reader.read_tag()? {
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type)?;
                    let payload = reader.read_len_delimited()?;
                    response
                        .results
                        .push(QueryResult::decode(&mut WireReader::from_slice(payload))?);
                }
                other => reader.skip(wire_type, other)?,
            }
        }
        Ok(response)
    }
}

impl ReadResponse {
    /// Decode a complete remote-read response (used by the conformance harness,
    /// which is a real client here, not a mock).
    pub fn from_bytes(bytes: &Bytes) -> Result<Self, WireError> {
        Self::decode_bytes(bytes)
    }

    /// One result per query, each from that query's engine result.
    pub fn from_queries(queries: &[Query], results: &[Vec<RangeSeries>]) -> Self {
        debug_assert_eq!(queries.len(), results.len());
        Self {
            results: results
                .iter()
                .map(|series| QueryResult::from_range_series(series))
                .collect(),
        }
    }

    /// The label sets returned for one result, for identity assertions.
    pub fn series_labels(&self, result: usize) -> Vec<Labels> {
        self.results
            .get(result)
            .map(|result| {
                result
                    .timeseries
                    .iter()
                    .filter_map(|series| {
                        Labels::new(
                            series
                                .labels
                                .iter()
                                .map(|label: &Label| (label.name.clone(), label.value.clone())),
                        )
                        .ok()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::write::Sample;
    use super::*;
    use crate::model::sample::Sample as EngineSample;

    fn fixture(name: &str) -> Bytes {
        let text = match name {
            "read_request" => include_str!("../../tests/prompb/read_request.hex"),
            "read_response" => include_str!("../../tests/prompb/read_response.hex"),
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

    /// A `NaN`-safe projection of a response: labels plus `(value bits, ts)`.
    fn shape(response: &ReadResponse) -> Vec<Vec<(Vec<(String, String)>, Vec<(u64, i64)>)>> {
        response
            .results
            .iter()
            .map(|result| {
                let series: Vec<(Vec<(String, String)>, Vec<(u64, i64)>)> = result
                    .timeseries
                    .iter()
                    .map(|series| {
                        let labels: Vec<(String, String)> = series
                            .labels
                            .iter()
                            .map(|label| (label.name.clone(), label.value.clone()))
                            .collect();
                        let samples: Vec<(u64, i64)> = series
                            .samples
                            .iter()
                            .map(|sample| (sample.value.to_bits(), sample.timestamp))
                            .collect();
                        (labels, samples)
                    })
                    .collect();
                series
            })
            .collect()
    }

    fn golden_request() -> ReadRequest {
        ReadRequest {
            queries: vec![Query {
                start_timestamp_ms: 1_704_067_200_000,
                end_timestamp_ms: 1_704_067_260_000,
                matchers: vec![
                    LabelMatcher {
                        matcher_type: MatcherType::Eq,
                        name: "__name__".into(),
                        value: "http_requests_total".into(),
                    },
                    LabelMatcher {
                        matcher_type: MatcherType::Re,
                        name: "host".into(),
                        value: "h1|h2".into(),
                    },
                ],
                hints: Some(ReadHints {
                    step_ms: 10_000,
                    func: String::new(),
                    start_ms: 0,
                    end_ms: 0,
                    grouping: Vec::new(),
                    by: false,
                    range_ms: 0,
                }),
            }],
            accepted_response_types: vec![ResponseType::Samples],
        }
    }

    fn golden_response() -> ReadResponse {
        ReadResponse {
            results: vec![QueryResult {
                timeseries: vec![TimeSeries {
                    labels: vec![
                        Label {
                            name: "__name__".into(),
                            value: "http_requests_total".into(),
                        },
                        Label {
                            name: "host".into(),
                            value: "h1".into(),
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
                        Sample {
                            value: f64::from_bits(crate::model::sample::STALE_NAN_BITS),
                            timestamp: 1_704_067_220_000,
                        },
                    ],
                    exemplars: Vec::new(),
                    histograms: Vec::new(),
                }],
            }],
        }
    }

    /// T090: the golden `ReadRequest` decodes field by field and re-encodes to
    /// the identical bytes.
    #[test]
    fn t090_read_request_roundtrips_against_the_golden_fixture() {
        let bytes = fixture("read_request");
        let decoded = ReadRequest::from_bytes(&bytes).expect("golden ReadRequest decodes");
        assert_eq!(decoded, golden_request());
        assert_eq!(decoded.encode_to_bytes(), bytes);
        assert!(decoded.accepts_samples());
        assert_eq!(decoded.queries[0].matchers[1].matcher_type, MatcherType::Re);
        assert_eq!(
            decoded.queries[0].render_matchers(),
            vec![
                r#"__name__="http_requests_total""#.to_string(),
                r#"host=~"h1|h2""#.to_string()
            ]
        );
        let matchers = decoded.queries[0].to_matchers().unwrap();
        assert_eq!(matchers.len(), 2);
        assert_eq!(matchers[1].op, MatchOp::Regex);
    }

    /// T090: the golden `ReadResponse` round-trips bit-exactly, including the
    /// stale marker, which is carried as its pinned NaN bit pattern.
    ///
    /// Comparison goes through [`shape`] because `f64::NaN != f64::NaN`: a
    /// derived `PartialEq` would refuse the very value the fixture exists to
    /// pin. Bits are compared instead, so the marker cannot slip through as an
    /// ordinary NaN.
    #[test]
    fn t090_read_response_roundtrips_against_the_golden_fixture() {
        let bytes = fixture("read_response");
        let decoded = ReadResponse::from_bytes(&bytes).expect("golden ReadResponse decodes");
        assert_eq!(shape(&decoded), shape(&golden_response()));
        assert_eq!(decoded.encode_to_bytes(), bytes);
        let stale = decoded.results[0].timeseries[0].samples[2].value;
        assert_eq!(stale.to_bits(), crate::model::sample::STALE_NAN_BITS);
        assert_eq!(decoded.series_labels(0).len(), 1);
    }

    /// T100: a `ReadResponse` is built from engine range results in ascending
    /// series order, so the same query is answered identically on replay.
    #[test]
    fn t100_read_response_is_built_from_engine_range_results() {
        let engine_labels = |host: &str| {
            Labels::new([
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), host.to_string()),
            ])
            .unwrap()
        };
        let results = vec![vec![
            RangeSeries {
                labels: engine_labels("h2"),
                samples: vec![EngineSample::float(30, 3.0), EngineSample::float(10, 1.0)],
            },
            RangeSeries {
                labels: engine_labels("h1"),
                samples: vec![EngineSample::float(20, 2.0)],
            },
        ]];
        let response = ReadResponse::from_queries(
            &[Query {
                start_timestamp_ms: 0,
                end_timestamp_ms: 100,
                matchers: Vec::new(),
                hints: None,
            }],
            &results,
        );
        let timeseries = &response.results[0].timeseries;
        assert_eq!(timeseries.len(), 2);
        // Ascending canonical label order: h1 before h2.
        assert_eq!(timeseries[0].labels[1].value, "h1");
        assert_eq!(timeseries[1].labels[1].value, "h2");
        // And samples ascend by timestamp regardless of input order.
        let timestamps: Vec<i64> = timeseries[1].samples.iter().map(|s| s.timestamp).collect();
        assert_eq!(timestamps, vec![10, 30]);

        // A response survives its own wire round-trip.
        let bytes = response.encode_to_bytes();
        assert_eq!(ReadResponse::from_bytes(&bytes).unwrap(), response);
    }

    /// T090: an unknown matcher type is refused rather than reinterpreted.
    #[test]
    fn t090_an_unknown_matcher_type_is_refused() {
        let matcher = LabelMatcher {
            matcher_type: MatcherType::Eq,
            name: "host".into(),
            value: "h1".into(),
        };
        let mut bytes = Vec::new();
        // A hand-written matcher with type = 9.
        let mut writer = WireWriter::new();
        writer.write_enum(1, 9);
        writer.write_string(2, "host");
        writer.write_string(3, "h1");
        bytes.extend_from_slice(writer.as_slice());
        let error = LabelMatcher::decode(&mut WireReader::from_slice(&bytes)).unwrap_err();
        assert!(
            matches!(error, WireError::UnknownEnumValue { field: 1, value: 9 }),
            "{error:?}"
        );
        // The well-formed value still decodes.
        assert_eq!(
            LabelMatcher::decode_bytes(&matcher.encode_to_bytes()).unwrap(),
            matcher
        );
    }

    /// T100: `has_matchers` distinguishes a real selector from an empty one.
    #[test]
    fn t100_a_matcherless_query_is_recognised() {
        let mut query = Query::default();
        assert!(!query.has_matchers());
        query.matchers.push(LabelMatcher {
            matcher_type: MatcherType::Eq,
            name: "__name__".into(),
            value: "m".into(),
        });
        assert!(query.has_matchers());
    }
}
