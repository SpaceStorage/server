//! Top-k collection, sorting and pagination (`T048`;
//! `contracts/query-ast-v1.md` §3/§4).
//!
//! Ordinary search visits matches without retaining them. This module orders the
//! result window (`_score` default, `_doc`, or a keyword/numeric/date field with
//! `missing` handling), applies `from`/`size`, and reads stored `_source` for the
//! page only. Ties break by segment order then doc id, which is stable for a
//! pinned generation.

use std::cmp::Ordering;
#[cfg(test)]
use std::cell::Cell;

use serde_json::Value;

use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};
use crate::seg::{DvSorted, SegmentReader};
use crate::store::SegmentSet;

use super::ast::{Missing, SortKind, SortOrder, SortSpec, SourceFilter, TermValue};
use super::exec::{decode_i64, keyword_value, numeric_value, DocRef, ExecContext, Matched};
use super::score::Explanation;
use super::source;

/// Reserved internal field names every segment carries.
pub const ID_FIELD: &str = "_id";
pub const VERSION_FIELD: &str = "_version";
pub const SEQ_NO_FIELD: &str = "_seq_no";
pub const PRIMARY_TERM_FIELD: &str = "_primary_term";

/// One hit of the `_search` response.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    pub index: String,
    pub id: String,
    pub score: Option<f32>,
    pub source: Option<Value>,
    pub version: u64,
    pub seq_no: u64,
    pub primary_term: u64,
    pub sort: Vec<Value>,
    pub explanation: Option<Explanation>,
}

#[derive(Debug, Clone, PartialEq)]
enum Key {
    Number(f64),
    /// An exact `i64` (a `date_nanos` sort key never passes through `f64`).
    Int(i64),
    Text(String),
    Missing,
}

