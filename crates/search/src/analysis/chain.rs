//! Chain composition (`T029`, `FR-OS-501`/`FR-OS-509`; `contracts/analysis-v1.md` §2).
//!
//! `char_filter_1 … char_filter_n → tokenizer → token_filter_1 … token_filter_m`.
//! The chain composes every char filter's offset map so the final tokens carry
//! byte offsets into the **original** text.

use crate::analysis::char_filter::{CharFilter, FilteredText};
use crate::analysis::token::{Token, TokenKind};
use crate::analysis::token_filter::TokenFilter;
use crate::analysis::tokenizer::Tokenizer;
use crate::error::SearchError;

/// One complete analysis pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisChain {
    /// Filters applied to the text before tokenization, in order.
    pub char_filters: Vec<CharFilter>,
    /// The tokenizer.
    pub tokenizer: Tokenizer,
    /// Filters applied to the tokens, in order.
    pub token_filters: Vec<TokenFilter>,
    /// When set, sort and join the surviving terms into one token
    /// (`fingerprint`).
    pub fingerprint: bool,
}

/// The intermediate streams of one analysis run (`_analyze?explain=true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisTrace {
    /// `(char filter name, filtered text)` per char filter, in order.
    pub char_filters: Vec<(&'static str, String)>,
    /// `(tokenizer name, tokens after offset remapping)`.
    pub tokenizer: (&'static str, Vec<Token>),
    /// `(token filter name, tokens after that filter)` per token filter.
    pub token_filters: Vec<(&'static str, Vec<Token>)>,
    /// The final stream (after the fingerprint step, when enabled).
    pub tokens: Vec<Token>,
}

impl AnalysisChain {
    /// Assemble a chain from its parts.
    pub fn new(
        char_filters: Vec<CharFilter>,
        tokenizer: Tokenizer,
        token_filters: Vec<TokenFilter>,
    ) -> Self {
        Self {
            char_filters,
            tokenizer,
            token_filters,
            fingerprint: false,
        }
    }

    /// Mark the chain as a `fingerprint` chain.
    pub fn with_fingerprint(mut self) -> Self {
        self.fingerprint = true;
        self
    }

    /// Analyse one input string.
    pub fn analyze(&self, input: &str) -> Result<Vec<Token>, SearchError> {
        Ok(self.analyze_traced(input)?.tokens)
    }

    /// Analyse one input string and keep every intermediate stream.
    pub fn analyze_traced(&self, input: &str) -> Result<AnalysisTrace, SearchError> {
        let mut current = input.to_owned();
        // `spans[i]` is the original byte span that produced output byte `i`.
        let mut spans: Vec<(u32, u32)> = Vec::with_capacity(input.len());
        for (offset, ch) in input.char_indices() {
            let start = offset as u32;
            for _ in 0..ch.len_utf8() {
                spans.push((start, start + ch.len_utf8() as u32));
            }
        }
        let mut approximate = false;
        let mut char_filter_trace = Vec::with_capacity(self.char_filters.len());

        for filter in &self.char_filters {
            let filtered: FilteredText = filter.apply(&current)?;
            let composed = compose(&spans, &filtered);
            spans = composed;
            current = filtered.text;
            approximate |= filtered.approximate;
            char_filter_trace.push((filter.name(), current.clone()));
        }

        let mut tokens = self.tokenizer.tokenize(&current)?;
        for token in &mut tokens {
            match remap(&spans, token.start_offset, token.end_offset) {
                Some((start, end)) => {
                    token.start_offset = start;
                    token.end_offset = end;
                }
                None => token.offsets_approximate = true,
            }
            if approximate {
                token.offsets_approximate = true;
            }
        }
        let tokenizer_trace = (self.tokenizer.name(), tokens.clone());

        let mut filter_trace = Vec::with_capacity(self.token_filters.len());
        for filter in &self.token_filters {
            tokens = filter.apply(tokens);
            filter_trace.push((filter.name(), tokens.clone()));
        }

        if self.fingerprint {
            let mut terms: Vec<String> = tokens.into_iter().map(|token| token.term).collect();
            terms.sort();
            terms.dedup();
            let term = terms.join(" ");
            tokens = vec![Token::new(
                term,
                0,
                0,
                input.len() as u32,
                TokenKind::Word,
            )];
            filter_trace.push(("fingerprint", tokens.clone()));
        }

        Ok(AnalysisTrace {
            char_filters: char_filter_trace,
            tokenizer: tokenizer_trace,
            token_filters: filter_trace,
            tokens,
        })
    }

    /// Apply only the keyword-level filters to one term (`normalizer`).
    pub fn normalize(&self, input: &str) -> Result<Vec<Token>, SearchError> {
        if !self.char_filters.is_empty() {
            return Err(SearchError::InvalidAnalysisParameter {
                component: "normalizer".into(),
                detail: "a normalizer may not declare a char filter".into(),
            });
        }
        let mut tokens = if input.is_empty() {
            Vec::new()
        } else {
            vec![Token::new(
                input,
                0,
                0,
                input.len() as u32,
                TokenKind::classify(input),
            )]
        };
        for filter in &self.token_filters {
            tokens = filter.apply(tokens);
        }
        Ok(tokens)
    }
}

fn compose(previous: &[(u32, u32)], filtered: &FilteredText) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(filtered.spans.len());
    for (start, end) in &filtered.spans {
        let original_start = previous
            .get(*start as usize)
            .map(|span| span.0)
            .unwrap_or(*start);
        let original_end = if *end == 0 {
            0
        } else {
            previous
                .get((*end as usize - 1).min(previous.len().saturating_sub(1)))
                .map(|span| span.1)
                .unwrap_or(*end)
        };
        out.push((original_start, original_end));
    }
    out
}

fn remap(spans: &[(u32, u32)], start: u32, end: u32) -> Option<(u32, u32)> {
    if start as usize >= spans.len() || end == 0 {
        return None;
    }
    let first = spans[start as usize];
    let last = spans[(end as usize - 1).min(spans.len().saturating_sub(1))];
    Some((first.0, last.1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::tokenizer::TokenizerKind;
    use serde_json::json;

    fn tokenizer(kind: TokenizerKind) -> Tokenizer {
        Tokenizer::new(kind)
    }

    /// T029: char-filter offsets compose back to the original text.
    #[test]
    fn offsets_point_into_the_original_text() {
        let filter = CharFilter::parse(
            "html_strip",
            json!({}).as_object().unwrap(),
        )
        .unwrap();
        let chain = AnalysisChain::new(
            vec![filter],
            tokenizer(TokenizerKind::Standard),
            Vec::new(),
        );
        let input = "<p>Hello</p> world";
        let tokens = chain.analyze(input).unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["Hello", "world"]
        );
        for token in &tokens {
            assert_eq!(
                &input[token.start_offset as usize..token.end_offset as usize],
                token.term
            );
            assert!(!token.offsets_approximate);
        }
    }

    /// T029: `stop` leaves a gap without shifting later positions.
    #[test]
    fn stop_keeps_absolute_positions() {
        let stop = TokenFilter::parse(
            "stop",
            json!({"stopwords": ["the"]}).as_object().unwrap(),
        )
        .unwrap();
        let chain = AnalysisChain::new(
            Vec::new(),
            tokenizer(TokenizerKind::Whitespace),
            vec![stop],
        );
        let tokens = chain.analyze("the quick brown").unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.position).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(tokens[0].position_increment, 2);
    }

    /// T029: two runs are byte-identical (determinism, §6).
    #[test]
    fn analysis_is_deterministic() {
        let chain = AnalysisChain::new(
            Vec::new(),
            tokenizer(TokenizerKind::Standard),
            vec![TokenFilter::parse("lowercase", &Default::default()).unwrap()],
        );
        let first = chain.analyze("Привет Мир 42").unwrap();
        let second = chain.analyze("Привет Мир 42").unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first.iter().map(|t| t.term.as_str()).collect::<Vec<_>>(),
            ["привет", "мир", "42"]
        );
    }

    /// T029: `normalize` never runs a tokenizer.
    #[test]
    fn normalizer_applies_filters_to_a_single_term() {
        let chain = AnalysisChain::new(
            Vec::new(),
            tokenizer(TokenizerKind::Keyword),
            vec![TokenFilter::parse("lowercase", &Default::default()).unwrap()],
        );
        let tokens = chain.normalize("AbC D").unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].term, "abc d");
    }
}
