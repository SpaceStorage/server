//! The analyzer registry (`T028`, `FR-OS-505`/`FR-OS-506`; `contracts/analysis-v1.md` §3.4/§3.5).
//!
//! Built-in names are fixed; a custom declaration is validated against the
//! registered component names and refused by name when it names something the
//! Increment does not implement. A normalizer may not declare a char filter or a
//! tokenizer (`contracts/analysis-v1.md` §2).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::analysis::chain::AnalysisChain;
use crate::analysis::char_filter::CharFilter;
use crate::analysis::token::Token;
use crate::analysis::token_filter::TokenFilter;
use crate::analysis::tokenizer::{Tokenizer, TokenizerKind};
use crate::error::SearchError;

/// The named analyzers and normalizers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzerRegistry {
    analyzers: BTreeMap<String, AnalysisChain>,
    normalizers: BTreeMap<String, AnalysisChain>,
    analyzer_aliases: BTreeMap<String, String>,
    normalizer_aliases: BTreeMap<String, String>,
    /// Named `char_filter` declarations from `settings.analysis`.
    char_filters: BTreeMap<String, CharFilter>,
    /// Named `tokenizer` declarations from `settings.analysis`.
    tokenizers: BTreeMap<String, Tokenizer>,
    /// Named `filter` declarations from `settings.analysis`.
    token_filters: BTreeMap<String, TokenFilter>,
}

