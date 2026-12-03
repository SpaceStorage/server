//! Tokenizers (`T026`, `FR-OS-503`; `contracts/analysis-v1.md` §3.2).
//!
//! Offsets produced here are byte offsets into the tokenizer input; the chain
//! remaps them to the original text after the char filters
//! (`contracts/analysis-v1.md` §1).

use serde_json::{Map, Value};
use unicode_segmentation::UnicodeSegmentation;

use crate::analysis::token::{Token, TokenKind};
use crate::error::SearchError;

/// The `standard` tokenizer's default ceiling, in Unicode code points.
pub const DEFAULT_MAX_TOKEN_LENGTH: usize = 255;

/// An Increment-1 tokenizer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenizerKind {
    /// UAX #29 word boundaries (`unicode-segmentation`).
    Standard,
    /// Split on Unicode whitespace.
    Whitespace,
    /// One token: the whole input.
    Keyword,
    /// Runs of Unicode letters.
    Letter,
    /// Regex split, or capture of `group` when supplied.
    Pattern {
        pattern: String,
        flags: String,
        group: Option<usize>,
    },
}

/// A tokenizer plus its `max_token_length`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokenizer {
    pub kind: TokenizerKind,
    pub max_token_length: usize,
}

impl Tokenizer {
    /// The tokenizer's canonical name, for `_analyze?explain=true`.
    pub fn name(&self) -> &'static str {
        match self.kind {
            TokenizerKind::Standard => "standard",
            TokenizerKind::Whitespace => "whitespace",
            TokenizerKind::Keyword => "keyword",
            TokenizerKind::Letter => "letter",
            TokenizerKind::Pattern { .. } => "pattern",
        }
    }

    /// A tokenizer with the default ceiling.
    pub fn new(kind: TokenizerKind) -> Self {
        Self {
            kind,
            max_token_length: DEFAULT_MAX_TOKEN_LENGTH,
        }
    }

    /// Parse a named tokenizer declaration.
    pub fn parse(name: &str, params: &Map<String, Value>) -> Result<Self, SearchError> {
        let max_token_length = match params.get("max_token_length") {
            None => DEFAULT_MAX_TOKEN_LENGTH,
            Some(value) => value
                .as_u64()
                .filter(|value| *value > 0)
                .map(|value| value as usize)
                .ok_or_else(|| {
                    invalid(
                        "tokenizer",
                        format!("max_token_length must be a positive integer, got {value}"),
                    )
                })?,
        };
        let kind = match name {
            "standard" => TokenizerKind::Standard,
            "whitespace" => TokenizerKind::Whitespace,
            "keyword" => TokenizerKind::Keyword,
            "letter" => TokenizerKind::Letter,
            "pattern" => {
                let pattern = params
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("pattern tokenizer", "pattern is required"))?;
                regex::Regex::new(pattern).map_err(|e| {
                    invalid("pattern tokenizer", format!("invalid pattern: {e}"))
                })?;
                let flags = params
                    .get("flags")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let group = match params.get("group") {
                    None => None,
                    Some(value) => Some(
                        value
                            .as_u64()
                            .map(|value| value as usize)
                            .ok_or_else(|| {
                                invalid("pattern tokenizer", "group must be an integer")
                            })?,
                    ),
                };
                TokenizerKind::Pattern {
                    pattern: pattern.to_owned(),
                    flags,
                    group,
                }
            }
            other => {
                return Err(SearchError::UnknownAnalysisComponent {
                    kind: "tokenizer",
                    name: other.to_owned(),
                })
            }
        };
        Ok(Self {
            kind,
            max_token_length,
        })
    }

    /// Tokenize one input string.
    pub fn tokenize(&self, text: &str) -> Result<Vec<Token>, SearchError> {
        let raw: Vec<(usize, usize, &str)> = match &self.kind {
            TokenizerKind::Standard => text
                .unicode_word_indices()
                .map(|(start, word)| (start, start + word.len(), word))
                .collect(),
            TokenizerKind::Whitespace => split_whitespace(text),
            TokenizerKind::Keyword => {
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![(0, text.len(), text)]
                }
            }
            TokenizerKind::Letter => letter_runs(text),
            TokenizerKind::Pattern {
                pattern,
                flags,
                group,
            } => pattern_tokens(text, pattern, flags, *group)?,
        };

        let mut tokens = Vec::new();
        let mut position = 0u32;
        for (start, _end, piece) in raw {
            for (chunk_start, chunk_end) in chunks(start, piece, self.max_token_length) {
                tokens.push(Token::new(
                    &text[chunk_start..chunk_end],
                    position,
                    chunk_start as u32,
                    chunk_end as u32,
                    TokenKind::classify(&text[chunk_start..chunk_end]),
                ));
                position += 1;
            }
        }
        Ok(tokens)
    }
}

/// Split the last-chunk metric: at most `max` code points per token.
fn chunks(start: usize, piece: &str, max: usize) -> Vec<(usize, usize)> {
    if piece.chars().count() <= max {
        return vec![(start, start + piece.len())];
    }
    let mut out = Vec::new();
    let mut chunk_start = start;
    let mut count = 0;
    for (offset, _) in piece.char_indices() {
        if count == max {
            out.push((chunk_start, start + offset));
            chunk_start = start + offset;
            count = 0;
        }
        count += 1;
    }
    out.push((chunk_start, start + piece.len()));
    out
}

