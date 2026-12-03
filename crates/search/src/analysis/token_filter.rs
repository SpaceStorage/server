//! Token filters (`T027`, `FR-OS-504`; `contracts/analysis-v1.md` §3.3).
//!
//! A filter may change a token's term, drop it (leaving a position gap) or emit
//! an expansion at the same position. Positions are absolute once the tokenizer
//! has run; a filter that drops a token raises the next surviving token's
//! `position_increment` instead of renumbering (`contracts/analysis-v1.md` §2/§7).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::analysis::token::Token;
use crate::error::SearchError;

/// The language of a `lowercase`/`uppercase` filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseLanguage {
    #[default]
    Default,
    Turkish,
    Irish,
}

impl CaseLanguage {
    fn parse(value: Option<&Value>, component: &str) -> Result<Self, SearchError> {
        match value.and_then(Value::as_str) {
            None | Some("") => Ok(Self::Default),
            Some("turkish") => Ok(Self::Turkish),
            Some("irish") => Ok(Self::Irish),
            Some(other) => Err(invalid(
                component,
                format!("unknown language [{other}]"),
            )),
        }
    }
}

/// An Increment-2 token filter (`contracts/analysis-v1.md` §3.3/§4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenFilter {
    Lowercase { language: CaseLanguage },
    Uppercase { language: CaseLanguage },
    Asciifolding { preserve_original: bool },
    Stop {
        stopwords: BTreeSet<String>,
        ignore_case: bool,
    },
    Trim,
    Length { min: usize, max: usize },
    Truncate { length: usize },
    Unique { only_on_same_position: bool },
    /// `porter_stem`, `stemmer` or `snowball`. The six documented languages
    /// (`english`, `french`, `german`, `spanish`, `italian`, `russian`) are
    /// served; any other language is refused by name (`T246`; `FR-OS-505`).
    Stemmer {
        name: &'static str,
        language: Option<crate::analysis::stem::Language>,
    },
    /// `keyword_marker`: marks matching terms so a later `stemmer` skips them.
    KeywordMarker {
        keywords: BTreeSet<String>,
        ignore_case: bool,
    },
    /// `ngram`: every character n-gram of a term at the same position.
    Ngram {
        min_gram: usize,
        max_gram: usize,
        token_chars: Vec<NgramChar>,
    },
    /// `edge_ngram`: the prefixes of a term at the same position.
    EdgeNgram { min_gram: usize, max_gram: usize },
    /// `shingle`: overlapping word n-grams with `position_length`.
    Shingle {
        min: usize,
        max: usize,
        output_unigrams: bool,
        separator: String,
    },
    /// `word_delimiter_graph`: split a term on delimiters, case and number
    /// transitions, emitting every part at the same position.
    WordDelimiterGraph {
        generate_word_parts: bool,
        generate_number_parts: bool,
        catenate_words: bool,
        catenate_numbers: bool,
        catenate_all: bool,
        split_on_case_change: bool,
        split_on_numerics: bool,
        preserve_original: bool,
        protected_words: BTreeSet<String>,
    },
    /// `synonym`/`synonym_graph`: multi-word expansions with `position_length`.
    SynonymGraph {
        rules: Vec<SynonymRule>,
        ignore_case: bool,
    },
}

/// A `token_chars` class accepted by `ngram`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NgramChar {
    Letter,
    Digit,
    Whitespace,
    Punctuation,
    Symbol,
}

impl NgramChar {
    fn parse(text: &str) -> Result<Self, SearchError> {
        match text {
            "letter" => Ok(Self::Letter),
            "digit" => Ok(Self::Digit),
            "whitespace" => Ok(Self::Whitespace),
            "punctuation" => Ok(Self::Punctuation),
            "symbol" => Ok(Self::Symbol),
            other => Err(invalid(
                "ngram",
                format!("unknown token_chars class [{other}]"),
            )),
        }
    }

    fn accepts(self, ch: char) -> bool {
        match self {
            Self::Letter => ch.is_alphabetic(),
            Self::Digit => ch.is_numeric(),
            Self::Whitespace => ch.is_whitespace(),
            Self::Punctuation => ch.is_ascii_punctuation() && !symbol_char(ch),
            Self::Symbol => symbol_char(ch),
        }
    }
}

fn symbol_char(ch: char) -> bool {
    ch.is_ascii_punctuation() && !matches!(ch, '.' | ',' | '!' | '?' | ';' | ':' | '\'' | '"' | '-' | '(' | ')' | '[' | ']' | '{' | '}')
}

/// One `left => right` synonym rule; every side is a whitespace-separated phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynonymRule {
    pub left: Vec<String>,
    pub right: Vec<Vec<String>>,
}