impl Default for AnalyzerRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl AnalyzerRegistry {
    /// The Increment-1 built-in set (`contracts/analysis-v1.md` §3.4/§3.5).
    pub fn with_builtins() -> Self {
        let mut analyzers = BTreeMap::new();

        analyzers.insert(
            "standard".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Standard),
                vec![lowercase()],
            ),
        );
        analyzers.insert(
            "simple".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Letter),
                vec![lowercase()],
            ),
        );
        analyzers.insert(
            "whitespace".to_owned(),
            AnalysisChain::new(Vec::new(), Tokenizer::new(TokenizerKind::Whitespace), Vec::new()),
        );
        analyzers.insert(
            "keyword".to_owned(),
            AnalysisChain::new(Vec::new(), Tokenizer::new(TokenizerKind::Keyword), Vec::new()),
        );
        analyzers.insert(
            "stop".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Standard),
                vec![TokenFilter::parse("stop", &Map::new()).expect("built-in stop")],
            ),
        );
        analyzers.insert(
            "pattern".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Pattern {
                    pattern: "\\W+".to_owned(),
                    flags: String::new(),
                    group: None,
                }),
                vec![lowercase()],
            ),
        );
        analyzers.insert(
            "fingerprint".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Standard),
                vec![
                    lowercase(),
                    TokenFilter::parse("asciifolding", &Map::new()).expect("built-in asciifolding"),
                    TokenFilter::parse("unique", &Map::new()).expect("built-in unique"),
                ],
            )
            .with_fingerprint(),
        );

        let mut normalizers = BTreeMap::new();
        normalizers.insert(
            "lowercase".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Keyword),
                vec![lowercase()],
            ),
        );
        normalizers.insert(
            "asciifolding".to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Keyword),
                vec![TokenFilter::parse("asciifolding", &Map::new()).expect("built-in")],
            ),
        );

        // The documented language analyzers (`contracts/analysis-v1.md` §4).
        // Each is a standard-tokenizer chain over that language's stop list and
        // that language's stemmer (`T246`): English is the full Porter
        // algorithm, the other five a bounded Snowball step-1 subset.
        analyzers.insert(
            "english".to_owned(),
            language_chain(ENGLISH_STOPWORDS, Some(crate::analysis::stem::Language::English)),
        );
        analyzers.insert(
            "french".to_owned(),
            language_chain(FRENCH_STOPWORDS, Some(crate::analysis::stem::Language::French)),
        );
        analyzers.insert(
            "german".to_owned(),
            language_chain(GERMAN_STOPWORDS, Some(crate::analysis::stem::Language::German)),
        );
        analyzers.insert(
            "spanish".to_owned(),
            language_chain(SPANISH_STOPWORDS, Some(crate::analysis::stem::Language::Spanish)),
        );
        analyzers.insert(
            "italian".to_owned(),
            language_chain(ITALIAN_STOPWORDS, Some(crate::analysis::stem::Language::Italian)),
        );
        analyzers.insert(
            "russian".to_owned(),
            language_chain(RUSSIAN_STOPWORDS, Some(crate::analysis::stem::Language::Russian)),
        );

        Self {
            analyzers,
            normalizers,
            analyzer_aliases: BTreeMap::new(),
            normalizer_aliases: BTreeMap::new(),
            char_filters: BTreeMap::new(),
            tokenizers: BTreeMap::new(),
            token_filters: BTreeMap::new(),
        }
    }

    /// Analyse with a named analyzer.
    pub fn analyze(&self, name: &str, text: &str) -> Result<Vec<Token>, SearchError> {
        let chain = self.resolve(&self.analyzers, &self.analyzer_aliases, name)?;
        chain.analyze(text)
    }

    /// Normalize with a named normalizer.
    pub fn normalize(&self, name: &str, text: &str) -> Result<Vec<Token>, SearchError> {
        let chain = self.resolve(&self.normalizers, &self.normalizer_aliases, name)?;
        chain.normalize(text)
    }

    fn resolve<'a>(
        &'a self,
        registry: &'a BTreeMap<String, AnalysisChain>,
        aliases: &'a BTreeMap<String, String>,
        name: &str,
    ) -> Result<&'a AnalysisChain, SearchError> {
        let mut current = name.to_owned();
        let mut seen = BTreeSet::new();
        loop {
            if !seen.insert(current.clone()) {
                return Err(SearchError::InvalidAnalysisParameter {
                    component: "analyzer".into(),
                    detail: format!("circular analyzer reference [{name}]"),
                });
            }
            if let Some(target) = aliases.get(&current) {
                current = target.clone();
                continue;
            }
            return registry
                .get(&current)
                .ok_or_else(|| SearchError::UnknownAnalyzer {
                    name: current.clone(),
                });
        }
    }

    /// The resolved analyzer chain (aliases resolved, unknown name refused).
    pub(crate) fn chain_for(&self, name: &str) -> Result<AnalysisChain, SearchError> {
        self.resolve(&self.analyzers, &self.analyzer_aliases, name)
            .cloned()
    }

    /// The resolved normalizer chain (aliases resolved, unknown name refused).
    pub(crate) fn normalizer_chain_for(&self, name: &str) -> Result<AnalysisChain, SearchError> {
        self.resolve(&self.normalizers, &self.normalizer_aliases, name)
            .cloned()
    }

    /// The registered analyzer names.
    pub fn analyzer_names(&self) -> impl Iterator<Item = &str> {
        self.analyzers.keys().map(String::as_str)
    }

    /// The registered normalizer names.
    pub fn normalizer_names(&self) -> impl Iterator<Item = &str> {
        self.normalizers.keys().map(String::as_str)
    }

    /// Define a custom analyzer from its declaration body.
    ///
    /// An alias body (`{"analyzer": "standard"}`) is resolved lazily and a
    /// cycle is refused naming it; an `_analyze` request never sees an
    /// unresolvable name.
    pub fn define_custom(&mut self, name: &str, body: &Value) -> Result<(), SearchError> {
        let object = body.as_object().ok_or_else(|| {
            invalid("analyzer", "a custom analyzer must be an object")
        })?;

        if let Some(Value::String(target)) = object.get("analyzer") {
            self.analyzer_aliases
                .insert(name.to_owned(), target.clone());
            if let Err(error) = self.resolve(&self.analyzers, &self.analyzer_aliases, name) {
                self.analyzer_aliases.remove(name);
                return Err(error);
            }
            return Ok(());
        }

        let mut char_filters = Vec::new();
        let mut token_filters = Vec::new();
        let mut tokenizer = None;
        for (key, value) in object {
            match key.as_str() {
                "type" => {}
                "tokenizer" => {
                    let value = value.as_str().ok_or_else(|| {
                        invalid("analyzer", "tokenizer must be a name")
                    })?;
                    tokenizer = Some(self.resolve_tokenizer(value)?);
                }
                "char_filter" => char_filters = self.parse_char_filters(value)?,
                "filter" => token_filters = self.parse_token_filters(value)?,
                other => {
                    return Err(invalid(
                        "analyzer",
                        format!("unknown analyzer setting [{other}]"),
                    ))
                }
            }
        }
        let tokenizer = tokenizer.ok_or_else(|| {
            invalid("analyzer", "a custom analyzer requires a tokenizer")
        })?;
        self.analyzers.insert(
            name.to_owned(),
            AnalysisChain::new(char_filters, tokenizer, token_filters),
        );
        Ok(())
    }

    /// Define a custom normalizer. A char filter or a tokenizer is refused by
    /// name (`contracts/analysis-v1.md` §2).
    pub fn define_custom_normalizer(
        &mut self,
        name: &str,
        body: &Value,
    ) -> Result<(), SearchError> {
        let object = body.as_object().ok_or_else(|| {
            invalid("normalizer", "a custom normalizer must be an object")
        })?;

        if let Some(Value::String(target)) = object.get("normalizer") {
            self.normalizer_aliases
                .insert(name.to_owned(), target.clone());
            if let Err(error) =
                self.resolve(&self.normalizers, &self.normalizer_aliases, name)
            {
                self.normalizer_aliases.remove(name);
                return Err(error);
            }
            return Ok(());
        }

        let mut token_filters = Vec::new();
        for (key, value) in object {
            match key.as_str() {
                "type" => {}
                "filter" => token_filters = self.parse_token_filters(value)?,
                "char_filter" => {
                    return Err(invalid(
                        "normalizer",
                        "a normalizer may not declare a char filter",
                    ))
                }
                "tokenizer" => {
                    return Err(invalid(
                        "normalizer",
                        "a normalizer may not declare a tokenizer",
                    ))
                }
                other => {
                    return Err(invalid(
                        "normalizer",
                        format!("unknown normalizer setting [{other}]"),
                    ))
                }
            }
        }
        self.normalizers.insert(
            name.to_owned(),
            AnalysisChain::new(
                Vec::new(),
                Tokenizer::new(TokenizerKind::Keyword),
                token_filters,
            ),
        );
        Ok(())
    }
}

