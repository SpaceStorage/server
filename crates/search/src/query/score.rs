//! BM25 scoring and the `explain` arithmetic (`T047`;
//! `contracts/query-ast-v1.md` §4).
//!
//! `idf = ln(1 + (N - df + 0.5)/(df + 0.5))`, with `k1 = 1.2` and `b = 0.75`
//! and the exact field length from `NORMS` (`1/sqrt(max(1, len))` is the norm
//! the segment stores; the length is recovered exactly, so no 256-entry
//! quantisation is involved). The `explain` tree's `value` is the product of
//! its two detail values, so a client can reproduce the returned score.

use crate::error::SearchError;
use crate::seg::{Norms, SegmentReader};

/// Default `k1`.
pub const K1: f32 = 1.2;
/// Default `b`.
pub const B: f32 = 0.75;

/// The BM25 parameters an index's `settings.index.similarity.default` may
/// override (`FR-OS-610`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bm25Params {
    pub k1: f32,
    pub b: f32,
}

impl Default for Bm25Params {
    fn default() -> Self {
        Self { k1: K1, b: B }
    }
}

impl Bm25Params {
    /// Read `index.similarity.default.bm25.{k1,b}` from an index settings body,
    /// accepting the nested and the flattened spelling.
    ///
    /// A similarity other than the default BM25 is refused by name: this build
    /// has one scorer, and silently ignoring `scripted`/`boolean` would return
    /// scores the client cannot reproduce.
    pub fn from_settings(settings: &serde_json::Value) -> Result<Self, SearchError> {
        let mut params = Self::default();
        let Some(object) = settings.as_object() else {
            return Ok(params);
        };
        // Flattened spellings: `index.similarity.default.bm25.k1`.
        for (key, value) in object {
            if let Some(rest) = key
                .strip_prefix("index.similarity.")
                .or_else(|| key.strip_prefix("similarity."))
            {
                apply_similarity(rest, value, &mut params)?;
            }
        }
        // Nested spelling: `{"index": {"similarity": {"default": {..}}}}`.
        let index = object.get("index").unwrap_or(settings);
        if let Some(similarity) = index.get("similarity") {
            let Some(similarity) = similarity.as_object() else {
                return Err(SearchError::IllegalArgument {
                    reason: "index.similarity must be an object".into(),
                });
            };
            for (name, body) in similarity {
                let body = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!("index.similarity.{name} must be an object"),
                })?;
                if name != "default" {
                    return Err(SearchError::UnsupportedOperation {
                        clause: "similarity".into(),
                        detail: format!(
                            "similarity [{name}] is not implemented in this build; only the \
                             default BM25 scorer exists (matrix row OS-D6-039)"
                        ),
                    });
                }
                for (key, value) in body {
                    apply_similarity(key, value, &mut params)?;
                }
            }
        }
        Ok(params)
    }
}

fn apply_similarity(
    rest: &str,
    value: &serde_json::Value,
    params: &mut Bm25Params,
) -> Result<(), SearchError> {
    let rest = rest.strip_prefix("default.").unwrap_or(rest);
    match rest {
        "bm25.k1" => {
            params.k1 = value.as_f64().ok_or_else(|| SearchError::IllegalArgument {
                reason: "similarity default bm25 k1 must be a number".into(),
            })? as f32;
        }
        "bm25.b" => {
            params.b = value.as_f64().ok_or_else(|| SearchError::IllegalArgument {
                reason: "similarity default bm25 b must be a number".into(),
            })? as f32;
        }
        "type" if value.as_str() == Some("BM25") => {}
        "type" => {
            return Err(SearchError::UnsupportedOperation {
                clause: "similarity".into(),
                detail: format!(
                    "similarity type [{}] is not implemented in this build; only BM25 exists \
                     (matrix row OS-D6-039)",
                    value.as_str().unwrap_or("non-string")
                ),
            });
        }
        "bm25" => {
            if let Some(object) = value.as_object() {
                for (key, value) in object {
                    apply_similarity(&format!("bm25.{key}"), value, params)?;
                }
            }
        }
        other if other.starts_with("bm25.") || other == "default" => {
            return Err(SearchError::UnsupportedOperation {
                clause: "similarity".into(),
                detail: format!(
                    "similarity parameter [{other}] is not implemented in this build \
                     (matrix row OS-D6-039)"
                ),
            });
        }
        _ => {}
    }
    Ok(())
}

