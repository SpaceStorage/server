//! `/api/v1/write` and `/api/v1/read`: prompb over snappy block with version
//! negotiation (`021` T103; FR-070; R10; contracts/prometheus-http §3).
//!
//! The snappy block codec is owned by [`spacestorage_codec`]: this crate never
//! names `snap` and does not depend on it, so the single-owner rule of
//! `003` `contracts/codecs.md` holds for the Prometheus surface too.
//!
//! ## Mapping
//!
//! * a write decodes into [`WriteRequest`] and is converted **once** by
//!   [`WriteRequest::to_append_args`] into the engine's append model; a native
//!   histogram becomes a histogram sample and is stored only when the
//!   container's value field declares the additive histogram domain.
//! * a read decodes into [`ReadRequest`], is routed per request, and every
//!   query is answered from the engine's `range`. The response is encoded only
//!   when **every** query succeeded — a partially satisfied remote read is
//!   never sent (`021` §7).

use std::collections::BTreeMap;
use std::sync::RwLock;

use bytes::Bytes;
use spacestorage_codec::codec::snappy;
use spacestorage_timeseries::TimeseriesError;
use spacestorage_timeseries::prompb::read::{ReadRequest, ReadResponse, ResponseType};
use spacestorage_timeseries::prompb::wire::Message;
use spacestorage_timeseries::prompb::write::{MetricMetadata, WriteRequest};

use crate::errors::PrometheusError;

/// The remote-write path.
pub const WRITE_PATH: &str = "/api/v1/write";
/// The remote-read path.
pub const READ_PATH: &str = "/api/v1/read";

/// Decode a remote-write body: snappy block, then the prompb message.
pub fn decode_write_body(body: &[u8]) -> Result<WriteRequest, PrometheusError> {
    let decoded = snappy::decompress_block(body)
        .map_err(|error| PrometheusError::bad_data(format!("remote_write_body: {error}")))?;
    WriteRequest::from_bytes(&Bytes::from(decoded))
        .map_err(|error| PrometheusError::bad_data(format!("remote_write_body: {error}")))
}

/// Decode a remote-read body: snappy block, then the prompb message.
pub fn decode_read_body(body: &[u8]) -> Result<ReadRequest, PrometheusError> {
    let decoded = snappy::decompress_block(body)
        .map_err(|error| PrometheusError::bad_data(format!("remote_read_body: {error}")))?;
    let request = ReadRequest::from_bytes(&Bytes::from(decoded))
        .map_err(|error| PrometheusError::bad_data(format!("remote_read_body: {error}")))?;
    // This build returns the sample representation only. Asking for streamed
    // XOR chunks is refused by name rather than silently downgraded.
    if !request.accepts_samples() {
        return Err(PrometheusError::from_timeseries(
            &TimeseriesError::DialectUnsupported {
                dialect: "prometheus".into(),
                element: format!(
                    "remote read response type {} (this build returns SAMPLES)",
                    request
                        .accepted_response_types
                        .iter()
                        .map(|response_type| match response_type {
                            ResponseType::Samples => "SAMPLES",
                            ResponseType::StreamedXorChunks => "STREAMED_XOR_CHUNKS",
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            },
        ));
    }
    Ok(request)
}

/// Encode a response body as a snappy block.
pub fn encode_body(message: &impl Message) -> Vec<u8> {
    snappy::compress(&message.encode_to_bytes())
}

/// The metric metadata carried alongside remote writes, for
/// `/api/v1/metadata` (`021` T095).
///
/// Metadata is not a sample, so it is kept beside the engine rather than in the
/// MemTable. The store is per handler (and therefore per credential-bound
/// namespace); the admin TSDB surface that will own it per container is Phase 9.
#[derive(Debug, Default)]
pub struct MetadataStore {
    entries: RwLock<BTreeMap<String, MetricMetadata>>,
}

impl MetadataStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the metadata of an accepted write. A later write of the same
    /// family replaces the earlier description, exactly as Prometheus does.
    pub fn record(&self, metadata: &[MetricMetadata]) {
        if metadata.is_empty() {
            return;
        }
        let mut entries = self.entries.write().expect("metadata lock");
        for entry in metadata {
            entries.insert(entry.metric_family_name.clone(), entry.clone());
        }
    }

    /// Every known family, sorted by metric name.
    pub fn snapshot(&self) -> Vec<MetricMetadata> {
        self.entries
            .read()
            .expect("metadata lock")
            .values()
            .cloned()
            .collect()
    }
}

/// Whether a content encoding names the snappy block format. An absent header
/// is accepted (the body is still snappy — that is the only framing this
/// endpoint defines).
pub fn is_snappy_encoding(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(value) => value.eq_ignore_ascii_case(crate::SNAPPY_ENCODING),
    }
}

/// Whether a content type is the prompb protobuf type (parameters allowed).
pub fn is_protobuf_content_type(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(value) => value
            .split(';')
            .next()
            .map(|media| {
                media
                    .trim()
                    .eq_ignore_ascii_case(crate::PROTOBUF_CONTENT_TYPE)
            })
            .unwrap_or(false),
    }
}