fn lowercase() -> TokenFilter {
    TokenFilter::parse("lowercase", &Map::new()).expect("built-in lowercase")
}

/// A stop list plus optional Porter stemming over the standard tokenizer.
fn language_chain(
    words: &[&str],
    language: Option<crate::analysis::stem::Language>,
) -> AnalysisChain {
    let stopwords = words.iter().map(|word| (*word).to_owned()).collect();
    let mut filters = vec![lowercase()];
    filters.push(TokenFilter::Stop {
        stopwords,
        ignore_case: false,
    });
    if let Some(language) = language {
        filters.push(TokenFilter::Stemmer {
            name: "stemmer",
            language: Some(language),
        });
    }
    AnalysisChain::new(Vec::new(), Tokenizer::new(TokenizerKind::Standard), filters)
}

/// The documented English stop list (Lucene's `english_stop.txt` subset).
const ENGLISH_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is",
    "it", "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there",
    "these", "they", "this", "to", "was", "will", "with",
];

const FRENCH_STOPWORDS: &[&str] = &[
    "au", "aux", "avec", "ce", "ces", "dans", "de", "des", "du", "elle", "en", "et", "eux",
    "il", "ils", "je", "la", "le", "les", "leur", "lui", "ma", "mais", "me", "mes", "moi",
    "mon", "ne", "nos", "notre", "nous", "on", "ou", "par", "pas", "pour", "qu", "que", "qui",
    "sa", "se", "ses", "son", "sur", "ta", "te", "tes", "toi", "ton", "tu", "un", "une", "vos",
    "votre", "vous", "c", "d", "j", "l", "m", "n", "s", "t", "y",
];

const GERMAN_STOPWORDS: &[&str] = &[
    "aber", "alle", "allem", "allen", "aller", "alles", "als", "also", "am", "an", "ander",
    "andere", "anderem", "anderen", "anderer", "anderes", "auch", "auf", "aus", "bei", "bin",
    "bis", "bist", "da", "damit", "dann", "das", "dass", "dein", "deine", "dem", "den", "der",
    "des", "die", "dies", "diese", "doch", "du", "durch", "ein", "eine", "einem", "einen",
    "einer", "eines", "er", "es", "für", "hat", "hier", "ich", "im", "in", "ist", "ja", "kann",
    "kein", "mit", "muss", "nach", "nicht", "noch", "nun", "nur", "ob", "oder", "sein", "sich",
    "sie", "sind", "so", "über", "um", "und", "uns", "von", "war", "was", "wenn", "wie", "wir",
    "zu", "zum", "zur",
];

