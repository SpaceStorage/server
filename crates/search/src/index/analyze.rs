//! `_analyze` over one index or the cluster defaults (`T079`,
//! `FR-OS-508`/`FR-OS-510`; `contracts/analysis-v1.md` §5).
//!
//! Resolution order: `normalizer` (a keyword-level chain), then `analyzer`,
//! then the named `field`'s search analyzer, then `tokenizer`/`char_filter`/
//! `filter` as an inline chain, then the default `standard` analyzer. `field`
//! still has to exist when `analyzer` is supplied, and `analyzer` wins for the
//! request. An unknown analyzer, component, field or attribute is refused by
//! name rather than returning an empty token list.

use serde_json::{json, Map, Value};

use crate::analysis::chain::{AnalysisChain, AnalysisTrace};
use crate::analysis::char_filter::CharFilter;
use crate::analysis::registry::AnalyzerRegistry;
use crate::analysis::token::Token;
use crate::analysis::token_filter::TokenFilter;
use crate::analysis::tokenizer::Tokenizer;
use crate::error::SearchError;

use super::IndexEngine;

/// The attributes a caller may request with `attributes`.
const ATTRIBUTES: [&str; 3] = ["positionLength", "keyword", "bytes"];

impl IndexEngine {
    /// `POST /_analyze` (cluster defaults) and `POST /{index}/_analyze`.
    pub fn analyze(&self, index: Option<&str>, body: &Value) -> Result<Value, SearchError> {
        let (metadata, registry) = match index {
            Some(index) => {
                let handle = self.index(index)?;
                let metadata = handle.metadata();
                let registry = metadata.analysis.clone();
                (Some(metadata), registry)
            }
            None => (None, self.registry.clone()),
        };

        let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: "the _analyze body must be an object".into(),
        })?;

        let texts = texts(object.get("text"))?;
        let attributes = requested_attributes(object.get("attributes"))?;

        let normalizer = object.get("normalizer").and_then(Value::as_str);
        let analyzer = object.get("analyzer").and_then(Value::as_str);
        if normalizer.is_some() && analyzer.is_some() {
            return Err(SearchError::InvalidAnalysisParameter {
                component: "normalizer".into(),
                detail: "supply either `analyzer` or `normalizer`, not both".into(),
            });
        }

        let field = object.get("field").and_then(Value::as_str);
        let field_mapper = match (metadata.as_ref(), field) {
            (Some(metadata), Some(field)) => {
                let mapper = metadata.mapping.get(field).ok_or_else(|| {
                    SearchError::IllegalArgument {
                        reason: format!(
                            "field [{field}] is not mapped in index [{}]",
                            metadata.name
                        ),
                    }
                })?;
                if analyzer.is_some() && mapper.field_type != crate::mapping::FieldTypeId::Text {
                    return Err(SearchError::InvalidAnalysisParameter {
                        component: "analyzer".into(),
                        detail: format!(
                            "field [{field}] is [{}] and does not take a text analyzer",
                            mapper.declared_name()
                        ),
                    });
                }
                Some(mapper)
            }
            (None, Some(field)) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "field [{field}] needs an index: call POST /{{index}}/_analyze"
                    ),
                })
            }
            _ => None,
        };

        let (chain, is_normalizer) = if let Some(normalizer) = normalizer {
            (registry.normalizer_chain_for(normalizer)?, true)
        } else if let Some(analyzer) = analyzer {
            (registry.chain_for(analyzer)?, false)
        } else if let Some(mapper) = field_mapper {
            if let Some(normalizer) = mapper.normalizer.as_deref() {
                (registry.normalizer_chain_for(normalizer)?, true)
            } else {
                let name = mapper
                    .search_analyzer
                    .as_deref()
                    .or(mapper.analyzer.as_deref())
                    .unwrap_or(if mapper.field_type == crate::mapping::FieldTypeId::Text {
                        "standard"
                    } else {
                        "keyword"
                    });
                (registry.chain_for(name)?, false)
            }
        } else {
            (inline_chain(&registry, object)?, false)
        };

        let mut combined: Option<AnalysisTrace> = None;
        for text in &texts {
            let trace = if is_normalizer {
                let tokens = chain.normalize(text)?;
                AnalysisTrace {
                    char_filters: Vec::new(),
                    tokenizer: ("keyword", tokens.clone()),
                    token_filters: Vec::new(),
                    tokens,
                }
            } else {
                chain.analyze_traced(text)?
            };
            combined = Some(match combined {
                None => trace,
                Some(mut previous) => {
                    let shift = previous
                        .tokens
                        .last()
                        .map_or(0, |token| token.position.saturating_add(1));
                    previous.tokens.extend(trace.tokens.iter().cloned().map(|mut token| {
                        token.position = token.position.saturating_add(shift);
                        token
                    }));
                    previous
                }
            });
        }
        let trace = combined.unwrap_or(AnalysisTrace {
            char_filters: Vec::new(),
            tokenizer: (if is_normalizer { "keyword" } else { chain.tokenizer.name() }, Vec::new()),
            token_filters: Vec::new(),
            tokens: Vec::new(),
        });

        let tokens: Vec<Value> = trace
            .tokens
            .iter()
            .map(|token| token_json(token, &attributes))
            .collect();
        let mut response = Map::new();
        response.insert("tokens".into(), Value::Array(tokens));
        if object.get("explain").and_then(Value::as_bool).unwrap_or(false) {
            response.insert("detail".into(), detail_json(&trace, &attributes));
        }
        Ok(Value::Object(response))
    }
}

