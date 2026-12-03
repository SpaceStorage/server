//! The ingest processor set (`T165`/`T166`; `FR-OS-1101`–`FR-OS-1106`).
//!
//! One parser turns the documented `processors` array into [`Processor`]
//! values; one executor applies them to a document. There is no second document
//! model: a processor reads and writes the same `_source` JSON object the index
//! layer later stores, and `_simulate` calls the same executor
//! (`FR-OS-1107`/`SC-004`).
//!
//! Every processor supports the documented common parameters (`tag`,
//! `description`, `if`, `ignore_failure`, `on_failure`). A failure names the
//! processor tag (or its type when it has no tag). An unknown processor type,
//! an unknown parameter and an unavailable external data source are refused at
//! pipeline-write time (`FR-OS-1109`).

use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::script::{Script, ScriptContext, ScriptScope};

/// The processor types this build executes natively.
pub const PROCESSORS: &[&str] = &[
    "append",
    "bytes",
    "community_id",
    "convert",
    "csv",
    "date",
    "date_index_name",
    "dissect",
    "dot_expander",
    "drop",
    "fail",
    "fingerprint",
    "foreach",
    "grok",
    "gsub",
    "html_strip",
    "join",
    "json",
    "kv",
    "lowercase",
    "pipeline",
    "remove",
    "rename",
    "script",
    "set",
    "sort",
    "split",
    "trim",
    "uppercase",
    "url_decode",
    "urldecode",
];

/// Processor types that are documented but need an external data source this
/// build does not ship (`FR-OS-1108`, `FR-OS-1910`).
pub const EXTERNAL_PROCESSORS: &[&str] = &["enrich", "geoip", "user_agent"];

const COMMON_KEYS: &[&str] = &["tag", "description", "if", "ignore_failure", "on_failure"];

/// One parsed processor plus its common parameters.
#[derive(Debug, Clone)]
pub struct Processor {
    pub kind: &'static str,
    pub config: Map<String, Value>,
    pub tag: Option<String>,
    pub description: Option<String>,
    pub condition: Option<Script>,
    pub ignore_failure: bool,
    pub on_failure: Vec<Processor>,
}

impl Processor {
    /// The name a failure uses: the tag when present, the type otherwise.
    pub fn display_name(&self) -> String {
        self.tag.clone().unwrap_or_else(|| self.kind.to_string())
    }
}

/// The document one pipeline runs over.
#[derive(Debug, Clone)]
pub struct IngestContext {
    pub source: Value,
    pub params: Value,
    /// Set by `date_index_name` and honoured by the write path.
    pub index_override: Option<String>,
    /// Set by `drop`; the write path discards the document.
    pub dropped: bool,
    /// Registry snapshot used to resolve a nested `pipeline` processor.
    pub pipelines: Option<
        std::sync::Arc<
            std::collections::BTreeMap<
                String,
                std::sync::Arc<crate::ingest::pipeline::PipelineDefinition>,
            >,
        >,
    >,
    /// Nesting depth, bounded so a bad graph cannot recurse forever.
    pub depth: usize,
}

impl IngestContext {
    pub fn new(source: Value) -> Self {
        Self {
            source,
            params: Value::Object(Map::new()),
            index_override: None,
            dropped: false,
            pipelines: None,
            depth: 0,
        }
    }
}

/// One per-processor trace row (`_simulate` with `verbose: true`).
#[derive(Debug, Clone, PartialEq)]
pub struct TraceEntry {
    pub kind: &'static str,
    pub tag: Option<String>,
    pub status: &'static str,
    pub condition: Option<String>,
    pub error: Option<Value>,
}

impl TraceEntry {
    pub fn to_json(&self) -> Value {
        let mut body = json!({
            "processor_type": self.kind,
            "status": self.status,
        });
        let object = body.as_object_mut().expect("object");
        if let Some(tag) = &self.tag {
            object.insert("tag".into(), json!(tag));
        }
        if let Some(condition) = &self.condition {
            object.insert("if".into(), json!(condition));
        }
        if let Some(error) = &self.error {
            object.insert("error".into(), error.clone());
        }
        body
    }
}

fn ingest_error(processor: Option<&str>, detail: impl Into<String>) -> SearchError {
    SearchError::IngestError {
        processor: processor.map(str::to_string),
        detail: detail.into(),
    }
}

/// Parse the `processors` array of a pipeline body.
pub fn parse_processors(
    value: &Value,
    context: Option<&str>,
) -> Result<Vec<Processor>, SearchError> {
    let array = value.as_array().ok_or_else(|| {
        ingest_error(context, "[processors] must be an array of processor objects")
    })?;
    let mut out = Vec::with_capacity(array.len());
    for (index, entry) in array.iter().enumerate() {
        out.push(parse_processor(entry, index, context)?);
    }
    Ok(out)
}

fn parse_processor(
    entry: &Value,
    index: usize,
    outer: Option<&str>,
) -> Result<Processor, SearchError> {
    let object = entry.as_object().ok_or_else(|| {
        ingest_error(
            outer,
            format!("processor at position [{index}] must be an object"),
        )
    })?;
    let type_names: Vec<&String> = object
        .keys()
        .filter(|key| !COMMON_KEYS.contains(&key.as_str()))
        .collect();
    let type_name = match type_names.as_slice() {
        [only] => (*only).clone(),
        [] => {
            return Err(ingest_error(
                outer,
                format!("processor at position [{index}] declares no type"),
            ))
        }
        _ => {
            return Err(ingest_error(
                outer,
                format!(
                    "processor at position [{index}] declares more than one type: {:?}",
                    type_names
                ),
            ))
        }
    };

    if EXTERNAL_PROCESSORS.contains(&type_name.as_str()) {
        return Err(ingest_error(
            Some(&type_name),
            format!(
                "processor [{type_name}] requires an external data source (a GeoIP, enrichment \
                 or user-agent database) that this build does not ship; it is refused at \
                 pipeline-write time"
            ),
        ));
    }
    let kind = PROCESSORS
        .iter()
        .find(|known| **known == type_name)
        .copied()
        .ok_or_else(|| {
            ingest_error(
                outer,
                format!(
                    "unknown processor type [{type_name}]; supported processors: {}",
                    PROCESSORS.join(", ")
                ),
            )
        })?;

    let config = object
        .get(kind)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let tag = match object.get("tag") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(ingest_error(
                Some(kind),
                "[tag] must be a string",
            ))
        }
        None => None,
    };
    let description = match object.get("description") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(ingest_error(
                Some(kind),
                "[description] must be a string",
            ))
        }
        None => None,
    };
    let condition = match object.get("if") {
        Some(body) => Some(
            Script::from_json(body, "/if", ScriptContext::Ingest)
                .map_err(|error| annotate(error, kind))?,
        ),
        None => None,
    };
    let ignore_failure = match object.get("ignore_failure") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(ingest_error(
                Some(kind),
                "[ignore_failure] must be a boolean",
            ))
        }
        None => false,
    };
    let on_failure = match object.get("on_failure") {
        Some(body) => parse_processors(body, Some(kind))?,
        None => Vec::new(),
    };

    validate_config(kind, &config)?;

    Ok(Processor {
        kind,
        config,
        tag,
        description,
        condition,
        ignore_failure,
        on_failure,
    })
}

fn annotate(error: SearchError, kind: &'static str) -> SearchError {
    match error {
        SearchError::ScriptParse {
            offset,
            construct,
            detail,
        } => SearchError::ScriptParse {
            offset,
            construct,
            detail: format!("processor [{kind}]: {detail}"),
        },
        other => other,
    }
}