impl SynonymRule {
    /// Parse the documented `"a, b => c, d"` rule grammar.
    ///
    /// The input side is a comma list of equivalent phrases (each may be
    /// multi-word); the output side is a comma list of alternatives. One input
    /// rule therefore yields one [`SynonymRule`] per input phrase.
    pub fn parse(text: &str, ignore_case: bool) -> Result<Vec<Self>, SearchError> {
        let (left, right) = text
            .split_once("=>")
            .map(|(left, right)| (left.trim(), right.trim()))
            .ok_or_else(|| invalid("synonym", format!("rule [{text}] has no `=>`")))?;
        let phrase = |side: &str| -> Vec<Vec<String>> {
            side.split(',')
                .map(|part| {
                    part.split_whitespace()
                        .map(|word| normalize_term(word, ignore_case))
                        .filter(|word| !word.is_empty())
                        .collect::<Vec<_>>()
                })
                .filter(|words| !words.is_empty())
                .collect()
        };
        let left = phrase(left);
        let right = phrase(right);
        if left.is_empty() {
            return Err(invalid(
                "synonym",
                format!("rule [{text}] has no input phrase"),
            ));
        }
        if right.is_empty() {
            return Err(invalid("synonym", format!("rule [{text}] has no output")));
        }
        Ok(left
            .into_iter()
            .map(|left| Self {
                left,
                right: right.clone(),
            })
            .collect())
    }
}

fn normalize_term(term: &str, ignore_case: bool) -> String {
    if ignore_case {
        term.to_lowercase()
    } else {
        term.to_owned()
    }
}

impl TokenFilter {
    /// Parse one named token filter declaration.
    pub fn parse(name: &str, params: &Map<String, Value>) -> Result<Self, SearchError> {
        match name {
            "lowercase" => Ok(Self::Lowercase {
                language: CaseLanguage::parse(params.get("language"), "lowercase")?,
            }),
            "uppercase" => Ok(Self::Uppercase {
                language: CaseLanguage::parse(params.get("language"), "uppercase")?,
            }),
            "asciifolding" => Ok(Self::Asciifolding {
                preserve_original: params
                    .get("preserve_original")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }),
            "stop" => {
                let ignore_case = params
                    .get("ignore_case")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut stopwords = BTreeSet::new();
                match params.get("stopwords") {
                    None => stopwords.extend(default_stopwords()),
                    Some(Value::Array(items)) => {
                        for item in items {
                            let word = item.as_str().ok_or_else(|| {
                                invalid("stop", "stopwords must be strings")
                            })?;
                            stopwords.insert(word.to_owned());
                        }
                    }
                    Some(Value::String(list)) => {
                        stopwords.extend(
                            list.split(',').map(|word| word.trim().to_owned()).filter(|w| !w.is_empty()),
                        );
                    }
                    Some(other) => {
                        return Err(invalid(
                            "stop",
                            format!("stopwords must be an array or string, got {other}"),
                        ))
                    }
                }
                Ok(Self::Stop {
                    stopwords,
                    ignore_case,
                })
            }
            "trim" => Ok(Self::Trim),
            "length" => {
                let min = integer(params.get("min"), "length", "min")?.unwrap_or(0);
                let max = integer(params.get("max"), "length", "max")?.unwrap_or(usize::MAX);
                if min > max {
                    return Err(invalid(
                        "length",
                        format!("min [{min}] is greater than max [{max}]"),
                    ));
                }
                Ok(Self::Length { min, max })
            }
            "truncate" => {
                let length = integer(params.get("length"), "truncate", "length")?
                    .ok_or_else(|| invalid("truncate", "length is required"))?;
                Ok(Self::Truncate { length })
            }
            "unique" => Ok(Self::Unique {
                only_on_same_position: params
                    .get("only_on_same_position")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }),
            "porter_stem" => Ok(Self::Stemmer {
                name: "porter_stem",
                language: Some(crate::analysis::stem::Language::English),
            }),
            "stemmer" | "snowball" => {
                let language = params
                    .get("language")
                    .and_then(Value::as_str)
                    .unwrap_or("english");
                let language =
                    crate::analysis::stem::Language::parse(language).ok_or_else(|| {
                        invalid(
                            name,
                            format!(
                                "language [{language}] is not served; this build implements the \
                                 documented stemmer sets for [{}]",
                                crate::analysis::stem::LANGUAGES.join(", ")
                            ),
                        )
                    })?;
                Ok(Self::Stemmer {
                    name: if name == "stemmer" { "stemmer" } else { "snowball" },
                    language: Some(language),
                })
            }
            "keyword_marker" => {
                let ignore_case = params
                    .get("ignore_case")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(Self::KeywordMarker {
                    keywords: string_set(params.get("keywords"), "keyword_marker")?,
                    ignore_case,
                })
            }
            "ngram" => {
                let min_gram = integer(params.get("min_gram"), "ngram", "min_gram")?
                    .unwrap_or(1);
                let max_gram = integer(params.get("max_gram"), "ngram", "max_gram")?
                    .unwrap_or(2);
                check_gram_range("ngram", min_gram, max_gram)?;
                let mut token_chars = Vec::new();
                if let Some(value) = params.get("token_chars") {
                    let items = value
                        .as_array()
                        .ok_or_else(|| invalid("ngram", "token_chars must be an array"))?;
                    for item in items {
                        let text = item.as_str().ok_or_else(|| {
                            invalid("ngram", "token_chars entries must be strings")
                        })?;
                        token_chars.push(NgramChar::parse(text)?);
                    }
                }
                Ok(Self::Ngram {
                    min_gram,
                    max_gram,
                    token_chars,
                })
            }
            "edge_ngram" => {
                let min_gram = integer(params.get("min_gram"), "edge_ngram", "min_gram")?
                    .unwrap_or(1);
                let max_gram = integer(params.get("max_gram"), "edge_ngram", "max_gram")?
                    .unwrap_or(2);
                check_gram_range("edge_ngram", min_gram, max_gram)?;
                Ok(Self::EdgeNgram { min_gram, max_gram })
            }
            "shingle" => {
                let min = integer(params.get("min_shingle_size"), "shingle", "min_shingle_size")?
                    .unwrap_or(2);
                let max = integer(params.get("max_shingle_size"), "shingle", "max_shingle_size")?
                    .unwrap_or(min);
                if min < 2 || max < min {
                    return Err(invalid(
                        "shingle",
                        format!("shingle sizes must satisfy 2 <= min <= max, got [{min}, {max}]"),
                    ));
                }
                Ok(Self::Shingle {
                    min,
                    max,
                    output_unigrams: params
                        .get("output_unigrams")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    separator: params
                        .get("token_separator")
                        .and_then(Value::as_str)
                        .unwrap_or(" ")
                        .to_owned(),
                })
            }
            "word_delimiter" | "word_delimiter_graph" => {
                let flag = |param: &str, default: bool| {
                    params.get(param).and_then(Value::as_bool).unwrap_or(default)
                };
                Ok(Self::WordDelimiterGraph {
                    generate_word_parts: flag("generate_word_parts", true),
                    generate_number_parts: flag("generate_number_parts", true),
                    catenate_words: flag("catenate_words", false),
                    catenate_numbers: flag("catenate_numbers", false),
                    catenate_all: flag("catenate_all", false),
                    split_on_case_change: flag("split_on_case_change", true),
                    split_on_numerics: flag("split_on_numerics", true),
                    preserve_original: flag("preserve_original", false),
                    protected_words: string_set(params.get("protected_words"), "word_delimiter")?,
                })
            }
            "synonym" | "synonym_graph" => {
                let ignore_case = params
                    .get("ignore_case")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let rules = match params.get("synonyms") {
                    Some(Value::Array(items)) => {
                        let mut rules = Vec::with_capacity(items.len());
                        for item in items {
                            let text = item.as_str().ok_or_else(|| {
                                invalid(name, "synonyms entries must be strings")
                            })?;
                            rules.extend(SynonymRule::parse(text, ignore_case)?);
                        }
                        rules
                    }
                    Some(Value::String(text)) => text
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .map(|line| SynonymRule::parse(line, ignore_case))
                        .collect::<Result<Vec<_>, _>>()?
                        .into_iter()
                        .flatten()
                        .collect(),
                    None => Vec::new(),
                    Some(other) => {
                        return Err(invalid(
                            name,
                            format!("synonyms must be an array or a string, got {other}"),
                        ))
                    }
                };
                Ok(Self::SynonymGraph { rules, ignore_case })
            }
            other => Err(SearchError::UnknownAnalysisComponent {
                kind: "token filter",
                name: other.to_owned(),
            }),
        }
    }