fn texts(value: Option<&Value>) -> Result<Vec<String>, SearchError> {
    match value {
        Some(Value::String(text)) => Ok(vec![text.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    SearchError::IllegalArgument {
                        reason: "text array entries must be strings".into(),
                    }
                })
            })
            .collect(),
        Some(other) => Err(SearchError::IllegalArgument {
            reason: format!("text must be a string or an array of strings, got {other}"),
        }),
        None => Err(SearchError::IllegalArgument {
            reason: "the _analyze body requires `text`".into(),
        }),
    }
}

fn requested_attributes(value: Option<&Value>) -> Result<Vec<&'static str>, SearchError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let items = value.as_array().ok_or_else(|| SearchError::InvalidAnalysisParameter {
        component: "attributes".into(),
        detail: "attributes must be an array of names".into(),
    })?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item.as_str().ok_or_else(|| SearchError::InvalidAnalysisParameter {
            component: "attributes".into(),
            detail: "attributes must be an array of names".into(),
        })?;
        let canonical = ATTRIBUTES
            .iter()
            .find(|known| **known == name)
            .copied()
            .ok_or_else(|| SearchError::InvalidAnalysisParameter {
                component: "attributes".into(),
                detail: format!("unknown attribute [{name}]"),
            })?;
        out.push(canonical);
    }
    Ok(out)
}