fn allowed_keys(kind: &str) -> &'static [&'static str] {
    match kind {
        "append" => &["field", "value"],
        "bytes" => &["field", "target_field", "ignore_missing"],
        "community_id" => &["field", "target_field", "ignore_missing"],
        "convert" => &["field", "target_field", "type", "ignore_missing"],
        "csv" => &["field", "target_fields", "separator", "quote", "ignore_missing", "empty_value", "trim"],
        "date" => &["field", "target_field", "formats", "timezone", "ignore_failure"],
        "date_index_name" => &[
            "field",
            "index_name_prefix",
            "date_rounding",
            "date_formats",
            "timezone",
            "index_name_format",
        ],
        "dissect" => &["field", "pattern", "target_field", "ignore_missing", "append_separator"],
        "dot_expander" => &["field", "path"],
        "drop" => &[],
        "fail" => &["message"],
        "fingerprint" => &["fields", "target_field", "method", "ignore_missing"],
        "foreach" => &["field", "processor"],
        "grok" => &[
            "field",
            "patterns",
            "pattern_definitions",
            "match",
            "break_on_match",
            "ignore_missing",
            "target_field",
            "keep_empty_captures",
        ],
        "gsub" => &["field", "pattern", "replacement", "target_field", "ignore_missing"],
        "html_strip" => &["field", "target_field", "ignore_missing"],
        "join" => &["field", "separator", "target_field", "ignore_missing"],
        "json" => &["field", "target_field", "add_to_root", "ignore_missing"],
        "kv" => &[
            "field",
            "field_split",
            "value_split",
            "target_field",
            "prefix",
            "trim_key",
            "trim_value",
            "include_keys",
            "exclude_keys",
            "ignore_missing",
        ],
        "lowercase" => &["field", "target_field", "ignore_missing"],
        "pipeline" => &["name", "ignore_missing"],
        "remove" => &["field", "keep", "ignore_missing"],
        "rename" => &["field", "target_field", "ignore_missing"],
        "script" => &["source", "lang", "params", "id"],
        "set" => &["field", "value", "override", "ignore_empty_value"],
        "sort" => &["field", "order", "target_field"],
        "split" => &["field", "separator", "target_field", "ignore_missing"],
        "trim" => &["field", "target_field", "ignore_missing"],
        "uppercase" => &["field", "target_field", "ignore_missing"],
        "url_decode" | "urldecode" => &["field", "target_field", "ignore_missing"],
        _ => &[],
    }
}