/// Encode a successful remote read.
pub fn encode_read_response(response: &ReadResponse) -> Vec<u8> {
    encode_body(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_timeseries::prompb::read::Query;
    use spacestorage_timeseries::prompb::write::{Exemplar, Label, Sample, TimeSeries};

    fn request() -> WriteRequest {
        WriteRequest {
            timeseries: vec![TimeSeries {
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
                exemplars: vec![Exemplar {
                    labels: vec![Label {
                        name: "trace_id".into(),
                        value: "abc".into(),
                    }],
                    value: 1.0,
                    timestamp: 1_704_067_200_000,
                }],
                histograms: Vec::new(),
            }],
            metadata: vec![MetricMetadata {
                metric_type: spacestorage_timeseries::prompb::write::MetricMetadataType::Gauge,
                metric_family_name: "up".into(),
                help: "1 if up".into(),
                unit: String::new(),
            }],
        }
    }

    /// T091: the snappy block round-trip goes through `spacestorage-codec`, and
    /// a body that is not snappy is a named `bad_data` refusal.
    #[test]
    fn t091_remote_write_bodies_are_snappy_blocks_via_the_codec() {
        let body = encode_body(&request());
        // The block carries its own decoded length; `decompress_block` owns it.
        assert_ne!(body, request().encode_to_bytes());
        let decoded = decode_write_body(&body).expect("snappy WriteRequest decodes");
        assert_eq!(decoded, request());

        let error = decode_write_body(&request().encode_to_bytes()).unwrap_err();
        assert_eq!(error.error_type().as_str(), "bad_data");
        assert!(error.message().contains("remote_write_body"));
    }

    /// T091: content type and content encoding accept the Prometheus forms and
    /// refuse anything else by name.
    #[test]
    fn t091_content_types_match_the_prometheus_forms() {
        assert!(is_protobuf_content_type(Some("application/x-protobuf")));
        assert!(is_protobuf_content_type(Some(
            "application/x-protobuf; charset=binary"
        )));
        assert!(!is_protobuf_content_type(Some("application/json")));
        assert!(is_snappy_encoding(Some("snappy")));
        assert!(!is_snappy_encoding(Some("gzip")));

        let read = ReadRequest {
            queries: vec![Query::default()],
            accepted_response_types: vec![ResponseType::StreamedXorChunks],
        };
        let body = encode_body(&read);
        let error = decode_read_body(&body).unwrap_err();
        assert!(error.message().contains("STREAMED_XOR_CHUNKS"), "{error:?}");
    }

    /// T091/T095: metadata recorded by an accepted write is what
    /// `/api/v1/metadata` reports.
    #[test]
    fn t091_metadata_is_reported_in_metric_order() {
        let store = MetadataStore::new();
        store.record(&request().metadata);
        store.record(&[MetricMetadata {
            metric_type: spacestorage_timeseries::prompb::write::MetricMetadataType::Counter,
            metric_family_name: "http_requests_total".into(),
            help: "Total requests".into(),
            unit: "requests".into(),
        }]);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].metric_family_name, "http_requests_total");
        assert_eq!(snapshot[1].metric_family_name, "up");
        assert_eq!(snapshot[1].metric_type.as_str(), "gauge");
    }
}
