//! The single executor (`T046`; `contracts/query-ast-v1.md` §3).
//!
//! Every node is evaluated over the published [`SegmentSet`] only: postings for
//! text/keyword, doc values for numeric/date, and the generation's liveness
//! (base `LIVE` plus delete delta). There is no second plan form and no clause
//! is skipped.

use std::collections::HashMap;

use uuid::Uuid;

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};
use crate::seg::{DvSorted, Posting, SegmentReader, TermPostings, TermsData};
use crate::store::SegmentSet;

use super::ast::{
    Bound, Fuzziness, MultiMatchField, MultiMatchType, Operator, QueryNode, TermValue,
};
use super::string::{glob_match, searchable_path};
use super::score::Explanation;

/// Identity of one document inside a shard generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DocRef {
    pub segment: Uuid,
    pub doc: u32,
}

/// One document that matched, with its per-segment score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matched {
    pub doc_ref: DocRef,
    pub score: f32,
}

/// The execution context: one pinned generation, the index mapping and the
/// analyzer registry.
pub struct ExecContext<'a> {
    pub set: &'a SegmentSet,
    pub mapping: &'a IndexMapping,
    pub registry: &'a AnalyzerRegistry,
    /// The index's BM25 `k1`/`b` (`settings.index.similarity.default.bm25`).
    pub bm25: super::score::Bm25Params,
    /// The k-NN pre-pass results. `None` outside a k-NN search, in which case a
    /// `knn` node matches nothing (it cannot exist without the pre-pass).
    pub knn: Option<&'a crate::vector::query::KnnResolutions>,
}

impl<'a> ExecContext<'a> {
    pub fn new(
        set: &'a SegmentSet,
        mapping: &'a IndexMapping,
        registry: &'a AnalyzerRegistry,
    ) -> Self {
        Self {
            set,
            mapping,
            registry,
            bm25: super::score::Bm25Params::default(),
            knn: None,
        }
    }

    /// [`Self::new`] with the index's configured BM25 parameters.
    pub fn with_bm25(
        set: &'a SegmentSet,
        mapping: &'a IndexMapping,
        registry: &'a AnalyzerRegistry,
        bm25: super::score::Bm25Params,
    ) -> Self {
        Self {
            set,
            mapping,
            registry,
            bm25,
            knn: None,
        }
    }

    /// Attach the k-NN pre-pass resolutions.
    pub fn with_knn(
        mut self,
        knn: &'a crate::vector::query::KnnResolutions,
    ) -> Self {
        self.knn = Some(knn);
        self
    }

    /// One posting's BM25 parts under this context's parameters.
    fn bm25(
        &self,
        reader: &SegmentReader,
        field_id: u16,
        doc: u32,
        freq: u32,
        doc_freq: u32,
    ) -> Result<super::score::Bm25Parts, SearchError> {
        super::score::bm25_with(reader, field_id, doc, freq, doc_freq, self.bm25)
    }

    /// Evaluate a node over every live document of the generation.
    pub fn execute(&self, node: &QueryNode) -> Result<Vec<Matched>, SearchError> {
        Ok(self.execute_limited(node, None)?.0)
    }

    /// Evaluate a node, stopping after `limit` matches (`terminate_after`).
    ///
    /// Returns the matches and whether the scan stopped early with at least one
    /// live document left unexamined. `limit = None` scans the whole generation.
    pub fn execute_limited(
        &self,
        node: &QueryNode,
        limit: Option<u32>,
    ) -> Result<(Vec<Matched>, bool), SearchError> {
        let mut out = Vec::new();
        let terminated = self.for_each_match(node, limit, |matched| {
            out.push(matched);
            Ok(())
        })?;
        Ok((out, terminated))
    }

    /// Visit matches in generation order without retaining them.
    ///
    /// `limit` is `terminate_after`: the scan stops once that many matches have
    /// been delivered. The returned flag is true when a live document was left
    /// unexamined.
    pub fn for_each_match(
        &self,
        node: &QueryNode,
        limit: Option<u32>,
        mut visit: impl FnMut(Matched) -> Result<(), SearchError>,
    ) -> Result<bool, SearchError> {
        let mut seen = 0usize;
        if limit == Some(0) {
            return Ok(true);
        }
        for reader in &self.set.segments {
            let segment = reader.segment_id();
            for doc in 0..reader.max_doc() {
                if !self.set.is_live(segment, doc) {
                    continue;
                }
                // `terminate_after` stops only when a further live document
                // would have been examined, matching the previous collector.
                if limit.is_some_and(|limit| seen >= limit as usize) {
                    return Ok(true);
                }
                if let Some(score) = self.matches(node, segment, doc)? {
                    seen += 1;
                    visit(Matched {
                        doc_ref: DocRef { segment, doc },
                        score,
                    })?;
                }
            }
        }
        Ok(false)
    }

