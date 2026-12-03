//! Search pipeline definitions and their processors (`T195`/`T196`;
//! `FR-OS-1501`, `FR-OS-1502`).
//!
//! A search pipeline names processors in two phases: `request_processors` run
//! before the query executes and may only change the request; `response_processors`
//! run after it and may only change the response. A `normalization-processor` is
//! a phase-results processor: it combines the lexical and k-NN rankings
//! ([`super::normalize`]).
//!
//! Refusal is by name: an unknown processor is `[unknown_processor]`, a known
//! processor in the wrong phase is `[wrong_phase]`, and a malformed parameter
//! names the parameter and the processor.

use serde_json::{Map, Value};

use crate::error::SearchError;
use crate::query::{QueryNode, SearchHit, SearchRequest, SearchResponse};
use crate::script::{Script, ScriptContext, ScriptScope};

use super::normalize::NormalizationPlan;

/// The processors this build executes, split by the phase they are legal in.
pub const REQUEST_PROCESSORS: &[&str] = &["filter_query", "oversample"];
pub const RESPONSE_PROCESSORS: &[&str] = &["rename_field", "script", "collapse"];
pub const PHASE_RESULTS_PROCESSORS: &[&str] = &["normalization-processor"];

/// Every processor this build knows, whichever phase it belongs to.
pub fn known_processor(name: &str) -> bool {
    REQUEST_PROCESSORS.contains(&name)
        || RESPONSE_PROCESSORS.contains(&name)
        || PHASE_RESULTS_PROCESSORS.contains(&name)
}

/// One parsed processor.
#[derive(Debug, Clone)]
pub enum SearchProcessor {
    /// Replace (or conjoin with) the request query.
    FilterQuery(QueryNode),
    /// Multiply `size` and every k-NN `k` before execution.
    Oversample { sample_factor: f64 },
    /// Rename a `_source` field.
    RenameField { field: String, target_field: String },
    /// Evaluate a bounded script against each hit and write the result.
    Script { script: Script, target_field: String },
    /// Keep one hit per distinct value of a `_source` field.
    Collapse { field: String },
}

impl SearchProcessor {
    pub fn name(&self) -> &'static str {
        match self {
            Self::FilterQuery(_) => "filter_query",
            Self::Oversample { .. } => "oversample",
            Self::RenameField { .. } => "rename_field",
            Self::Script { .. } => "script",
            Self::Collapse { .. } => "collapse",
        }
    }
}

/// One processor plus the documented common keys.
#[derive(Debug, Clone)]
pub struct ProcessorStep {
    pub processor: SearchProcessor,
    pub tag: Option<String>,
    pub description: Option<String>,
    pub ignore_failure: bool,
}

/// One stored search pipeline.
#[derive(Debug, Clone)]
pub struct SearchPipeline {
    pub name: String,
    pub description: Option<String>,
    pub version: Option<u64>,
    pub request_processors: Vec<ProcessorStep>,
    pub response_processors: Vec<ProcessorStep>,
    pub phase_results_processors: Vec<NormalizationPlan>,
    /// The body as stored, replayed by `GET /_search/pipeline/{id}`.
    pub raw: Value,
}