/// The arithmetic behind one term's score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bm25Parts {
    pub k1: f32,
    pub b: f32,
    pub idf: f32,
    pub tf: f32,
    pub tf_norm: f32,
    pub field_len: f32,
    pub avg_field_len: f32,
    pub doc_count: u32,
    pub doc_freq: u32,
    pub score: f32,
}

/// One `_explanation` node.
#[derive(Debug, Clone, PartialEq)]
pub struct Explanation {
    pub value: f32,
    pub description: String,
    pub details: Vec<Explanation>,
}

impl Explanation {
    pub fn leaf(value: f32, description: impl Into<String>) -> Self {
        Self {
            value,
            description: description.into(),
            details: Vec::new(),
        }
    }

    /// Serialize to the documented `_explanation` shape.
    pub fn to_json(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "value": self.value,
            "description": self.description,
        });
        if !self.details.is_empty() {
            body.as_object_mut().expect("object").insert(
                "details".into(),
                serde_json::Value::Array(self.details.iter().map(Self::to_json).collect()),
            );
        }
        body
    }
}

impl Bm25Parts {
    /// The `explain` tree: `score` is the product of the two details.
    pub fn explain(&self, field: &str, term: &str) -> Explanation {
        Explanation {
            value: self.score,
            description: format!("score(freq={}, doc={}) for term [{term}] in field [{field}]", self.tf, self.doc_count),
            details: vec![
                Explanation::leaf(
                    self.idf,
                    format!(
                        "idf, computed as ln(1 + (N - n + 0.5)/(n + 0.5)) where N={}, n={}",
                        self.doc_count, self.doc_freq
                    ),
                ),
                Explanation {
                    value: self.tf_norm,
                    description: format!(
                        "tf, computed as (freq * (k1 + 1)) / (freq + k1 * (1 - b + b * dl / avgdl)) \
                         where freq={}, k1={}, b={}, dl={}, avgdl={}",
                        self.tf, self.k1, self.b, self.field_len, self.avg_field_len
                    ),
                    details: Vec::new(),
                },
            ],
        }
    }
}

/// Score one posting of `field_id` in `reader`.
///
/// `doc_freq` is the term's exact dictionary `doc_freq`; `doc_count`/`avgdl`
/// come from `FIELD_STATS` so the executor never scans `TERMS` for them.
pub fn bm25(
    reader: &SegmentReader,
    field_id: u16,
    doc: u32,
    freq: u32,
    doc_freq: u32,
) -> Result<Bm25Parts, SearchError> {
    bm25_with(reader, field_id, doc, freq, doc_freq, Bm25Params::default())
}

/// [`bm25`] with the index's configured `k1`/`b`.
pub fn bm25_with(
    reader: &SegmentReader,
    field_id: u16,
    doc: u32,
    freq: u32,
    doc_freq: u32,
    params: Bm25Params,
) -> Result<Bm25Parts, SearchError> {
    let stat = reader.stat_of(field_id).map_err(segment_error)?;
    let (doc_count, sum_total_term_freq) = match stat {
        Some(stat) => (stat.doc_count.max(1), stat.sum_total_term_freq),
        None => (reader.doc_count().max(1), 0),
    };
    let avg_field_len = if sum_total_term_freq == 0 {
        1.0
    } else {
        sum_total_term_freq as f32 / doc_count as f32
    };
    let field_len = reader
        .norms(field_id)
        .map_err(segment_error)?
        .map(|norms| norms.length(doc) as f32)
        .unwrap_or(1.0)
        .max(1.0);

    // Exact term-level guard: df can never exceed N, and a float artefact of
    // `1e-7` would make idf negative for a term in every document.
    let n = doc_count as f32;
    let df = doc_freq as f32;
    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
    let tf = freq.max(1) as f32;
    let tf_norm = (tf * (params.k1 + 1.0))
        / (tf + params.k1 * (1.0 - params.b + params.b * field_len / avg_field_len));
    Ok(Bm25Parts {
        k1: params.k1,
        b: params.b,
        idf,
        tf,
        tf_norm,
        field_len,
        avg_field_len,
        doc_count,
        doc_freq,
        score: idf * tf_norm,
    })
}