    /// Evaluate a node for one document. `None` means "no match".
    pub fn matches(
        &self,
        node: &QueryNode,
        segment: Uuid,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let reader = self.reader(segment)?;
        match node {
            QueryNode::MatchAll { boost } => Ok(Some(*boost)),
            QueryNode::Term {
                field,
                value,
                boost,
                case_insensitive,
            } => self.term(reader, field, value, *case_insensitive, *boost, doc),
            QueryNode::Terms {
                field,
                values,
                boost,
            } => {
                let mut best: Option<f32> = None;
                for value in values {
                    if let Some(score) = self.term(reader, field, value, false, *boost, doc)? {
                        best = Some(best.map_or(score, |current| current.max(score)));
                    }
                }
                Ok(best)
            }
            QueryNode::Ids { values, boost } => {
                let mut best: Option<f32> = None;
                for id in values {
                    let value = TermValue::Str(id.clone());
                    if let Some(score) = self.term(reader, "_id", &value, false, *boost, doc)? {
                        best = Some(best.map_or(score, |current| current.max(score)));
                    }
                }
                Ok(best)
            }
            QueryNode::Range {
                field,
                lower,
                upper,
                boost,
                ..
            } => {
                if self.range_matches(reader, field, lower, upper, doc)? {
                    Ok(Some(*boost))
                } else {
                    Ok(None)
                }
            }
            QueryNode::Exists { field, boost } => {
                if self.exists(reader, field, doc)? {
                    Ok(Some(*boost))
                } else {
                    Ok(None)
                }
            }
            QueryNode::Match {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost,
            } => self.match_query(
                reader,
                field,
                query,
                *operator,
                minimum_should_match.as_ref(),
                analyzer.as_deref(),
                *boost,
                doc,
            ),
            QueryNode::MatchPhrasePrefix {
                field,
                query,
                slop,
                max_expansions,
                analyzer,
                boost,
            } => self.match_phrase_prefix(
                reader,
                field,
                query,
                *slop,
                *max_expansions,
                analyzer.as_deref(),
                *boost,
                doc,
            ),
            QueryNode::MatchBoolPrefix {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost,
            } => self.match_bool_prefix(
                reader,
                field,
                query,
                *operator,
                minimum_should_match.as_ref(),
                analyzer.as_deref(),
                *boost,
                doc,
            ),
            QueryNode::MultiMatch {
                fields,
                query,
                kind,
                operator,
                minimum_should_match,
                tie_breaker,
                analyzer,
                boost,
            } => self.multi_match(
                reader,
                fields,
                query,
                *kind,
                *operator,
                minimum_should_match.as_ref(),
                *tie_breaker,
                analyzer.as_deref(),
                *boost,
                doc,
            ),
            QueryNode::StringQuery { .. } => Err(SearchError::IllegalArgument {
                reason: "query_string was not lowered against the index mapping before execution"
                    .into(),
            }),
            QueryNode::Wildcard {
                field,
                value,
                case_insensitive,
                boost,
            } => self.wildcard_query(reader, field, value, *case_insensitive, *boost, doc),
            QueryNode::Regexp {
                field,
                value,
                case_insensitive,
                boost,
                ..
            } => self.regexp_query(reader, field, value, *case_insensitive, *boost, doc),
            QueryNode::Fuzzy {
                field,
                value,
                fuzziness,
                prefix_length,
                max_expansions,
                transpositions,
                boost,
            } => self.fuzzy_query(
                reader,
                field,
                value,
                fuzziness,
                *prefix_length,
                *max_expansions,
                *transpositions,
                *boost,
                doc,
            ),
            QueryNode::DisMax {
                queries,
                tie_breaker,
                boost,
            } => {
                let mut scores = Vec::new();
                for clause in queries {
                    if let Some(score) = self.matches(clause, segment, doc)? {
                        scores.push(score);
                    }
                }
                if scores.is_empty() {
                    return Ok(None);
                }
                scores.sort_by(|left, right| {
                    right.partial_cmp(left).unwrap_or(std::cmp::Ordering::Equal)
                });
                let best = scores[0];
                let rest: f32 = scores[1..].iter().sum();
                Ok(Some((best + *tie_breaker * rest) * *boost))
            }
            QueryNode::Boosting {
                positive,
                negative,
                negative_boost,
            } => match self.matches(positive, segment, doc)? {
                None => Ok(None),
                Some(score) => {
                    if self.matches(negative, segment, doc)?.is_some() {
                        Ok(Some(score * *negative_boost))
                    } else {
                        Ok(Some(score))
                    }
                }
            },
            QueryNode::MatchPhrase {
                field,
                query,
                slop,
                analyzer,
                boost,
            } => self.match_phrase(reader, field, query, *slop, analyzer.as_deref(), *boost, doc),
            QueryNode::Bool {
                must,
                filter,
                should,
                must_not,
                minimum_should_match,
                boost,
            } => {
                for clause in must_not {
                    if self.matches(clause, segment, doc)?.is_some() {
                        return Ok(None);
                    }
                }
                let mut score = 0.0f32;
                for clause in must {
                    match self.matches(clause, segment, doc)? {
                        Some(value) => score += value,
                        None => return Ok(None),
                    }
                }
                for clause in filter {
                    if self.matches(clause, segment, doc)?.is_none() {
                        return Ok(None);
                    }
                }
                let mut should_matched = 0u32;
                let mut should_score = 0.0f32;
                for clause in should {
                    if let Some(value) = self.matches(clause, segment, doc)? {
                        should_matched += 1;
                        should_score += value;
                    }
                }
                let required = minimum_should_match
                    .as_ref()
                    .map(|minimum| minimum.resolve(should.len() as u32))
                    .unwrap_or_else(|| {
                        if !should.is_empty() && must.is_empty() && filter.is_empty() {
                            1
                        } else {
                            0
                        }
                    });
                if should_matched < required {
                    return Ok(None);
                }
                score += should_score;
                if must.is_empty() && filter.is_empty() && should.is_empty() {
                    score = 1.0;
                }
                Ok(Some(score * *boost))
            }
            QueryNode::ConstantScore { filter, boost } => {
                if self.matches(filter, segment, doc)?.is_some() {
                    Ok(Some(*boost))
                } else {
                    Ok(None)
                }
            }
            QueryNode::Knn { clause } => Ok(self
                .knn
                .and_then(|knn| knn.get(clause, DocRef { segment, doc }))),
        }
    }

    /// The `explain` tree for a matching document, or `None` when the node
    /// does not match. The tree's `value` is the same score [`Self::matches`]
    /// returns and every leaf records the arithmetic it came from.
    pub fn explain(
        &self,
        node: &QueryNode,
        segment: Uuid,
        doc: u32,
    ) -> Result<Option<Explanation>, SearchError> {
        let Some(score) = self.matches(node, segment, doc)? else {
            return Ok(None);
        };
        let reader = self.reader(segment)?;
        self.explain_node(node, reader, score, doc).map(Some)
    }