impl SearchPipeline {
    /// Parse and validate a pipeline body.
    pub fn from_json(name: &str, body: &Value) -> Result<Self, SearchError> {
        super::validate_pipeline_name(name)?;
        let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("search pipeline [{name}] body must be an object"),
        })?;
        const ALLOWED: &[&str] = &[
            "description",
            "version",
            "request_processors",
            "response_processors",
            "phase_results_processors",
        ];
        for key in object.keys() {
            if !ALLOWED.contains(&key.as_str()) {
                return Err(SearchError::IllegalArgument {
                    reason: format!("unknown search pipeline field [{key}] for pipeline [{name}]"),
                });
            }
        }
        let description = match object.get("description") {
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("search pipeline [{name}] [description] must be a string"),
                })
            }
            None => None,
        };
        let version = match object.get("version") {
            Some(Value::Number(number)) => number.as_u64(),
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "search pipeline [{name}] [version] must be a non-negative integer"
                    ),
                })
            }
            None => None,
        };
        let request_processors = parse_steps(
            object.get("request_processors"),
            REQUEST_PROCESSORS,
            "request_processors",
            name,
        )?;
        let response_processors = parse_steps(
            object.get("response_processors"),
            RESPONSE_PROCESSORS,
            "response_processors",
            name,
        )?;
        let phase_results_processors =
            parse_phase_results(object.get("phase_results_processors"), name)?;
        Ok(Self {
            name: name.to_string(),
            description,
            version,
            request_processors,
            response_processors,
            phase_results_processors,
            raw: body.clone(),
        })
    }

    /// True when the pipeline combines hybrid phases.
    pub fn normalization(&self) -> Option<&NormalizationPlan> {
        self.phase_results_processors.first()
    }

    /// Apply the request phase: processors run in order against the request.
    /// Returns the adjusted request and the size the response is truncated to.
    pub fn prepare(&self, request: &SearchRequest) -> Result<(SearchRequest, u32), SearchError> {
        let original_size = request.size;
        let mut prepared = request.clone();
        for step in &self.request_processors {
            let outcome = match &step.processor {
                SearchProcessor::FilterQuery(node) => {
                    apply_filter_query(&mut prepared, node.clone());
                    Ok(())
                }
                SearchProcessor::Oversample { sample_factor } => {
                    apply_oversample(&mut prepared, *sample_factor);
                    Ok(())
                }
                other => Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[wrong_phase] processor [{}] is not a request processor",
                        other.name()
                    ),
                }),
            };
            if let Err(error) = outcome {
                if step.ignore_failure {
                    continue;
                }
                return Err(error);
            }
        }
        Ok((prepared, original_size))
    }

    /// Apply the response phase and truncate an oversampled page back to the
    /// size the client asked for.
    pub fn apply_response(
        &self,
        response: &mut SearchResponse,
        original_size: u32,
    ) -> Result<(), SearchError> {
        for step in &self.response_processors {
            let outcome = match &step.processor {
                SearchProcessor::RenameField {
                    field,
                    target_field,
                } => apply_rename_field(response, field, target_field),
                SearchProcessor::Script {
                    script,
                    target_field,
                } => apply_script(response, script, target_field),
                SearchProcessor::Collapse { field } => apply_collapse(response, field),
                other => Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[wrong_phase] processor [{}] is not a response processor",
                        other.name()
                    ),
                }),
            };
            if let Err(error) = outcome {
                if step.ignore_failure {
                    continue;
                }
                return Err(error);
            }
        }
        let limit = (original_size as usize).min(response.hits.len());
        if response.hits.len() > limit {
            response.hits.truncate(limit);
        }
        Ok(())
    }

    /// The body `GET /_search/pipeline/{id}` returns.
    pub fn to_json(&self) -> Value {
        self.raw.clone()
    }
}

fn parse_steps(
    value: Option<&Value>,
    allowed: &[&str],
    phase: &str,
    pipeline: &str,
) -> Result<Vec<ProcessorStep>, SearchError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let list = value.as_array().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("search pipeline [{pipeline}] [{phase}] must be an array"),
    })?;
    let mut steps = Vec::with_capacity(list.len());
    for entry in list {
        steps.push(parse_step(entry, allowed, phase, pipeline)?);
    }
    Ok(steps)
}

fn parse_step(
    entry: &Value,
    allowed: &[&str],
    phase: &str,
    pipeline: &str,
) -> Result<ProcessorStep, SearchError> {
    let object = entry.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("search pipeline [{pipeline}] [{phase}] entries must be objects"),
    })?;
    const COMMON: &[&str] = &["tag", "description", "ignore_failure"];
    let mut name = None;
    let mut config = None;
    for (key, value) in object {
        if COMMON.contains(&key.as_str()) {
            continue;
        }
        if name.is_some() {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "search pipeline [{pipeline}] [{phase}] entry names more than one processor"
                ),
            });
        }
        name = Some(key.clone());
        config = Some(value.clone());
    }
    let name = name.ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("search pipeline [{pipeline}] [{phase}] entry names no processor"),
    })?;
    if !known_processor(&name) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[unknown_processor] [{name}] in search pipeline [{pipeline}]; the registered set \
                 is {}",
                REQUEST_PROCESSORS
                    .iter()
                    .chain(RESPONSE_PROCESSORS)
                    .chain(PHASE_RESULTS_PROCESSORS)
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        });
    }
    if !allowed.contains(&name.as_str()) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[wrong_phase] processor [{name}] is not legal in [{phase}] of search pipeline \
                 [{pipeline}]"
            ),
        });
    }
    let config = config.unwrap_or(Value::Null);
    let processor = parse_processor(&name, &config, pipeline)?;
    let tag = match object.get("tag") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(SearchError::IllegalArgument {
                reason: format!("search pipeline [{pipeline}] processor [tag] must be a string"),
            })
        }
        None => None,
    };
    let description = match object.get("description") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "search pipeline [{pipeline}] processor [description] must be a string"
                ),
            })
        }
        None => None,
    };
    let ignore_failure = match object.get("ignore_failure") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "search pipeline [{pipeline}] processor [ignore_failure] must be a boolean"
                ),
            })
        }
        None => false,
    };
    Ok(ProcessorStep {
        processor,
        tag,
        description,
        ignore_failure,
    })
}