impl Key {
    fn compare(&self, other: &Self, order: SortOrder, missing: &Missing) -> Ordering {
        let ordering = match (self, other) {
            (Self::Missing, Self::Missing) => Ordering::Equal,
            (Self::Missing, _) => {
                if matches!(missing, Missing::First) {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Self::Missing) => {
                if matches!(missing, Missing::First) {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Self::Number(left), Self::Number(right)) => {
                left.partial_cmp(right).unwrap_or(Ordering::Equal)
            }
            (Self::Int(left), Self::Int(right)) => left.cmp(right),
            (Self::Int(left), Self::Number(right)) => (*left as f64)
                .partial_cmp(right)
                .unwrap_or(Ordering::Equal),
            (Self::Number(left), Self::Int(right)) => left
                .partial_cmp(&(*right as f64))
                .unwrap_or(Ordering::Equal),
            (Self::Text(left), Self::Text(right)) => left.cmp(right),
            (Self::Number(left), Self::Text(right)) => {
                left.partial_cmp(&right.parse().unwrap_or(f64::NAN)).unwrap_or(Ordering::Equal)
            }
            (Self::Text(left), Self::Number(right)) => {
                left.parse::<f64>()
                    .unwrap_or(f64::NAN)
                    .partial_cmp(right)
                    .unwrap_or(Ordering::Equal)
            }
            (Self::Int(left), Self::Text(right)) => (*left as f64)
                .partial_cmp(&right.parse().unwrap_or(f64::NAN))
                .unwrap_or(Ordering::Equal),
            (Self::Text(left), Self::Int(right)) => left
                .parse::<f64>()
                .unwrap_or(f64::NAN)
                .partial_cmp(&(*right as f64))
                .unwrap_or(Ordering::Equal),
        };
        if order == SortOrder::Desc {
            ordering.reverse()
        } else {
            ordering
        }
    }
}

struct Candidate {
    doc_ref: DocRef,
    segment_order: usize,
    score: f32,
    keys: Vec<Key>,
}

/// One ordered match before `_source` materialization.
///
/// A scroll context keeps this list: the query runs once against the pinned
/// generation and later pages are reads from the same ordered result, never a
/// re-execution (`FR-OS-604`).
#[derive(Debug, Clone, PartialEq)]
pub struct OrderedDoc {
    pub segment: uuid::Uuid,
    pub doc: u32,
    pub score: f32,
    /// The sort values, in request order (the implicit `_doc` tie-breaker is
    /// the last entry when the request needs one).
    pub sort: Vec<Value>,
}

/// Order every match of one pinned generation and report `hits.total` and
/// `max_score`. `search_after` narrows the ordered view, never the count.
#[allow(clippy::too_many_arguments)]
pub fn order(
    set: &SegmentSet,
    mapping: &IndexMapping,
    matched: &[Matched],
    sort: &[SortSpec],
    search_after: Option<&[TermValue]>,
) -> Result<(Vec<OrderedDoc>, usize, Option<f32>), SearchError> {
    let mut candidates = Vec::with_capacity(matched.len());
    // A document's ordinal in the generation: `_doc` must be unique across
    // segments, or `search_after` cannot tell two documents with equal sort
    // values apart.
    let mut bases = Vec::with_capacity(set.segments.len());
    let mut base = 0u64;
    for reader in &set.segments {
        bases.push(base);
        base += reader.max_doc() as u64;
    }
    for matched in matched {
        let segment_order = set
            .segments
            .iter()
            .position(|reader| reader.segment_id() == matched.doc_ref.segment)
            .ok_or_else(|| SearchError::CorruptSegment {
                section: "collect".into(),
                detail: format!("segment [{}] is not in the generation", matched.doc_ref.segment),
            })?;
        let reader = &set.segments[segment_order];
        let doc_ordinal = bases[segment_order] + matched.doc_ref.doc as u64;
        let mut keys = Vec::with_capacity(sort.len());
        for spec in sort {
            keys.push(sort_key(reader, mapping, spec, matched, doc_ordinal)?);
        }
        candidates.push(Candidate {
            doc_ref: matched.doc_ref,
            segment_order,
            score: matched.score,
            keys,
        });
    }
    candidates.sort_by(|left, right| compare_candidates(left, right, sort));

    // `hits.total` and `max_score` describe every match; `search_after` only
    // moves the page, it does not narrow the count (`FR-OS-612`).
    let total = candidates.len();
    let max_score = candidates
        .iter()
        .map(|candidate| candidate.score)
        .filter(|score| score.is_finite())
        .reduce(f32::max);

    if let Some(marker) = search_after {
        candidates.retain(|candidate| after_marker(candidate, marker, sort));
    }

        let ordered = candidates.iter().map(ordered_doc).collect();
    Ok((ordered, total, max_score))
}

#[cfg(test)]
thread_local! {
    static TRACK_PAGE_RETENTION: Cell<bool> = const { Cell::new(false) };
    static PAGE_RETAINED_PEAK: Cell<usize> = const { Cell::new(0) };
}

/// Start recording how many ordinary-search candidates this thread retains.
#[cfg(test)]
pub(crate) fn begin_page_retention_tracking() {
    TRACK_PAGE_RETENTION.with(|flag| flag.set(true));
    PAGE_RETAINED_PEAK.with(|peak| peak.set(0));
}

/// Peak candidates retained since [`begin_page_retention_tracking`].
#[cfg(test)]
pub(crate) fn page_retained_peak() -> usize {
    PAGE_RETAINED_PEAK.with(Cell::get)
}

/// Bounded ordinary-search collector (`031` INV-005).
///
/// Counts every match and keeps only the best `from + size` candidates that
/// fall after `search_after`. Sort keys for the discarded matches are dropped
/// immediately, so page RAM follows the result window rather than the match set.
pub struct PageCollector<'a> {
    sort: &'a [SortSpec],
    search_after: Option<&'a [TermValue]>,
    window: usize,
    bases: Vec<u64>,
    retained: Vec<Candidate>,
    total: usize,
    max_score: Option<f32>,
}

impl<'a> PageCollector<'a> {
    pub fn new(
        set: &SegmentSet,
        sort: &'a [SortSpec],
        search_after: Option<&'a [TermValue]>,
        window: usize,
    ) -> Self {
        let mut bases = Vec::with_capacity(set.segments.len());
        let mut base = 0u64;
        for reader in &set.segments {
            bases.push(base);
            base += reader.max_doc() as u64;
        }
        Self {
            sort,
            search_after,
            window,
            bases,
            retained: Vec::new(),
            total: 0,
            max_score: None,
        }
    }

