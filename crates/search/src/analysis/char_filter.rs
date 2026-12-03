//! Char filters (`T025`, `FR-OS-502`; `contracts/analysis-v1.md` §3.1).
//!
//! A char filter changes the text **before** tokenization. Every output byte is
//! tracked back to the original byte span it came from, so the tokenizer's
//! offsets can always be remapped to the original text (`contracts/analysis-v1.md`
//! §1). When a filter cannot map a span exactly it sets [`FilteredText::approximate`],
//! and the chain marks the affected tokens `offsets_approximate`.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::analysis::token::TokenKind;
use crate::error::SearchError;

/// Text after one char filter, with a per-byte map back to its input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilteredText {
    /// The transformed text.
    pub text: String,
    /// For each output byte, the `(start, end)` byte span of the input that
    /// produced it.
    pub spans: Vec<(u32, u32)>,
    /// Set when a replacement expanded a span and exact remapping was lost.
    pub approximate: bool,
}

impl FilteredText {
    /// Identity: the text is unchanged and every byte maps to itself.
    pub fn identity(input: &str) -> Self {
        let mut builder = Builder::default();
        for (offset, ch) in input.char_indices() {
            let start = offset as u32;
            builder.push(ch, start, start + ch.len_utf8() as u32);
        }
        builder.finish(false)
    }

    /// Remap a token span in this text back to the filter input.
    ///
    /// Returns `None` when the span does not land on tracked bytes; the caller
    /// then marks the token approximate instead of guessing.
    pub fn map_span(&self, start: u32, end: u32) -> Option<(u32, u32)> {
        if start as usize >= self.spans.len() || end == 0 {
            return None;
        }
        let first = self.spans[start as usize];
        let last = self.spans[(end as usize - 1).min(self.spans.len() - 1)];
        Some((first.0, last.1))
    }
}

#[derive(Default)]
struct Builder {
    text: String,
    spans: Vec<(u32, u32)>,
}

impl Builder {
    /// Append one character, attributing each of its output bytes to the input
    /// span that produced it.
    fn push(&mut self, ch: char, start: u32, end: u32) {
        self.text.push(ch);
        for _ in 0..ch.len_utf8() {
            self.spans.push((start, end));
        }
    }

    fn push_str(&mut self, text: &str, start: u32, end: u32) {
        for ch in text.chars() {
            self.push(ch, start, end);
        }
    }

    fn finish(self, approximate: bool) -> FilteredText {
        FilteredText {
            text: self.text,
            spans: self.spans,
            approximate,
        }
    }
}

/// One ordered `a=>b` rule of the `mapping` char filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingRule {
    pub from: String,
    pub to: String,
}

/// An Increment-1 char filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CharFilter {
    /// Remove HTML tags and decode the five named entities.
    HtmlStrip { escaped_tags: Vec<String> },
    /// Ordered literal replacement, longest `from` first.
    Mapping { rules: Vec<MappingRule> },
    /// Regex replacement (`$1` style captures allowed).
    PatternReplace {
        pattern: String,
        replacement: String,
        flags: String,
    },
}