/// A convenience for callers that already hold the field's norms.
pub fn norm_of(norms: Option<&Norms>, doc: u32) -> f32 {
    norms.map(|norms| norms.norm(doc)).unwrap_or(1.0)
}

fn segment_error(error: crate::seg::SegmentError) -> SearchError {
    SearchError::CorruptSegment {
        section: "query".into(),
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{
        FieldInput, FieldStat, LiveDocs, Norms, SegmentConfig, SegmentWriter, StoredFields,
        TermPostings, TypeId,
    };

    fn segment(lengths: Vec<u32>, freq: u32, docs: u32) -> SegmentReader {
        let terms = vec![TermPostings {
            term: b"quick".to_vec(),
            postings: (0..docs)
                .map(|doc| crate::seg::Posting {
                    doc,
                    freq,
                    positions: (0..freq).collect(),
                    offsets: Vec::new(),
                })
                .collect(),
        }];
        let bytes = SegmentWriter::new(SegmentConfig::new(uuid::Uuid::now_v7(), 0))
            .max_doc(docs)
            .doc_count(docs)
            .field(
                FieldInput::new("body", TypeId::Text)
                    .with_terms(terms)
                    .with_norms(Norms::new(lengths)),
            )
            .stored(StoredFields::new())
            .live(LiveDocs::all_live(docs))
            .assemble()
            .unwrap()
            .bytes;
        SegmentReader::from_bytes(bytes).unwrap()
    }

    /// T047: the BM25 arithmetic is exact and the explain tree reproduces it.
    #[test]
    fn bm25_explain_reproduces_the_score() {
        let reader = segment(vec![4, 8, 2], 2, 3);
        let field_id = reader.field_id("body").unwrap();
        let parts = bm25(&reader, field_id, 1, 2, 3).unwrap();
        assert!(parts.score > 0.0);
        let explain = parts.explain("body", "quick");
        assert!((explain.value - parts.score).abs() < 1e-6);
        assert_eq!(explain.details.len(), 2);
        let product = explain.details[0].value * explain.details[1].value;
        assert!((product - parts.score).abs() < 1e-6, "{product} != {}", parts.score);
        assert!((parts.field_len - 8.0).abs() < f32::EPSILON);
        let stat = reader.stat_of(field_id).unwrap().unwrap();
        assert_eq!(stat.doc_count, 3);
    }

    /// T047: a shorter field scores higher for the same frequency (the norm
    /// direction).
    #[test]
    fn a_shorter_field_scores_higher() {
        let reader = segment(vec![1, 20, 2], 1, 3);
        let field_id = reader.field_id("body").unwrap();
        let short = bm25(&reader, field_id, 0, 1, 3).unwrap().score;
        let long = bm25(&reader, field_id, 1, 1, 3).unwrap().score;
        assert!(short > long, "short={short} long={long}");
    }

    #[test]
    fn field_stats_shape_is_used() {
        let reader = segment(vec![1, 1], 1, 2);
        let field_id = reader.field_id("body").unwrap();
        let stat = reader.stat_of(field_id).unwrap().unwrap();
        assert_eq!(
            stat,
            FieldStat {
                field_id,
                doc_count: 2,
                sum_total_term_freq: 2,
                sum_doc_freq: 2
            }
        );
    }
}