fn validate_config(kind: &'static str, config: &Map<String, Value>) -> Result<(), SearchError> {
    let allowed = allowed_keys(kind);
    for key in config.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ingest_error(
                Some(kind),
                format!("unknown parameter [{key}] for processor [{kind}]"),
            ));
        }
    }
    let has = |key: &str| config.contains_key(key);
    let string = |key: &str| match config.get(key) {
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ingest_error(
            Some(kind),
            format!("parameter [{key}] must be a string"),
        )),
        None => Ok(None),
    };
    match kind {
        "append" | "set" => {
            if !has("field") {
                return Err(ingest_error(Some(kind), "parameter [field] is required"));
            }
            string("field")?;
            if kind == "append" {
                if !has("value") {
                    return Err(ingest_error(Some(kind), "parameter [value] is required"));
                }
            }
        }
        "bytes" | "community_id" | "html_strip" | "lowercase" | "uppercase" | "trim"
        | "url_decode" | "urldecode" | "json" | "kv" | "split" | "join" | "gsub" | "date"
        | "date_index_name" | "dissect" | "csv" | "grok" | "convert" | "rename" | "remove"
        | "sort" | "foreach" => {
            if !has("field") {
                return Err(ingest_error(Some(kind), "parameter [field] is required"));
            }
            string("field")?;
        }
        "dot_expander" => {}
        "drop" => {}
        "fail" => {}
        "fingerprint" => {}
        "pipeline" => {
            if !has("name") {
                return Err(ingest_error(Some(kind), "parameter [name] is required"));
            }
            string("name")?;
        }
        "script" => {
            if has("id") && !has("source") {
                return Err(ingest_error(
                    Some(kind),
                    "a stored [id] is not bound into the ingest processor in this build; \
                     use an inline [source]",
                ));
            }
            if !has("source") {
                return Err(ingest_error(Some(kind), "parameter [source] is required"));
            }
            Script::from_json(
                config.get("source").expect("checked"),
                "/source",
                ScriptContext::Ingest,
            )
            .map_err(|error| annotate(error, kind))?;
        }
        other => {
            return Err(ingest_error(
                Some(other),
                format!("processor [{other}] is not implemented in this build"),
            ))
        }
    }
    match kind {
        "grok" => {
            let compiled = Grok::compile(config)?;
            let _ = compiled;
        }
        "gsub" => {
            let pattern = config
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| ingest_error(Some(kind), "parameter [pattern] is required"))?;
            Regex::new(pattern).map_err(|error| {
                ingest_error(
                    Some(kind),
                    format!("pattern [{pattern}] does not compile: {error}"),
                )
            })?;
            if !has("replacement") {
                return Err(ingest_error(Some(kind), "parameter [replacement] is required"));
            }
        }
        "csv" => {
            if !config.get("target_fields").is_some_and(Value::is_array) {
                return Err(ingest_error(
                    Some(kind),
                    "parameter [target_fields] must be an array",
                ));
            }
        }
        "convert" => {
            let ty = config
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| ingest_error(Some(kind), "parameter [type] is required"))?;
            if !matches!(
                ty,
                "integer" | "long" | "float" | "double" | "string" | "boolean" | "auto"
            ) {
                return Err(ingest_error(
                    Some(kind),
                    format!("[type] [{ty}] is not integer|long|float|double|string|boolean|auto"),
                ));
            }
        }
        "date" => {
            if !config.get("formats").is_some_and(Value::is_array)
                && !config.get("formats").is_some_and(Value::is_string)
            {
                return Err(ingest_error(
                    Some(kind),
                    "parameter [formats] must be a string or an array",
                ));
            }
        }
        "date_index_name" => {
            if !has("index_name_prefix") {
                return Err(ingest_error(
                    Some(kind),
                    "parameter [index_name_prefix] is required",
                ));
            }
            if !has("date_rounding") {
                return Err(ingest_error(Some(kind), "parameter [date_rounding] is required"));
            }
            let rounding = config
                .get("date_rounding")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !matches!(rounding, "s" | "m" | "h" | "d" | "w" | "M" | "y") {
                return Err(ingest_error(
                    Some(kind),
                    format!("[date_rounding] [{rounding}] is not s|m|h|d|w|M|y"),
                ));
            }
        }
        "fingerprint" => {
            let method = config
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("sha1");
            if method != "sha1" {
                return Err(ingest_error(
                    Some(kind),
                    format!(
                        "fingerprint method [{method}] needs a digest this build does not \
                         link; sha1 is supported"
                    ),
                ));
            }
            if !config.get("fields").is_some_and(Value::is_array) {
                return Err(ingest_error(
                    Some(kind),
                    "parameter [fields] must be an array",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Apply a processor sequence; return the per-processor trace.
pub fn run_processors(
    processors: &[Processor],
    context: &mut IngestContext,
    trace: Option<&mut Vec<TraceEntry>>,
) -> Result<(), SearchError> {
    let mut collected: Vec<TraceEntry> = Vec::new();
    for processor in processors {
        if context.dropped {
            break;
        }
        if let Some(condition) = &processor.condition {
            let scope = ScriptScope::ingest(&context.source, &context.params);
            let keep = condition
                .run(&scope)
                .map_err(|error| with_tag(error, processor))
                .and_then(|value| match value {
                    Value::Bool(flag) => Ok(flag),
                    other => Err(ingest_error(
                        Some(&processor.display_name()),
                        format!(
                            "the [if] expression must evaluate to a boolean, got {}",
                            kind_name(&other)
                        ),
                    )),
                });
            match keep {
                Ok(true) => {}
                Ok(false) => {
                    collected.push(TraceEntry {
                        kind: processor.kind,
                        tag: processor.tag.clone(),
                        status: "skipped",
                        condition: Some("false".into()),
                        error: None,
                    });
                    continue;
                }
                Err(error) => {
                    let handled = handle_failure(processor, error, context, &mut collected)?;
                    if handled {
                        continue;
                    }
                }
            }
        }
        let outcome = execute(processor, context, &mut collected);
        match outcome {
            Ok(()) => collected.push(TraceEntry {
                kind: processor.kind,
                tag: processor.tag.clone(),
                status: "success",
                condition: None,
                error: None,
            }),
            Err(error) => {
                let handled = handle_failure(processor, error, context, &mut collected)?;
                if !handled {
                    if let Some(trace) = trace {
                        trace.extend(collected);
                    }
                    return Err(ingest_error(
                        Some(&processor.display_name()),
                        "processor failed and no [on_failure] handled it",
                    ));
                }
            }
        }
    }
    if let Some(trace) = trace {
        trace.extend(collected);
    }
    Ok(())
}

fn handle_failure(
    processor: &Processor,
    error: SearchError,
    context: &mut IngestContext,
    collected: &mut Vec<TraceEntry>,
) -> Result<bool, SearchError> {
    let envelope = json!({
        "type": error.code(),
        "reason": error.to_string(),
    });
    if processor.ignore_failure {
        collected.push(TraceEntry {
            kind: processor.kind,
            tag: processor.tag.clone(),
            status: "error",
            condition: None,
            error: Some(envelope),
        });
        return Ok(true);
    }
    if !processor.on_failure.is_empty() {
        collected.push(TraceEntry {
            kind: processor.kind,
            tag: processor.tag.clone(),
            status: "error",
            condition: None,
            error: Some(envelope),
        });
        run_processors(&processor.on_failure, context, Some(collected))?;
        return Ok(true);
    }
    Err(with_tag(error, processor))
}

fn with_tag(error: SearchError, processor: &Processor) -> SearchError {
    match error {
        SearchError::IngestError { detail, .. } => SearchError::IngestError {
            processor: Some(processor.display_name()),
            detail,
        },
        other => other,
    }
}

fn is_missing(config: &Map<String, Value>) -> bool {
    config
        .get("ignore_missing")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn field_name(kind: &str, config: &Map<String, Value>) -> Result<String, SearchError> {
    config
        .get("field")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ingest_error(Some(kind), "parameter [field] is required"))
}

fn target_or_same(config: &Map<String, Value>, field: &str) -> String {
    config
        .get("target_field")
        .and_then(Value::as_str)
        .unwrap_or(field)
        .to_string()
}

fn execute(
    processor: &Processor,
    context: &mut IngestContext,
    trace: &mut Vec<TraceEntry>,
) -> Result<(), SearchError> {
    let kind = processor.kind;
    let config = &processor.config;
    match kind {
        "set" => {
            let field = field_name(kind, config)?;
            let override_existing = config
                .get("override")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let value = config.get("value").cloned().unwrap_or(Value::Null);
            if value.is_null()
                && config
                    .get("ignore_empty_value")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                return Ok(());
            }
            if !override_existing && get_path(&context.source, &field).is_some() {
                return Ok(());
            }
            set_path(&mut context.source, &field, value);
        }
        "remove" => {
            let fields = match config.get("field") {
                Some(Value::String(field)) => vec![field.clone()],
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => return Err(ingest_error(Some(kind), "parameter [field] is required")),
            };
            let keep = config.get("keep").and_then(Value::as_bool).unwrap_or(false);
            if keep {
                let mut retained = Value::Object(Map::new());
                for field in &fields {
                    if let Some(value) = get_path(&context.source, field).cloned() {
                        set_path(&mut retained, field, value);
                    }
                }
                context.source = retained;
            } else {
                let mut missing = false;
                for field in fields {
                    if remove_path(&mut context.source, &field).is_none() {
                        missing = true;
                    }
                }
                if missing && !is_missing(config) {
                    return Err(ingest_error(
                        Some(kind),
                        "a field to remove is missing and [ignore_missing] is false",
                    ));
                }
            }
        }
        "rename" => {
            let field = field_name(kind, config)?;
            let target = config
                .get("target_field")
                .and_then(Value::as_str)
                .ok_or_else(|| ingest_error(Some(kind), "parameter [target_field] is required"))?;
            match remove_path(&mut context.source, &field) {
                Some(value) => set_path(&mut context.source, target, value),
                None if is_missing(config) => {}
                None => {
                    return Err(ingest_error(
                        Some(kind),
                        format!("field [{field}] is missing and [ignore_missing] is false"),
                    ))
                }
            }
        }
        "convert" => {
            let field = field_name(kind, config)?;
            let target = target_or_same(config, &field);
            let ty = config.get("type").and_then(Value::as_str).unwrap_or("string");
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(
                    Some(kind),
                    format!("field [{field}] is missing and [ignore_missing] is false"),
                ));
            };
            let converted = convert_value(kind, value, ty)?;
            set_path(&mut context.source, &target, converted);
        }
        "gsub" => {
            let field = field_name(kind, config)?;
            let pattern = config
                .get("pattern")
                .and_then(Value::as_str)
                .expect("validated");
            let replacement = config
                .get("replacement")
                .and_then(Value::as_str)
                .expect("validated");
            let target = target_or_same(config, &field);
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value).ok_or_else(|| {
                ingest_error(Some(kind), format!("field [{field}] is not a string"))
            })?;
            let regex = Regex::new(pattern)
                .map_err(|error| ingest_error(Some(kind), format!("pattern [{pattern}]: {error}")))?;
            set_path(
                &mut context.source,
                &target,
                Value::String(regex.replace_all(&text, replacement).into_owned()),
            );
        }
        "date" => {
            let field = field_name(kind, config)?;
            let target = target_or_same(config, &field);
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a date")))?;
            let formats = formats(config);
            let millis = parse_date(kind, &text, &formats)?;
            set_path(&mut context.source, &target, Value::String(format_epoch_millis(millis)));
        }
        "date_index_name" => {
            let field = field_name(kind, config)?;
            let Some(value) = get_path(&context.source, &field).cloned() else {
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a date")))?;
            let formats = config
                .get("date_formats")
                .map(|_| formats(config))
                .unwrap_or_else(|| vec!["ISO8601".into()]);
            let millis = parse_date(kind, &text, &formats)?;
            let rounding = config
                .get("date_rounding")
                .and_then(Value::as_str)
                .expect("validated");
            let rounded = round_millis(millis, rounding);
            let prefix = config
                .get("index_name_prefix")
                .and_then(Value::as_str)
                .expect("validated");
            let format = config
                .get("index_name_format")
                .and_then(Value::as_str)
                .unwrap_or("yyyy.MM.dd");
            let suffix = format_date(rounded, format);
            let index = format!("{prefix}-{suffix}");
            context.index_override = Some(index);
        }
        "grok" => {
            let compiled = Grok::compile(config)?;
            compiled.apply(context)?;
        }
        "json" => {
            let field = field_name(kind, config)?;
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a string")))?;
            let parsed: Value = serde_json::from_str(&text).map_err(|error| {
                ingest_error(Some(kind), format!("field [{field}] is not JSON: {error}"))
            })?;
            if config
                .get("add_to_root")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                if !parsed.is_object() {
                    return Err(ingest_error(
                        Some(kind),
                        "[add_to_root] requires the parsed JSON to be an object",
                    ));
                }
                if let Value::Object(source) = &mut context.source {
                    for (key, value) in parsed.as_object().expect("object") {
                        source.insert(key.clone(), value.clone());
                    }
                }
            } else {
                let target = target_or_same(config, &field);
                set_path(&mut context.source, &target, parsed);
            }
        }
        "kv" | "split" => {
            let field = field_name(kind, config)?;
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a string")))?;
            if kind == "split" {
                let separator = config
                    .get("separator")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ingest_error(Some(kind), "parameter [separator] is required"))?;
                if separator.is_empty() {
                    return Err(ingest_error(Some(kind), "[separator] must not be empty"));
                }
                let target = target_or_same(config, &field);
                set_path(
                    &mut context.source,
                    &target,
                    Value::Array(
                        text.split(separator)
                            .map(|part| Value::String(part.to_string()))
                            .collect(),
                    ),
                );
            } else {
                let field_split = config
                    .get("field_split")
                    .and_then(Value::as_str)
                    .unwrap_or("&");
                let value_split = config
                    .get("value_split")
                    .and_then(Value::as_str)
                    .unwrap_or("=");
                let target = target_or_same(config, &field);
                let mut object = Map::new();
                let prefix = config.get("prefix").and_then(Value::as_str).unwrap_or("");
                let include: BTreeSet<&str> = config
                    .get("include_keys")
                    .and_then(Value::as_array)
                    .map(|keys| keys.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let exclude: BTreeSet<&str> = config
                    .get("exclude_keys")
                    .and_then(Value::as_array)
                    .map(|keys| keys.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                for pair in text.split(field_split) {
                    let Some((key, value)) = pair.split_once(value_split) else {
                        continue;
                    };
                    let key = key.trim();
                    let value = value.trim();
                    if !include.is_empty() && !include.contains(key) {
                        continue;
                    }
                    if exclude.contains(key) {
                        continue;
                    }
                    object.insert(format!("{prefix}{key}"), Value::String(value.to_string()));
                }
                set_path(&mut context.source, &target, Value::Object(object));
            }
        }
        "trim" | "lowercase" | "uppercase" | "html_strip" | "url_decode" | "urldecode"
        | "bytes" | "community_id" => {
            let field = field_name(kind, config)?;
            let target = target_or_same(config, &field);
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a string")))?;
            let converted = match kind {
                "trim" => Value::String(text.trim().to_string()),
                "lowercase" => Value::String(text.to_lowercase()),
                "uppercase" => Value::String(text.to_uppercase()),
                "html_strip" => Value::String(html_strip(&text)),
                "url_decode" | "urldecode" => Value::String(url_decode(kind, &text)?),
                "bytes" => Value::from(parse_bytes(kind, &text)?),
                _ => Value::String(community_id(&text)),
            };
            set_path(&mut context.source, &target, converted);
        }
        "append" => {
            let field = field_name(kind, config)?;
            let value = config.get("value").cloned().unwrap_or(Value::Null);
            match get_path(&context.source, &field).cloned() {
                Some(Value::Array(mut items)) => {
                    match value {
                        Value::Array(more) => items.extend(more),
                        other => items.push(other),
                    }
                    set_path(&mut context.source, &field, Value::Array(items));
                }
                Some(_) => {
                    return Err(ingest_error(
                        Some(kind),
                        format!("field [{field}] is not an array"),
                    ))
                }
                None => {
                    let items = match value {
                        Value::Array(items) => items,
                        other => vec![other],
                    };
                    set_path(&mut context.source, &field, Value::Array(items));
                }
            }
        }
        "join" => {
            let field = field_name(kind, config)?;
            let separator = config
                .get("separator")
                .and_then(Value::as_str)
                .unwrap_or(",");
            let target = target_or_same(config, &field);
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let items = value.as_array().ok_or_else(|| {
                ingest_error(Some(kind), format!("field [{field}] is not an array"))
            })?;
            let joined = items
                .iter()
                .map(|item| json_text(item).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(separator);
            set_path(&mut context.source, &target, Value::String(joined));
        }
        "dissect" => {
            let field = field_name(kind, config)?;
            let pattern = config
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| ingest_error(Some(kind), "parameter [pattern] is required"))?;
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a string")))?;
            let captures = dissect(kind, pattern, &text)?;
            match config.get("target_field").and_then(Value::as_str) {
                Some(target) => {
                    set_path(&mut context.source, target, Value::Object(captures));
                }
                None => {
                    if let Value::Object(source) = &mut context.source {
                        for (key, value) in captures {
                            source.insert(key, value);
                        }
                    }
                }
            }
        }
        "csv" => {
            let field = field_name(kind, config)?;
            let Some(value) = get_path(&context.source, &field).cloned() else {
                if is_missing(config) {
                    return Ok(());
                }
                return Err(ingest_error(Some(kind), format!("field [{field}] is missing")));
            };
            let text = json_text(&value)
                .ok_or_else(|| ingest_error(Some(kind), format!("field [{field}] is not a string")))?;
            let separator = config
                .get("separator")
                .and_then(Value::as_str)
                .unwrap_or(",");
            let quote = config.get("quote").and_then(Value::as_str).unwrap_or("\"");
            let target_fields = config
                .get("target_fields")
                .and_then(Value::as_array)
                .expect("validated");
            let cells = parse_csv(&text, separator, quote);
            let prefix = config.get("target_field").and_then(Value::as_str);
            for (index, cell) in cells.iter().enumerate() {
                let Some(name) = target_fields.get(index).and_then(Value::as_str) else {
                    break;
                };
                let cell = if cell.is_empty() {
                    config
                        .get("empty_value")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new()))
                } else {
                    Value::String(cell.clone())
                };
                let path = match prefix {
                    Some(prefix) => format!("{prefix}.{name}"),
                    None => name.to_string(),
                };
                set_path(&mut context.source, &path, cell);
            }
        }
        "dot_expander" => {
            let filter = config.get("field").and_then(Value::as_str);
            expand_dots(&mut context.source, filter);
        }
        "foreach" => {
            let field = field_name(kind, config)?;
            let Some(value) = get_path(&context.source, &field).cloned() else {
                return Ok(());
            };
            let items = value.as_array().ok_or_else(|| {
                ingest_error(Some(kind), format!("field [{field}] is not an array"))
            })?;
            let inner = parse_processors(
                &Value::Array(vec![
                    config
                        .get("processor")
                        .cloned()
                        .ok_or_else(|| ingest_error(Some(kind), "parameter [processor] is required"))?,
                ]),
                Some(kind),
            )?;
            for (position, item) in items.iter().enumerate() {
                let mut scope = IngestContext::new(item.clone());
                scope.params = context.params.clone();
                scope.pipelines = context.pipelines.clone();
                scope.depth = context.depth;
                run_processors(&inner, &mut scope, Some(trace))?;
                set_path(
                    &mut context.source,
                    &format!("{field}.{position}"),
                    scope.source,
                );
            }
        }
        "sort" => {
            let fields = match config.get("field") {
                Some(Value::String(field)) => vec![field.clone()],
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => return Err(ingest_error(Some(kind), "parameter [field] is required")),
            };
            let order = config.get("order").and_then(Value::as_str).unwrap_or("asc");
            if !matches!(order, "asc" | "desc") {
                return Err(ingest_error(Some(kind), "[order] must be asc|desc"));
            }
            let target = config.get("target_field").and_then(Value::as_str);
            let source_path = target.or(fields.first().map(String::as_str))
                .ok_or_else(|| ingest_error(Some(kind), "parameter [field] is required"))?;
            let Some(value) = get_path(&context.source, source_path).cloned() else {
                return Ok(());
            };
            let mut items = value.as_array().cloned().ok_or_else(|| {
                ingest_error(Some(kind), format!("field [{source_path}] is not an array"))
            })?;
            items.sort_by(|left, right| {
                let ordering = compare_values(
                    get_path(left, &fields[0]),
                    get_path(right, &fields[0]),
                );
                if order == "desc" {
                    ordering.reverse()
                } else {
                    ordering
                }
            });
            set_path(&mut context.source, source_path, Value::Array(items));
        }
        "pipeline" => {
            let name = config
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| ingest_error(Some(kind), "parameter [name] is required"))?;
            let Some(registry) = context.pipelines.clone() else {
                return Err(ingest_error(
                    Some(kind),
                    format!("pipeline [{name}] cannot be resolved without a pipeline registry"),
                ));
            };
            let Some(nested) = registry.get(name).cloned() else {
                return Err(ingest_error(
                    Some(kind),
                    format!("pipeline [{name}] does not exist"),
                ));
            };
            if context.depth >= 16 {
                return Err(ingest_error(
                    Some(kind),
                    format!("nested pipeline [{name}] exceeds 16 levels"),
                ));
            }
            context.depth += 1;
            let outcome = run_processors(&nested.processors, context, Some(trace));
            context.depth -= 1;
            match outcome {
                Ok(()) => {}
                Err(error) if !nested.on_failure.is_empty() => {
                    run_processors(&nested.on_failure, context, Some(trace))?;
                }
                Err(error) => return Err(error),
            }
        }
        "script" => {
            let body = config.get("source").cloned().unwrap_or(Value::Null);
            let mut script = Script::from_json(&body, "/source", ScriptContext::Ingest)
                .map_err(|error| annotate(error, kind))?;
            if let Some(params) = config.get("params") {
                let mut merged = context.params.clone();
                if let (Value::Object(target), Value::Object(source)) = (&mut merged, params) {
                    for (key, value) in source {
                        target.insert(key.clone(), value.clone());
                    }
                }
                context.params = merged;
            }
            let scope = ScriptScope::ingest(&context.source, &context.params);
            let result = script.run(&scope).map_err(|error| annotate(error, kind))?;
            if let Value::Object(object) = result {
                if let Value::Object(source) = &mut context.source {
                    for (key, value) in object {
                        source.insert(key, value);
                    }
                }
            } else if !result.is_null() {
                return Err(ingest_error(
                    Some(kind),
                    "an ingest script must return an object to merge into the document",
                ));
            }
            let _ = &mut script;
        }
        "fail" => {
            let message = config
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("fail processor");
            return Err(ingest_error(Some(kind), message));
        }
        "drop" => {
            context.dropped = true;
        }
        "fingerprint" => {
            let fields = config
                .get("fields")
                .and_then(Value::as_array)
                .expect("validated");
            let mut parts = Vec::new();
            let mut missing = false;
            for field in fields.iter().filter_map(Value::as_str) {
                match get_path(&context.source, field) {
                    Some(value) => {
                        let text = json_text(value).unwrap_or_else(|| value.to_string());
                        parts.push(format!("{field}={text}"));
                    }
                    None => missing = true,
                }
            }
            if missing && !is_missing(config) {
                return Err(ingest_error(
                    Some(kind),
                    "a fingerprint field is missing and [ignore_missing] is false",
                ));
            }
            let digest = sha1_hex(parts.join("|").as_bytes());
            let target = config
                .get("target_field")
                .and_then(Value::as_str)
                .unwrap_or("fingerprint");
            set_path(&mut context.source, target, Value::String(digest));
        }
        other => {
            return Err(ingest_error(
                Some(other),
                format!("processor [{other}] is not implemented"),
            ))
        }
    }
    Ok(())
}