    /// The filter's canonical name, for `_analyze?explain=true`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Lowercase { .. } => "lowercase",
            Self::Uppercase { .. } => "uppercase",
            Self::Asciifolding { .. } => "asciifolding",
            Self::Stop { .. } => "stop",
            Self::Trim => "trim",
            Self::Length { .. } => "length",
            Self::Truncate { .. } => "truncate",
            Self::Unique { .. } => "unique",
            Self::Stemmer { name, .. } => name,
            Self::KeywordMarker { .. } => "keyword_marker",
            Self::Ngram { .. } => "ngram",
            Self::EdgeNgram { .. } => "edge_ngram",
            Self::Shingle { .. } => "shingle",
            Self::WordDelimiterGraph { .. } => "word_delimiter_graph",
            Self::SynonymGraph { .. } => "synonym_graph",
        }
    }

    /// Apply the filter to a token stream.
    pub fn apply(&self, tokens: Vec<Token>) -> Vec<Token> {
        match self {
            Self::Lowercase { language } => map_terms(tokens, |term| lowercase(term, *language)),
            Self::Uppercase { language } => map_terms(tokens, |term| uppercase(term, *language)),
            Self::Asciifolding { preserve_original } => asciifolding(tokens, *preserve_original),
            Self::Stop {
                stopwords,
                ignore_case,
            } => stop(tokens, stopwords, *ignore_case),
            Self::Trim => map_terms(tokens, |term| term.trim().to_owned()),
            Self::Length { min, max } => tokens
                .into_iter()
                .filter(|token| {
                    let length = token.term.chars().count();
                    length >= *min && length <= *max
                })
                .collect(),
            Self::Truncate { length } => map_terms(tokens, |term| {
                term.chars().take(*length).collect()
            }),
            Self::Unique {
                only_on_same_position,
            } => unique(tokens, *only_on_same_position),
            Self::Stemmer { language, .. } => tokens
                .into_iter()
                .map(|mut token| {
                    if !token.keyword {
                        token.term = match language {
                            Some(language) => language.stem(&token.term),
                            None => crate::analysis::stem::porter_stem(&token.term),
                        };
                    }
                    token
                })
                .collect(),
            Self::KeywordMarker {
                keywords,
                ignore_case,
            } => tokens
                .into_iter()
                .map(|mut token| {
                    let probe = normalize_term(&token.term, *ignore_case);
                    token.keyword |= keywords.contains(&probe);
                    token
                })
                .collect(),
            Self::Ngram {
                min_gram,
                max_gram,
                token_chars,
            } => ngrams(tokens, *min_gram, *max_gram, token_chars, false),
            Self::EdgeNgram { min_gram, max_gram } => {
                ngrams(tokens, *min_gram, *max_gram, &[], true)
            }
            Self::Shingle {
                min,
                max,
                output_unigrams,
                separator,
            } => shingles(tokens, *min, *max, *output_unigrams, separator),
            Self::WordDelimiterGraph {
                generate_word_parts,
                generate_number_parts,
                catenate_words,
                catenate_numbers,
                catenate_all,
                split_on_case_change,
                split_on_numerics,
                preserve_original,
                protected_words,
            } => word_delimiter_graph(
                tokens,
                WordDelimiterOptions {
                    generate_word_parts: *generate_word_parts,
                    generate_number_parts: *generate_number_parts,
                    catenate_words: *catenate_words,
                    catenate_numbers: *catenate_numbers,
                    catenate_all: *catenate_all,
                    split_on_case_change: *split_on_case_change,
                    split_on_numerics: *split_on_numerics,
                    preserve_original: *preserve_original,
                    protected_words,
                },
            ),
            Self::SynonymGraph { rules, ignore_case } => synonyms(tokens, rules, *ignore_case),
        }
    }
}