impl CharFilter {
    /// The filter's canonical name, for `_analyze?explain=true`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::HtmlStrip { .. } => "html_strip",
            Self::Mapping { .. } => "mapping",
            Self::PatternReplace { .. } => "pattern_replace",
        }
    }

    /// Parse one char filter declaration.
    pub fn parse(name: &str, params: &Map<String, Value>) -> Result<Self, SearchError> {
        match name {
            "html_strip" => {
                let escaped_tags = match params.get("escaped_tags") {
                    None => Vec::new(),
                    Some(Value::Array(items)) => items
                        .iter()
                        .map(|item| {
                            item.as_str().map(str::to_owned).ok_or_else(|| {
                                invalid("html_strip", "escaped_tags must be strings")
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    Some(other) => {
                        return Err(invalid(
                            "html_strip",
                            format!("escaped_tags must be an array, got {other}"),
                        ))
                    }
                };
                Ok(Self::HtmlStrip { escaped_tags })
            }
            "mapping" => {
                if params.contains_key("mappings_path") {
                    // No `std::fs` on the request path (`contracts/persistence-v1.md`
                    // §5): a path is refused by name rather than read inline.
                    return Err(invalid(
                        "mapping char filter",
                        "mappings_path is not supported; inline `mappings` only",
                    ));
                }
                let mut rules = Vec::new();
                match params.get("mappings") {
                    None => {}
                    Some(Value::Array(items)) => {
                        for item in items {
                            let text = item.as_str().ok_or_else(|| {
                                invalid("mapping char filter", "mappings must be strings")
                            })?;
                            let (from, to) = parse_mapping_rule(text)?;
                            rules.push(MappingRule { from, to });
                        }
                    }
                    Some(other) => {
                        return Err(invalid(
                            "mapping char filter",
                            format!("mappings must be an array, got {other}"),
                        ))
                    }
                }
                // Longest match first, declaration order for equal lengths.
                rules.sort_by(|a, b| b.from.len().cmp(&a.from.len()));
                Ok(Self::Mapping { rules })
            }
            "pattern_replace" => {
                let pattern = params
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("pattern_replace", "pattern is required"))?;
                // Validate the regex at declaration time.
                regex::Regex::new(pattern)
                    .map_err(|e| invalid("pattern_replace", format!("invalid pattern: {e}")))?;
                let replacement = params
                    .get("replacement")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let flags = params
                    .get("flags")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Ok(Self::PatternReplace {
                    pattern: pattern.to_owned(),
                    replacement,
                    flags,
                })
            }
            other => Err(SearchError::UnknownAnalysisComponent {
                kind: "char filter",
                name: other.to_owned(),
            }),
        }
    }

    /// Apply the filter to one input string.
    pub fn apply(&self, input: &str) -> Result<FilteredText, SearchError> {
        match self {
            Self::HtmlStrip { escaped_tags } => Ok(html_strip(input, escaped_tags)),
            Self::Mapping { rules } => Ok(mapping_filter(input, rules)),
            Self::PatternReplace {
                pattern,
                replacement,
                flags,
            } => pattern_replace(input, pattern, replacement, flags),
        }
    }
}

fn parse_mapping_rule(text: &str) -> Result<(String, String), SearchError> {
    let (from, to) = text.split_once("=>").ok_or_else(|| {
        invalid(
            "mapping char filter",
            format!("rule [{text}] is not of the form a=>b"),
        )
    })?;
    if from.is_empty() {
        return Err(invalid("mapping char filter", "a rule has an empty key"));
    }
    Ok((from.to_owned(), to.to_owned()))
}

fn html_strip(input: &str, escaped_tags: &[String]) -> FilteredText {
    const ENTITIES: &[(&str, char)] = &[
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&apos;", '\''),
    ];

    let mut builder = Builder::default();
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &input[index..];
        let ch = rest.chars().next().expect("index is a char boundary");

        if ch == '<' {
            // Drop the tag, unless it is explicitly escaped.
            if let Some(close) = rest.find('>') {
                let tag = &rest[..=close];
                let tag_name = tag
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                if escaped_tags.iter().any(|name| name == tag_name) {
                    builder.push_str(tag, index as u32, (index + close + 1) as u32);
                }
                index += close + 1;
                continue;
            }
        }

        if ch == '&' {
            if let Some((entity, decoded)) = ENTITIES
                .iter()
                .find(|(entity, _)| rest.starts_with(entity))
            {
                builder.push(
                    *decoded,
                    index as u32,
                    (index + entity.len()) as u32,
                );
                index += entity.len();
                continue;
            }
        }

        builder.push(ch, index as u32, (index + ch.len_utf8()) as u32);
        index += ch.len_utf8();
    }
    builder.finish(false)
}

fn mapping_filter(input: &str, rules: &[MappingRule]) -> FilteredText {
    let mut builder = Builder::default();
    let mut index = 0;
    while index < input.len() {
        let rest = &input[index..];
        let matched = rules
            .iter()
            .find(|rule| !rule.from.is_empty() && rest.starts_with(&rule.from));
        if let Some(rule) = matched {
            let end = index + rule.from.len();
            builder.push_str(&rule.to, index as u32, end as u32);
            index = end;
            continue;
        }
        let ch = rest.chars().next().expect("index is a char boundary");
        builder.push(ch, index as u32, (index + ch.len_utf8()) as u32);
        index += ch.len_utf8();
    }
    builder.finish(false)
}

fn pattern_replace(
    input: &str,
    pattern: &str,
    replacement: &str,
    flags: &str,
) -> Result<FilteredText, SearchError> {
    let compiled = regex::RegexBuilder::new(pattern)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .build()
        .map_err(|e| invalid("pattern_replace", format!("invalid pattern: {e}")))?;

    let mut builder = Builder::default();
    let mut last = 0usize;
    let mut approximate = false;
    for captures in compiled.captures_iter(input) {
        let whole = captures.get(0).expect("group 0 always exists");
        for (offset, ch) in input[last..whole.start()].char_indices() {
            let start = (last + offset) as u32;
            builder.push(ch, start, start + ch.len_utf8() as u32);
        }
        let mut expanded = String::new();
        captures.expand(replacement, &mut expanded);
        if expanded.chars().count() != input[whole.start()..whole.end()].chars().count() {
            approximate = true;
        }
        builder.push_str(&expanded, whole.start() as u32, whole.end() as u32);
        last = whole.end();
        if whole.start() == whole.end() && last == input.len() {
            break;
        }
    }
    for (offset, ch) in input[last..].char_indices() {
        let start = (last + offset) as u32;
        builder.push(ch, start, start + ch.len_utf8() as u32);
    }
    Ok(builder.finish(approximate))
}

fn invalid(component: &str, detail: impl Into<String>) -> SearchError {
    SearchError::InvalidAnalysisParameter {
        component: component.to_owned(),
        detail: detail.into(),
    }
}

/// Parse a list of named char filters (`["html_strip", {"mapping": {...}}]`).
pub fn parse_char_filter_list(
    value: &Value,
    named: &BTreeMap<String, CharFilter>,
) -> Result<Vec<CharFilter>, SearchError> {
    let items = value.as_array().ok_or_else(|| {
        invalid("char_filter", "char_filter must be an array of names or objects")
    })?;
    let mut filters = Vec::with_capacity(items.len());
    for item in items {
        filters.push(match item {
            Value::String(name) => named
                .get(name)
                .cloned()
                .ok_or_else(|| SearchError::UnknownAnalysisComponent {
                    kind: "char filter",
                    name: name.clone(),
                })?,
            Value::Object(object) => {
                let (name, params) = object.iter().next().ok_or_else(|| {
                    invalid("char_filter", "an inline char filter must have a name")
                })?;
                let params = params.as_object().ok_or_else(|| {
                    invalid("char_filter", "inline char filter parameters must be an object")
                })?;
                CharFilter::parse(name, params)?
            }
            _ => return Err(invalid("char_filter", "a char filter must be a name or object")),
        });
    }
    Ok(filters)
}

/// Token kinds a char filter can never change.
pub(crate) fn _kind_is_stable(_kind: TokenKind) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    /// T025: `html_strip` removes tags, decodes entities and keeps exact offsets.
    #[test]
    fn html_strip_removes_tags_and_keeps_offsets() {
        let filter = CharFilter::parse("html_strip", &params(json!({}))).unwrap();
        let filtered = filter.apply("<b>Tom</b> &amp; Jerry").unwrap();
        assert_eq!(filtered.text, "Tom & Jerry");

        let tom = filtered.text.find("Tom").unwrap() as u32;
        let (start, end) = filtered.map_span(tom, tom + 3).unwrap();
        assert_eq!(&"<b>Tom</b> &amp; Jerry"[start as usize..end as usize], "Tom");

        let amp = filtered.text.find('&').unwrap() as u32;
        let (start, end) = filtered.map_span(amp, amp + 1).unwrap();
        assert_eq!(&"<b>Tom</b> &amp; Jerry"[start as usize..end as usize], "&amp;");
        assert!(!filtered.approximate);
    }

    /// T025: `mapping` applies ordered rules and prefers the longest match.
    #[test]
    fn mapping_filter_is_ordered_and_longest_first() {
        let filter = CharFilter::parse(
            "mapping",
            &params(json!({"mappings": ["ph=>f", ":)=>🙂", "&=>and"]})),
        ).unwrap();
        let filtered = filter.apply("phone & :)").unwrap();
        assert_eq!(filtered.text, "fone and 🙂");
        assert!(!filtered.approximate);
    }

    /// T025: `pattern_replace` expands captures and flags approximation.
    #[test]
    fn pattern_replace_maps_expanded_spans() {
        let filter = CharFilter::parse(
            "pattern_replace",
            &params(json!({"pattern": "([0-9]+)", "replacement": "num-$1"})),
        ).unwrap();
        let filtered = filter.apply("a 42 b").unwrap();
        assert_eq!(filtered.text, "a num-42 b");
        assert!(filtered.approximate);
        let start = filtered.text.find("num-42").unwrap() as u32;
        let (start, end) = filtered.map_span(start, start + 6).unwrap();
        assert_eq!(&"a 42 b"[start as usize..end as usize], "42");
    }

    #[test]
    fn unknown_char_filter_is_refused_by_name() {
        let error = CharFilter::parse("nope", &Map::new()).unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnknownAnalysisComponent { kind: "char filter", ref name } if name == "nope"
        ));
    }

    #[test]
    fn mappings_path_is_refused_without_reading_a_file() {
        let error = CharFilter::parse(
            "mapping",
            &params(json!({"mappings_path": "/etc/passwd"})),
        )
        .unwrap_err();
        assert!(error.to_string().contains("mappings_path"), "{error}");
    }
}