fn convert_value(kind: &str, value: Value, ty: &str) -> Result<Value, SearchError> {
    let text = json_text(&value).unwrap_or_else(|| value.to_string());
    Ok(match ty {
        "integer" | "long" => {
            let number: i64 = text.trim().parse().map_err(|_| {
                ingest_error(Some(kind), format!("[{text}] is not an integer"))
            })?;
            Value::from(number)
        }
        "float" | "double" => {
            let number: f64 = text.trim().parse().map_err(|_| {
                ingest_error(Some(kind), format!("[{text}] is not a number"))
            })?;
            serde_json::Number::from_f64(number)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        }
        "boolean" => match text.trim() {
            "true" | "TRUE" | "True" | "1" => Value::Bool(true),
            "false" | "FALSE" | "False" | "0" => Value::Bool(false),
            other => {
                return Err(ingest_error(
                    Some(kind),
                    format!("[{other}] is not a boolean"),
                ))
            }
        },
        "auto" => match value {
            Value::String(text) => {
                if let Ok(integer) = text.parse::<i64>() {
                    Value::from(integer)
                } else if let Ok(float) = text.parse::<f64>() {
                    serde_json::Number::from_f64(float)
                        .map(Value::Number)
                        .unwrap_or(Value::String(text))
                } else {
                    match text.as_str() {
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        _ => Value::String(text),
                    }
                }
            }
            other => other,
        },
        _ => Value::String(text),
    })
}