const SPANISH_STOPWORDS: &[&str] = &[
    "de", "la", "que", "el", "en", "y", "a", "los", "del", "se", "las", "por", "un", "para",
    "con", "no", "una", "su", "al", "lo", "como", "más", "pero", "sus", "le", "ya", "o", "este",
    "sí", "porque", "esta", "entre", "cuando", "muy", "sin", "sobre", "también", "me", "hasta",
    "hay", "donde", "quien", "desde", "todo", "nos", "durante", "todos", "uno", "les", "ni",
    "contra", "otros", "ese", "eso", "ante", "ellos", "esto", "mí", "antes", "algunos", "qué",
    "unos", "yo", "otro", "otras", "otra", "él", "esa", "estos", "mucho", "quienes", "nada",
    "muchos", "cual", "poco", "ella", "estar", "estas", "algunas", "algo", "nosotros", "mi",
    "mis", "tú", "te", "ti", "tu", "tus", "ellas", "os",
];

const ITALIAN_STOPWORDS: &[&str] = &[
    "ad", "al", "allo", "alla", "ai", "agli", "all", "agl", "alle", "con", "col", "coi", "da",
    "dal", "dallo", "dalla", "dai", "dagli", "dall", "dagl", "dalle", "di", "del", "dello",
    "della", "dei", "degli", "dell", "degl", "delle", "in", "nel", "nello", "nella", "nei",
    "negli", "nell", "negl", "nelle", "su", "sul", "sullo", "sulla", "sui", "sugli", "sull",
    "sugl", "sulle", "per", "tra", "contro", "io", "tu", "lui", "lei", "noi", "voi", "loro",
    "mio", "mia", "miei", "mie", "tuo", "tua", "tuoi", "tue", "suo", "sua", "suoi", "sue",
    "nostro", "nostra", "nostri", "nostre", "vostro", "vostra", "vostri", "vostre", "mi", "ti",
    "ci", "vi", "lo", "la", "li", "le", "gli", "ne", "il", "un", "uno", "una", "ma", "ed", "se",
    "perché", "anche", "come", "dove", "che", "chi", "cui", "non", "più", "quale", "quanto",
    "quanti", "quanta", "quante", "quello", "quella", "questo", "questa", "si", "sì", "e", "o",
];

const RUSSIAN_STOPWORDS: &[&str] = &[
    "и", "в", "во", "не", "что", "он", "на", "я", "с", "со", "как", "а", "то", "все", "она",
    "так", "его", "но", "да", "ты", "к", "у", "же", "вы", "за", "бы", "по", "только", "ее",
    "мне", "было", "вот", "от", "меня", "еще", "нет", "о", "из", "ему", "теперь", "когда",
    "даже", "ну", "вдруг", "ли", "если", "уже", "или", "ни", "быть", "был", "него", "до",
    "вас", "опять", "уж", "вам", "ведь", "там", "потом", "себя", "ничего", "ей", "может",
    "они", "тут", "где", "есть", "надо", "ней", "для", "мы", "тебя", "их", "чем", "была",
    "сам", "чтоб", "без", "будто", "чего", "раз", "тоже", "себе", "под", "будет", "ж",
    "тогда", "кто", "этот", "того", "потому", "этого", "какой", "совсем", "ним", "здесь",
    "этом", "один", "почти", "мой", "тем", "чтобы", "нее", "сейчас", "были", "куда", "зачем",
    "всех", "никогда", "можно", "при", "наконец", "об", "другой", "хоть", "после", "над",
    "больше", "тот", "через", "эти", "нас", "про", "всего", "них", "какая", "много", "разве",
    "три", "эту", "моя", "впрочем", "хорошо", "свою", "этой", "перед", "иногда", "лучше",
    "чуть", "том", "нельзя", "такой", "им", "более", "всегда", "конечно", "всю", "между",
];

/// Split a component declaration into its `type` and the remaining parameters.
fn component_body(name: &str, body: &Value) -> Result<(String, Map<String, Value>), SearchError> {
    let object = body.as_object().ok_or_else(|| {
        invalid(name, "a component declaration must be an object")
    })?;
    let ty = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(name, "a component declaration requires `type`"))?;
    let mut params = object.clone();
    params.remove("type");
    Ok((ty.to_owned(), params))
}