    fn explain_node(
        &self,
        node: &QueryNode,
        reader: &SegmentReader,
        score: f32,
        doc: u32,
    ) -> Result<Explanation, SearchError> {
        match node {
            QueryNode::Match {
                field,
                query,
                analyzer,
                boost,
                ..
            } => {
                let Some(field_id) = reader.field_id(field) else {
                    return Ok(Explanation::leaf(score, format!("field [{field}]")));
                };
                let terms = self.analyze(field, query, analyzer.as_deref())?;
                let mut details = Vec::new();
                for term in &terms {
                    let Some((posting, doc_freq)) =
                        posting_for(reader, field_id, term.term.as_bytes(), doc)?
                    else {
                        continue;
                    };
                    let parts =
                        self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
                    details.push(parts.explain(field, &term.term));
                }
                Ok(combine(score, *boost, details, format!("match on [{field}]")))
            }
            QueryNode::MatchPhrase {
                field,
                query,
                analyzer,
                boost,
                ..
            } => {
                let Some(field_id) = reader.field_id(field) else {
                    return Ok(Explanation::leaf(score, format!("field [{field}]")));
                };
                let terms = self.analyze(field, query, analyzer.as_deref())?;
                let mut details = Vec::new();
                for term in &terms {
                    let Some((posting, doc_freq)) =
                        posting_for(reader, field_id, term.term.as_bytes(), doc)?
                    else {
                        continue;
                    };
                    let parts =
                        self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
                    details.push(parts.explain(field, &term.term));
                }
                Ok(combine(
                    score,
                    *boost,
                    details,
                    format!("match_phrase on [{field}]"),
                ))
            }
            QueryNode::Term {
                field,
                value,
                case_insensitive,
                boost,
            } => self
                .explain_term(reader, field, value, *case_insensitive, *boost, score, doc)
                .map(|explanation| {
                    explanation.unwrap_or_else(|| {
                        Explanation::leaf(score, format!("term on [{field}] boost={boost}"))
                    })
                }),
            QueryNode::Terms { field, values, boost } => {
                let mut best: Option<Explanation> = None;
                for value in values {
                    if let Ok(Some(candidate)) =
                        self.explain_term(reader, field, value, false, *boost, score, doc)
                    {
                        let better = best
                            .as_ref()
                            .map_or(true, |current| candidate.value > current.value);
                        if better {
                            best = Some(candidate);
                        }
                    }
                }
                Ok(best.unwrap_or_else(|| Explanation::leaf(score, format!("terms on [{field}]"))))
            }
            QueryNode::Bool {
                must,
                filter,
                should,
                boost,
                ..
            } => {
                let mut details = Vec::new();
                for clause in must.iter().chain(should) {
                    if let Some(explanation) = self.explain(clause, reader.segment_id(), doc)? {
                        details.push(explanation);
                    }
                }
                for clause in filter {
                    if self.matches(clause, reader.segment_id(), doc)?.is_some() {
                        details.push(Explanation::leaf(0.0, "filter clause (no score)"));
                    }
                }
                Ok(combine(score, *boost, details, "bool".to_string()))
            }
            QueryNode::ConstantScore { boost, .. } => {
                Ok(Explanation::leaf(score, format!("constant_score boost={boost}")))
            }
            QueryNode::MatchAll { boost } => {
                Ok(Explanation::leaf(score, format!("match_all boost={boost}")))
            }
            QueryNode::Range { field, boost, .. } => {
                Ok(Explanation::leaf(score, format!("range on [{field}] boost={boost}")))
            }
            QueryNode::Exists { field, boost } => {
                Ok(Explanation::leaf(score, format!("exists on [{field}] boost={boost}")))
            }
            QueryNode::Ids { boost, .. } => {
                Ok(Explanation::leaf(score, format!("ids boost={boost}")))
            }
            QueryNode::MatchPhrasePrefix { field, boost, .. } => Ok(Explanation::leaf(
                score,
                format!("match_phrase_prefix on [{field}] boost={boost}"),
            )),
            QueryNode::MatchBoolPrefix { field, boost, .. } => Ok(Explanation::leaf(
                score,
                format!("match_bool_prefix on [{field}] boost={boost}"),
            )),
            QueryNode::MultiMatch {
                fields,
                query,
                operator,
                analyzer,
                boost,
                ..
            } => {
                let mut details = Vec::new();
                for (field, _) in self.expand_fields(fields) {
                    let child = QueryNode::Match {
                        field: field.clone(),
                        query: query.clone(),
                        operator: *operator,
                        minimum_should_match: None,
                        analyzer: analyzer.clone(),
                        boost: 1.0,
                    };
                    if let Some(found) = self.explain(&child, reader.segment_id(), doc)? {
                        details.push(found);
                    }
                }
                Ok(combine(score, *boost, details, "multi_match".to_string()))
            }
            QueryNode::StringQuery { .. } => Err(SearchError::IllegalArgument {
                reason: "query_string was not lowered against the index mapping before _explain"
                    .into(),
            }),
            QueryNode::Wildcard { field, boost, .. } => Ok(Explanation::leaf(
                score,
                format!("wildcard on [{field}] boost={boost} (constant score)"),
            )),
            QueryNode::Regexp { field, boost, .. } => Ok(Explanation::leaf(
                score,
                format!("regexp on [{field}] boost={boost} (constant score)"),
            )),
            QueryNode::Fuzzy { field, boost, .. } => Ok(Explanation::leaf(
                score,
                format!("fuzzy on [{field}] boost={boost} (bm25 x similarity)"),
            )),
            QueryNode::DisMax {
                queries,
                tie_breaker,
                boost,
            } => {
                let mut details = Vec::new();
                for clause in queries {
                    if let Some(found) = self.explain(clause, reader.segment_id(), doc)? {
                        details.push(found);
                    }
                }
                Ok(combine(
                    score,
                    *boost,
                    details,
                    format!("dis_max tie_breaker={tie_breaker}"),
                ))
            }
            QueryNode::Boosting {
                positive,
                negative,
                negative_boost,
            } => {
                let mut details = Vec::new();
                if let Some(found) = self.explain(positive, reader.segment_id(), doc)? {
                    details.push(found);
                }
                if self.matches(negative, reader.segment_id(), doc)?.is_some() {
                    details.push(Explanation::leaf(
                        score,
                        format!("negative clause matched: score x negative_boost {negative_boost}"),
                    ));
                }
                Ok(combine(score, 1.0, details, "boosting".to_string()))
            }
            QueryNode::Knn { clause } => Ok(Explanation::leaf(
                score,
                format!(
                    "knn on [{}] k={} boost={} (score projected onto [0,1])",
                    clause.field, clause.k, clause.boost
                ),
            )),
        }
    }