fn inline_chain(
    registry: &AnalyzerRegistry,
    object: &Map<String, Value>,
) -> Result<AnalysisChain, SearchError> {
    // No `analyzer`/`field`/`normalizer` and no inline components: the request
    // uses the built-in `standard` analyzer (standard tokenizer + lowercase),
    // not a bare tokenizer (`contracts/analysis-v1.md` §3.4/§5).
    if !object.contains_key("tokenizer")
        && !object.contains_key("char_filter")
        && !object.contains_key("filter")
    {
        return registry.chain_for("standard");
    }
    let tokenizer = match object.get("tokenizer") {
        None => Tokenizer::parse("standard", &Map::new())?,
        Some(Value::String(name)) => registry.resolve_tokenizer(name)?,
        Some(Value::Object(declaration)) => {
            let (name, params) = declaration.iter().next().ok_or_else(|| {
                SearchError::InvalidAnalysisParameter {
                    component: "tokenizer".into(),
                    detail: "an inline tokenizer needs a name".into(),
                }
            })?;
            let params = params.as_object().ok_or_else(|| {
                SearchError::InvalidAnalysisParameter {
                    component: "tokenizer".into(),
                    detail: "inline tokenizer parameters must be an object".into(),
                }
            })?;
            Tokenizer::parse(name, params)?
        }
        Some(other) => {
            return Err(SearchError::InvalidAnalysisParameter {
                component: "tokenizer".into(),
                detail: format!("tokenizer must be a name or object, got {other}"),
            })
        }
    };

    let mut char_filters = Vec::new();
    if let Some(value) = object.get("char_filter") {
        let items = value.as_array().ok_or_else(|| SearchError::InvalidAnalysisParameter {
            component: "char_filter".into(),
            detail: "char_filter must be an array".into(),
        })?;
        for item in items {
            char_filters.push(match item {
                Value::String(name) => registry.resolve_char_filter(name)?,
                Value::Object(declaration) => {
                    let (name, params) = declaration.iter().next().ok_or_else(|| {
                        SearchError::InvalidAnalysisParameter {
                            component: "char_filter".into(),
                            detail: "an inline char filter needs a name".into(),
                        }
                    })?;
                    let params = params.as_object().ok_or_else(|| {
                        SearchError::InvalidAnalysisParameter {
                            component: "char_filter".into(),
                            detail: "inline char filter parameters must be an object".into(),
                        }
                    })?;
                    CharFilter::parse(name, params)?
                }
                _ => {
                    return Err(SearchError::InvalidAnalysisParameter {
                        component: "char_filter".into(),
                        detail: "a char filter must be a name or object".into(),
                    })
                }
            });
        }
    }

    let mut token_filters = Vec::new();
    if let Some(value) = object.get("filter") {
        let items = value.as_array().ok_or_else(|| SearchError::InvalidAnalysisParameter {
            component: "filter".into(),
            detail: "filter must be an array".into(),
        })?;
        for item in items {
            token_filters.push(match item {
                Value::String(name) => registry.resolve_filter(name)?,
                Value::Object(declaration) => {
                    let (name, params) = declaration.iter().next().ok_or_else(|| {
                        SearchError::InvalidAnalysisParameter {
                            component: "filter".into(),
                            detail: "an inline filter needs a name".into(),
                        }
                    })?;
                    let params = params.as_object().ok_or_else(|| {
                        SearchError::InvalidAnalysisParameter {
                            component: "filter".into(),
                            detail: "inline filter parameters must be an object".into(),
                        }
                    })?;
                    TokenFilter::parse(name, params)?
                }
                _ => {
                    return Err(SearchError::InvalidAnalysisParameter {
                        component: "filter".into(),
                        detail: "a filter must be a name or object".into(),
                    })
                }
            });
        }
    }

    Ok(AnalysisChain::new(char_filters, tokenizer, token_filters))
}

fn token_json(token: &Token, attributes: &[&str]) -> Value {
    let mut object = Map::new();
    object.insert("token".into(), Value::String(token.term.clone()));
    object.insert("start_offset".into(), json!(token.start_offset));
    object.insert("end_offset".into(), json!(token.end_offset));
    object.insert("type".into(), Value::String(token.kind.as_str().to_owned()));
    object.insert("position".into(), json!(token.position));
    for attribute in attributes {
        match *attribute {
            "positionLength" => {
                object.insert("positionLength".into(), json!(token.position_length));
            }
            "keyword" => {
                object.insert("keyword".into(), json!(token.keyword));
            }
            "bytes" => {
                object.insert(
                    "bytes".into(),
                    Value::String(base64(token.term.as_bytes())),
                );
            }
            _ => {}
        }
    }
    Value::Object(object)
}

fn detail_json(trace: &AnalysisTrace, attributes: &[&str]) -> Value {
    let custom_analyzer = !trace.char_filters.is_empty()
        || trace.tokenizer.0 != "standard"
        || !trace.token_filters.is_empty();
    json!({
        "custom_analyzer": custom_analyzer,
        "charfilters": trace
            .char_filters
            .iter()
            .map(|(name, text)| json!({"name": name, "filtered_text": text}))
            .collect::<Vec<_>>(),
        "tokenizer": {
            "name": trace.tokenizer.0,
            "tokens": trace.tokenizer.1.iter().map(|token| token_json(token, attributes)).collect::<Vec<_>>(),
        },
        "tokenfilters": trace
            .token_filters
            .iter()
            .map(|(name, tokens)| json!({
                "name": name,
                "tokens": tokens.iter().map(|token| token_json(token, attributes)).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
    })
}

/// Standard base64, so `attributes: ["bytes"]` matches the documented form.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[(first >> 2) as usize] as char);
        out.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