fn map_terms<F>(tokens: Vec<Token>, map: F) -> Vec<Token>
where
    F: Fn(&str) -> String,
{
    tokens
        .into_iter()
        .map(|mut token| {
            token.term = map(&token.term);
            token
        })
        .collect()
}

fn lowercase(term: &str, language: CaseLanguage) -> String {
    match language {
        CaseLanguage::Default => term.to_lowercase(),
        CaseLanguage::Turkish => term
            .chars()
            .map(|ch| match ch {
                'I' => 'ı',
                'İ' => 'i',
                other => other.to_lowercase().next().unwrap_or(other),
            })
            .collect(),
        CaseLanguage::Irish => term.to_lowercase(),
    }
}

fn uppercase(term: &str, language: CaseLanguage) -> String {
    match language {
        CaseLanguage::Turkish => term
            .chars()
            .map(|ch| match ch {
                'i' => 'İ',
                'ı' => 'I',
                other => other.to_uppercase().next().unwrap_or(other),
            })
            .collect(),
        CaseLanguage::Default | CaseLanguage::Irish => term.to_uppercase(),
    }
}

/// NFKD, drop combining marks, keep ASCII (`contracts/analysis-v1.md` §3.3).
pub fn fold_ascii(term: &str) -> String {
    term.nfkd()
        .filter(|ch| {
            !unicode_normalization::char::is_combining_mark(*ch) && ch.is_ascii()
        })
        .collect()
}

fn asciifolding(tokens: Vec<Token>, preserve_original: bool) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    for token in tokens {
        let folded = fold_ascii(&token.term);
        if preserve_original && folded != token.term {
            let mut original = token.clone();
            original.position_increment = token.position_increment;
            let mut extra = token.clone();
            extra.term = folded;
            extra.position_increment = 0;
            out.push(original);
            out.push(extra);
        } else {
            let mut only = token;
            only.term = folded;
            out.push(only);
        }
    }
    out
}

fn stop(tokens: Vec<Token>, stopwords: &BTreeSet<String>, ignore_case: bool) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    let mut skipped: u16 = 0;
    for mut token in tokens {
        let is_stop = if ignore_case {
            stopwords.contains(&token.term.to_lowercase())
        } else {
            stopwords.contains(&token.term)
        };
        if is_stop {
            skipped = skipped.saturating_add(1);
            continue;
        }
        token.position_increment = token.position_increment.saturating_add(skipped);
        skipped = 0;
        out.push(token);
    }
    out
}

fn unique(tokens: Vec<Token>, only_on_same_position: bool) -> Vec<Token> {
    let mut seen: BTreeMap<(String, Option<u32>), ()> = BTreeMap::new();
    let mut out = Vec::with_capacity(tokens.len());
    for token in tokens {
        let key = if only_on_same_position {
            (token.term.clone(), Some(token.position))
        } else {
            (token.term.clone(), None)
        };
        if seen.insert(key, ()).is_none() {
            out.push(token);
        }
    }
    out
}