    fn explain_term(
        &self,
        reader: &SegmentReader,
        field: &str,
        value: &TermValue,
        case_insensitive: bool,
        boost: f32,
        score: f32,
        doc: u32,
    ) -> Result<Option<Explanation>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Ok(None);
        };
        let ty = self.field_type(field);
        if matches!(
            ty,
            Some(FieldTypeId::Long)
                | Some(FieldTypeId::Integer)
                | Some(FieldTypeId::Double)
                | Some(FieldTypeId::Float)
                | Some(FieldTypeId::Date)
                | Some(FieldTypeId::Boolean)
        ) {
            return Ok(Some(Explanation::leaf(
                score,
                format!("term [{}] on numeric field [{field}] boost={boost}", value.as_text()),
            )));
        }
        let needle = term_bytes(value, case_insensitive);
        let Some((posting, doc_freq)) = posting_for(reader, field_id, &needle, doc)? else {
            return Ok(None);
        };
        let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
        let explanation = parts.explain(field, &String::from_utf8_lossy(&needle));
        Ok(Some(if (boost - 1.0).abs() < f32::EPSILON {
            explanation
        } else {
            Explanation {
                value: score,
                description: format!("term score multiplied by boost {boost}"),
                details: vec![explanation],
            }
        }))
    }

    pub fn reader(&self, segment: Uuid) -> Result<&SegmentReader, SearchError> {
        self.set
            .segments
            .iter()
            .find(|reader| reader.segment_id() == segment)
            .map(|reader| reader.as_ref())
            .ok_or_else(|| SearchError::CorruptSegment {
                section: "query".into(),
                detail: format!("segment [{segment}] is not in the pinned generation"),
            })
    }

    fn term(
        &self,
        reader: &SegmentReader,
        field: &str,
        value: &TermValue,
        case_insensitive: bool,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Err(SearchError::ParsingError {
                pointer: format!("/query/term/{field}"),
                detail: format!("query_shard_exception: field [{field}] is not mapped"),
            });
        };
        let ty = self.field_type(field);
        if matches!(
            ty,
            Some(FieldTypeId::Long)
                | Some(FieldTypeId::Integer)
                | Some(FieldTypeId::Double)
                | Some(FieldTypeId::Float)
                | Some(FieldTypeId::Date)
                | Some(FieldTypeId::Boolean)
        ) {
            let wanted = value.as_number().ok_or_else(|| SearchError::IllegalArgument {
                reason: format!(
                    "term value [{}] is not numeric but field [{field}] is [{}]",
                    value.as_text(),
                    ty.map(|ty| ty.as_str()).unwrap_or("unknown")
                ),
            })?;
            let found = numeric_value(reader, field_id, ty.unwrap(), doc)?;
            return Ok(match found {
                Some(found) if (found - wanted).abs() < f64::EPSILON => Some(boost),
                _ => None,
            });
        }
        let needle = term_bytes(value, case_insensitive);
        let Some((posting, doc_freq)) = posting_for(reader, field_id, &needle, doc)? else {
            return Ok(None);
        };
        let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
        Ok(Some(parts.score * boost))
    }

    fn match_query(
        &self,
        reader: &SegmentReader,
        field: &str,
        query: &str,
        operator: Operator,
        minimum_should_match: Option<&super::ast::ShouldMatch>,
        analyzer: Option<&str>,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Err(SearchError::ParsingError {
                pointer: format!("/query/match/{field}"),
                detail: format!("query_shard_exception: field [{field}] is not mapped"),
            });
        };
        let terms = self.analyze(field, query, analyzer)?;
        if terms.is_empty() {
            return Ok(None);
        }
        let mut score = 0.0f32;
        let mut matched_terms = 0usize;
        for term in &terms {
            let Some((posting, doc_freq)) =
                posting_for(reader, field_id, term.term.as_bytes(), doc)?
            else {
                continue;
            };
            let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
            score += parts.score;
            matched_terms += 1;
        }
        let required = match minimum_should_match {
            Some(minimum) => minimum.resolve(terms.len() as u32),
            None => {
                if operator == Operator::And {
                    terms.len() as u32
                } else {
                    1
                }
            }
        };
        if matched_terms == 0 || (matched_terms as u32) < required.max(1) {
            return Ok(None);
        }
        Ok(Some(score * boost))
    }

    /// `match_phrase_prefix`: the exact phrase with the last token expanded as
    /// a dictionary prefix (`max_expansions` bounds the expansion).
    fn match_phrase_prefix(
        &self,
        reader: &SegmentReader,
        field: &str,
        query: &str,
        slop: u32,
        max_expansions: u32,
        analyzer: Option<&str>,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Err(SearchError::ParsingError {
                pointer: format!("/query/match_phrase_prefix/{field}"),
                detail: format!("query_shard_exception: field [{field}] is not mapped"),
            });
        };
        let mut tokens = self.analyze(field, query, analyzer)?;
        let Some(last) = tokens.pop() else {
            return Ok(None);
        };
        if tokens.is_empty() {
            // A single token: the prefix expansion behaves like a prefix query.
            let terms = self.terms(reader, field_id)?;
            let Some(terms) = terms else {
                return Ok(None);
            };
            let ords = prefix_ords(&terms, last.term.as_bytes(), max_expansions)?;
            let mut best: Option<f32> = None;
            for ord in ords {
                if let Some((posting, doc_freq)) = posting_at(reader, field_id, ord, doc)? {
                    let parts =
                        self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
                    best = Some(best.map_or(parts.score, |current: f32| current.max(parts.score)));
                }
            }
            return Ok(best.map(|score| score * boost));
        }
        let terms = self.terms(reader, field_id)?;
        let Some(terms) = terms else {
            return Ok(None);
        };
        let ords = prefix_ords(&terms, last.term.as_bytes(), max_expansions)?;
        let mut positions_per_term: Vec<Vec<u32>> = Vec::with_capacity(tokens.len());
        let mut score = 0.0f32;
        for token in &tokens {
            let Some((posting, doc_freq)) =
                posting_for(reader, field_id, token.term.as_bytes(), doc)?
            else {
                return Ok(None);
            };
            if posting.positions.is_empty() {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "field [{field}] records no positions; match_phrase_prefix needs \
                         index_options positions"
                    ),
                });
            }
            let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
            score += parts.score;
            positions_per_term.push(posting.positions);
        }
        let mut best: Option<f32> = None;
        for ord in ords {
            let Some((posting, doc_freq)) = posting_at(reader, field_id, ord, doc)? else {
                continue;
            };
            let mut positions = positions_per_term.clone();
            positions.push(posting.positions.clone());
            if !phrase_positions(&positions, slop) {
                continue;
            }
            let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
            let candidate = score + parts.score;
            best = Some(best.map_or(candidate, |current: f32| current.max(candidate)));
        }
        Ok(best.map(|score| score * boost))
    }

    /// `match_bool_prefix`: every token is a term clause, the last one a prefix.
    fn match_bool_prefix(
        &self,
        reader: &SegmentReader,
        field: &str,
        query: &str,
        operator: Operator,
        minimum_should_match: Option<&super::ast::ShouldMatch>,
        analyzer: Option<&str>,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Err(SearchError::ParsingError {
                pointer: format!("/query/match_bool_prefix/{field}"),
                detail: format!("query_shard_exception: field [{field}] is not mapped"),
            });
        };
        let mut tokens = self.analyze(field, query, analyzer)?;
        if tokens.is_empty() {
            return Ok(None);
        }
        let last = tokens.pop().expect("non-empty");
        let mut score = 0.0f32;
        let mut matched = 0u32;
        let mut total = 1u32;
        for token in &tokens {
            if let Some((posting, doc_freq)) =
                posting_for(reader, field_id, token.term.as_bytes(), doc)?
            {
                let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
                score += parts.score;
                matched += 1;
            }
            total += 1;
        }
        if let Some(terms) = self.terms(reader, field_id)? {
            let ords = prefix_ords(&terms, last.term.as_bytes(), 1024)?;
            let mut best: Option<f32> = None;
            for ord in ords {
                let Some((posting, doc_freq)) = posting_at(reader, field_id, ord, doc)? else {
                    continue;
                };
                let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
                best = Some(best.map_or(parts.score, |current: f32| current.max(parts.score)));
            }
            if let Some(best) = best {
                score += best;
                matched += 1;
            }
        }
        let required = match minimum_should_match {
            Some(minimum) => minimum.resolve(total),
            None => {
                if operator == Operator::And {
                    total
                } else {
                    1
                }
            }
        };
        if matched == 0 || matched < required.max(1) {
            return Ok(None);
        }
        Ok(Some(score * boost))
    }

    /// `multi_match` over the expanded field patterns (`FR-OS-601`).
    #[allow(clippy::too_many_arguments)]
    fn multi_match(
        &self,
        reader: &SegmentReader,
        fields: &[MultiMatchField],
        query: &str,
        kind: MultiMatchType,
        operator: Operator,
        minimum_should_match: Option<&super::ast::ShouldMatch>,
        tie_breaker: f32,
        analyzer: Option<&str>,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let expanded = self.expand_fields(fields);
        if expanded.is_empty() {
            return Ok(None);
        }
        let mut per_field = Vec::with_capacity(expanded.len());
        for (field, field_boost) in &expanded {
            let per_clause = match kind {
                MultiMatchType::Phrase => self.match_phrase(
                    reader,
                    field,
                    query,
                    0,
                    analyzer,
                    1.0,
                    doc,
                )?,
                MultiMatchType::PhrasePrefix => self.match_phrase_prefix(
                    reader,
                    field,
                    query,
                    0,
                    1024,
                    analyzer,
                    1.0,
                    doc,
                )?,
                _ => self.match_query(
                    reader,
                    field,
                    query,
                    operator,
                    minimum_should_match,
                    analyzer,
                    1.0,
                    doc,
                )?,
            };
            if let Some(score) = per_clause {
                per_field.push(score * field_boost);
            }
        }
        if per_field.is_empty() {
            return Ok(None);
        }
        let score = match kind {
            MultiMatchType::MostFields | MultiMatchType::CrossFields => {
                per_field.iter().sum::<f32>()
            }
            MultiMatchType::BestFields
            | MultiMatchType::Phrase
            | MultiMatchType::PhrasePrefix => {
                per_field.sort_by(|left, right| {
                    right.partial_cmp(left).unwrap_or(std::cmp::Ordering::Equal)
                });
                let best = per_field[0];
                let rest: f32 = per_field[1..].iter().sum();
                best + tie_breaker * rest
            }
        };
        Ok(Some(score * boost))
    }

    /// `wildcard`: an anchored match over the field's term dictionary. The scan
    /// starts at the pattern's literal prefix and is bounded; the score is the
    /// clause `boost` (a constant-score match).
    fn wildcard_query(
        &self,
        reader: &SegmentReader,
        field: &str,
        pattern: &str,
        case_insensitive: bool,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Ok(None);
        };
        let Some(terms) = self.terms(reader, field_id)? else {
            return Ok(None);
        };
        let typed = self.field_type(field);
        let text_field = matches!(
            typed,
            Some(crate::mapping::FieldTypeId::Text)
                | Some(crate::mapping::FieldTypeId::MatchOnlyText)
                | None
        );
        let pattern = if text_field || case_insensitive {
            pattern.to_lowercase()
        } else {
            pattern.to_string()
        };
        let literal = literal_prefix(&pattern);
        let ords = prefix_ords(&terms, literal.as_bytes(), TERM_SCAN_LIMIT)?;
        for ord in ords {
            let Some(term) = terms.by_ord(ord) else {
                continue;
            };
            let text = String::from_utf8_lossy(&term.term);
            if !glob_match(&pattern, &text) {
                continue;
            }
            if posting_at(reader, field_id, ord, doc)?.is_some() {
                return Ok(Some(boost));
            }
        }
        Ok(None)
    }

    /// `regexp`: the pattern is anchored (`^(?:…)$`) and matched against the
    /// term dictionary; the score is the clause `boost`.
    fn regexp_query(
        &self,
        reader: &SegmentReader,
        field: &str,
        pattern: &str,
        case_insensitive: bool,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Ok(None);
        };
        let Some(terms) = self.terms(reader, field_id)? else {
            return Ok(None);
        };
        let typed = self.field_type(field);
        let text_field = matches!(
            typed,
            Some(crate::mapping::FieldTypeId::Text)
                | Some(crate::mapping::FieldTypeId::MatchOnlyText)
        );
        let expression = format!("^(?:{pattern})$");
        let regex = regex::RegexBuilder::new(&expression)
            .case_insensitive(case_insensitive || text_field)
            .build()
            .map_err(|error| SearchError::ParsingError {
                pointer: format!("/query/regexp/{field}"),
                detail: format!("[{pattern}] is not a valid regexp: {error}"),
            })?;
        if terms.len() > TERM_SCAN_LIMIT as usize {
            return Err(too_many_terms(TERM_SCAN_LIMIT));
        }
        for term in &terms.terms {
            let text = String::from_utf8_lossy(&term.term);
            if !regex.is_match(&text) {
                continue;
            }
            if posting_at(reader, field_id, term.term_ord, doc)?.is_some() {
                return Ok(Some(boost));
            }
        }
        Ok(None)
    }

    /// `fuzzy`: a bounded Levenshtein automaton over the term dictionary.
    #[allow(clippy::too_many_arguments)]
    fn fuzzy_query(
        &self,
        reader: &SegmentReader,
        field: &str,
        value: &str,
        fuzziness: &Fuzziness,
        prefix_length: u32,
        max_expansions: u32,
        transpositions: bool,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Ok(None);
        };
        let Some(terms) = self.terms(reader, field_id)? else {
            return Ok(None);
        };
        let typed = self.field_type(field);
        let text_field = matches!(
            typed,
            Some(crate::mapping::FieldTypeId::Text)
                | Some(crate::mapping::FieldTypeId::MatchOnlyText)
                | None
        );
        let needle = if text_field {
            value.to_lowercase()
        } else {
            value.to_string()
        };
        let prefix_len = prefix_length as usize;
        let prefix = prefix_byte_len(&needle, prefix_len);
        let ords = prefix_ords(&terms, &needle.as_bytes()[..prefix], TERM_SCAN_LIMIT)?;
        let mut best: Option<f32> = None;
        let mut expansions = 0u32;
        for ord in ords {
            let Some(term) = terms.by_ord(ord) else {
                continue;
            };
            let candidate = String::from_utf8_lossy(&term.term).into_owned();
            if !candidate.starts_with(&needle[..prefix]) {
                continue;
            }
            let distance = fuzziness.for_len(candidate.chars().count());
            let Some(distance) = bounded_levenshtein(
                &needle,
                &candidate,
                distance,
                prefix_len,
                transpositions,
            ) else {
                continue;
            };
            let Some((posting, doc_freq)) = posting_at(reader, field_id, ord, doc)? else {
                continue;
            };
            expansions += 1;
            if expansions > max_expansions.max(1) {
                break;
            }
            let parts = self.bm25(reader, field_id, doc, posting.freq, doc_freq)?;
            let length = candidate.chars().count().max(1) as f32;
            let similarity = (1.0 - distance as f32 / length).max(0.0);
            let candidate = parts.score * similarity * boost;
            best = Some(best.map_or(candidate, |current: f32| current.max(candidate)));
        }
        Ok(best)
    }

    fn terms(
        &self,
        reader: &SegmentReader,
        field_id: u16,
    ) -> Result<Option<std::sync::Arc<TermsData>>, SearchError> {
        reader.terms(field_id).map_err(segment_error)
    }

    /// Expand `multi_match` field patterns against the live mapping.
    fn expand_fields(&self, fields: &[MultiMatchField]) -> Vec<(String, f32)> {
        let mut out = Vec::new();
        let leaf_paths = self.mapping.leaf_paths();
        for field in fields {
            if field.field.contains('*') || field.field.contains('?') {
                let mut matched: Vec<String> = leaf_paths
                    .iter()
                    .filter(|path| {
                        glob_match(&field.field, path) && searchable_path(self.mapping, path)
                    })
                    .cloned()
                    .collect();
                matched.sort();
                matched.dedup();
                out.extend(matched.into_iter().map(|name| (name, field.boost)));
            } else {
                out.push((field.field.clone(), field.boost));
            }
        }
        out.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.partial_cmp(&right.1).unwrap_or(std::cmp::Ordering::Equal))
        });
        out.dedup();
        out
    }

    fn match_phrase(
        &self,
        reader: &SegmentReader,
        field: &str,
        query: &str,
        slop: u32,
        analyzer: Option<&str>,
        boost: f32,
        doc: u32,
    ) -> Result<Option<f32>, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Err(SearchError::ParsingError {
                pointer: format!("/query/match_phrase/{field}"),
                detail: format!("query_shard_exception: field [{field}] is not mapped"),
            });
        };
        let tokens = self.analyze(field, query, analyzer)?;
        if tokens.is_empty() {
            return Ok(None);
        }
        let tokens = tokens
            .iter()
            .map(|token| (token.term.clone().into_bytes(), token.position))
            .collect::<Vec<_>>();
        let postings = reader
            .postings(field_id)
            .map_err(|error| SearchError::CorruptSegment {
                section: "query".into(),
                detail: error.to_string(),
            })?;
        let terms = reader
            .terms(field_id)
            .map_err(|error| SearchError::CorruptSegment {
                section: "query".into(),
                detail: error.to_string(),
            })?;
        let Some(terms) = terms else {
            return Ok(None);
        };
        let mut positions_per_term: Vec<Vec<u32>> = Vec::with_capacity(tokens.len());
        let mut score = 0.0f32;
        for (term, _) in &tokens {
            let Some(ord) = terms.ord(term) else {
                return Ok(None);
            };
            let entry = &postings[ord as usize];
            let Some(posting) = entry.postings.iter().find(|posting| posting.doc == doc) else {
                return Ok(None);
            };
            if posting.positions.is_empty() {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "field [{field}] records no positions; match_phrase needs index_options positions"
                    ),
                });
            }
            let parts = self.bm25(reader, field_id, doc, posting.freq, entry.doc_freq())?;
            score += parts.score;
            positions_per_term.push(posting.positions.clone());
        }
        if phrase_positions(&positions_per_term, slop) {
            Ok(Some(score * boost))
        } else {
            Ok(None)
        }
    }

    fn range_matches(
        &self,
        reader: &SegmentReader,
        field: &str,
        lower: &Bound,
        upper: &Bound,
        doc: u32,
    ) -> Result<bool, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            return Ok(false);
        };
        let ty = self.field_type(field);
        let numeric = matches!(
            ty,
            Some(FieldTypeId::Long)
                | Some(FieldTypeId::Integer)
                | Some(FieldTypeId::Double)
                | Some(FieldTypeId::Float)
                | Some(FieldTypeId::Date)
                | Some(FieldTypeId::Boolean)
        );
        if numeric {
            let Some(value) = numeric_value(reader, field_id, ty.unwrap(), doc)? else {
                return Ok(false);
            };
            let above = match lower {
                Bound::Unbounded => true,
                Bound::Gte(bound) => bound
                    .as_number()
                    .is_some_and(|bound| value >= bound),
                Bound::Gt(bound) => bound
                    .as_number()
                    .is_some_and(|bound| value > bound),
                Bound::Lte(_) | Bound::Lt(_) => true,
            };
            let below = match upper {
                Bound::Unbounded => true,
                Bound::Lte(bound) => bound
                    .as_number()
                    .is_some_and(|bound| value <= bound),
                Bound::Lt(bound) => bound
                    .as_number()
                    .is_some_and(|bound| value < bound),
                Bound::Gte(_) | Bound::Gt(_) => true,
            };
            return Ok(above && below);
        }
        let Some(value) = keyword_value(reader, field_id, doc)? else {
            return Ok(false);
        };
        let value = value.into_bytes();
        let above = match lower {
            Bound::Unbounded => true,
            Bound::Gte(bound) => value >= term_bytes(bound, false),
            Bound::Gt(bound) => value > term_bytes(bound, false),
            Bound::Lte(_) | Bound::Lt(_) => true,
        };
        let below = match upper {
            Bound::Unbounded => true,
            Bound::Lte(bound) => value <= term_bytes(bound, false),
            Bound::Lt(bound) => value < term_bytes(bound, false),
            Bound::Gte(_) | Bound::Gt(_) => true,
        };
        Ok(above && below)
    }

    fn exists(
        &self,
        reader: &SegmentReader,
        field: &str,
        doc: u32,
    ) -> Result<bool, SearchError> {
        let Some(field_id) = reader.field_id(field) else {
            // `exists` on an unmapped field is an empty result, not an error.
            return Ok(false);
        };
        let ty = self.field_type(field);
        if let Some(ty) = ty {
            if matches!(
                ty,
                FieldTypeId::Keyword
                    | FieldTypeId::Long
                    | FieldTypeId::Integer
                    | FieldTypeId::Double
                    | FieldTypeId::Float
                    | FieldTypeId::Date
                    | FieldTypeId::Boolean
            ) {
                return Ok(numeric_value(reader, field_id, ty, doc)
                    .ok()
                    .flatten()
                    .is_some()
                    || keyword_value(reader, field_id, doc)?.is_some());
            }
        }
        if let Some(norms) = reader.norms(field_id).map_err(segment_error)? {
            if norms.length(doc) > 0 {
                return Ok(true);
            }
        }
        Ok(source_path_exists(
            &reader.stored_doc(doc).map_err(segment_error)?.unwrap_or_default(),
            field,
        ))
    }

    fn analyze(
        &self,
        field: &str,
        text: &str,
        analyzer: Option<&str>,
    ) -> Result<Vec<crate::analysis::Token>, SearchError> {
        let mapper = self.mapping.get(field);
        let name = analyzer
            .map(str::to_string)
            .or_else(|| mapper.and_then(|mapper| mapper.analyzer.clone()))
            .unwrap_or_else(|| match mapper.map(|mapper| mapper.field_type) {
                // A keyword-like field has no analysis chain: one token, case
                // preserved, exactly as the documented default.
                Some(crate::mapping::FieldTypeId::Keyword)
                | Some(crate::mapping::FieldTypeId::ConstantKeyword)
                | Some(crate::mapping::FieldTypeId::Wildcard) => "keyword".into(),
                _ => "standard".into(),
            });
        self.registry.analyze(&name, text)
    }

    fn field_type(&self, field: &str) -> Option<FieldTypeId> {
        self.mapping
            .effective_field(field)
            .map(|(_, mapper)| mapper.field_type)
    }
}