// ---------------------------------------------------------------------------
// Path helpers and value coercion
// ---------------------------------------------------------------------------

pub fn get_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in path.split('.') {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

pub fn set_path(root: &mut Value, path: &str, value: Value) {
    let segments: Vec<&str> = path.split('.').collect();
    let (last, parents) = segments.split_last().expect("a path has one segment");
    let mut current = root;
    for segment in parents {
        if !current.is_object() {
            *current = Value::Object(Map::new());
        }
        let object = current.as_object_mut().expect("object");
        current = object
            .entry((*segment).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if !current.is_object() {
        *current = Value::Object(Map::new());
    }
    current
        .as_object_mut()
        .expect("object")
        .insert((*last).to_string(), value);
}

pub fn remove_path(root: &mut Value, path: &str) -> Option<Value> {
    let segments: Vec<&str> = path.split('.').collect();
    let (last, parents) = segments.split_last()?;
    let mut current = root;
    for segment in parents {
        current = match current {
            Value::Object(map) => map.get_mut(*segment)?,
            _ => return None,
        };
    }
    match current {
        Value::Object(map) => map.remove(*last),
        _ => None,
    }
}

fn json_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn kind_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compare_values(left: Option<&Value>, right: Option<&Value>) -> std::cmp::Ordering {
    let key = |value: Option<&Value>| {
        value
            .and_then(|value| match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.parse::<f64>().ok(),
                _ => None,
            })
    };
    match (key(left), key(right)) {
        (Some(left), Some(right)) => left.partial_cmp(&right).unwrap_or(std::cmp::Ordering::Equal),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

fn formats(config: &Map<String, Value>) -> Vec<String> {
    match config.get("formats") {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => vec!["ISO8601".into()],
    }
}

/// Parse a date field under the documented format names this build reads.
pub fn parse_date(kind: &str, text: &str, formats: &[String]) -> Result<i64, SearchError> {
    let text = text.trim();
    for format in formats {
        let parsed = match format.as_str() {
            "epoch_millis" | "UNIX_MS" | "strict_date_optional_time_millis" => {
                text.parse::<i64>().ok()
            }
            "epoch_second" | "UNIX" => text.parse::<i64>().ok().map(|value| value * 1_000),
            "ISO8601" | "strict_date_optional_time" | "date_optional_time" => parse_iso(text),
            "yyyy-MM-dd" | "strict_date" => parse_iso(&format!("{text}T00:00:00Z")),
            "yyyy-MM-dd HH:mm:ss" | "yyyy/MM/dd HH:mm:ss" => {
                parse_iso(&text.replace(' ', "T"))
            }
            other => {
                return Err(ingest_error(
                    Some(kind),
                    format!(
                        "date format [{other}] is not one this build reads; supported: \
                         ISO8601, epoch_millis, epoch_second, yyyy-MM-dd, yyyy-MM-dd HH:mm:ss"
                    ),
                ))
            }
        };
        if let Some(millis) = parsed {
            return Ok(millis);
        }
    }
    Err(ingest_error(
        Some(kind),
        format!("[{text}] does not match any declared date format"),
    ))
}

fn parse_iso(text: &str) -> Option<i64> {
    if let Ok(millis) = text.parse::<i64>() {
        return Some(millis);
    }
    let (date, rest) = match text.split_once('T') {
        Some((date, rest)) => (date, Some(rest)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut millis = days_from_civil(year, month, day).checked_mul(86_400_000)?;
    if let Some(rest) = rest {
        let rest = rest.strip_suffix('Z').unwrap_or(rest);
        let (clock, fraction) = match rest.split_once('.') {
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (rest, None),
        };
        if clock.contains(['+', '-']) {
            return None;
        }
        let mut clock_parts = clock.split(':');
        let hour: i64 = clock_parts.next()?.parse().ok()?;
        let minute: i64 = clock_parts.next()?.parse().ok()?;
        let second: i64 = clock_parts.next()?.parse().ok()?;
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        millis += hour * 3_600_000 + minute * 60_000 + second * 1_000;
        if let Some(fraction) = fraction {
            let mut digits = fraction.trim_end_matches('Z').to_string();
            digits.truncate(3);
            while digits.len() < 3 {
                digits.push('0');
            }
            millis += digits.parse::<i64>().ok()?;
        }
    }
    Some(millis)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn round_millis(millis: i64, rounding: &str) -> i64 {
    match rounding {
        "s" => millis.div_euclid(1_000) * 1_000,
        "m" => millis.div_euclid(60_000) * 60_000,
        "h" => millis.div_euclid(3_600_000) * 3_600_000,
        "d" => millis.div_euclid(86_400_000) * 86_400_000,
        "w" => {
            // 1970-01-01 was a Thursday; ISO weeks start Monday.
            let days = millis.div_euclid(86_400_000);
            let weekday = (days + 3).rem_euclid(7);
            (days - weekday) * 86_400_000
        }
        "M" | "y" => {
            let (year, month, _) = civil_from_millis(millis);
            let (year, month) = if rounding == "y" { (year, 1) } else { (year, month) };
            days_from_civil(year, month, 1) * 86_400_000
        }
        _ => millis,
    }
}

fn civil_from_millis(millis: i64) -> (i64, i64, i64) {
    let days = millis.div_euclid(86_400_000);
    civil_from_days(days)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn format_epoch_millis(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let within = millis.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = within / 3_600_000;
    let minute = (within / 60_000) % 60;
    let second = (within / 1_000) % 60;
    let milli = within % 1_000;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z"
    )
}

fn format_date(millis: i64, pattern: &str) -> String {
    let (year, month, day) = civil_from_millis(millis);
    match pattern {
        "yyyy.MM.dd" => format!("{year:04}.{month:02}.{day:02}"),
        "yyyy-MM-dd" => format!("{year:04}-{month:02}-{day:02}"),
        "yyyy.MM" => format!("{year:04}.{month:02}"),
        "yyyy" => format!("{year:04}"),
        other => format_epoch_millis(millis).replace(['-', ':', 'T'], other),
    }
}

// ---------------------------------------------------------------------------
// Grok
// ---------------------------------------------------------------------------

/// The documented grok pattern library subset this build ships.
pub const GROK_PATTERNS: &[(&str, &str)] = &[
    ("WORD", r"\b\w+\b"),
    ("NUMBER", r"\d+(?:\.\d+)?"),
    ("INT", r"[+-]?\d+"),
    ("BASE10NUM", r"[+-]?(?:\d+(?:\.\d+)?|\.\d+)"),
    ("POSINT", r"\d+"),
    ("DATA", r".*?"),
    ("GREEDYDATA", r".*"),
    ("NOTSPACE", r"\S+"),
    ("SPACE", r"\s*"),
    ("USERNAME", r"[a-zA-Z0-9._-]+"),
    ("EMAILADDRESS", r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}"),
    ("IPV4", r"(?:\d{1,3}\.){3}\d{1,3}"),
    ("IPV6", r"[0-9a-fA-F:]+"),
    ("IP", r"(?:(?:\d{1,3}\.){3}\d{1,3}|[0-9a-fA-F:]+)"),
    ("HOSTNAME", r"[a-zA-Z0-9][a-zA-Z0-9.-]*"),
    ("URI", r"[a-zA-Z][a-zA-Z0-9+.-]*://\S+"),
    ("UUID", r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"),
    ("LOGLEVEL", r"(?:TRACE|DEBUG|INFO|WARN|ERROR|FATAL)"),
    ("HTTPDATE", r"\d{1,2}/[A-Za-z]{3}/\d{4}:\d{2}:\d{2}:\d{2} [+-]\d{4}"),
    ("MONTH", r"(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)"),
    ("YEAR", r"\d{4}"),
    ("QUOTEDSTRING", r#""[^"]*""#),
    ("PATH", r"(?:/[^\s]*)+"),
    ("TIMESTAMP_ISO8601", r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?"),
    ("COMMONAPACHELOG", r#"\S+ \S+ \S+ \[[^\]]+\] "[^"]*" \d+ \d+"#),
];

/// A compiled grok processor (pattern expansion plus field captures).
#[derive(Debug, Clone)]
pub struct Grok {
    /// `(field, regex)` pairs in evaluation order.
    patterns: Vec<(String, Regex)>,
    break_on_match: bool,
    ignore_missing: bool,
    target_field: Option<String>,
}

impl Grok {
    /// Compile a grok config, refusing an unknown pattern or invalid regex by
    /// name (`FR-OS-1103`).
    pub fn compile(config: &Map<String, Value>) -> Result<Self, SearchError> {
        let definitions: BTreeMap<String, String> = GROK_PATTERNS
            .iter()
            .map(|(name, pattern)| ((*name).to_string(), (*pattern).to_string()))
            .chain(
                config
                    .get("pattern_definitions")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flat_map(|map| map.iter())
                    .filter_map(|(name, value)| {
                        value
                            .as_str()
                            .map(|pattern| (name.clone(), pattern.to_string()))
                    }),
            )
            .collect();
        let field = config
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let mut patterns = Vec::new();
        let push = |patterns: &mut Vec<(String, Regex)>,
                    target: &str,
                    source: &str|
         -> Result<(), SearchError> {
            let expanded = expand_grok(source, &definitions, 0)?;
            let regex = Regex::new(&format!("^(?:{expanded})$")).map_err(|error| {
                ingest_error(
                    Some("grok"),
                    format!("pattern [{source}] does not compile: {error}"),
                )
            })?;
            patterns.push((target.to_string(), regex));
            Ok(())
        };
        if let Some(Value::Object(map)) = config.get("match") {
            for (target, value) in map {
                match value {
                    Value::String(pattern) => push(&mut patterns, target, pattern)?,
                    Value::Array(items) => {
                        for pattern in items.iter().filter_map(Value::as_str) {
                            push(&mut patterns, target, pattern)?;
                        }
                    }
                    _ => {
                        return Err(ingest_error(
                            Some("grok"),
                            format!("[match.{target}] must be a string or an array"),
                        ))
                    }
                }
            }
        } else if let Some(value) = config.get("match") {
            return Err(ingest_error(
                Some("grok"),
                format!("[match] must be an object, got {}", kind_name(value)),
            ));
        } else if let Some(value) = config.get("patterns") {
            let items = value.as_array().ok_or_else(|| {
                ingest_error(Some("grok"), "[patterns] must be an array")
            })?;
            for pattern in items.iter().filter_map(Value::as_str) {
                push(&mut patterns, field, pattern)?;
            }
        } else {
            return Err(ingest_error(Some("grok"), "parameter [match] is required"));
        }
        Ok(Self {
            patterns,
            break_on_match: config
                .get("break_on_match")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            ignore_missing: is_missing(config),
            target_field: config
                .get("target_field")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    fn apply(&self, context: &mut IngestContext) -> Result<(), SearchError> {
        let mut matched = false;
        for (field, regex) in &self.patterns {
            let Some(value) = get_path(&context.source, field).cloned() else {
                if self.ignore_missing {
                    continue;
                }
                return Err(ingest_error(
                    Some("grok"),
                    format!("field [{field}] is missing and [ignore_missing] is false"),
                ));
            };
            let Some(text) = json_text(&value) else {
                return Err(ingest_error(
                    Some("grok"),
                    format!("field [{field}] is not a string"),
                ));
            };
            let Some(captures) = regex.captures(&text) else {
                continue;
            };
            matched = true;
            for name in regex.capture_names().flatten() {
                let Some(value) = captures.name(name) else {
                    continue;
                };
                let path = match &self.target_field {
                    Some(target) => format!("{target}.{name}"),
                    None => name.to_string(),
                };
                set_path(
                    &mut context.source,
                    &path,
                    Value::String(value.as_str().to_string()),
                );
            }
            if self.break_on_match {
                break;
            }
        }
        if !matched {
            return Err(ingest_error(
                Some("grok"),
                "no pattern matched the configured field(s)",
            ));
        }
        Ok(())
    }
}

fn expand_grok(
    source: &str,
    definitions: &BTreeMap<String, String>,
    depth: usize,
) -> Result<String, SearchError> {
    expand_grok_inner(source, definitions, depth, true)
}

/// `literal` is true for the top-level pattern (its text is regex-escaped) and
/// false for a `pattern_definitions` value, which is already a regex.
fn expand_grok_inner(
    source: &str,
    definitions: &BTreeMap<String, String>,
    depth: usize,
    literal: bool,
) -> Result<String, SearchError> {
    if depth > 16 {
        return Err(ingest_error(
            Some("grok"),
            "pattern expansion exceeded 16 levels (circular pattern_definitions?)",
        ));
    }
    let mut out = String::new();
    let mut rest = source;
    names_used(reset_marker(&mut out));
    while let Some(start) = rest.find("%{") {
        let head = &rest[..start];
        if literal {
            out.push_str(&escape_regex(head));
        } else {
            out.push_str(head);
        }
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(ingest_error(
                Some("grok"),
                format!("unterminated pattern reference in [{source}]"),
            ));
        };
        let body = &after[..end];
        let mut parts = body.split(':');
        let name = parts.next().unwrap_or_default();
        let field = parts.next();
        let ty = parts.next();
        if parts.next().is_some() {
            return Err(ingest_error(
                Some("grok"),
                format!("pattern reference [%{{{body}}}] has too many [:] fields"),
            ));
        }
        let pattern = definitions.get(name).ok_or_else(|| {
            ingest_error(
                Some("grok"),
                format!("unknown grok pattern [{name}]; declare it in [pattern_definitions]"),
            )
        })?;
        let expanded = expand_grok_inner(pattern, definitions, depth + 1, false)?;
        match field {
            Some(field) if !field.is_empty() => {
                let field = sanitize_group("grok", field)?;
                out.push_str(&format!("(?P<{field}>{expanded})"));
            }
            _ => out.push_str(&format!("(?:{expanded})")),
        }
        // `:type` is accepted by the documented syntax; conversion of a typed
        // capture is the `convert` processor's job, so it is not applied here.
        let _ = ty;
        rest = &after[end + 1..];
    }
    if literal {
        out.push_str(&escape_regex(rest));
    } else {
        out.push_str(rest);
    }
    Ok(out)
}

fn reset_marker(out: &mut String) -> &str {
    out.clear();
    ""
}

fn names_used<'a>(_: &str) -> &'a str {
    ""
}

fn escape_regex(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if "\\.^$|?*+()[]{}".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn sanitize_group(kind: &str, name: &str) -> Result<String, SearchError> {
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(ingest_error(
            Some(kind),
            format!("capture name [{name}] must be ASCII alphanumeric or [_]"),
        ));
    }
    Ok(name.to_string())
}

// ---------------------------------------------------------------------------
// Misc processors
// ---------------------------------------------------------------------------

fn dissect(
    kind: &str,
    pattern: &str,
    text: &str,
) -> Result<Map<String, Value>, SearchError> {
    let mut literals: Vec<String> = Vec::new();
    let mut keys: Vec<Option<String>> = Vec::new();
    let mut current = String::new();
    let mut rest = pattern;
    while let Some(start) = rest.find("%{") {
        current.push_str(&rest[..start]);
        literals.push(std::mem::take(&mut current));
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(ingest_error(
                Some(kind),
                format!("unterminated dissect token in [{pattern}]"),
            ));
        };
        let body = &after[..end];
        let (name, skip) = match body.split_once("->") {
            Some((name, _)) => (name, true),
            None => (body, false),
        };
        keys.push(if skip || name.is_empty() {
            None
        } else {
            Some(sanitize_group(kind, name)?)
        });
        rest = &after[end + 1..];
    }
    current.push_str(rest);
    literals.push(current);

    let mut captures = Map::new();
    let mut cursor = 0usize;
    for (index, literal) in literals.iter().enumerate() {
        if !literal.is_empty() {
            let Some(found) = text[cursor..].find(literal.as_str()) else {
                return Err(ingest_error(
                    Some(kind),
                    format!("literal [{literal}] was not found in the field"),
                ));
            };
            cursor += found + literal.len();
        }
        if let Some(Some(key)) = keys.get(index) {
            let end = if let Some(next) = literals.get(index + 1) {
                if next.is_empty() {
                    text.len()
                } else {
                    text[cursor..]
                        .find(next.as_str())
                        .map(|offset| cursor + offset)
                        .ok_or_else(|| {
                            ingest_error(
                                Some(kind),
                                format!("literal [{next}] was not found in the field"),
                            )
                        })?
                }
            } else {
                text.len()
            };
            captures.insert(key.clone(), Value::String(text[cursor..end].to_string()));
            cursor = end;
        }
    }
    Ok(captures)
}

fn parse_csv(text: &str, separator: &str, quote: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let quote_char = quote.chars().next();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if Some(ch) == quote_char {
            quoted = !quoted;
            continue;
        }
        if !quoted && ch.to_string() == separator {
            cells.push(std::mem::take(&mut current));
            continue;
        }
        current.push(ch);
    }
    cells.push(current);
    cells
}

fn expand_dots(value: &mut Value, filter: Option<&str>) {
    let mut moved: Vec<(String, Value)> = Vec::new();
    {
        let Value::Object(map) = value else { return };
        for key in map.keys().cloned().collect::<Vec<_>>() {
            if filter.is_some_and(|filter| filter != key && !key.starts_with(&format!("{filter}.")))
            {
                continue;
            }
            if key.contains('.') {
                if let Some(child) = map.remove(&key) {
                    moved.push((key, child));
                }
            } else if let Some(child) = map.get_mut(&key) {
                expand_dots(child, filter);
            }
        }
    }
    for (key, child) in moved {
        set_path(value, &key, child);
    }
}

fn html_strip(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            other if !in_tag => out.push(other),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

fn url_decode(kind: &str, text: &str) -> Result<String, SearchError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                let pair = bytes.get(index + 1..index + 3).ok_or_else(|| {
                    ingest_error(Some(kind), "truncated percent escape")
                })?;
                let text = std::str::from_utf8(pair).map_err(|_| {
                    ingest_error(Some(kind), "percent escape is not ASCII")
                })?;
                let byte = u8::from_str_radix(text, 16).map_err(|_| {
                    ingest_error(Some(kind), format!("invalid percent escape [%{text}]"))
                })?;
                out.push(byte);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| ingest_error(Some(kind), "decoded value is not UTF-8"))
}

fn parse_bytes(kind: &str, text: &str) -> Result<i64, SearchError> {
    let text = text.trim().to_ascii_lowercase();
    let split = text
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.' || ch == '-'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().map_err(|_| {
        ingest_error(Some(kind), format!("[{text}] is not a byte size"))
    })?;
    let factor = match unit {
        "" | "b" => 1.0,
        "kb" => 1024.0,
        "mb" => 1024.0 * 1024.0,
        "gb" => 1024.0 * 1024.0 * 1024.0,
        "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "pb" => 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(ingest_error(
                Some(kind),
                format!("byte unit [{other}] is not b|kb|mb|gb|tb|pb"),
            ))
        }
    };
    Ok((value * factor) as i64)
}

// ---------------------------------------------------------------------------
// SHA-1 / community_id / fingerprint (in-tree, no extra crate)
// ---------------------------------------------------------------------------

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut w = [0u32; 80];
        for (index, word) in chunk.chunks(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            w[index] = (w[index - 3] ^ w[index - 8] ^ w[index - 14] ^ w[index - 16])
                .rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (index, word) in w.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (index, word) in h.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha1_hex(data: &[u8]) -> String {
    sha1_digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) as usize & 63] as char);
        out.push(TABLE[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The documented Community ID v1 for a flow tuple.
fn community_id(text: &str) -> String {
    let digest = sha1_digest(text.as_bytes());
    format!("1:{}", base64(&digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(source: Value) -> IngestContext {
        IngestContext::new(source)
    }

    fn run(kind: &str, config: Value, source: Value) -> Result<Value, SearchError> {
        let processors = parse_processors(
            &json!([{ kind: config }]),
            None,
        )?;
        let mut context = ctx(source);
        run_processors(&processors, &mut context, None)?;
        Ok(context.source)
    }

    #[test]
    fn the_documented_processors_transform_the_same_source() {
        let source = json!({
            "message": "hello   world",
            "kind": " BOOK ",
            "n": "42",
            "tags": ["a", "b"],
            "drop_me": 1,
        });
        let source = run("trim", json!({"field": "kind"}), source).expect("trim");
        let source = run("lowercase", json!({"field": "kind"}), source).expect("lower");
        let source = run("uppercase", json!({"field": "kind"}), source).expect("upper");
        let source = run("convert", json!({"field": "n", "type": "integer"}), source).expect("convert");
        let source = run("append", json!({"field": "tags", "value": "c"}), source).expect("append");
        let source = run("join", json!({"field": "tags", "separator": "-"}), source).expect("join");
        let source = run("set", json!({"field": "added", "value": true}), source).expect("set");
        let source = run("rename", json!({"field": "added", "target_field": "renamed"}), source).expect("rename");
        let source = run("remove", json!({"field": "drop_me"}), source).expect("remove");
        let source = run("gsub", json!({"field": "message", "pattern": "\\s+", "replacement": " "}), source).expect("gsub");
        assert_eq!(source["kind"], "BOOK");
        assert_eq!(source["n"], 42);
        assert_eq!(source["tags"], "a-b-c");
        assert_eq!(source["renamed"], true);
        assert!(source.get("drop_me").is_none());
        assert_eq!(source["message"], "hello world");
    }

    #[test]
    fn split_date_json_kv_and_grok_are_real() {
        let source = json!({
            "csvish": "a|b|c",
            "when": "2024-01-02T03:04:05Z",
            "body": "{\"x\":1}",
            "pairs": "a=1&b=2",
            "log": "level=INFO code=200",
        });
        let source = run("split", json!({"field": "csvish", "separator": "|"}), source).expect("split");
        let source = run("date", json!({"field": "when", "formats": ["ISO8601"]}), source).expect("date");
        let source = run("json", json!({"field": "body"}), source).expect("json");
        let source = run("kv", json!({"field": "pairs"}), source).expect("kv");
        let source = run(
            "grok",
            json!({"field": "log", "match": {"log": "%{DATA:level} code=%{INT:code}"}}),
            source,
        )
        .expect("grok");
        assert_eq!(source["csvish"], json!(["a", "b", "c"]));
        assert_eq!(source["when"], "2024-01-02T03:04:05.000Z");
        assert_eq!(source["body"], json!({"x": 1}));
        assert_eq!(source["pairs"], json!({"a": "1", "b": "2"}));
        assert_eq!(source["level"], "level=INFO");
        assert_eq!(source["code"], "200");
    }

    #[test]
    fn an_unknown_processor_and_parameter_are_refused_by_name() {
        let error = parse_processors(&json!([{"nope": {}}]), None).expect_err("refused");
        assert!(error.to_string().contains("nope"), "{error}");
        let error = parse_processors(
            &json!([{"set": {"field": "x", "bogus": 1}}]),
            None,
        )
        .expect_err("refused");
        assert!(error.to_string().contains("bogus"), "{error}");
        let error = parse_processors(&json!([{"geoip": {"field": "ip"}}]), None)
            .expect_err("external");
        assert!(error.to_string().contains("geoip"), "{error}");
    }

    #[test]
    fn on_failure_and_ignore_failure_follow_the_documented_semantics() {
        let processors = parse_processors(
            &json!([
                {"fail": {"message": "boom"}, "tag": "first", "ignore_failure": true},
                {"fail": {"message": "boom"}, "tag": "second", "on_failure": [
                    {"set": {"field": "recovered", "value": true}}
                ]},
            ]),
            None,
        )
        .expect("parses");
        let mut context = ctx(json!({}));
        run_processors(&processors, &mut context, None).expect("handled");
        assert_eq!(context.source["recovered"], true);
    }

    #[test]
    fn a_failure_names_the_processor_tag() {
        let processors = parse_processors(
            &json!([{"fail": {"message": "boom"}, "tag": "my-tag"}]),
            None,
        )
        .expect("parses");
        let error = run_processors(&processors, &mut ctx(json!({})), None).expect_err("fails");
        assert!(error.to_string().contains("my-tag"), "{error}");
    }

    #[test]
    fn an_uncompilable_grok_pattern_names_the_pattern() {
        let error = parse_processors(
            &json!([{"grok": {"field": "m", "match": {"m": "%{NOPE:x}"}}}]),
            None,
        )
        .expect_err("refused");
        assert!(error.to_string().contains("NOPE"), "{error}");
    }

    #[test]
    fn date_index_name_rewrites_the_target_and_drop_stops_the_pipeline() {
        let processors = parse_processors(
            &json!([
                {"date_index_name": {
                    "field": "when",
                    "index_name_prefix": "logs",
                    "date_rounding": "d",
                }},
            ]),
            None,
        )
        .expect("parses");
        let mut context = ctx(json!({"when": "2024-01-02T03:04:05Z"}));
        run_processors(&processors, &mut context, None).expect("runs");
        assert_eq!(context.index_override.as_deref(), Some("logs-2024.01.02"));

        let processors = parse_processors(
            &json!([{"drop": {}}, {"set": {"field": "after", "value": 1}}]),
            None,
        )
        .expect("parses");
        let mut context = ctx(json!({}));
        run_processors(&processors, &mut context, None).expect("runs");
        assert!(context.dropped);
        assert!(context.source.get("after").is_none());
    }

    #[test]
    fn dissect_csv_and_fingerprint_are_deterministic() {
        let source = json!({"line": "a-b-c", "csv": "\"a,b\",c", "f1": "x", "f2": "y"});
        let source = run(
            "dissect",
            json!({"field": "line", "pattern": "%{first}-%{second}-%{third}"}),
            source,
        )
        .expect("dissect");
        let source = run(
            "csv",
            json!({"field": "csv", "target_fields": ["one", "two"], "separator": ",", "quote": "\""}),
            source,
        )
        .expect("csv");
        let source = run(
            "fingerprint",
            json!({"fields": ["f1", "f2"]}),
            source,
        )
        .expect("fingerprint");
        assert_eq!(source["first"], "a");
        assert_eq!(source["one"], "a,b");
        assert_eq!(source["two"], "c");
        assert_eq!(source["fingerprint"].as_str().unwrap().len(), 40);
    }

    #[test]
    fn script_processor_refuses_an_unbounded_construct_at_creation() {
        let error = parse_processors(
            &json!([{"script": {"source": "for (;;) {}"}}]),
            None,
        )
        .expect_err("refused");
        assert_eq!(error.code(), "script_exception");
        assert!(error.to_string().contains("byte ["), "{error}");
    }
}