fn parse_processor(name: &str, config: &Value, pipeline: &str) -> Result<SearchProcessor, SearchError> {
    let object = || -> Result<&Map<String, Value>, SearchError> {
        config.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!(
                "search pipeline [{pipeline}] processor [{name}] body must be an object"
            ),
        })
    };
    match name {
        "filter_query" => {
            let object = object()?;
            let query = object.get("query").ok_or_else(|| SearchError::IllegalArgument {
                reason: format!(
                    "search pipeline [{pipeline}] processor [filter_query] has no [query]"
                ),
            })?;
            let node = QueryNode::from_json(
                &format!("/request_processors/filter_query/query"),
                query,
            )?;
            Ok(SearchProcessor::FilterQuery(node))
        }
        "oversample" => {
            let object = object()?;
            let factor = object
                .get("sample_factor")
                .and_then(Value::as_f64)
                .ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!(
                        "search pipeline [{pipeline}] processor [oversample] needs a numeric \
                         [sample_factor]"
                    ),
                })?;
            if !factor.is_finite() || factor < 1.0 {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "search pipeline [{pipeline}] processor [oversample] [sample_factor] must \
                         be a finite number >= 1.0, got [{factor}]"
                    ),
                });
            }
            Ok(SearchProcessor::Oversample {
                sample_factor: factor,
            })
        }
        "rename_field" => {
            let object = object()?;
            let field = required_string(object, "field", pipeline, name)?;
            let target_field = required_string(object, "target_field", pipeline, name)?;
            Ok(SearchProcessor::RenameField {
                field,
                target_field,
            })
        }
        "script" => {
            let object = object()?;
            let script_body = object.get("script").ok_or_else(|| SearchError::IllegalArgument {
                reason: format!(
                    "search pipeline [{pipeline}] processor [script] has no [script]"
                ),
            })?;
            let script = Script::from_json(
                script_body,
                "/response_processors/script/script",
                ScriptContext::Score,
            )?;
            let target_field = required_string(object, "target_field", pipeline, name)?;
            Ok(SearchProcessor::Script {
                script,
                target_field,
            })
        }
        "collapse" => {
            let object = object()?;
            let field = required_string(object, "field", pipeline, name)?;
            Ok(SearchProcessor::Collapse { field })
        }
        other => Err(SearchError::IllegalArgument {
            reason: format!("[unknown_processor] [{other}] in search pipeline [{pipeline}]"),
        }),
    }
}

fn required_string(
    object: &Map<String, Value>,
    key: &str,
    pipeline: &str,
    processor: &str,
) -> Result<String, SearchError> {
    match object.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(SearchError::IllegalArgument {
            reason: format!(
                "search pipeline [{pipeline}] processor [{processor}] needs a non-empty string \
                 [{key}]"
            ),
        }),
    }
}

fn parse_phase_results(
    value: Option<&Value>,
    pipeline: &str,
) -> Result<Vec<NormalizationPlan>, SearchError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let list = value.as_array().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!(
            "search pipeline [{pipeline}] [phase_results_processors] must be an array"
        ),
    })?;
    let mut plans = Vec::with_capacity(list.len());
    for entry in list {
        let object = entry.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!(
                "search pipeline [{pipeline}] [phase_results_processors] entries must be objects"
            ),
        })?;
        let mut name = None;
        let mut config = None;
        for (key, value) in object {
            if matches!(key.as_str(), "tag" | "description" | "ignore_failure") {
                continue;
            }
            name = Some(key.clone());
            config = Some(value.clone());
        }
        let name = name.ok_or_else(|| SearchError::IllegalArgument {
            reason: format!(
                "search pipeline [{pipeline}] [phase_results_processors] entry names no processor"
            ),
        })?;
        if !known_processor(&name) {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[unknown_processor] [{name}] in search pipeline [{pipeline}]; \
                     phase-results processors are {}",
                    PHASE_RESULTS_PROCESSORS.join(", ")
                ),
            });
        }
        if name != "normalization-processor" {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[wrong_phase] processor [{name}] is not a phase-results processor of search \
                     pipeline [{pipeline}]"
                ),
            });
        }
        plans.push(NormalizationPlan::from_json(
            config.as_ref().unwrap_or(&Value::Null),
        )?);
    }
    Ok(plans)
}