/// Upper bound on the terms one anchored `regexp`/`wildcard` scan may touch.
const TERM_SCAN_LIMIT: u32 = 65_536;

/// Ordinals whose term starts with `prefix`, ascending and capped at `max`.
fn prefix_ords(terms: &TermsData, prefix: &[u8], max: u32) -> Result<Vec<u32>, SearchError> {
    let start = terms
        .terms
        .partition_point(|entry| entry.term.as_slice() < prefix);
    let mut found = Vec::new();
    for entry in &terms.terms[start..] {
        if !entry.term.starts_with(prefix) || found.len() >= max as usize {
            break;
        }
        found.push(entry.term_ord);
    }
    Ok(found)
}

/// The posting of one dictionary ordinal for `doc`, with the term's `doc_freq`.
fn posting_at(
    reader: &SegmentReader,
    field_id: u16,
    ord: u32,
    doc: u32,
) -> Result<Option<(Posting, u32)>, SearchError> {
    let postings = reader.postings(field_id).map_err(segment_error)?;
    let Some(entry) = postings.get(ord as usize) else {
        return Ok(None);
    };
    Ok(entry
        .postings
        .iter()
        .find(|posting| posting.doc == doc)
        .map(|posting| (posting.clone(), entry.doc_freq())))
}

/// The literal bytes before the first wildcard character.
fn literal_prefix(pattern: &str) -> String {
    pattern
        .chars()
        .take_while(|character| *character != '*' && *character != '?')
        .collect()
}

