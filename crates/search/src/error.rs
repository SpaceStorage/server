//! The Increment-1 error taxonomy (`tasks.md` T003/T004).
//!
//! Every variant names the offending element and renders as a refusal. A
//! `SearchError` has a stable `code()` (the wire error type the handler emits)
//! and an HTTP status, so a caller can never confuse a refusal with a success.

use std::fmt;

/// A search-engine refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchError {
    /// No index with this name in the caller's namespace.
    IndexNotFound { index: String },
    /// A create against an existing index name.
    IndexAlreadyExists { index: String },
    /// A read or write against a closed index (`FR-OS-212`).
    IndexClosed { index: String },
    /// A named metadata object (alias, template, repository) that does not
    /// exist.
    ResourceNotFound { kind: String, name: String },
    /// A named metadata object that already exists.
    ResourceAlreadyExists { kind: String, name: String },
    /// Two templates match an index at the same priority and would produce
    /// different bodies (`FR-OS-208`).
    TemplateConflict {
        pattern: String,
        first: String,
        second: String,
    },
    /// An index expression that names another tenant namespace (constitution
    /// IX).
    CrossNamespace { expression: String },
    /// A setting the body names that this build does not serve.
    UnknownSetting { setting: String },
    /// A static setting changed on an open index (`FR-OS-204`).
    StaticSettingRefused { setting: String, index: String },
    /// An incompatible mapping change: type or analyzer differs.
    ///
    /// Changing either requires reindexing into a new container through the
    /// `010` transform; a live index is never reinterpreted (`FR-OS-411`).
    MappingConflict {
        field: String,
        existing: String,
        requested: String,
    },
    /// A field type name that is not in the datatype registry.
    UnknownFieldType { ty: String, field: String },
    /// A field parameter name that the mapper does not implement.
    UnknownFieldParam { field: String, param: String },
    /// A query node name that the Increment-1 AST does not implement.
    UnknownQueryType { name: String, pointer: String },
    /// An aggregation name that the registry does not implement.
    UnknownAggregation { name: String },
    /// A segment whose format version is not the supported version.
    SegmentVersionRefused { found: u16, supported: u16 },
    /// A truncated or checksum-invalid segment section.
    CorruptSegment { section: String, detail: String },
    /// A mapping body that does not parse, with the JSON pointer to the fault.
    MappingParseError { pointer: String, detail: String },
    /// A get/update/delete of a document that does not exist.
    DocumentNotFound { id: String },
    /// Optimistic-concurrency or `version_type` mismatch.
    VersionConflict {
        index: String,
        id: String,
        expected: u64,
        actual: u64,
    },
    /// The requested shard is not active on this node.
    ShardUnavailable { shard: u32 },
    /// No engine is injected into the port (first-binary refusal, `FR-OS-012`).
    EngineAbsent,
    /// An analyzer or normalizer name that is not registered.
    UnknownAnalyzer { name: String },
    /// An analysis component name that is not registered.
    UnknownAnalysisComponent { kind: &'static str, name: String },
    /// An analysis component parameter that is invalid for the component.
    InvalidAnalysisParameter {
        component: String,
        detail: String,
    },
    /// `dynamic: strict` met a field that the mapping does not declare.
    StrictDynamicMapping { field: String },
    /// A request parameter or setting outside the build's limits (shard count,
    /// result window, sort without doc values, `wait_for_active_shards`, …).
    IllegalArgument { reason: String },
    /// A query/aggregation body that does not parse, with the JSON pointer.
    ParsingError { pointer: String, detail: String },
    /// A documented clause this build refuses by name (`unsupported_operation`,
    /// `contracts/query-ast-v1.md` §8). The clause is named so a client can
    /// probe the refusal instead of seeing a generic bad request.
    UnsupportedOperation { clause: String, detail: String },
    /// A circuit breaker refused the reservation before an allocation
    /// (`circuit_breaking_exception`, `429`; `FR-OS-709`, `FR-OS-1721`).
    CircuitBreaker {
        breaker: String,
        limit: usize,
        estimated: usize,
    },
    /// An aggregation planned more buckets than `search.max_buckets`
    /// (`too_many_buckets_exception`, `429`; `FR-OS-710`).
    TooManyBuckets { limit: usize, requested: usize },
    /// More open scroll/PIT contexts than `search.max_open_scroll_context`
    /// (`too_many_scroll_contexts`, `429`; `FR-OS-604`, `FR-OS-622`).
    TooManyScrollContexts { limit: usize },
    /// A scroll or PIT id that is unknown, cleared or expired
    /// (`search_context_missing_exception`, `404`; `FR-OS-604`).
    SearchContextMissing { id: String },
    /// A bounded-script source that does not parse or names a refused construct
    /// (`FR-OS-1909`). The byte offset and construct are always carried.
    ScriptParse {
        offset: usize,
        construct: String,
        detail: String,
    },
    /// A bounded-script source that exceeds the node/evaluation budget
    /// (`FR-OS-1909`; `contracts/query-ast-v1.md` §5).
    ScriptBudget {
        budget: &'static str,
        limit: usize,
        observed: usize,
    },
    /// An SQL/PPL source that does not parse (`FR-OS-1206`).
    SyntaxCheck { position: usize, detail: String },
    /// A well-formed SQL/PPL construct this build refuses by name
    /// (`FR-OS-1206`; no silent rewrite).
    SemanticCheck { construct: String, detail: String },
    /// An ingest processor or pipeline failure (`FR-OS-1104`/`FR-OS-1109`).
    IngestError {
        processor: Option<String>,
        detail: String,
    },
}