fn apply_filter_query(request: &mut SearchRequest, node: QueryNode) {
    if request.query_explicit {
        request.query = QueryNode::Bool {
            must: vec![request.query.clone(), node],
            filter: Vec::new(),
            should: Vec::new(),
            must_not: Vec::new(),
            minimum_should_match: None,
            boost: 1.0,
        };
    } else {
        request.query = node;
    }
    request.query_explicit = true;
}

fn apply_oversample(request: &mut SearchRequest, factor: f64) {
    request.size = ((request.size as f64) * factor).ceil() as u32;
    for clause in &mut request.knn {
        clause.k = ((clause.k as f64) * factor).ceil() as u32;
    }
}

fn apply_rename_field(
    response: &mut SearchResponse,
    field: &str,
    target_field: &str,
) -> Result<(), SearchError> {
    for hit in &mut response.hits {
        let Some(source) = hit.source.as_mut() else {
            continue;
        };
        if let Some(value) = remove_path(source, field) {
            set_path(source, target_field, value);
        }
    }
    Ok(())
}

fn apply_script(
    response: &mut SearchResponse,
    script: &Script,
    target_field: &str,
) -> Result<(), SearchError> {
    for hit in &mut response.hits {
        let scope = ScriptScope {
            doc: hit.source.as_ref(),
            score: hit.score.map(f64::from),
            ..ScriptScope::default()
        };
        let result = script.run(&scope)?;
        let Some(source) = hit.source.as_mut() else {
            continue;
        };
        set_path(source, target_field, result);
    }
    Ok(())
}