/// The byte index after the first `count` characters.
fn prefix_byte_len(text: &str, count: usize) -> usize {
    text.char_indices()
        .nth(count)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}

/// Bounded Levenshtein (optionally Damerau) distance.
///
/// `None` means the distance exceeds `max`, the length difference alone exceeds
/// `max`, or the first `prefix_len` characters differ (the documented
/// `prefix_length` rule). The DP abandons a row as soon as its minimum exceeds
/// `max`, so a distant candidate is rejected without a full table.
fn bounded_levenshtein(
    a: &str,
    b: &str,
    max: u32,
    prefix_len: usize,
    transpositions: bool,
) -> Option<u32> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let prefix = prefix_len.min(a.len()).min(b.len());
    if a[..prefix] != b[..prefix] {
        return None;
    }
    let max = max as usize;
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut prev2 = vec![0usize; b.len() + 1];
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut value = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            if transpositions && i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                value = value.min(prev2[j - 2] + 1);
            }
            curr[j] = value;
            row_min = row_min.min(value);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    let distance = prev[b.len()];
    (distance <= max).then_some(distance as u32)
}

fn too_many_terms(limit: u32) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!(
            "too_many_clauses: the field's term dictionary exceeds the {limit}-term scan bound"
        ),
    }
}

fn segment_error(error: crate::seg::SegmentError) -> SearchError {
    SearchError::CorruptSegment {
        section: "query".into(),
        detail: error.to_string(),
    }
}