    /// Number of candidates currently retained for the page window.
    pub fn retained_len(&self) -> usize {
        self.retained.len()
    }

    pub fn observe(
        &mut self,
        set: &SegmentSet,
        mapping: &IndexMapping,
        matched: &Matched,
    ) -> Result<(), SearchError> {
        let candidate = candidate_for(set, mapping, self.sort, &self.bases, matched)?;
        self.total += 1;
        if candidate.score.is_finite() {
            self.max_score = Some(match self.max_score {
                Some(current) => current.max(candidate.score),
                None => candidate.score,
            });
        }
        if self
            .search_after
            .is_some_and(|marker| !after_marker(&candidate, marker, self.sort))
        {
            return Ok(());
        }
        if self.window == 0 {
            return Ok(());
        }
        self.retained.push(candidate);
        if self.retained.len() > self.window {
            let mut worst = 0usize;
            for index in 1..self.retained.len() {
                if compare_candidates(&self.retained[index], &self.retained[worst], self.sort)
                    == Ordering::Greater
                {
                    worst = index;
                }
            }
            self.retained.swap_remove(worst);
        }
        #[cfg(test)]
        if TRACK_PAGE_RETENTION.with(Cell::get) {
            PAGE_RETAINED_PEAK.with(|peak| {
                peak.set(peak.get().max(self.retained.len()));
            });
        }
        Ok(())
    }