impl SearchError {
    /// The stable wire error type emitted in the `{"error":{"type":…}}` envelope.
    pub fn code(&self) -> &'static str {
        match self {
            Self::IndexNotFound { .. } => "index_not_found_exception",
            Self::IndexAlreadyExists { .. } => "resource_already_exists_exception",
            Self::IndexClosed { .. } => "index_closed_exception",
            Self::ResourceNotFound { .. } => "resource_not_found_exception",
            Self::ResourceAlreadyExists { .. } => "resource_already_exists_exception",
            Self::TemplateConflict { .. } => "invalid_index_template_exception",
            Self::CrossNamespace { .. } => "illegal_argument_exception",
            Self::UnknownSetting { .. } => "illegal_argument_exception",
            Self::StaticSettingRefused { .. } => "illegal_argument_exception",
            Self::MappingConflict { .. } => "illegal_argument_exception",
            Self::UnknownFieldType { .. } | Self::UnknownFieldParam { .. } => {
                "mapper_parsing_exception"
            }
            Self::UnknownQueryType { .. } | Self::UnknownAggregation { .. } => "parsing_exception",
            Self::SegmentVersionRefused { .. } => "unsupported_segment_version",
            Self::CorruptSegment { .. } => "corrupt_segment_exception",
            Self::MappingParseError { .. } => "mapper_parsing_exception",
            Self::DocumentNotFound { .. } => "document_missing_exception",
            Self::VersionConflict { .. } => "version_conflict_engine_exception",
            Self::ShardUnavailable { .. } => "search_phase_execution_exception",
            Self::EngineAbsent => "engine_absent",
            Self::UnknownAnalyzer { .. }
            | Self::UnknownAnalysisComponent { .. }
            | Self::InvalidAnalysisParameter { .. } => "illegal_argument_exception",
            Self::StrictDynamicMapping { .. } => "strict_dynamic_mapping_exception",
            Self::IllegalArgument { .. } => "illegal_argument_exception",
            Self::ParsingError { .. } => "parsing_exception",
            Self::UnsupportedOperation { .. } => "unsupported_operation",
            Self::CircuitBreaker { .. } => "circuit_breaking_exception",
            Self::TooManyBuckets { .. } => "too_many_buckets_exception",
            Self::TooManyScrollContexts { .. } => "too_many_scroll_contexts",
            Self::SearchContextMissing { .. } => "search_context_missing_exception",
            Self::ScriptParse { .. } | Self::ScriptBudget { .. } => "script_exception",
            Self::SyntaxCheck { .. } => "SyntaxCheckException",
            Self::SemanticCheck { .. } => "SemanticCheckException",
            Self::IngestError { .. } => "ingest_exception",
        }
    }

    /// The HTTP status the handler uses for this refusal.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::IndexNotFound { .. }
            | Self::DocumentNotFound { .. }
            | Self::ResourceNotFound { .. }
            | Self::SearchContextMissing { .. } => 404,
            Self::IndexAlreadyExists { .. }
            | Self::VersionConflict { .. }
            | Self::ResourceAlreadyExists { .. } => 409,
            Self::ShardUnavailable { .. } => 503,
            Self::EngineAbsent => 501,
            Self::SegmentVersionRefused { .. } | Self::CorruptSegment { .. } => 500,
            Self::CircuitBreaker { .. }
            | Self::TooManyBuckets { .. }
            | Self::TooManyScrollContexts { .. } => 429,
            Self::MappingConflict { .. }
            | Self::UnknownFieldType { .. }
            | Self::UnknownFieldParam { .. }
            | Self::UnknownQueryType { .. }
            | Self::UnknownAggregation { .. }
            | Self::MappingParseError { .. }
            | Self::UnknownAnalyzer { .. }
            | Self::UnknownAnalysisComponent { .. }
            | Self::InvalidAnalysisParameter { .. }
            | Self::StrictDynamicMapping { .. }
            | Self::IndexClosed { .. }
            | Self::TemplateConflict { .. }
            | Self::CrossNamespace { .. }
            | Self::UnknownSetting { .. }
            | Self::StaticSettingRefused { .. } => 400,
            Self::IllegalArgument { .. } => 400,
            Self::ParsingError { .. } => 400,
            Self::UnsupportedOperation { .. } => 400,
            Self::ScriptParse { .. }
            | Self::ScriptBudget { .. }
            | Self::SyntaxCheck { .. }
            | Self::SemanticCheck { .. }
            | Self::IngestError { .. } => 400,
        }
    }

    /// True for every variant: there is no success constructor in this type.
    pub fn is_refusal(&self) -> bool {
        true
    }
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // One renderer, one place: the code prefixes the human detail, so a
        // refusal can never look like a success.
        let text = match self {
            Self::IndexNotFound { index } => format!("no such index [{index}]"),
            Self::IndexAlreadyExists { index } => format!("index [{index}] already exists"),
            Self::IndexClosed { index } => format!(
                "index [{index}] is closed; open it before searching or writing"
            ),
            Self::ResourceNotFound { kind, name } => format!("no such {kind} [{name}]"),
            Self::ResourceAlreadyExists { kind, name } => {
                format!("{kind} [{name}] already exists")
            }
            Self::TemplateConflict {
                pattern,
                first,
                second,
            } => format!(
                "index pattern [{pattern}] matches templates [{first}] and [{second}] at the \
                 same priority and they resolve to different bodies; set a priority"
            ),
            Self::CrossNamespace { expression } => format!(
                "index expression [{expression}] names a namespace outside this tenant; \
                 cross-namespace resolution is refused"
            ),
            Self::UnknownSetting { setting } => {
                format!("setting [{setting}] is not implemented in this build")
            }
            Self::StaticSettingRefused { setting, index } => format!(
                "setting [{setting}] is static and cannot be updated on open index [{index}]; \
                 close the index first"
            ),
            Self::MappingConflict {
                field,
                existing,
                requested,
            } => format!(
                "mapping conflict on field [{field}]: existing [{existing}], requested \
                 [{requested}]; requires the 010 transform"
            ),
            Self::UnknownFieldType { ty, field } => {
                format!("unknown field type [{ty}] on field [{field}]")
            }
            Self::UnknownFieldParam { field, param } => {
                format!("unknown parameter [{param}] on field [{field}]")
            }
            Self::UnknownQueryType { name, pointer } => {
                format!("unknown query [{name}] at {pointer}")
            }
            Self::UnknownAggregation { name } => format!("unknown aggregation [{name}]"),
            Self::SegmentVersionRefused { found, supported } => format!(
                "segment version [{found}] is not supported (supported: [{supported}])"
            ),
            Self::CorruptSegment { section, detail } => {
                format!("section [{section}] is corrupt: {detail}")
            }
            Self::MappingParseError { pointer, detail } => {
                format!("mapping error at [{pointer}]: {detail}")
            }
            Self::DocumentNotFound { id } => format!("document [{id}] is missing"),
            Self::VersionConflict {
                index,
                id,
                expected,
                actual,
            } => format!(
                "version conflict on [{index}]/[{id}]: expected [{expected}], actual [{actual}]"
            ),
            Self::ShardUnavailable { shard } => format!("shard [{shard}] is unavailable"),
            Self::EngineAbsent => "no search engine is wired into this node".into(),
            Self::UnknownAnalyzer { name } => format!("unknown analyzer [{name}]"),
            Self::UnknownAnalysisComponent { kind, name } => format!("unknown {kind} [{name}]"),
            Self::InvalidAnalysisParameter { component, detail } => {
                format!("invalid {component}: {detail}")
            }
            Self::StrictDynamicMapping { field } => {
                format!("field [{field}] is not mapped and dynamic mapping is strict")
            }
            Self::IllegalArgument { reason } => reason.clone(),
            Self::ParsingError { pointer, detail } => {
                format!("query error at [{pointer}]: {detail}")
            }
            Self::UnsupportedOperation { clause, detail } => {
                format!("[{clause}] {detail}")
            }
            Self::CircuitBreaker {
                breaker,
                limit,
                estimated,
            } => format!(
                "{breaker} breaker: estimated [{estimated}] bytes would exceed the [{limit}]-byte \
                 limit"
            ),
            Self::TooManyBuckets { limit, requested } => format!(
                "too many buckets: the aggregation would create [{requested}] buckets but \
                 search.max_buckets is [{limit}]"
            ),
            Self::TooManyScrollContexts { limit } => format!(
                "too many open scroll contexts: search.max_open_scroll_context is [{limit}]; \
                 clear a context with DELETE /_search/scroll or DELETE /_pit"
            ),
            Self::SearchContextMissing { id } => format!(
                "no search context found for id [{id}]; it was cleared, never opened or expired"
            ),
            Self::ScriptParse {
                offset,
                construct,
                detail,
            } => format!(
                "bounded script refused at byte [{offset}]: construct [{construct}]: {detail}"
            ),
            Self::ScriptBudget {
                budget,
                limit,
                observed,
            } => format!(
                "bounded script exceeded the {budget} budget: limit [{limit}], observed \
                 [{observed}]"
            ),
            Self::SyntaxCheck { position, detail } => {
                format!("syntax error at byte [{position}]: {detail}")
            }
            Self::SemanticCheck { construct, detail } => {
                format!("semantic error in [{construct}]: {detail}")
            }
            Self::IngestError { processor, detail } => match processor {
                Some(tag) => format!("ingest processor [{tag}] failed: {detail}"),
                None => format!("ingest pipeline failed: {detail}"),
            },
        };
        write!(f, "{}: {text}", self.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T003: every Inc-1 refusal exists, names its offender, and is never a
    /// success.
    fn taxonomy() -> Vec<(SearchError, &'static str, &'static str)> {
        vec![
            (SearchError::IndexNotFound { index: "docs".into() }, "index_not_found_exception", "docs"),
            (
                SearchError::IndexAlreadyExists { index: "docs".into() },
                "resource_already_exists_exception",
                "docs",
            ),
            (
                SearchError::MappingConflict {
                    field: "title".into(),
                    existing: "text".into(),
                    requested: "keyword".into(),
                },
                "illegal_argument_exception",
                "title",
            ),
            (
                SearchError::UnknownFieldType { ty: "nope".into(), field: "f".into() },
                "mapper_parsing_exception",
                "nope",
            ),
            (
                SearchError::UnknownFieldParam {
                    field: "title".into(),
                    param: "bogus".into(),
                },
                "mapper_parsing_exception",
                "bogus",
            ),
            (
                SearchError::UnknownQueryType {
                    name: "wildcard".into(),
                    pointer: "/query/wildcard".into(),
                },
                "parsing_exception",
                "wildcard",
            ),
            (
                SearchError::UnknownAggregation { name: "cardinality".into() },
                "parsing_exception",
                "cardinality",
            ),
            (
                SearchError::SegmentVersionRefused { found: 2, supported: 1 },
                "unsupported_segment_version",
                "2",
            ),
            (
                SearchError::CorruptSegment {
                    section: "FOOTER".into(),
                    detail: "truncated".into(),
                },
                "corrupt_segment_exception",
                "FOOTER",
            ),
            (
                SearchError::MappingParseError {
                    pointer: "/properties/title/type".into(),
                    detail: "missing type".into(),
                },
                "mapper_parsing_exception",
                "/properties/title/type",
            ),
            (
                SearchError::DocumentNotFound { id: "42".into() },
                "document_missing_exception",
                "42",
            ),
            (
                SearchError::VersionConflict {
                    index: "docs".into(),
                    id: "42".into(),
                    expected: 3,
                    actual: 2,
                },
                "version_conflict_engine_exception",
                "42",
            ),
            (
                SearchError::ShardUnavailable { shard: 0 },
                "search_phase_execution_exception",
                "0",
            ),
            (SearchError::EngineAbsent, "engine_absent", "search engine"),
        ]
    }

    #[test]
    fn every_inc1_variant_names_the_offender_and_is_a_refusal() {
        for (error, code, needle) in taxonomy() {
            let rendered = error.to_string();
            assert_eq!(error.code(), code, "{rendered}");
            assert!(error.is_refusal(), "{rendered}");
            assert!(
                (400..600).contains(&error.http_status()),
                "{rendered} status"
            );
            assert!(
                rendered.contains(needle),
                "display `{rendered}` must name `{needle}`"
            );
            assert!(
                rendered.starts_with(code),
                "display `{rendered}` must start with its code `{code}`"
            );
            assert!(
                !rendered.starts_with("ok") && !rendered.contains(" success"),
                "a refusal never formats as a success: {rendered}"
            );
        }
    }

    #[test]
    fn mapping_conflict_names_the_required_transform() {
        let error = SearchError::MappingConflict {
            field: "title".into(),
            existing: "text".into(),
            requested: "keyword".into(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("010 transform"), "{rendered}");
        assert!(rendered.contains("existing [text]"), "{rendered}");
        assert!(rendered.contains("requested [keyword]"), "{rendered}");
    }

    #[test]
    fn analysis_and_strict_dynamic_refusals_are_named() {        let cases = [
            SearchError::UnknownAnalyzer { name: "english".into() },
            SearchError::UnknownAnalysisComponent {
                kind: "token filter",
                name: "stemmer".into(),
            },
            SearchError::InvalidAnalysisParameter {
                component: "pattern tokenizer".into(),
                detail: "invalid regex".into(),
            },
            SearchError::StrictDynamicMapping { field: "extra".into() },
        ];
        for error in cases {
            let rendered = error.to_string();
            assert!(rendered.starts_with(error.code()), "{rendered}");
            assert!((400..500).contains(&error.http_status()), "{rendered}");
        }
        assert_eq!(
            SearchError::StrictDynamicMapping { field: "extra".into() }.code(),
            "strict_dynamic_mapping_exception"
        );
    }

    /// T080: a documented clause this build refuses is `unsupported_operation`
    /// and the display names the clause.
    #[test]
    fn an_unsupported_clause_is_named_and_is_not_a_success() {
        let error = SearchError::UnsupportedOperation {
            clause: "function_score".into(),
            detail: "see the capability matrix row OS-D6-024".into(),
        };
        assert_eq!(error.code(), "unsupported_operation");
        assert_eq!(error.http_status(), 400);
        assert!(error.is_refusal());
        let rendered = error.to_string();
        assert!(rendered.starts_with("unsupported_operation"), "{rendered}");
        assert!(rendered.contains("[function_score]"), "{rendered}");
        assert!(rendered.contains("OS-D6-024"), "{rendered}");
    }
}