fn check_gram_range(component: &str, min_gram: usize, max_gram: usize) -> Result<(), SearchError> {
    if min_gram == 0 || max_gram < min_gram {
        return Err(invalid(
            component,
            format!("gram sizes must satisfy 1 <= min <= max, got [{min_gram}, {max_gram}]"),
        ));
    }
    Ok(())
}

fn string_set(value: Option<&Value>, component: &str) -> Result<BTreeSet<String>, SearchError> {
    let mut out = BTreeSet::new();
    match value {
        None => {}
        Some(Value::Array(items)) => {
            for item in items {
                let text = item.as_str().ok_or_else(|| {
                    invalid(component, "a word list must contain strings")
                })?;
                out.insert(text.to_owned());
            }
        }
        Some(Value::String(text)) => {
            out.extend(
                text.split(|ch: char| ch == ',' || ch.is_whitespace())
                    .filter(|word| !word.is_empty())
                    .map(str::to_owned),
            );
        }
        Some(other) => {
            return Err(invalid(
                component,
                format!("a word list must be an array or a string, got {other}"),
            ))
        }
    }
    Ok(out)
}

/// The run of one term that a `token_chars` class set accepts, as byte spans.
fn char_runs(term: &str, token_chars: &[NgramChar]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut current: Option<(usize, usize)> = None;
    for (offset, ch) in term.char_indices() {
        let accepted = token_chars.is_empty() || token_chars.iter().any(|class| class.accepts(ch));
        if accepted {
            match current {
                Some((start, _)) => current = Some((start, offset + ch.len_utf8())),
                None => current = Some((offset, offset + ch.len_utf8())),
            }
        } else if let Some(run) = current.take() {
            runs.push(run);
        }
    }
    if let Some(run) = current {
        runs.push(run);
    }
    runs
}

fn ngrams(
    tokens: Vec<Token>,
    min_gram: usize,
    max_gram: usize,
    token_chars: &[NgramChar],
    edge_only: bool,
) -> Vec<Token> {
    let mut out = Vec::new();
    for token in tokens {
        let runs = char_runs(&token.term, token_chars);
        let mut emitted = 0usize;
        for (run_start, run_end) in runs {
            let run = &token.term[run_start..run_end];
            let boundaries: Vec<usize> = run
                .char_indices()
                .map(|(offset, _)| offset)
                .chain(std::iter::once(run.len()))
                .collect();
            let starts: Box<dyn Iterator<Item = usize>> = if edge_only {
                Box::new(std::iter::once(0))
            } else {
                Box::new(0..boundaries.len().saturating_sub(1))
            };
            for start_index in starts {
                for size in min_gram..=max_gram {
                    if start_index + size >= boundaries.len() {
                        break;
                    }
                    let start = boundaries[start_index];
                    let end = boundaries[start_index + size];
                    let mut gram = token.clone();
                    gram.term = run[start..end].to_owned();
                    gram.start_offset = token.start_offset + (run_start + start) as u32;
                    gram.end_offset = token.start_offset + (run_start + end) as u32;
                    if emitted > 0 {
                        gram.position_increment = 0;
                    }
                    out.push(gram);
                    emitted += 1;
                }
            }
        }
    }
    out
}

fn shingles(
    tokens: Vec<Token>,
    min: usize,
    max: usize,
    output_unigrams: bool,
    separator: &str,
) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    for (index, token) in tokens.iter().enumerate() {
        if output_unigrams {
            let mut unigram = token.clone();
            if index > 0 {
                unigram.position_increment = 0;
            }
            out.push(unigram);
        }
        for size in min..=max {
            if index + size > tokens.len() {
                break;
            }
            if size == 1 && output_unigrams {
                continue;
            }
            let window = &tokens[index..index + size];
            let mut shingle = tokens[index].clone();
            shingle.term = window
                .iter()
                .map(|token| token.term.as_str())
                .collect::<Vec<_>>()
                .join(separator);
            shingle.position_length = size as u16;
            shingle.position_increment = 0;
            shingle.end_offset = window[window.len() - 1].end_offset;
            out.push(shingle);
        }
    }
    out
}

struct WordDelimiterOptions<'a> {
    generate_word_parts: bool,
    generate_number_parts: bool,
    catenate_words: bool,
    catenate_numbers: bool,
    catenate_all: bool,
    split_on_case_change: bool,
    split_on_numerics: bool,
    preserve_original: bool,
    protected_words: &'a BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartKind {
    Word,
    Number,
}

