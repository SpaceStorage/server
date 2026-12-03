//! Analysis (`T024`–`T030`, `FR-OS-501`…`FR-OS-511`; `contracts/analysis-v1.md`).
//!
//! The only place text becomes terms. The pipeline is
//! `char_filter_1 … char_filter_n → tokenizer → token_filter_1 … token_filter_m`
//! and every token carries byte offsets into the original text.

pub mod chain;
pub mod char_filter;
pub mod custom;
pub mod registry;
pub mod stem;
pub mod token;
pub mod token_filter;
pub mod tokenizer;

pub use chain::{AnalysisChain, AnalysisTrace};
pub use char_filter::{CharFilter, FilteredText};
pub use registry::AnalyzerRegistry;
pub use token::{Token, TokenKind};
pub use token_filter::TokenFilter;
pub use tokenizer::{Tokenizer, TokenizerKind};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CORPUS: &str =
        "The quick brown foxes jumped over <b>13</b> lazy dogs &amp; café — 42";

    /// T030: the corpus chain is deterministic, offset-accurate and remaps
    /// char-filter spans back into the original text.
    #[test]
    fn golden_corpus_is_deterministic_and_offset_accurate() {
        let filter = CharFilter::parse(
            "html_strip",
            json!({}).as_object().unwrap(),
        )
        .unwrap();
        let chain = AnalysisChain::new(
            vec![filter],
            Tokenizer::new(TokenizerKind::Standard),
            vec![
                TokenFilter::parse("lowercase", &Default::default()).unwrap(),
                TokenFilter::parse("asciifolding", &Default::default()).unwrap(),
            ],
        );

        let first = chain.analyze(CORPUS).unwrap();
        let second = chain.analyze(CORPUS).unwrap();
        assert_eq!(first, second, "analysis must be byte-identical across runs");

        assert_eq!(
            first.iter().map(|token| token.term.as_str()).collect::<Vec<_>>(),
            [
                "the", "quick", "brown", "foxes", "jumped", "over", "13", "lazy", "dogs",
                "cafe", "42"
            ]
        );

        for token in &first {
            assert!(token.start_offset <= token.end_offset);
            assert!((token.end_offset as usize) <= CORPUS.len());
            if !token.offsets_approximate {
                // `html_strip` is exact: the span must be the original text.
                let slice = &CORPUS[token.start_offset as usize..token.end_offset as usize];
                assert!(!slice.is_empty(), "an exact span is never empty");
                if token.term != "cafe" {
                    // `cafe` is the ascii-folded form of `café`; every other
                    // term is the lower-cased original slice.
                    assert_eq!(slice.to_lowercase(), token.term, "span must point at the original text");
                }
            }
        }

        // The decoded entity contributed no term, but `café` folded and kept
        // its original multi-byte span.
        let cafe = first.iter().find(|token| token.term == "cafe").unwrap();
        assert_eq!(
            &CORPUS[cafe.start_offset as usize..cafe.end_offset as usize],
            "café"
        );
    }

    /// T030: every built-in chain reports offsets inside the input.
    #[test]
    fn every_builtin_chain_reports_offsets() {
        let registry = AnalyzerRegistry::with_builtins();
        for name in registry.analyzer_names() {
            let tokens = registry
                .analyze(name, "Hello, World! 42")
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            for token in &tokens {
                assert!(token.start_offset <= token.end_offset, "{name}");
                assert!(
                    (token.end_offset as usize) <= "Hello, World! 42".len(),
                    "{name}"
                );
            }
        }
    }

    /// T030: each built-in chain is deterministic.
    #[test]
    fn every_builtin_chain_is_deterministic() {
        let registry = AnalyzerRegistry::with_builtins();
        for name in registry.analyzer_names() {
            let first = registry.analyze(name, CORPUS).unwrap();
            let second = registry.analyze(name, CORPUS).unwrap();
            assert_eq!(first, second, "{name} is not deterministic");
        }
        for name in registry.normalizer_names() {
            let first = registry.normalize(name, "CAFÉ").unwrap();
            let second = registry.normalize(name, "CAFÉ").unwrap();
            assert_eq!(first, second, "{name} is not deterministic");
        }
    }
}