    pub fn finish(mut self) -> (Vec<OrderedDoc>, usize, Option<f32>) {
        self.retained
            .sort_by(|left, right| compare_candidates(left, right, self.sort));
        let ordered = self.retained.iter().map(ordered_doc).collect();
        (ordered, self.total, self.max_score)
    }
}

fn compare_candidates(left: &Candidate, right: &Candidate, sort: &[SortSpec]) -> Ordering {
    for (index, spec) in sort.iter().enumerate() {
        let ordering = left.keys[index].compare(&right.keys[index], spec.order, &spec.missing);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.segment_order
        .cmp(&right.segment_order)
        .then_with(|| left.doc_ref.doc.cmp(&right.doc_ref.doc))
}

fn candidate_for(
    set: &SegmentSet,
    mapping: &IndexMapping,
    sort: &[SortSpec],
    bases: &[u64],
    matched: &Matched,
) -> Result<Candidate, SearchError> {
    let segment_order = set
        .segments
        .iter()
        .position(|reader| reader.segment_id() == matched.doc_ref.segment)
        .ok_or_else(|| SearchError::CorruptSegment {
            section: "collect".into(),
            detail: format!("segment [{}] is not in the generation", matched.doc_ref.segment),
        })?;
    let reader = &set.segments[segment_order];
    let doc_ordinal = bases[segment_order] + matched.doc_ref.doc as u64;
    let mut keys = Vec::with_capacity(sort.len());
    for spec in sort {
        keys.push(sort_key(reader, mapping, spec, matched, doc_ordinal)?);
    }
    Ok(Candidate {
        doc_ref: matched.doc_ref,
        segment_order,
        score: matched.score,
        keys,
    })
}

fn ordered_doc(candidate: &Candidate) -> OrderedDoc {
    OrderedDoc {
        segment: candidate.doc_ref.segment,
        doc: candidate.doc_ref.doc,
        score: candidate.score,
        sort: candidate
            .keys
            .iter()
            .map(|key| match key {
                Key::Number(number) => serde_json::Number::from_f64(*number)
                    .map(Value::Number)
                    .unwrap_or(Value::Null),
                Key::Int(number) => Value::Number((*number).into()),
                Key::Text(text) => Value::String(text.clone()),
                Key::Missing => Value::Null,
            })
            .collect(),
    }
}

/// Materialize one page of an ordered result set into `SearchHit`s.
#[allow(clippy::too_many_arguments)]
pub fn page(
    set: &SegmentSet,
    index: &str,
    context: &ExecContext<'_>,
    node: &super::ast::QueryNode,
    ordered: &[OrderedDoc],
    from: u32,
    size: u32,
    filter: &SourceFilter,
    explain: bool,
) -> Result<Vec<SearchHit>, SearchError> {
    let start = (from as usize).min(ordered.len());
    let end = start.saturating_add(size as usize).min(ordered.len());
    let mut hits = Vec::with_capacity(end - start);
    for candidate in &ordered[start..end] {
        let segment_order = set
            .segments
            .iter()
            .position(|reader| reader.segment_id() == candidate.segment)
            .ok_or_else(|| SearchError::CorruptSegment {
                section: "collect".into(),
                detail: format!("segment [{}] is not in the generation", candidate.segment),
            })?;
        let reader = &set.segments[segment_order];
        let doc = candidate.doc;
        let id = keyword_value(reader, field_id(reader, ID_FIELD)?, doc)?.unwrap_or_default();
        let source_value = match reader.stored_doc(doc) {
            Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => Some(value),
                Err(_) => None,
            },
            _ => None,
        };
        let source = match source_value {
            Some(value) if filter.enabled => Some(source::filter_source(&value, filter)),
            Some(_) => None,
            None => None,
        };
        let explanation = if explain {
            context.explain(node, candidate.segment, doc)?
        } else {
            None
        };
        hits.push(SearchHit {
            index: index.to_string(),
            id,
            score: Some(candidate.score),
            source,
            version: doc_u64(reader, VERSION_FIELD, doc)?.unwrap_or(1),
            seq_no: doc_u64(reader, SEQ_NO_FIELD, doc)?.unwrap_or(0),
            primary_term: doc_u64(reader, PRIMARY_TERM_FIELD, doc)?.unwrap_or(1),
            sort: candidate.sort.clone(),
            explanation,
        });
    }
    Ok(hits)
}

/// Order, paginate and materialize the matched documents.
#[allow(clippy::too_many_arguments)]
pub fn collect(
    set: &SegmentSet,
    mapping: &IndexMapping,
    index: &str,
    context: &ExecContext<'_>,
    node: &super::ast::QueryNode,
    matched: &[Matched],
    sort: &[SortSpec],
    filter: &SourceFilter,
    from: u32,
    size: u32,
    explain: bool,
    search_after: Option<&[TermValue]>,
) -> Result<(Vec<SearchHit>, usize, Option<f32>), SearchError> {
    let (ordered, total, max_score) = order(set, mapping, matched, sort, search_after)?;
    let hits = page(set, index, context, node, &ordered, from, size, filter, explain)?;
    Ok((hits, total, max_score))
}

/// Read one internal numeric field (`_version`/`_seq_no`/`_primary_term`).
pub fn doc_u64(
    reader: &SegmentReader,
    field: &str,
    doc: u32,
) -> Result<Option<u64>, SearchError> {
    let Some(field_id) = reader.field_id(field) else {
        return Ok(None);
    };
    Ok(reader
        .dv_num(field_id)
        .map_err(|error| SearchError::CorruptSegment {
            section: "collect".into(),
            detail: error.to_string(),
        })?
        .and_then(|column| column.value(doc)))
}

fn field_id(reader: &SegmentReader, field: &str) -> Result<u16, SearchError> {
    reader.field_id(field).ok_or_else(|| SearchError::CorruptSegment {
        section: "collect".into(),
        detail: format!("internal field [{field}] is absent from the segment"),
    })
}

fn sort_key(
    reader: &SegmentReader,
    mapping: &IndexMapping,
    spec: &SortSpec,
    matched: &Matched,
    doc_ordinal: u64,
) -> Result<Key, SearchError> {
    match &spec.kind {
        SortKind::Score => Ok(Key::Number(matched.score as f64)),
        SortKind::Doc => Ok(Key::Number(doc_ordinal as f64)),
        SortKind::Field(field) => {
            // The internal document fields have no mapping entry but are real
            // doc values; Increment 11 sorts a transform page by `_seq_no`.
            if matches!(field.as_str(), SEQ_NO_FIELD | VERSION_FIELD | PRIMARY_TERM_FIELD) {
                return Ok(match doc_u64(reader, field, matched.doc_ref.doc)? {
                    Some(value) => Key::Int(value as i64),
                    None => missing_key(spec),
                });
            }
            let Some((effective, mapper)) = mapping.effective_field(field) else {
                return Ok(missing_key(spec));
            };
            let Some(field_id) = reader.field_id(&effective) else {
                return Ok(missing_key(spec));
            };
            if matches!(
                mapper.field_type,
                FieldTypeId::Keyword
                    | FieldTypeId::Text
                    | FieldTypeId::Ip
            ) {
                return Ok(match keyword_value(reader, field_id, matched.doc_ref.doc)? {
                    Some(value) => Key::Text(value),
                    None => missing_key(spec),
                });
            }
            if mapper.field_type == FieldTypeId::DateNanos {
                // Read the raw biased `i64`; `numeric_value` would return an
                // `f64` and drop sub-millisecond precision (`FR-OS-903`).
                let Some(column) = reader.dv_sorted(field_id).map_err(|error| {
                    SearchError::CorruptSegment {
                        section: "docvalues".into(),
                        detail: error.to_string(),
                    }
                })? else {
                    return Ok(missing_key(spec));
                };
                let raw = column
                    .entries
                    .iter()
                    .find(|entry| entry.doc == matched.doc_ref.doc)
                    .and_then(DvSorted::value_of);
                return Ok(match raw {
                    Some(raw) => Key::Int(decode_i64(raw)),
                    None => missing_key(spec),
                });
            }
            if !mapper.field_type.is_numeric()
                && !matches!(mapper.field_type, FieldTypeId::Date | FieldTypeId::Boolean)
            {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "sort field [{field}] has no doc values in this build"
                    ),
                });
            }
            let stored = numeric_value(reader, field_id, mapper.field_type, matched.doc_ref.doc)?;
            // One doc value per document in this build, so the reduction has a
            // single input; `SortMode::reduce` is still the documented rule.
            let reduced = stored.and_then(|value| spec.mode.reduce(vec![value]));
            Ok(match reduced {
                Some(value) => Key::Number(value),
                None => missing_key(spec),
            })
        }
    }
}