impl AnalyzerRegistry {
    /// Define a named `char_filter` from `settings.analysis.char_filter`.
    pub fn define_char_filter(&mut self, name: &str, body: &Value) -> Result<(), SearchError> {
        let (ty, params) = component_body("char_filter", body)?;
        let filter = CharFilter::parse(&ty, &params)?;
        self.char_filters.insert(name.to_owned(), filter);
        Ok(())
    }

    /// Define a named `tokenizer` from `settings.analysis.tokenizer`.
    pub fn define_tokenizer(&mut self, name: &str, body: &Value) -> Result<(), SearchError> {
        let (ty, params) = component_body("tokenizer", body)?;
        let tokenizer = Tokenizer::parse(&ty, &params)?;
        self.tokenizers.insert(name.to_owned(), tokenizer);
        Ok(())
    }

    /// Define a named `filter` from `settings.analysis.filter`.
    pub fn define_filter(&mut self, name: &str, body: &Value) -> Result<(), SearchError> {
        let (ty, params) = component_body("filter", body)?;
        let filter = TokenFilter::parse(&ty, &params)?;
        self.token_filters.insert(name.to_owned(), filter);
        Ok(())
    }

    /// The named component declarations, for `_settings` echo.
    pub fn component_names(&self) -> (Vec<&str>, Vec<&str>, Vec<&str>) {
        (
            self.char_filters.keys().map(String::as_str).collect(),
            self.tokenizers.keys().map(String::as_str).collect(),
            self.token_filters.keys().map(String::as_str).collect(),
        )
    }

    pub(crate) fn resolve_tokenizer(&self, name: &str) -> Result<Tokenizer, SearchError> {
        if let Some(tokenizer) = self.tokenizers.get(name) {
            return Ok(tokenizer.clone());
        }
        Tokenizer::parse(name, &Map::new())
    }

    pub(crate) fn resolve_char_filter(&self, name: &str) -> Result<CharFilter, SearchError> {
        if let Some(filter) = self.char_filters.get(name) {
            return Ok(filter.clone());
        }
        CharFilter::parse(name, &Map::new())
    }

    pub(crate) fn resolve_filter(&self, name: &str) -> Result<TokenFilter, SearchError> {
        if let Some(filter) = self.token_filters.get(name) {
            return Ok(filter.clone());
        }
        TokenFilter::parse(name, &Map::new())
    }