fn word_delimiter_graph(tokens: Vec<Token>, options: WordDelimiterOptions<'_>) -> Vec<Token> {
    let mut out = Vec::new();
    for token in tokens {
        if options.protected_words.contains(&token.term) {
            out.push(token);
            continue;
        }
        let parts = split_parts(&token, &options);
        let mut emitted = 0usize;
        let mut emit = |mut part: Token, out: &mut Vec<Token>| {
            if emitted > 0 {
                part.position_increment = 0;
            }
            out.push(part);
            emitted += 1;
        };
        if options.preserve_original {
            emit(token.clone(), &mut out);
        }
        for (part, _) in &parts {
            emit(part.clone(), &mut out);
        }
        if options.catenate_all && parts.len() > 1 {
            emit(catenate(&token, &parts, 0, parts.len(), ""), &mut out);
        }
        if options.catenate_words || options.catenate_numbers {
            let mut index = 0;
            while index < parts.len() {
                let kind = parts[index].1;
                let start = index;
                while index + 1 < parts.len() && parts[index + 1].1 == kind {
                    index += 1;
                }
                index += 1;
                let enabled = match kind {
                    PartKind::Word => options.catenate_words,
                    PartKind::Number => options.catenate_numbers,
                };
                if enabled && index - start > 1 {
                    emit(catenate(&token, &parts, start, index, ""), &mut out);
                }
            }
        }
    }
    out
}

fn catenate(
    original: &Token,
    parts: &[(Token, PartKind)],
    start: usize,
    end: usize,
    separator: &str,
) -> Token {
    let mut joined = original.clone();
    joined.term = parts[start..end]
        .iter()
        .map(|(part, _)| part.term.as_str())
        .collect::<Vec<_>>()
        .join(separator);
    joined.start_offset = parts[start].0.start_offset;
    joined.end_offset = parts[end - 1].0.end_offset;
    joined.position_increment = 0;
    joined.position_length = 1;
    joined
}

fn split_parts(token: &Token, options: &WordDelimiterOptions<'_>) -> Vec<(Token, PartKind)> {
    let mut parts = Vec::new();
    let mut start: Option<usize> = None;
    let mut kind = PartKind::Word;
    let mut previous: Option<char> = None;
    let chars: Vec<(usize, char)> = token.term.char_indices().collect();
    let flush = |parts: &mut Vec<(Token, PartKind)>,
                 start: Option<usize>,
                 end: usize,
                 kind: PartKind,
                 options: &WordDelimiterOptions<'_>| {
        let Some(begin) = start else { return };
        let enabled = match kind {
            PartKind::Word => options.generate_word_parts,
            PartKind::Number => options.generate_number_parts,
        };
        if !enabled || begin == end {
            return;
        }
        let mut part = token.clone();
        part.term = token.term[begin..end].to_owned();
        part.start_offset = token.start_offset + begin as u32;
        part.end_offset = token.start_offset + end as u32;
        part.keyword = false;
        parts.push((part, kind));
    };
    for (offset, ch) in chars {
        let ch_kind = if ch.is_numeric() {
            PartKind::Number
        } else {
            PartKind::Word
        };
        let boundary = match previous {
            None => true,
            Some(prev) => {
                if !ch.is_alphanumeric() || !prev.is_alphanumeric() {
                    true
                } else if ch_kind != kind_of(prev) && options.split_on_numerics {
                    true
                } else if options.split_on_case_change
                    && prev.is_lowercase()
                    && ch.is_uppercase()
                {
                    true
                } else {
                    false
                }
            }
        };
        if !ch.is_alphanumeric() {
            if let Some(begin) = start.take() {
                flush(&mut parts, Some(begin), offset, kind, options);
            }
            previous = Some(ch);
            continue;
        }
        if boundary {
            if let Some(begin) = start.take() {
                flush(&mut parts, Some(begin), offset, kind, options);
            }
            start = Some(offset);
            kind = ch_kind;
        }
        previous = Some(ch);
    }
    if let Some(begin) = start {
        flush(&mut parts, Some(begin), token.term.len(), kind, options);
    }
    parts
}

fn kind_of(ch: char) -> PartKind {
    if ch.is_numeric() {
        PartKind::Number
    } else {
        PartKind::Word
    }
}