fn split_whitespace(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (offset, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = start.take() {
                out.push((start, offset, &text[start..offset]));
            }
        } else if start.is_none() {
            start = Some(offset);
        }
    }
    if let Some(start) = start {
        out.push((start, text.len(), &text[start..]));
    }
    out
}

fn letter_runs(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (offset, ch) in text.char_indices() {
        if ch.is_alphabetic() {
            if start.is_none() {
                start = Some(offset);
            }
        } else if let Some(start) = start.take() {
            out.push((start, offset, &text[start..offset]));
        }
    }
    if let Some(start) = start {
        out.push((start, text.len(), &text[start..]));
    }
    out
}

fn pattern_tokens<'a>(
    text: &'a str,
    pattern: &str,
    flags: &str,
    group: Option<usize>,
) -> Result<Vec<(usize, usize, &'a str)>, SearchError> {
    let compiled = regex::RegexBuilder::new(pattern)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .build()
        .map_err(|e| invalid("pattern tokenizer", format!("invalid pattern: {e}")))?;

    let mut out = Vec::new();
    if let Some(group) = group {
        for captures in compiled.captures_iter(text) {
            if let Some(span) = captures.get(group) {
                if span.start() != span.end() {
                    out.push((span.start(), span.end(), &text[span.start()..span.end()]));
                }
            }
        }
        return Ok(out);
    }

    let mut last = 0usize;
    for matched in compiled.find_iter(text) {
        if matched.start() > last {
            out.push((last, matched.start(), &text[last..matched.start()]));
        }
        last = matched.end();
        if matched.start() == matched.end() && last == text.len() {
            break;
        }
    }
    if last < text.len() {
        out.push((last, text.len(), &text[last..]));
    }
    Ok(out)
}

fn invalid(component: &str, detail: impl Into<String>) -> SearchError {
    SearchError::InvalidAnalysisParameter {
        component: component.to_owned(),
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(name: &str, value: Value) -> Tokenizer {
        let params = value.as_object().cloned().unwrap_or_default();
        Tokenizer::parse(name, &params).unwrap()
    }

    fn terms(tokens: &[Token]) -> Vec<&str> {
        tokens.iter().map(|token| token.term.as_str()).collect()
    }

    /// T026: `standard` keeps numbers and reports byte offsets.
    #[test]
    fn standard_tokenizer_splits_words_and_numbers() {
        let tokens = parse("standard", json!({})).tokenize("Quick 42 foxes").unwrap();
        assert_eq!(terms(&tokens), ["Quick", "42", "foxes"]);
        assert_eq!(tokens[1].start_offset, 6);
        assert_eq!(tokens[1].end_offset, 8);
        assert_eq!(tokens[1].kind, TokenKind::Number);
        assert_eq!(tokens[2].position, 2);
    }

    /// T026: `whitespace`, `keyword` and `letter`.
    #[test]
    fn alternate_tokenizers_split_as_declared() {
        let whitespace = parse("whitespace", json!({}))
            .tokenize("a\tb  c")
            .unwrap();
        assert_eq!(terms(&whitespace), ["a", "b", "c"]);

        let keyword = parse("keyword", json!({}))
            .tokenize("Hello World")
            .unwrap();
        assert_eq!(terms(&keyword), ["Hello World"]);
        assert_eq!(keyword[0].span(), (0, 11));

        let letter = parse("letter", json!({}))
            .tokenize("ab-12 cd")
            .unwrap();
        assert_eq!(terms(&letter), ["ab", "cd"]);
    }

    /// T026: `pattern` splits on the delimiter or captures a group.
    #[test]
    fn pattern_tokenizer_splits_and_captures() {
        let split = parse("pattern", json!({"pattern": "\\W+"}))
            .tokenize("a, b; c")
            .unwrap();
        assert_eq!(terms(&split), ["a", "b", "c"]);

        let capture = parse(
            "pattern",
            json!({"pattern": "([a-z]+)=([0-9]+)", "group": 2}),
        )
        .tokenize("x=1 y=22")
        .unwrap();
        assert_eq!(terms(&capture), ["1", "22"]);
        assert_eq!(capture[1].start_offset, 6);
    }

    /// T026: `max_token_length` chunks a long token without changing its text.
    #[test]
    fn max_token_length_chunks_long_tokens() {
        let tokenizer = parse("keyword", json!({"max_token_length": 3}));
        let tokens = tokenizer.tokenize("abcdefg").unwrap();
        assert_eq!(terms(&tokens), ["abc", "def", "g"]);
        assert_eq!(tokens[1].span(), (3, 6));
    }

    #[test]
    fn unknown_tokenizer_is_refused_by_name() {
        let error = Tokenizer::parse("ngram", &Map::new()).unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnknownAnalysisComponent { kind: "tokenizer", ref name } if name == "ngram"
        ));
    }
}