    fn parse_char_filters(&self, value: &Value) -> Result<Vec<CharFilter>, SearchError> {
        let items = value
            .as_array()
            .ok_or_else(|| invalid("char_filter", "char_filter must be an array"))?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(match item {
                Value::String(name) => self.resolve_char_filter(name)?,
                Value::Object(object) => {
                    let (name, params) = object.iter().next().ok_or_else(|| {
                        invalid("char_filter", "an inline char filter must have a name")
                    })?;
                    let params = params.as_object().ok_or_else(|| {
                        invalid("char_filter", "inline char filter parameters must be an object")
                    })?;
                    CharFilter::parse(name, params)?
                }
                _ => {
                    return Err(invalid(
                        "char_filter",
                        "a char filter must be a name or object",
                    ))
                }
            });
        }
        Ok(out)
    }

    fn parse_token_filters(&self, value: &Value) -> Result<Vec<TokenFilter>, SearchError> {
        let items = value
            .as_array()
            .ok_or_else(|| invalid("filter", "filter must be an array"))?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            out.push(match item {
                Value::String(name) => self.resolve_filter(name)?,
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
        Ok(out)
    }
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

    fn terms(tokens: &[Token]) -> Vec<&str> {
        tokens.iter().map(|token| token.term.as_str()).collect()
    }

    /// T028: the built-in analyzers produce their documented streams.
    #[test]
    fn builtin_analyzers_analyse() {
        let registry = AnalyzerRegistry::with_builtins();
        assert_eq!(
            terms(&registry.analyze("standard", "Quick 42").unwrap()),
            ["quick", "42"]
        );
        assert_eq!(
            terms(&registry.analyze("simple", "Quick 42").unwrap()),
            ["quick"]
        );
        assert_eq!(
            terms(&registry.analyze("whitespace", "Quick 42").unwrap()),
            ["Quick", "42"]
        );
        assert_eq!(
            terms(&registry.analyze("keyword", "Quick 42").unwrap()),
            ["Quick 42"]
        );
        assert_eq!(
            terms(&registry.analyze("fingerprint", "Beta alpha beta").unwrap()),
            ["alpha beta"]
        );
    }

    /// T078: the thirteen documented built-in analyzers exist.
    #[test]
    fn thirteen_named_analyzers_are_registered() {
        let registry = AnalyzerRegistry::with_builtins();
        let names: Vec<&str> = registry.analyzer_names().collect();
        for expected in [
            "standard", "simple", "whitespace", "keyword", "stop", "pattern", "fingerprint",
            "english", "french", "german", "spanish", "italian", "russian",
        ] {
            assert!(names.contains(&expected), "missing analyzer [{expected}]");
        }
        assert_eq!(names.len(), 13);
        assert_eq!(
            terms(&registry.analyze("english", "The jumping foxes").unwrap()),
            ["jump", "fox"]
        );
        // T246: the language analyzers now run their bounded stemmer, so the
        // russian analyzer returns the stem rather than the source form.
        assert_eq!(
            terms(&registry.analyze("russian", "и быстрый лис").unwrap()),
            ["быстр", "лис"]
        );
    }

    /// T028: the normalizers exist and lower-case/ascii-fold a single term.
    #[test]
    fn builtin_normalizers_normalize() {
        let registry = AnalyzerRegistry::with_builtins();
        assert_eq!(
            terms(&registry.normalize("lowercase", "MiXeD").unwrap()),
            ["mixed"]
        );
        assert_eq!(
            terms(&registry.normalize("asciifolding", "café").unwrap()),
            ["cafe"]
        );
    }

    /// T028: an unknown analyzer or component is refused by name.
    #[test]
    fn unknown_names_are_refused() {
        let mut registry = AnalyzerRegistry::with_builtins();
        let error = registry.analyze("klingon", "hello").unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnknownAnalyzer { ref name } if name == "klingon"
        ));

        let error = registry
            .define_custom(
                "custom",
                &json!({"type": "custom", "tokenizer": "standard", "filter": ["nope"]}),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnknownAnalysisComponent { kind: "token filter", ref name } if name == "nope"
        ));
    }

    /// T028: a normalizer refuses a char filter and a tokenizer by name.
    #[test]
    fn normalizer_refuses_char_filter_and_tokenizer() {
        let mut registry = AnalyzerRegistry::with_builtins();
        let error = registry
            .define_custom_normalizer(
                "bad",
                &json!({"type": "custom", "char_filter": ["html_strip"]}),
            )
            .unwrap_err();
        assert!(error.to_string().contains("char filter"), "{error}");

        let error = registry
            .define_custom_normalizer(
                "bad2",
                &json!({"type": "custom", "tokenizer": "standard"}),
            )
            .unwrap_err();
        assert!(error.to_string().contains("tokenizer"), "{error}");
    }

    /// T028: a custom analyzer is validated, then analysable.
    #[test]
    fn custom_analyzer_is_registered() {
        let mut registry = AnalyzerRegistry::with_builtins();
        registry
            .define_custom(
                "folded",
                &json!({
                    "type": "custom",
                    "tokenizer": "standard",
                    "filter": ["lowercase", "asciifolding"]
                }),
            )
            .unwrap();
        assert_eq!(
            terms(&registry.analyze("folded", "Café").unwrap()),
            ["cafe"]
        );
        assert!(registry.analyzer_names().any(|name| name == "folded"));
    }

    /// T028: a circular alias is refused naming the cycle.
    #[test]
    fn circular_alias_is_refused() {
        let mut registry = AnalyzerRegistry::with_builtins();
        registry
            .define_custom("a", &json!({"analyzer": "b"}))
            .unwrap_err();
        // `b` does not exist yet, so the first definition is refused.
        assert!(registry.analyze("a", "x").is_err());

        registry
            .define_custom("alias1", &json!({"analyzer": "standard"}))
            .unwrap();
        assert_eq!(terms(&registry.analyze("alias1", "X").unwrap()), ["x"]);

        // A self-alias is a cycle and is refused.
        let error = registry
            .define_custom("loop", &json!({"analyzer": "loop"}))
            .unwrap_err();
        assert!(error.to_string().contains("circular"), "{error}");
        assert!(registry.analyze("loop", "x").is_err());
    }
}