fn apply_collapse(response: &mut SearchResponse, field: &str) -> Result<(), SearchError> {
    if !response.hits.iter().any(|hit| hit.source.is_some()) {
        return Ok(());
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut kept: Vec<SearchHit> = Vec::with_capacity(response.hits.len());
    for hit in std::mem::take(&mut response.hits) {
        let key = hit
            .source
            .as_ref()
            .and_then(|source| get_path(source, field))
            .map(|value| value.to_string());
        match key {
            Some(key) => {
                if seen.insert(key) {
                    kept.push(hit);
                }
            }
            // A document without the collapse field has no group to join.
            None => {}
        }
    }
    response.hits = kept;
    response.total.value = response.hits.len() as u64;
    Ok(())
}

/// Read a dotted path out of a JSON value.
pub fn get_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

/// Write a dotted path, creating intermediate objects.
pub fn set_path(value: &mut Value, path: &str, new: Value) {
    let mut segments = path.split('.').peekable();
    let mut current = value;
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            if let Some(object) = current.as_object_mut() {
                object.insert(segment.to_string(), new);
            }
            return;
        }
        if !current.is_object() {
            *current = Value::Object(Map::new());
        }
        current = current
            .as_object_mut()
            .expect("object")
            .entry(segment.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
}

/// Remove a dotted path, returning the value that was there.
fn remove_path(value: &mut Value, path: &str) -> Option<Value> {
    let (head, tail) = match path.split_once('.') {
        Some((head, tail)) => (head, Some(tail)),
        None => (path, None),
    };
    let object = value.as_object_mut()?;
    match tail {
        None => object.remove(head),
        Some(tail) => object.get_mut(head).and_then(|child| remove_path(child, tail)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{ShardsInfo, TotalHits};
    use serde_json::json;

    fn pipeline(body: Value) -> SearchPipeline {
        SearchPipeline::from_json("p", &body).expect("pipeline parses")
    }

    fn hit(id: &str, score: f32, source: Value) -> SearchHit {
        SearchHit {
            index: "idx".into(),
            id: id.into(),
            score: Some(score),
            source: Some(source),
            version: 1,
            seq_no: 1,
            primary_term: 1,
            sort: Vec::new(),
            explanation: None,
        }
    }

    fn response(hits: Vec<SearchHit>) -> SearchResponse {
        SearchResponse {
            took_ms: 0,
            timed_out: false,
            terminated_early: false,
            shards: ShardsInfo::default(),
            total: TotalHits {
                value: hits.len() as u64,
                relation: "eq",
            },
            max_score: None,
            hits,
            aggregations: None,
            scroll_id: None,
            pit_id: None,
        }
    }

    #[test]
    fn filter_query_conjoins_with_an_explicit_query() {
        let pipeline = pipeline(json!({
            "request_processors": [
                {"filter_query": {"query": {"term": {"kind": "book"}}}}
            ]
        }));
        let mut request = SearchRequest::default();
        request.query = QueryNode::from_json("", &json!({"term": {"lang": "en"}})).unwrap();
        request.query_explicit = true;
        let (prepared, _) = pipeline.prepare(&request).expect("prepare");
        match prepared.query {
            QueryNode::Bool { must, .. } => {
                assert_eq!(must.len(), 2);
                assert_eq!(must[0], request.query);
            }
            other => panic!("expected bool, got {other:?}"),
        }
        assert!(prepared.query_explicit);
    }

    #[test]
    fn oversample_scales_size_and_knn_k() {
        let pipeline = pipeline(json!({
            "request_processors": [{"oversample": {"sample_factor": 2.5}}]
        }));
        let mut request = SearchRequest::default();
        request.size = 4;
        request.knn = vec![crate::vector::query::KnnClause {
            field: "vec".into(),
            vector: vec![0.0, 1.0],
            k: 4,
            filter: None,
            min_score: None,
            max_distance: None,
            boost: 1.0,
        }];
        let (prepared, original) = pipeline.prepare(&request).expect("prepare");
        assert_eq!(original, 4);
        assert_eq!(prepared.size, 10);
        assert_eq!(prepared.knn[0].k, 10);
    }

    #[test]
    fn rename_field_moves_the_source_field() {
        let pipeline = pipeline(json!({
            "response_processors": [
                {"rename_field": {"field": "old", "target_field": "nested.new"}}
            ]
        }));
        let mut response = response(vec![hit("1", 1.0, json!({"old": 7, "keep": true}))]);
        pipeline.apply_response(&mut response, 10).expect("apply");
        assert_eq!(
            response.hits[0].source,
            Some(json!({"keep": true, "nested": {"new": 7}}))
        );
    }

    #[test]
    fn script_writes_its_result_to_the_target_field() {
        let pipeline = pipeline(json!({
            "response_processors": [{
                "script": {
                    "script": {"source": "doc['n'] * 2"},
                    "target_field": "doubled"
                }
            }]
        }));
        let mut response = response(vec![hit("1", 1.0, json!({"n": 21}))]);
        pipeline.apply_response(&mut response, 10).expect("apply");
        assert_eq!(
            response.hits[0].source,
            Some(json!({"n": 21, "doubled": 42}))
        );
    }

    #[test]
    fn collapse_keeps_one_hit_per_distinct_value() {
        let pipeline = pipeline(json!({
            "response_processors": [{"collapse": {"field": "group"}}]
        }));
        let mut response = response(vec![
            hit("1", 3.0, json!({"group": "a"})),
            hit("2", 2.0, json!({"group": "a"})),
            hit("3", 1.0, json!({"group": "b"})),
            hit("4", 0.5, json!({"other": 1})),
        ]);
        pipeline.apply_response(&mut response, 10).expect("apply");
        let ids: Vec<&str> = response.hits.iter().map(|hit| hit.id.as_str()).collect();
        assert_eq!(ids, vec!["1", "3"]);
        assert_eq!(response.total.value, 2);
    }

    #[test]
    fn normalization_processor_is_phase_results_only() {
        let body = json!({
            "phase_results_processors": [{
                "normalization-processor": {
                    "normalization": {"technique": "min_max"},
                    "combination": {
                        "technique": "arithmetic_mean",
                        "parameters": {"weights": [0.5, 0.5]}
                    }
                }
            }]
        });
        let pipeline = pipeline(body);
        let plan = pipeline.normalization().expect("plan");
        assert_eq!(plan.weights, vec![0.5, 0.5]);

        let wrong_phase = SearchPipeline::from_json("p", &json!({
            "request_processors": [{"normalization-processor": {}}]
        }))
        .expect_err("normalization is not a request processor");
        assert!(wrong_phase.to_string().contains("[wrong_phase]"), "{wrong_phase}");
    }

    #[test]
    fn an_unknown_processor_is_refused_by_name() {
        let error = SearchPipeline::from_json("p", &json!({
            "response_processors": [{"teleport": {"field": "x"}}]
        }))
        .expect_err("unknown processor");
        let message = error.to_string();
        assert!(message.contains("[unknown_processor]"), "{message}");
        assert!(message.contains("teleport"), "{message}");
    }

    #[test]
    fn a_request_processor_listed_as_a_response_processor_is_wrong_phase() {
        let error = SearchPipeline::from_json("p", &json!({
            "response_processors": [{"filter_query": {"query": {"match_all": {}}}}]
        }))
        .expect_err("wrong phase");
        assert!(error.to_string().contains("[wrong_phase]"), "{error}");
    }
}