fn synonyms(tokens: Vec<Token>, rules: &[SynonymRule], ignore_case: bool) -> Vec<Token> {
    let mut order: Vec<&SynonymRule> = rules.iter().collect();
    order.sort_by(|left, right| right.left.len().cmp(&left.left.len()));
    let mut out = Vec::with_capacity(tokens.len());
    let mut index = 0;
    let mut shift: i64 = 0;
    'outer: while index < tokens.len() {
        for rule in &order {
            let size = rule.left.len();
            if index + size > tokens.len() {
                continue;
            }
            let matched = rule.left.iter().enumerate().all(|(offset, expected)| {
                let token = &tokens[index + offset];
                normalize_term(&token.term, ignore_case) == *expected
                    && (offset == 0
                        || token.position == tokens[index + offset - 1].position.saturating_add(1))
            });
            if !matched {
                continue;
            }
            let first = &tokens[index];
            let last = &tokens[index + size - 1];
            let span = rule
                .right
                .iter()
                .map(Vec::len)
                .max()
                .unwrap_or(1);
            let mut emitted = 0usize;
            for alternative in &rule.right {
                let Some(head) = alternative.first() else { continue };
                let mut token = first.clone();
                token.term = head.clone();
                token.start_offset = first.start_offset;
                token.end_offset = last.end_offset;
                token.position_length = alternative.len() as u16;
                token.position_increment = if emitted == 0 {
                    first.position_increment
                } else {
                    0
                };
                token.keyword = false;
                out.push(token);
                emitted += 1;
                for (offset, term) in alternative.iter().enumerate().skip(1) {
                    let mut next = first.clone();
                    next.term = term.clone();
                    next.position = first.position.saturating_add(offset as u32);
                    next.position_increment = 1;
                    next.position_length = 1;
                    next.keyword = false;
                    out.push(next);
                }
            }
            shift += span as i64 - size as i64;
            index += size;
            continue 'outer;
        }
        let mut token = tokens[index].clone();
        token.position = (token.position as i64 + shift).max(0) as u32;
        out.push(token);
        index += 1;
    }
    out
}

fn integer(value: Option<&Value>, component: &str, param: &str) -> Result<Option<usize>, SearchError> {
    match value {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|value| Some(value as usize))
            .ok_or_else(|| invalid(component, format!("{param} must be a non-negative integer"))),
    }
}