/// The term bytes a `term`/`terms` clause compares against.
pub fn term_bytes(value: &TermValue, case_insensitive: bool) -> Vec<u8> {
    let text = value.as_text();
    if case_insensitive {
        text.to_lowercase().into_bytes()
    } else {
        text.into_bytes()
    }
}

/// Find one term's posting for a doc and the term's exact `doc_freq`.
fn posting_for(
    reader: &SegmentReader,
    field_id: u16,
    term: &[u8],
    doc: u32,
) -> Result<Option<(Posting, u32)>, SearchError> {
    let Some(terms) = reader.terms(field_id).map_err(segment_error)? else {
        return Ok(None);
    };
    let Some(ord) = terms.ord(term) else {
        return Ok(None);
    };
    let postings = reader.postings(field_id).map_err(segment_error)?;
    let entry: &TermPostings = &postings[ord as usize];
    Ok(entry
        .postings
        .iter()
        .find(|posting| posting.doc == doc)
        .map(|posting| (posting.clone(), entry.doc_freq())))
}

/// The term's postings (used by phrase matching and tests).
pub fn term_postings(
    reader: &SegmentReader,
    field_id: u16,
    term: &[u8],
) -> Result<Option<TermPostings>, SearchError> {
    let Some(terms) = reader.terms(field_id).map_err(segment_error)? else {
        return Ok(None);
    };
    let Some(ord) = terms.ord(term) else {
        return Ok(None);
    };
    Ok(reader
        .postings(field_id)
        .map_err(segment_error)?
        .get(ord as usize)
        .cloned())
}