/// True when a candidate sorts strictly after the `search_after` marker.
///
/// The comparison is lexicographic over the sort keys in the request's order,
/// so a tie on the first key falls through to the next one.
fn after_marker(candidate: &Candidate, marker: &[TermValue], sort: &[SortSpec]) -> bool {
    for (index, spec) in sort.iter().enumerate() {
        let Some(value) = marker.get(index) else {
            // The marker is shorter than the sort list: the implicit `_doc`
            // tie-breaker sorts after an equal prefix.
            return true;
        };
        let ordering = candidate.keys[index].compare(&key_of(value), spec.order, &spec.missing);
        if ordering != Ordering::Equal {
            return ordering == Ordering::Greater;
        }
    }
    false
}

fn key_of(value: &TermValue) -> Key {
    match value {
        TermValue::Int(number) => Key::Int(*number),
        TermValue::Float(number) => Key::Number(*number),
        TermValue::Bool(flag) => Key::Number(u8::from(*flag) as f64),
        TermValue::Str(text) => Key::Text(text.clone()),
    }
}

/// The sort key for a document without a value: `_first`/`_last` stay
/// [`Key::Missing`], an explicit `missing` scalar becomes that value.
fn missing_key(spec: &SortSpec) -> Key {
    match &spec.missing {
        Missing::Value(TermValue::Int(number)) => Key::Int(*number),
        Missing::Value(TermValue::Float(number)) => Key::Number(*number),
        Missing::Value(TermValue::Bool(flag)) => Key::Number(u8::from(*flag) as f64),
        Missing::Value(TermValue::Str(text)) => Key::Text(text.clone()),
        Missing::Last | Missing::First => Key::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_comparison_honours_order_and_missing() {
        let low = Key::Number(1.0);
        let high = Key::Number(2.0);
        assert_eq!(low.compare(&high, SortOrder::Asc, &Missing::Last), Ordering::Less);
        assert_eq!(low.compare(&high, SortOrder::Desc, &Missing::Last), Ordering::Greater);
        assert_eq!(
            Key::Missing.compare(&low, SortOrder::Asc, &Missing::First),
            Ordering::Less
        );
        assert_eq!(
            Key::Missing.compare(&low, SortOrder::Asc, &Missing::Last),
            Ordering::Greater
        );
        assert_eq!(
            Key::Text("a".into()).compare(&Key::Text("b".into()), SortOrder::Asc, &Missing::Last),
            Ordering::Less
        );
    }
}