fn default_stopwords() -> Vec<String> {
    [
        "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is",
        "it", "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there",
        "these", "they", "this", "to", "was", "will", "with",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

/// Parse a list of named token filters (`["lowercase", {"stop": {...}}]`).
pub fn parse_token_filter_list(
    value: &Value,
    named: &BTreeMap<String, TokenFilter>,
) -> Result<Vec<TokenFilter>, SearchError> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid("filter", "filter must be an array of names or objects"))?;
    let mut filters = Vec::with_capacity(items.len());
    for item in items {
        filters.push(match item {
            Value::String(name) => named.get(name).cloned().ok_or_else(|| {
                SearchError::UnknownAnalysisComponent {
                    kind: "token filter",
                    name: name.clone(),
                }
            })?,
            Value::Object(object) => {
                let (name, params) = object
                    .iter()
                    .next()
                    .ok_or_else(|| invalid("filter", "an inline filter must have a name"))?;
                let params = params.as_object().ok_or_else(|| {
                    invalid("filter", "inline filter parameters must be an object")
                })?;
                TokenFilter::parse(name, params)?
            }
            _ => return Err(invalid("filter", "a filter must be a name or object")),
        });
    }
    Ok(filters)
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
    use crate::analysis::token::TokenKind;
    use serde_json::json;

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn token(term: &str, position: u32) -> Token {
        Token::new(term, position, position, position + 1, TokenKind::Word)
    }

    /// T027: `lowercase` and `asciifolding` fold terms.
    #[test]
    fn case_and_ascii_folding() {
        let tokens = vec![token("CAFÉ", 0)];
        let tokens = TokenFilter::parse("lowercase", &Map::new())
            .unwrap()
            .apply(tokens);
        assert_eq!(tokens[0].term, "café");

        let tokens = TokenFilter::parse("asciifolding", &params(json!({})))
            .unwrap()
            .apply(tokens);
        assert_eq!(tokens[0].term, "cafe");

        let preserved = TokenFilter::parse(
            "asciifolding",
            &params(json!({"preserve_original": true})),
        )
        .unwrap()
        .apply(vec![token("café", 2)]);
        assert_eq!(
            preserved.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["café", "cafe"]
        );
        assert_eq!(preserved[1].position, 2);
        assert_eq!(preserved[1].position_increment, 0);
    }

    /// T027: `stop` leaves a position gap rather than renumbering.
    #[test]
    fn stop_leaves_a_position_gap() {
        let tokens = vec![token("a", 0), token("b", 1), token("c", 2)];
        let stopped = TokenFilter::parse(
            "stop",
            &params(json!({"stopwords": ["b"], "ignore_case": true})),
        )
        .unwrap()
        .apply(tokens);
        assert_eq!(
            stopped.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["a", "c"]
        );
        assert_eq!(stopped[1].position, 2);
        assert_eq!(stopped[1].position_increment, 2, "the gap is preserved");
    }

    /// T027: `trim`, `length`, `truncate` and `unique`.
    #[test]
    fn term_shaping_filters() {
        let trimmed = TokenFilter::parse("trim", &Map::new())
            .unwrap()
            .apply(vec![token("  x  ", 0)]);
        assert_eq!(trimmed[0].term, "x");

        let length = TokenFilter::parse("length", &params(json!({"min": 2, "max": 4})))
            .unwrap()
            .apply(vec![token("a", 0), token("bcd", 1), token("efghi", 2)]);
        assert_eq!(
            length.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["bcd"]
        );

        let truncated = TokenFilter::parse("truncate", &params(json!({"length": 3})))
            .unwrap()
            .apply(vec![token("abcdef", 0)]);
        assert_eq!(truncated[0].term, "abc");

        let unique = TokenFilter::parse("unique", &params(json!({})))
            .unwrap()
            .apply(vec![token("a", 0), token("a", 1), token("a", 0)]);
        assert_eq!(unique.len(), 1);

        let same_position = TokenFilter::parse(
            "unique",
            &params(json!({"only_on_same_position": true})),
        )
        .unwrap()
        .apply(vec![token("a", 0), token("a", 1), token("a", 0)]);
        assert_eq!(
            same_position
                .iter()
                .map(|t| t.position)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn unknown_filter_is_refused_by_name() {
        let error = TokenFilter::parse("phonetic", &Map::new()).unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnknownAnalysisComponent { kind: "token filter", ref name } if name == "phonetic"
        ));
    }

    /// T077: `porter_stem`, `stemmer` and `snowball` stem English; a
    /// `keyword_marker` protects a term from the following stemmer.
    #[test]
    fn stemming_and_keyword_marker() {
        let stemmed = TokenFilter::parse("porter_stem", &Map::new())
            .unwrap()
            .apply(vec![token("running", 0)]);
        assert_eq!(stemmed[0].term, "run");

        let snowball = TokenFilter::parse(
            "snowball",
            &params(json!({"language": "english"})),
        )
        .unwrap()
        .apply(vec![token("generously", 0)]);
        assert_eq!(snowball[0].term, "gener");

        let marked = TokenFilter::parse(
            "keyword_marker",
            &params(json!({"keywords": ["running"]})),
        )
        .unwrap()
        .apply(vec![token("running", 0)]);
        assert!(marked[0].keyword);
        let after = TokenFilter::parse("stemmer", &Map::new())
            .unwrap()
            .apply(marked);
        assert_eq!(after[0].term, "running");

        // T246: the five non-English languages Real Rambler ships now stem;
        // a language outside the six documented sets is still refused by name.
        let french = TokenFilter::parse(
            "stemmer",
            &params(json!({"language": "french"})),
        )
        .unwrap()
        .apply(vec![token("petites", 0)]);
        assert_eq!(french[0].term, "petit");

        let error = TokenFilter::parse(
            "stemmer",
            &params(json!({"language": "swedish"})),
        )
        .unwrap_err();
        assert!(error.to_string().contains("swedish"), "{error}");
    }

    /// T077: `ngram` and `edge_ngram` emit every gram at the same position.
    #[test]
    fn ngram_and_edge_ngram() {
        let grams = TokenFilter::parse(
            "ngram",
            &params(json!({"min_gram": 2, "max_gram": 3})),
        )
        .unwrap()
        .apply(vec![token("abcd", 0)]);
        assert_eq!(
            grams.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["ab", "abc", "bc", "bcd", "cd"]
        );
        assert!(grams.iter().all(|token| token.position == 0));

        let prefixes = TokenFilter::parse(
            "edge_ngram",
            &params(json!({"min_gram": 2, "max_gram": 3})),
        )
        .unwrap()
        .apply(vec![token("abcd", 0)]);
        assert_eq!(
            prefixes.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["ab", "abc"]
        );
    }

    /// T077: `shingle` emits overlapping word n-grams with `position_length`.
    #[test]
    fn shingles_carry_position_length() {
        let shingled = TokenFilter::parse(
            "shingle",
            &params(json!({"min_shingle_size": 2, "max_shingle_size": 2})),
        )
        .unwrap()
        .apply(vec![token("a", 0), token("b", 1), token("c", 2)]);
        assert_eq!(
            shingled
                .iter()
                .map(|t| (t.term.as_str(), t.position, t.position_length))
                .collect::<Vec<_>>(),
            [
                ("a", 0, 1),
                ("a b", 0, 2),
                ("b", 1, 1),
                ("b c", 1, 2),
                ("c", 2, 1),
            ]
        );
    }

    /// T077: `word_delimiter_graph` splits delimiters and case changes.
    #[test]
    fn word_delimiter_graph_splits_at_the_same_position() {
        let parts = TokenFilter::parse(
            "word_delimiter_graph",
            &params(json!({"preserve_original": true})),
        )
        .unwrap()
        .apply(vec![token("PowerShot-42", 0)]);
        assert_eq!(
            parts.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["PowerShot-42", "Power", "Shot", "42"]
        );
        assert!(parts.iter().all(|token| token.position == 0));
    }

    /// T077: `synonym_graph` expands a multi-word rule and keeps positions.
    #[test]
    fn synonym_graph_expands_multi_word_rules() {
        let expanded = TokenFilter::parse(
            "synonym_graph",
            &params(json!({"synonyms": ["usa, united states => america"]})),
        )
        .unwrap()
        .apply(vec![token("united", 0), token("states", 1), token("now", 2)]);
        assert_eq!(
            expanded.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["america", "now"]
        );
        assert_eq!(expanded[0].position, 0);
        assert_eq!(expanded[0].position_length, 1);
        assert_eq!(expanded[1].position, 1, "following positions use the output span");
    }
}