/// Wrap per-clause explanations, keeping a single un-boosted clause verbatim so
/// its `idf`/`tf` leaves stay visible at the hit level.
fn combine(
    score: f32,
    boost: f32,
    mut details: Vec<Explanation>,
    description: String,
) -> Explanation {
    if details.len() == 1 && (boost - 1.0).abs() < f32::EPSILON {
        return details.remove(0);
    }
    if details.is_empty() {
        return Explanation::leaf(score, description);
    }
    Explanation {
        value: score,
        description: format!("{description}, sum of the matching clauses' scores"),
        details,
    }
}

/// Phrase adjacency with `slop` allowed gaps.
fn phrase_positions(positions_per_term: &[Vec<u32>], slop: u32) -> bool {
    let Some(first) = positions_per_term.first() else {
        return false;
    };
    for start in first {
        let mut previous = *start;
        let mut ok = true;
        for positions in &positions_per_term[1..] {
            let next = positions
                .iter()
                .copied()
                .filter(|position| *position > previous)
                .find(|position| position - previous - 1 <= slop);
            match next {
                Some(position) => previous = position,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return true;
        }
    }
    false
}

/// The keyword value of one doc (DV_ORD → term dictionary).
pub fn keyword_value(
    reader: &SegmentReader,
    field_id: u16,
    doc: u32,
) -> Result<Option<String>, SearchError> {
    let Some(column) = reader.dv_ord(field_id).map_err(segment_error)? else {
        return Ok(None);
    };
    let Some(position) = column.position(doc) else {
        return Ok(None);
    };
    let Some(terms) = reader.terms(field_id).map_err(segment_error)? else {
        return Ok(None);
    };
    Ok(terms
        .by_ord(position)
        .map(|term| String::from_utf8_lossy(&term.term).into_owned()))
}

/// Encode an `i64` so unsigned byte/numeric order equals signed order.
pub fn encode_i64(value: i64) -> u64 {
    (value as u64) ^ (1u64 << 63)
}

pub fn decode_i64(value: u64) -> i64 {
    (value ^ (1u64 << 63)) as i64
}

/// Encode an `f64` into the same order-preserving `u64` space.
pub fn encode_f64(value: f64) -> u64 {
    if value == 0.0 {
        // `0.0 == -0.0`, so both encode to the same order-preserving value.
        return 1u64 << 63;
    }
    let bits = value.to_bits();
    if bits & (1u64 << 63) != 0 {
        !bits
    } else {
        bits | (1u64 << 63)
    }
}

pub fn decode_f64(value: u64) -> f64 {
    let bits = if value & (1u64 << 63) != 0 {
        value & !(1u64 << 63)
    } else {
        !value
    };
    f64::from_bits(bits)
}

/// The numeric value of one doc, read from `DV_SORTED`.
pub fn numeric_value(
    reader: &SegmentReader,
    field_id: u16,
    ty: FieldTypeId,
    doc: u32,
) -> Result<Option<f64>, SearchError> {
    let Some(column) = reader.dv_sorted(field_id).map_err(segment_error)? else {
        return Ok(None);
    };
    Ok(sorted_value(&column, ty, doc))
}

fn sorted_value(column: &DvSorted, ty: FieldTypeId, doc: u32) -> Option<f64> {
    let entry = column.entries.iter().find(|entry| entry.doc == doc)?;
    let raw = DvSorted::value_of(entry)?;
    Some(match ty {
        FieldTypeId::Double | FieldTypeId::Float => decode_f64(raw),
        _ => decode_i64(raw) as f64,
    })
}

fn source_path_exists(source: &[u8], path: &str) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(source) else {
        return false;
    };
    path_exists(&value, path)
}

fn path_exists(value: &serde_json::Value, path: &str) -> bool {
    let segments: Vec<&str> = path.split('.').collect();
    fn walk(value: &serde_json::Value, segments: &[&str]) -> bool {
        let Some((head, rest)) = segments.split_first() else {
            return !value.is_null();
        };
        match value {
            serde_json::Value::Object(map) => map
                .get(*head)
                .is_some_and(|value| walk(value, rest)),
            serde_json::Value::Array(items) => {
                items.iter().any(|item| walk(item, segments))
            }
            _ => false,
        }
    }
    walk(value, &segments)
}

/// A cheap map from doc id to score for tests and phrase helpers.
pub fn score_map(matched: &[Matched]) -> HashMap<DocRef, f32> {
    matched
        .iter()
        .map(|matched| (matched.doc_ref, matched.score))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_encodings_are_order_preserving() {
        for (a, b) in [(-10i64, 3i64), (0, 0), (i64::MIN, i64::MAX)] {
            assert_eq!(encode_i64(a).cmp(&encode_i64(b)), a.cmp(&b));
            assert_eq!(decode_i64(encode_i64(a)), a);
        }
        for (a, b) in [(-1.5f64, 2.25f64), (0.0, -0.0), (1e-9, 1e9)] {
            assert_eq!(encode_f64(a).cmp(&encode_f64(b)), a.partial_cmp(&b).unwrap());
            assert_eq!(decode_f64(encode_f64(a)), a);
        }
    }

    #[test]
    fn phrase_positions_accepts_adjacent_terms_and_slop() {
        assert!(phrase_positions(&[vec![3], vec![4]], 0));
        assert!(!phrase_positions(&[vec![3], vec![5]], 0));
        assert!(phrase_positions(&[vec![3], vec![5]], 1));
        assert!(phrase_positions(&[vec![1, 9], vec![2], vec![3]], 0));
        assert!(!phrase_positions(&[vec![1], vec![2], vec![9]], 0));
    }
}
