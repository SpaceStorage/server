//! The one typed query AST (`T044`; `contracts/query-ast-v1.md` §2/§3).
//!
//! The DSL parser produces [`QueryNode`]; every other producer (SQL/PPL in a
//! later increment) produces the same tree. A node outside the Increment-1 set
//! is [`SearchError::UnknownQueryType`] naming it, and an unknown parameter
//! inside a known node is a [`SearchError::ParsingError`] with an RFC 6901 JSON
//! pointer. Nothing is silently dropped.

use serde_json::{Map, Value, json};

use crate::error::SearchError;

/// A scalar a term/terms/range clause compares against.
#[derive(Debug, Clone, PartialEq)]
pub enum TermValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl TermValue {
    /// Read a JSON scalar; objects, arrays and null are refused.
    pub fn from_json(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        match value {
            Value::String(text) => Ok(Self::Str(text.clone())),
            Value::Bool(flag) => Ok(Self::Bool(*flag)),
            Value::Number(number) => {
                if let Some(int) = number.as_i64() {
                    Ok(Self::Int(int))
                } else if let Some(float) = number.as_f64() {
                    Ok(Self::Float(float))
                } else {
                    Err(SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: "number is out of the supported range".into(),
                    })
                }
            }
            other => Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "a term value must be a string, number or boolean, got {}",
                    json_kind(other)
                ),
            }),
        }
    }

    /// The JSON form, so `to_json`/`from_json` round-trip.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Str(text) => Value::String(text.clone()),
            Self::Int(number) => Value::from(*number),
            Self::Float(number) => serde_json::Number::from_f64(*number)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            Self::Bool(flag) => Value::Bool(*flag),
        }
    }

    /// The value as text, used for term dictionaries and error messages.
    pub fn as_text(&self) -> String {
        match self {
            Self::Str(text) => text.clone(),
            Self::Int(number) => number.to_string(),
            Self::Float(number) => number.to_string(),
            Self::Bool(flag) => flag.to_string(),
        }
    }

    /// Numeric interpretation for `long`/`date`/`double` comparisons.
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Self::Int(number) => Some(*number as f64),
            Self::Float(number) => Some(*number),
            Self::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Self::Str(text) => text.trim().parse().ok(),
        }
    }
}

/// `match` boolean operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    Or,
    And,
}

/// One bound of a `range` clause.
#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    Unbounded,
    Gte(TermValue),
    Gt(TermValue),
    Lte(TermValue),
    Lt(TermValue),
}

impl Bound {
    pub fn value(&self) -> Option<&TermValue> {
        match self {
            Self::Unbounded => None,
            Self::Gte(value) | Self::Gt(value) | Self::Lte(value) | Self::Lt(value) => Some(value),
        }
    }
}

/// The Increment-1/2 query node set.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryNode {
    MatchAll {
        boost: f32,
    },
    Term {
        field: String,
        value: TermValue,
        boost: f32,
        case_insensitive: bool,
    },
    Terms {
        field: String,
        values: Vec<TermValue>,
        boost: f32,
    },
    Ids {
        values: Vec<String>,
        boost: f32,
    },
    Range {
        field: String,
        lower: Bound,
        upper: Bound,
        format: Option<String>,
        boost: f32,
    },
    Exists {
        field: String,
        boost: f32,
    },
    Match {
        field: String,
        query: String,
        operator: Operator,
        minimum_should_match: Option<ShouldMatch>,
        analyzer: Option<String>,
        boost: f32,
    },
    MatchPhrase {
        field: String,
        query: String,
        slop: u32,
        analyzer: Option<String>,
        boost: f32,
    },
    MatchPhrasePrefix {
        field: String,
        query: String,
        slop: u32,
        max_expansions: u32,
        analyzer: Option<String>,
        boost: f32,
    },
    MatchBoolPrefix {
        field: String,
        query: String,
        operator: Operator,
        minimum_should_match: Option<ShouldMatch>,
        analyzer: Option<String>,
        boost: f32,
    },
    MultiMatch {
        fields: Vec<MultiMatchField>,
        query: String,
        kind: MultiMatchType,
        operator: Operator,
        minimum_should_match: Option<ShouldMatch>,
        tie_breaker: f32,
        analyzer: Option<String>,
        boost: f32,
    },
    /// `query_string`/`simple_query_string`. The clause keeps its text and
    /// parameters; [`QueryNode::lower_strings`] turns it into the concrete node
    /// set against the live mapping because field-pattern expansion and
    /// term-vs-match both depend on the mapping. Every execution entry point
    /// lowers before it walks the tree, so the executor never sees this node
    /// unlowered (`contracts/query-ast-v1.md` §6).
    StringQuery { spec: Box<StringQuery> },
    Wildcard {
        field: String,
        value: String,
        case_insensitive: bool,
        boost: f32,
    },
    Regexp {
        field: String,
        value: String,
        flags: RegexFlags,
        case_insensitive: bool,
        boost: f32,
    },
    Fuzzy {
        field: String,
        value: String,
        fuzziness: Fuzziness,
        prefix_length: u32,
        max_expansions: u32,
        transpositions: bool,
        boost: f32,
    },
    Bool {
        must: Vec<QueryNode>,
        filter: Vec<QueryNode>,
        should: Vec<QueryNode>,
        must_not: Vec<QueryNode>,
        minimum_should_match: Option<ShouldMatch>,
        boost: f32,
    },
    ConstantScore {
        filter: Box<QueryNode>,
        boost: f32,
    },
    DisMax {
        queries: Vec<QueryNode>,
        tie_breaker: f32,
        boost: f32,
    },
    Boosting {
        positive: Box<QueryNode>,
        negative: Box<QueryNode>,
        negative_boost: f32,
    },
    /// One resolved `knn` clause (`FR-OS-803`). The node is produced by
    /// [`crate::vector::hybrid::combine`] after the native engine has answered;
    /// its scores live in [`crate::vector::query::KnnResolutions`] keyed by the
    /// clause itself, so the tree stays a plain value.
    Knn {
        clause: Box<crate::vector::query::KnnClause>,
    },
}

/// One `multi_match`/`query_string` field pattern with its optional `^boost`.
#[derive(Debug, Clone, PartialEq)]
pub struct MultiMatchField {
    pub field: String,
    pub boost: f32,
}

impl MultiMatchField {
    pub fn plain(field: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            boost: 1.0,
        }
    }

    /// The `field^boost` spelling the DSL accepts.
    fn parse(pointer: &str, value: &str) -> Result<Self, SearchError> {
        let text = value.trim();
        if text.is_empty() {
            return Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: "a field pattern must not be empty".into(),
            });
        }
        let (field, boost) = match text.rsplit_once('^') {
            Some((field, boost)) => {
                let boost: f32 = boost.parse().map_err(|_| SearchError::ParsingError {
                    pointer: pointer.into(),
                    detail: format!("field boost [{boost}] is not a number"),
                })?;
                (field, boost)
            }
            None => (text, 1.0),
        };
        if field.is_empty() {
            return Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: "a field pattern must name a field before [^]".into(),
            });
        }
        Ok(Self {
            field: field.to_string(),
            boost,
        })
    }
}

/// `multi_match` execution type (`FR-OS-601`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiMatchType {
    BestFields,
    MostFields,
    CrossFields,
    Phrase,
    PhrasePrefix,
}

impl MultiMatchType {
    pub fn parse(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        match value.as_str() {
            Some("best_fields") => Ok(Self::BestFields),
            Some("most_fields") => Ok(Self::MostFields),
            Some("cross_fields") => Ok(Self::CrossFields),
            Some("phrase") => Ok(Self::Phrase),
            Some("phrase_prefix") => Ok(Self::PhrasePrefix),
            other => Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "multi_match type must be best_fields|most_fields|cross_fields|phrase|\
                     phrase_prefix, got {}",
                    other.unwrap_or("a non-string")
                ),
            }),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BestFields => "best_fields",
            Self::MostFields => "most_fields",
            Self::CrossFields => "cross_fields",
            Self::Phrase => "phrase",
            Self::PhrasePrefix => "phrase_prefix",
        }
    }
}

/// `fuzziness`: `AUTO`, `AUTO:low,high`, or a fixed edit distance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fuzziness {
    Auto { low: u32, high: u32 },
    Fixed(u32),
}

impl Fuzziness {
    /// `AUTO` with the documented defaults (`3,6`).
    pub const fn auto() -> Self {
        Self::Auto { low: 3, high: 6 }
    }

    pub fn parse(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        match value {
            Value::Number(number) => match number.as_u64() {
                Some(distance) if distance <= 2 => Ok(Self::Fixed(distance as u32)),
                _ => Err(SearchError::ParsingError {
                    pointer: pointer.into(),
                    detail: "fuzziness accepts 0, 1, 2, AUTO or AUTO:low,high".into(),
                }),
            },
            Value::String(text) => {
                let text = text.trim();
                if text.eq_ignore_ascii_case("AUTO") {
                    return Ok(Self::auto());
                }
                if let Some(rest) = text
                    .strip_prefix("AUTO:")
                    .or_else(|| text.strip_prefix("auto:"))
                {
                    let (low, high) = rest.split_once(',').ok_or_else(|| {
                        SearchError::ParsingError {
                            pointer: pointer.into(),
                            detail: format!("fuzziness [{text}] needs AUTO:low,high"),
                        }
                    })?;
                    let low = low.trim().parse().ok().filter(|low| *low > 0);
                    let high = high.trim().parse().ok().filter(|high| *high > 0);
                    return match (low, high) {
                        (Some(low), Some(high)) if low <= high => Ok(Self::Auto { low, high }),
                        _ => Err(SearchError::ParsingError {
                            pointer: pointer.into(),
                            detail: format!("fuzziness [{text}] needs AUTO:low,high with 0 < low <= high"),
                        }),
                    };
                }
                match text.parse::<u32>() {
                    Ok(distance) if distance <= 2 => Ok(Self::Fixed(distance)),
                    _ => Err(SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: format!(
                            "fuzziness [{text}] is not 0|1|2|AUTO|AUTO:low,high"
                        ),
                    }),
                }
            }
            other => Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "fuzziness must be a number or string, got {}",
                    json_kind(other)
                ),
            }),
        }
    }

    /// The maximum edit distance for a term of `len` characters.
    pub fn for_len(&self, len: usize) -> u32 {
        match *self {
            Self::Fixed(distance) => distance,
            Self::Auto { low, high } => {
                let len = len as u32;
                if len < low {
                    0
                } else if len <= high {
                    1
                } else {
                    2
                }
            }
        }
    }

    pub fn to_json(self) -> Value {
        match self {
            Self::Fixed(distance) => json!(distance),
            Self::Auto { low, high } if (low, high) == (3, 6) => json!("AUTO"),
            Self::Auto { low, high } => json!(format!("AUTO:{low},{high}")),
        }
    }
}

/// Lucene `regexp` flags this build can honour. The optional-operator flags
/// (`COMPLEMENT`, `INTERSECTION`, `ANYSTRING`, `EMPTY`, `INTERVAL`) are refused
/// by name because their grammar is not implemented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegexFlags {
    pub all: bool,
    pub none: bool,
}

impl RegexFlags {
    fn parse(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        let tokens: Vec<&str> = match value {
            Value::String(text) => text.split('|').collect(),
            Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str().ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: "a regexp flag must be a string".into(),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            other => {
                return Err(SearchError::ParsingError {
                    pointer: pointer.into(),
                    detail: format!(
                        "regexp flags must be a string or array, got {}",
                        json_kind(other)
                    ),
                })
            }
        };
        let mut flags = Self::default();
        for token in tokens {
            match token.trim() {
                "ALL" => flags.all = true,
                "NONE" => flags.none = true,
                "" => {}
                other @ ("COMPLEMENT" | "INTERSECTION" | "ANYSTRING" | "EMPTY" | "INTERVAL") => {
                    return Err(SearchError::UnsupportedOperation {
                        clause: "regexp".into(),
                        detail: format!(
                            "flag [{other}] needs a regexp grammar this build does not implement; \
                             see the capability matrix row OS-D6-034"
                        ),
                    })
                }
                other => {
                    return Err(SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: format!("unknown regexp flag [{other}]"),
                    })
                }
            }
        }
        Ok(flags)
    }

    fn to_json(self) -> Value {
        let mut out = Vec::new();
        if self.all {
            out.push("ALL");
        }
        if self.none {
            out.push("NONE");
        }
        if out.is_empty() {
            Value::Null
        } else {
            json!(out.join("|"))
        }
    }
}

/// `minimum_should_match`: the documented integer, negative integer, percentage
/// and conditional forms (`FR-OS-601`), resolved exactly as documented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShouldMatch {
    /// A non-negative absolute count, or a negative "total - |n|" count.
    Count(i32),
    /// A non-negative percentage, or a negative "total - p%" percentage.
    Percent(i32),
    /// Conditional: `(threshold, spec)` pairs, applied to the greatest
    /// threshold the optional-clause count satisfies.
    Conditional(Vec<(i32, ShouldMatch)>),
}

impl ShouldMatch {
    pub fn parse(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        match value {
            Value::Number(number) => number
                .as_i64()
                .and_then(|number| i32::try_from(number).ok())
                .map(Self::Count)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer.into(),
                    detail: "minimum_should_match must be a 32-bit integer or a string".into(),
                }),
            Value::String(text) => Self::parse_text(pointer, text),
            other => Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "minimum_should_match must be an integer or string, got {}",
                    json_kind(other)
                ),
            }),
        }
    }

    fn parse_text(pointer: &str, text: &str) -> Result<Self, SearchError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: "minimum_should_match must not be empty".into(),
            });
        }
        if text.contains('<') {
            let mut specs = Vec::new();
            for part in text.split_whitespace() {
                let (threshold, spec) = part.split_once('<').ok_or_else(|| {
                    SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: format!("conditional minimum_should_match [{part}] needs n<spec"),
                    }
                })?;
                let threshold: i32 = threshold.trim().parse().map_err(|_| {
                    SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: format!(
                            "conditional minimum_should_match threshold [{threshold}] is not an integer"
                        ),
                    }
                })?;
                let spec = Self::parse_text(pointer, spec)?;
                if matches!(spec, Self::Conditional(_)) {
                    return Err(SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: "a conditional minimum_should_match spec cannot nest".into(),
                    });
                }
                specs.push((threshold, spec));
            }
            if specs.is_empty() {
                return Err(SearchError::ParsingError {
                    pointer: pointer.into(),
                    detail: "conditional minimum_should_match has no specs".into(),
                });
            }
            return Ok(Self::Conditional(specs));
        }
        if let Some(percent) = text.strip_suffix('%') {
            let percent: i32 = percent.trim().parse().map_err(|_| {
                SearchError::ParsingError {
                    pointer: pointer.into(),
                    detail: format!("minimum_should_match percentage [{text}] is not an integer"),
                }
            })?;
            return Ok(Self::Percent(percent));
        }
        text.parse::<i32>().map(Self::Count).map_err(|_| {
            SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "minimum_should_match [{text}] is not an integer, percentage or conditional"
                ),
            }
        })
    }

    /// Resolve the documented rule against `optional` optional clauses.
    pub fn resolve(&self, optional: u32) -> u32 {
        match self {
            Self::Count(count) if *count >= 0 => *count as u32,
            Self::Count(count) => optional.saturating_sub(count.unsigned_abs()),
            Self::Percent(percent) if *percent >= 0 => {
                (optional as u64 * *percent as u64 / 100) as u32
            }
            Self::Percent(percent) => optional.saturating_sub(
                (optional as u64 * percent.unsigned_abs() as u64 / 100) as u32,
            ),
            Self::Conditional(specs) => specs
                .iter()
                .filter(|(threshold, _)| optional as i32 >= *threshold)
                .next_back()
                .map(|(_, spec)| spec.resolve(optional))
                .unwrap_or(0),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Count(count) => json!(count),
            Self::Percent(percent) => json!(format!("{percent}%")),
            Self::Conditional(specs) => json!(specs
                .iter()
                .map(|(threshold, spec)| {
                    let spec = match spec.to_json() {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    format!("{threshold}<{spec}")
                })
                .collect::<Vec<_>>()
                .join(" ")),
        }
    }
}

/// Which mini-language a [`QueryNode::StringQuery`] speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringDialect {
    QueryString,
    Simple,
}

impl StringDialect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QueryString => "query_string",
            Self::Simple => "simple_query_string",
        }
    }
}

/// One `query_string`/`simple_query_string` clause before lowering.
///
/// The text is parsed by [`super::string`] against the live mapping at
/// execution time: `*` field patterns expand over the mapping's leaf paths and
/// a numeric/date field parses its term numerically, none of which is known
/// when the request body is first read.
#[derive(Debug, Clone, PartialEq)]
pub struct StringQuery {
    pub query: String,
    pub dialect: StringDialect,
    pub fields: Vec<MultiMatchField>,
    pub default_field: Option<String>,
    pub default_operator: Operator,
    pub minimum_should_match: Option<ShouldMatch>,
    pub analyzer: Option<String>,
    pub boost: f32,
}

impl StringQuery {
    /// Lower the clause against `mapping`.
    pub fn lower(&self, mapping: &crate::mapping::IndexMapping) -> Result<QueryNode, SearchError> {
        let spec = super::string::StringSpec {
            query: &self.query,
            fields: self.fields.clone(),
            default_field: self.default_field.as_deref(),
            default_operator: self.default_operator,
            minimum_should_match: self.minimum_should_match.clone(),
            analyzer: self.analyzer.as_deref(),
            boost: self.boost,
            mapping: Some(mapping),
        };
        match self.dialect {
            StringDialect::QueryString => super::string::lower_query_string(spec),
            StringDialect::Simple => super::string::lower_simple_query_string(spec),
        }
    }

    fn with_boost(mut self, boost: f32) -> Self {
        self.boost = boost;
        self
    }

    /// The DSL body, so `to_json`/`from_json` round-trip.
    pub fn to_json(&self) -> Value {
        let mut body = Map::new();
        body.insert("query".into(), json!(self.query));
        if !self.fields.is_empty() {
            body.insert(
                "fields".into(),
                Value::Array(
                    self.fields
                        .iter()
                        .map(|field| {
                            if (field.boost - 1.0).abs() < f32::EPSILON {
                                json!(field.field)
                            } else {
                                json!(format!("{}^{}", field.field, field.boost))
                            }
                        })
                        .collect(),
                ),
            );
        }
        if let Some(field) = &self.default_field {
            body.insert("default_field".into(), json!(field));
        }
        if self.default_operator == Operator::And {
            body.insert("default_operator".into(), json!("and"));
        }
        if let Some(minimum) = &self.minimum_should_match {
            body.insert("minimum_should_match".into(), minimum.to_json());
        }
        if let Some(analyzer) = &self.analyzer {
            body.insert("analyzer".into(), json!(analyzer));
        }
        if (self.boost - 1.0).abs() >= f32::EPSILON {
            body.insert("boost".into(), json!(self.boost));
        }
        let mut out = Map::new();
        out.insert(self.dialect.as_str().to_string(), Value::Object(body));
        Value::Object(out)
    }
}

impl QueryNode {
    /// A `match_all` with the default boost.
    pub fn match_all() -> Self {
        Self::MatchAll { boost: 1.0 }
    }

    /// Lower every `query_string`/`simple_query_string` in this tree against
    /// `mapping`, including the ones nested in a compound clause.
    ///
    /// The mini-language needs the mapping (field-pattern expansion and the
    /// numeric/date/boolean term forms), which the request parser does not have
    /// when it reads a body; every execution entry point calls this before it
    /// walks the tree.
    pub fn lower_strings(&self, mapping: &crate::mapping::IndexMapping) -> Result<Self, SearchError> {
        fn all(
            nodes: &[QueryNode],
            mapping: &crate::mapping::IndexMapping,
        ) -> Result<Vec<QueryNode>, SearchError> {
            nodes
                .iter()
                .map(|node| node.lower_strings(mapping))
                .collect()
        }
        Ok(match self {
            Self::StringQuery { spec } => spec.lower(mapping)?,
            Self::Bool {
                must,
                filter,
                should,
                must_not,
                minimum_should_match,
                boost,
            } => Self::Bool {
                must: all(must, mapping)?,
                filter: all(filter, mapping)?,
                should: all(should, mapping)?,
                must_not: all(must_not, mapping)?,
                minimum_should_match: minimum_should_match.clone(),
                boost: *boost,
            },
            Self::ConstantScore { filter, boost } => Self::ConstantScore {
                filter: Box::new(filter.lower_strings(mapping)?),
                boost: *boost,
            },
            Self::DisMax {
                queries,
                tie_breaker,
                boost,
            } => Self::DisMax {
                queries: all(queries, mapping)?,
                tie_breaker: *tie_breaker,
                boost: *boost,
            },
            Self::Boosting {
                positive,
                negative,
                negative_boost,
            } => Self::Boosting {
                positive: Box::new(positive.lower_strings(mapping)?),
                negative: Box::new(negative.lower_strings(mapping)?),
                negative_boost: *negative_boost,
            },
            Self::Knn { clause } => {
                let mut clause = clause.as_ref().clone();
                if let Some(filter) = clause.filter.take() {
                    clause.filter = Some(filter.lower_strings(mapping)?);
                }
                Self::Knn {
                    clause: Box::new(clause),
                }
            }
            other => other.clone(),
        })
    }

    /// Multiply this node's own `boost` by `factor`.
    ///
    /// A `query_string` clause carries its boost into the lowering; a node
    /// without a boost field is returned unchanged.
    pub fn boosted(self, factor: f32) -> Self {
        if (factor - 1.0).abs() < f32::EPSILON {
            return self;
        }
        match self {
            Self::MatchAll { boost } => Self::MatchAll { boost: boost * factor },
            Self::Term {
                field,
                value,
                boost,
                case_insensitive,
            } => Self::Term {
                field,
                value,
                boost: boost * factor,
                case_insensitive,
            },
            Self::Terms {
                field,
                values,
                boost,
            } => Self::Terms {
                field,
                values,
                boost: boost * factor,
            },
            Self::Ids { values, boost } => Self::Ids {
                values,
                boost: boost * factor,
            },
            Self::Range {
                field,
                lower,
                upper,
                format,
                boost,
            } => Self::Range {
                field,
                lower,
                upper,
                format,
                boost: boost * factor,
            },
            Self::Exists { field, boost } => Self::Exists {
                field,
                boost: boost * factor,
            },
            Self::Match {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost,
            } => Self::Match {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost: boost * factor,
            },
            Self::MatchPhrase {
                field,
                query,
                slop,
                analyzer,
                boost,
            } => Self::MatchPhrase {
                field,
                query,
                slop,
                analyzer,
                boost: boost * factor,
            },
            Self::MatchPhrasePrefix {
                field,
                query,
                slop,
                max_expansions,
                analyzer,
                boost,
            } => Self::MatchPhrasePrefix {
                field,
                query,
                slop,
                max_expansions,
                analyzer,
                boost: boost * factor,
            },
            Self::MatchBoolPrefix {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost,
            } => Self::MatchBoolPrefix {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost: boost * factor,
            },
            Self::MultiMatch {
                fields,
                query,
                kind,
                operator,
                minimum_should_match,
                tie_breaker,
                analyzer,
                boost,
            } => Self::MultiMatch {
                fields,
                query,
                kind,
                operator,
                minimum_should_match,
                tie_breaker,
                analyzer,
                boost: boost * factor,
            },
            Self::StringQuery { spec } => {
                let boost = spec.boost * factor;
                Self::StringQuery {
                    spec: Box::new(spec.as_ref().clone().with_boost(boost)),
                }
            }
            Self::Wildcard {
                field,
                value,
                case_insensitive,
                boost,
            } => Self::Wildcard {
                field,
                value,
                case_insensitive,
                boost: boost * factor,
            },
            Self::Regexp {
                field,
                value,
                flags,
                case_insensitive,
                boost,
            } => Self::Regexp {
                field,
                value,
                flags,
                case_insensitive,
                boost: boost * factor,
            },
            Self::Fuzzy {
                field,
                value,
                fuzziness,
                prefix_length,
                max_expansions,
                transpositions,
                boost,
            } => Self::Fuzzy {
                field,
                value,
                fuzziness,
                prefix_length,
                max_expansions,
                transpositions,
                boost: boost * factor,
            },
            Self::Bool {
                must,
                filter,
                should,
                must_not,
                minimum_should_match,
                boost,
            } => Self::Bool {
                must,
                filter,
                should,
                must_not,
                minimum_should_match,
                boost: boost * factor,
            },
            Self::ConstantScore { filter, boost } => Self::ConstantScore {
                filter,
                boost: boost * factor,
            },
            Self::DisMax {
                queries,
                tie_breaker,
                boost,
            } => Self::DisMax {
                queries,
                tie_breaker,
                boost: boost * factor,
            },
            other => other,
        }
    }

    /// Parse one DSL query object. `pointer` is the RFC 6901 location of the
    /// object inside the request body (`""` for the root `query`).
    ///
    /// A `query_string`/`simple_query_string` body needs the index mapping to
    /// lower `field:value` onto `term` vs `match`; [`Self::from_json_in`] takes
    /// it. Without one the field is treated as `text`.
    pub fn from_json(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        Self::from_json_in(None, pointer, value)
    }

    /// Parse one DSL query object against an index mapping.
    pub fn from_json_in(
        mapping: Option<&crate::mapping::IndexMapping>,
        pointer: &str,
        value: &Value,
    ) -> Result<Self, SearchError> {
        let object = value.as_object().ok_or_else(|| SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("a query must be an object, got {}", json_kind(value)),
        })?;
        if object.is_empty() {
            return Ok(Self::match_all());
        }
        if object.len() != 1 {
            let extra = object.keys().nth(1).cloned().unwrap_or_default();
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, &extra),
                detail: format!("query object has more than one clause (second is [{extra}])"),
            });
        }
        let (name, body) = object.iter().next().expect("one entry");
        let at = pointer_for(pointer, name);
        match name.as_str() {
            "match_all" => Ok(Self::MatchAll {
                boost: parse_boost(&at, body)?,
            }),
            "term" => parse_term(&at, body),
            "terms" => parse_terms(&at, body),
            "ids" => parse_ids(&at, body),
            "range" => parse_range(&at, body),
            "exists" => parse_exists(&at, body),
            "match" => parse_match(&at, body),
            "match_phrase" => parse_match_phrase(&at, body),
            "match_phrase_prefix" => parse_match_phrase_prefix(&at, body),
            "match_bool_prefix" => parse_match_bool_prefix(&at, body),
            "multi_match" => parse_multi_match(mapping, &at, body),
            "query_string" => parse_query_string(mapping, &at, body),
            "simple_query_string" => parse_simple_query_string(mapping, &at, body),
            "wildcard" => parse_wildcard(&at, body),
            "regexp" => parse_regexp(&at, body),
            "fuzzy" => parse_fuzzy(&at, body),
            "bool" => parse_bool(mapping, &at, body),
            "constant_score" => parse_constant_score(mapping, &at, body),
            "dis_max" => parse_dis_max(mapping, &at, body),
            "boosting" => parse_boosting(mapping, &at, body),
            // A `knn` clause is a `_search` body key, not a query node; the
            // engine itself refuses it inside `query` so the refusal names the
            // right location instead of silently scoring zero.
            "knn" => Err(SearchError::IllegalArgument {
                reason: "a knn clause is a _search body key, not a query clause; declare it \
                         beside [query]"
                    .into(),
            }),
            // Typed refusals (`T080`): `nested`/`has_child`/`has_parent` are
            // refused by name at parse time. They cannot be deferred to
            // execution: an empty index never evaluates a clause, and a refusal
            // must not turn into an empty 200 on a document-less shard.
            "nested" | "has_child" | "has_parent" => Err(SearchError::UnsupportedOperation {
                clause: name.clone(),
                detail: format!(
                    "query [{name}] is not implemented in this build; see the capability matrix \
                     row OS-D6-043"
                ),
            }),
            // Named refusals (`T081`): documented families outside this
            // increment are `unsupported_operation`, never an unknown clause.
            other if refused_query_family(other).is_some() => {
                Err(SearchError::UnsupportedOperation {
                    clause: other.to_string(),
                    detail: format!(
                        "query [{other}] is not implemented in this build; see the capability \
                         matrix row {}",
                        refused_query_family(other).expect("checked")
                    ),
                })
            }
            other => Err(SearchError::UnknownQueryType {
                name: other.to_string(),
                pointer: at,
            }),
        }
    }

    /// Serialize back to the DSL shape [`Self::from_json`] accepts.
    ///
    /// `query_string`/`simple_query_string` render their **lowered** tree
    /// (`contracts/query-ast-v1.md` §6), not a source-text echo.
    pub fn to_json(&self) -> Value {
        match self {
            Self::MatchAll { boost } => {
                let mut body = Map::new();
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "match_all": body })
            }
            Self::Term {
                field,
                value,
                boost,
                case_insensitive,
            } => {
                let mut inner = Map::new();
                inner.insert("value".into(), value.to_json());
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                if *case_insensitive {
                    inner.insert("case_insensitive".into(), json!(true));
                }
                json!({ "term": { field: Value::Object(inner) } })
            }
            Self::Terms {
                field,
                values,
                boost,
            } => {
                let mut body = Map::new();
                body.insert(
                    field.clone(),
                    Value::Array(values.iter().map(TermValue::to_json).collect()),
                );
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "terms": body })
            }
            Self::Ids { values, boost } => {
                let mut body = Map::new();
                body.insert("values".into(), json!(values));
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "ids": body })
            }
            Self::Range {
                field,
                lower,
                upper,
                format,
                boost,
            } => {
                let mut inner = Map::new();
                for (key, bound) in [("gte", lower), ("gt", lower), ("lte", upper), ("lt", upper)] {
                    match bound {
                        Bound::Gte(value) if key == "gte" => {
                            inner.insert("gte".into(), value.to_json());
                        }
                        Bound::Gt(value) if key == "gt" => {
                            inner.insert("gt".into(), value.to_json());
                        }
                        Bound::Lte(value) if key == "lte" => {
                            inner.insert("lte".into(), value.to_json());
                        }
                        Bound::Lt(value) if key == "lt" => {
                            inner.insert("lt".into(), value.to_json());
                        }
                        _ => {}
                    }
                }
                if let Some(format) = format {
                    inner.insert("format".into(), json!(format));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "range": { field: Value::Object(inner) } })
            }
            Self::Exists { field, boost } => {
                let mut body = Map::new();
                body.insert("field".into(), json!(field));
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "exists": body })
            }
            Self::Match {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("query".into(), json!(query));
                if *operator == Operator::And {
                    inner.insert("operator".into(), json!("and"));
                }
                if let Some(minimum) = minimum_should_match {
                    inner.insert("minimum_should_match".into(), minimum.to_json());
                }
                if let Some(analyzer) = analyzer {
                    inner.insert("analyzer".into(), json!(analyzer));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "match": { field: Value::Object(inner) } })
            }
            Self::MatchPhrase {
                field,
                query,
                slop,
                analyzer,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("query".into(), json!(query));
                if *slop != 0 {
                    inner.insert("slop".into(), json!(slop));
                }
                if let Some(analyzer) = analyzer {
                    inner.insert("analyzer".into(), json!(analyzer));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "match_phrase": { field: Value::Object(inner) } })
            }
            Self::MatchPhrasePrefix {
                field,
                query,
                slop,
                max_expansions,
                analyzer,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("query".into(), json!(query));
                if *slop != 0 {
                    inner.insert("slop".into(), json!(slop));
                }
                inner.insert("max_expansions".into(), json!(max_expansions));
                if let Some(analyzer) = analyzer {
                    inner.insert("analyzer".into(), json!(analyzer));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "match_phrase_prefix": { field: Value::Object(inner) } })
            }
            Self::MatchBoolPrefix {
                field,
                query,
                operator,
                minimum_should_match,
                analyzer,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("query".into(), json!(query));
                if *operator == Operator::And {
                    inner.insert("operator".into(), json!("and"));
                }
                if let Some(minimum) = minimum_should_match {
                    inner.insert("minimum_should_match".into(), minimum.to_json());
                }
                if let Some(analyzer) = analyzer {
                    inner.insert("analyzer".into(), json!(analyzer));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "match_bool_prefix": { field: Value::Object(inner) } })
            }
            Self::MultiMatch {
                fields,
                query,
                kind,
                operator,
                minimum_should_match,
                tie_breaker,
                analyzer,
                boost,
            } => {
                let mut body = Map::new();
                body.insert(
                    "query".into(),
                    json!(query),
                );
                body.insert(
                    "fields".into(),
                    Value::Array(
                        fields
                            .iter()
                            .map(|field| {
                                if (field.boost - 1.0).abs() < f32::EPSILON {
                                    json!(field.field)
                                } else {
                                    json!(format!("{}^{}", field.field, field.boost))
                                }
                            })
                            .collect(),
                    ),
                );
                if *kind != MultiMatchType::BestFields {
                    body.insert("type".into(), json!(kind.as_str()));
                }
                if *operator == Operator::And {
                    body.insert("operator".into(), json!("and"));
                }
                if let Some(minimum) = minimum_should_match {
                    body.insert("minimum_should_match".into(), minimum.to_json());
                }
                if *tie_breaker != 0.0 {
                    body.insert("tie_breaker".into(), json!(tie_breaker));
                }
                if let Some(analyzer) = analyzer {
                    body.insert("analyzer".into(), json!(analyzer));
                }
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "multi_match": body })
            }
            Self::StringQuery { spec } => spec.to_json(),
            Self::Wildcard {
                field,
                value,
                case_insensitive,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("value".into(), json!(value));
                if *case_insensitive {
                    inner.insert("case_insensitive".into(), json!(true));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "wildcard": { field: Value::Object(inner) } })
            }
            Self::Regexp {
                field,
                value,
                flags,
                case_insensitive,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("value".into(), json!(value));
                let encoded = flags.to_json();
                if !encoded.is_null() {
                    inner.insert("flags".into(), encoded);
                }
                if *case_insensitive {
                    inner.insert("case_insensitive".into(), json!(true));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "regexp": { field: Value::Object(inner) } })
            }
            Self::Fuzzy {
                field,
                value,
                fuzziness,
                prefix_length,
                max_expansions,
                transpositions,
                boost,
            } => {
                let mut inner = Map::new();
                inner.insert("value".into(), json!(value));
                inner.insert("fuzziness".into(), fuzziness.to_json());
                if *prefix_length != 0 {
                    inner.insert("prefix_length".into(), json!(prefix_length));
                }
                inner.insert("max_expansions".into(), json!(max_expansions));
                if !*transpositions {
                    inner.insert("transpositions".into(), json!(false));
                }
                if *boost != 1.0 {
                    inner.insert("boost".into(), json!(boost));
                }
                json!({ "fuzzy": { field: Value::Object(inner) } })
            }
            Self::Bool {
                must,
                filter,
                should,
                must_not,
                minimum_should_match,
                boost,
            } => {
                let mut body = Map::new();
                if !must.is_empty() {
                    body.insert(
                        "must".into(),
                        Value::Array(must.iter().map(Self::to_json).collect()),
                    );
                }
                if !filter.is_empty() {
                    body.insert(
                        "filter".into(),
                        Value::Array(filter.iter().map(Self::to_json).collect()),
                    );
                }
                if !should.is_empty() {
                    body.insert(
                        "should".into(),
                        Value::Array(should.iter().map(Self::to_json).collect()),
                    );
                }
                if !must_not.is_empty() {
                    body.insert(
                        "must_not".into(),
                        Value::Array(must_not.iter().map(Self::to_json).collect()),
                    );
                }
                if let Some(minimum) = minimum_should_match {
                    body.insert("minimum_should_match".into(), minimum.to_json());
                }
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "bool": body })
            }
            Self::ConstantScore { filter, boost } => {
                json!({ "constant_score": { "filter": filter.to_json(), "boost": boost } })
            }
            Self::DisMax {
                queries,
                tie_breaker,
                boost,
            } => {
                let mut body = Map::new();
                body.insert(
                    "queries".into(),
                    Value::Array(queries.iter().map(Self::to_json).collect()),
                );
                if *tie_breaker != 0.0 {
                    body.insert("tie_breaker".into(), json!(tie_breaker));
                }
                if *boost != 1.0 {
                    body.insert("boost".into(), json!(boost));
                }
                json!({ "dis_max": body })
            }
            Self::Boosting {
                positive,
                negative,
                negative_boost,
            } => json!({
                "boosting": {
                    "positive": positive.to_json(),
                    "negative": negative.to_json(),
                    "negative_boost": negative_boost,
                }
            }),
            Self::Knn { clause } => clause.to_json(),
        }
    }
}

fn parse_boost(pointer: &str, body: &Value) -> Result<f32, SearchError> {
    let Some(object) = body.as_object() else {
        // `match_all` accepts an absent/null body as defaults.
        if body.is_null() {
            return Ok(1.0);
        }
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("expected an object body, got {}", json_kind(body)),
        });
    };
    match object.get("boost") {
        Some(value) => number_param(&pointer_for(pointer, "boost"), value),
        None => Ok(1.0),
    }
}

fn number_param(pointer: &str, value: &Value) -> Result<f32, SearchError> {
    value
        .as_f64()
        .map(|number| number as f32)
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("expected a number, got {}", json_kind(value)),
        })
}

fn parse_optional_bool(pointer: &str, object: &Map<String, Value>, key: &str) -> Result<bool, SearchError> {
    match object.get(key) {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(other) => Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, key),
            detail: format!("expected a boolean, got {}", json_kind(other)),
        }),
    }
}

fn parse_term(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = single_field_object(pointer, body, "term")?;
    let (field, inner) = object;
    let at = pointer_for(pointer, &field);
    let (value, boost, case_insensitive) = match inner {
        Value::Object(map) => {
            let value = map.get("value").ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(&at, "value"),
                detail: "term needs a value".into(),
            })?;
            for key in map.keys() {
                if !matches!(key.as_str(), "value" | "boost" | "case_insensitive") {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(&at, key),
                        detail: format!("unknown parameter [{key}] on a term clause"),
                    });
                }
            }
            let boost = match map.get("boost") {
                Some(value) => number_param(&pointer_for(&at, "boost"), value)?,
                None => 1.0,
            };
            let case_insensitive = parse_optional_bool(&at, &map, "case_insensitive")?;
            (
                TermValue::from_json(&pointer_for(&at, "value"), value)?,
                boost,
                case_insensitive,
            )
        }
        scalar => (TermValue::from_json(&at, &scalar)?, 1.0, false),
    };
    Ok(QueryNode::Term {
        field,
        value,
        boost,
        case_insensitive,
    })
}

fn parse_terms(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "terms must be an object".into(),
    })?;
    let mut field = None;
    let mut values = None;
    let mut boost = 1.0;
    for (key, value) in object {
        match key.as_str() {
            "boost" => boost = number_param(&pointer_for(pointer, "boost"), value)?,
            _ => {
                if field.is_some() {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(pointer, key),
                        detail: "terms supports exactly one field".into(),
                    });
                }
                let array = value.as_array().ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, key),
                    detail: "terms values must be an array".into(),
                })?;
                if array.is_empty() {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(pointer, key),
                        detail: "terms needs at least one value".into(),
                    });
                }
                let parsed = array
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        TermValue::from_json(
                            &pointer_for(&pointer_for(pointer, key), &index.to_string()),
                            value,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                field = Some(key.clone());
                values = Some(parsed);
            }
        }
    }
    Ok(QueryNode::Terms {
        field: field.ok_or_else(|| SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "terms needs a field".into(),
        })?,
        values: values.unwrap_or_default(),
        boost,
    })
}

fn parse_ids(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "ids must be an object".into(),
    })?;
    for key in object.keys() {
        if !matches!(key.as_str(), "values" | "boost") {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: format!("unknown parameter [{key}] on an ids clause"),
            });
        }
    }
    let values = object
        .get("values")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer_for(pointer, "values"),
            detail: "ids needs a values array".into(),
        })?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(&pointer_for(pointer, "values"), &index.to_string()),
                    detail: "an id must be a string".into(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let boost = match object.get("boost") {
        Some(value) => number_param(&pointer_for(pointer, "boost"), value)?,
        None => 1.0,
    };
    Ok(QueryNode::Ids { values, boost })
}

fn parse_range(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = single_field_object(pointer, body, "range")?;
    let (field, inner) = object;
    let at = pointer_for(pointer, &field);
    let map = inner.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: at.clone(),
        detail: "a range body must be an object".into(),
    })?;
    let mut lower = Bound::Unbounded;
    let mut upper = Bound::Unbounded;
    let mut format = None;
    let mut boost = 1.0;
    for (key, value) in map {
        match key.as_str() {
            "gte" => lower = Bound::Gte(TermValue::from_json(&pointer_for(&at, key), value)?),
            "gt" => lower = Bound::Gt(TermValue::from_json(&pointer_for(&at, key), value)?),
            "lte" => upper = Bound::Lte(TermValue::from_json(&pointer_for(&at, key), value)?),
            "lt" => upper = Bound::Lt(TermValue::from_json(&pointer_for(&at, key), value)?),
            "format" => {
                format = Some(value.as_str().ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(&at, key),
                    detail: "format must be a string".into(),
                })?
                .to_string())
            }
            "time_zone" => {
                if !value.is_string() {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(&at, key),
                        detail: "time_zone must be a string".into(),
                    });
                }
            }
            "boost" => boost = number_param(&pointer_for(&at, key), value)?,
            other => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(&at, other),
                    detail: format!("unknown parameter [{other}] on a range clause"),
                });
            }
        }
    }
    Ok(QueryNode::Range {
        field,
        lower,
        upper,
        format,
        boost,
    })
}

fn parse_exists(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "exists must be an object".into(),
    })?;
    for key in object.keys() {
        if !matches!(key.as_str(), "field" | "boost") {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: format!("unknown parameter [{key}] on an exists clause"),
            });
        }
    }
    let field = object
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer_for(pointer, "field"),
            detail: "exists needs a field".into(),
        })?
        .to_string();
    let boost = match object.get("boost") {
        Some(value) => number_param(&pointer_for(pointer, "boost"), value)?,
        None => 1.0,
    };
    Ok(QueryNode::Exists { field, boost })
}

fn parse_match(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = single_field_object(pointer, body, "match")?;
    let (field, inner) = object;
    let at = pointer_for(pointer, &field);
    let (query, operator, minimum_should_match, analyzer, boost) = match inner {
        Value::String(text) => (text.clone(), Operator::Or, None, None, 1.0),
        Value::Object(map) => {
            for key in map.keys() {
                if !matches!(
                    key.as_str(),
                    "query" | "operator" | "minimum_should_match" | "analyzer" | "boost"
                ) {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(&at, key),
                        detail: format!("unknown parameter [{key}] on a match clause"),
                    });
                }
            }
            let query = map
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(&at, "query"),
                    detail: "match needs a query string".into(),
                })?
                .to_string();
            let operator = parse_operator(&at, &map)?;
            let minimum_should_match = match map.get("minimum_should_match") {
                Some(value) => Some(ShouldMatch::parse(
                    &pointer_for(&at, "minimum_should_match"),
                    value,
                )?),
                None => None,
            };
            let analyzer = map
                .get("analyzer")
                .and_then(Value::as_str)
                .map(str::to_string);
            let boost = match map.get("boost") {
                Some(value) => number_param(&pointer_for(&at, "boost"), value)?,
                None => 1.0,
            };
            (query, operator, minimum_should_match, analyzer, boost)
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at.clone(),
                detail: format!("match expects a string or object, got {}", json_kind(&other)),
            });
        }
    };
    Ok(QueryNode::Match {
        field,
        query,
        operator,
        minimum_should_match,
        analyzer,
        boost,
    })
}

fn parse_operator(pointer: &str, map: &Map<String, Value>) -> Result<Operator, SearchError> {
    match map.get("operator") {
        None => Ok(Operator::Or),
        Some(Value::String(operator)) if operator == "or" => Ok(Operator::Or),
        Some(Value::String(operator)) if operator == "and" => Ok(Operator::And),
        Some(other) => Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, "operator"),
            detail: format!("operator must be or|and, got {}", json_kind(other)),
        }),
    }
}

fn parse_match_phrase(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = single_field_object(pointer, body, "match_phrase")?;
    let (field, inner) = object;
    let at = pointer_for(pointer, &field);
    let (query, slop, analyzer, boost) = match inner {
        Value::String(text) => (text.clone(), 0, None, 1.0),
        Value::Object(map) => {
            for key in map.keys() {
                if !matches!(key.as_str(), "query" | "slop" | "analyzer" | "boost") {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(&at, key),
                        detail: format!("unknown parameter [{key}] on a match_phrase clause"),
                    });
                }
            }
            let query = map
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(&at, "query"),
                    detail: "match_phrase needs a query string".into(),
                })?
                .to_string();
            let slop = match map.get("slop") {
                None => 0,
                Some(value) => value
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(&at, "slop"),
                        detail: "slop must be a non-negative integer".into(),
                    })?,
            };
            let analyzer = map
                .get("analyzer")
                .and_then(Value::as_str)
                .map(str::to_string);
            let boost = match map.get("boost") {
                Some(value) => number_param(&pointer_for(&at, "boost"), value)?,
                None => 1.0,
            };
            (query, slop, analyzer, boost)
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at.clone(),
                detail: format!(
                    "match_phrase expects a string or object, got {}",
                    json_kind(&other)
                ),
            });
        }
    };
    Ok(QueryNode::MatchPhrase {
        field,
        query,
        slop,
        analyzer,
        boost,
    })
}

fn parse_match_phrase_prefix(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = single_field_object(pointer, body, "match_phrase_prefix")?;
    let (field, inner) = object;
    let at = pointer_for(pointer, &field);
    let (query, slop, max_expansions, analyzer, boost) = match inner {
        Value::String(text) => (text, 0, 50, None, 1.0),
        Value::Object(map) => {
            only_keys(
                &at,
                &map,
                "match_phrase_prefix",
                &["query", "slop", "max_expansions", "analyzer", "boost"],
            )?;
            let query = required_str(&pointer_for(&at, "query"), &map, "query")?;
            let slop = optional_u32(&at, &map, "slop", 0)?;
            let max_expansions = optional_u32(&at, &map, "max_expansions", 50)?;
            let analyzer = optional_str(&map, "analyzer");
            let boost = optional_number(&at, &map, "boost", 1.0)?;
            (query, slop, max_expansions, analyzer, boost)
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at,
                detail: format!(
                    "match_phrase_prefix expects a string or object, got {}",
                    json_kind(&other)
                ),
            })
        }
    };
    Ok(QueryNode::MatchPhrasePrefix {
        field,
        query,
        slop,
        max_expansions,
        analyzer,
        boost,
    })
}

fn parse_match_bool_prefix(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let object = single_field_object(pointer, body, "match_bool_prefix")?;
    let (field, inner) = object;
    let at = pointer_for(pointer, &field);
    let (query, operator, minimum_should_match, analyzer, boost) = match inner {
        Value::String(text) => (text, Operator::Or, None, None, 1.0),
        Value::Object(map) => {
            only_keys(
                &at,
                &map,
                "match_bool_prefix",
                &["query", "operator", "minimum_should_match", "analyzer", "boost"],
            )?;
            let query = required_str(&pointer_for(&at, "query"), &map, "query")?;
            let operator = parse_operator(&at, &map)?;
            let minimum_should_match = match map.get("minimum_should_match") {
                Some(value) => Some(ShouldMatch::parse(
                    &pointer_for(&at, "minimum_should_match"),
                    value,
                )?),
                None => None,
            };
            let analyzer = optional_str(&map, "analyzer");
            let boost = optional_number(&at, &map, "boost", 1.0)?;
            (query, operator, minimum_should_match, analyzer, boost)
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at,
                detail: format!(
                    "match_bool_prefix expects a string or object, got {}",
                    json_kind(&other)
                ),
            })
        }
    };
    Ok(QueryNode::MatchBoolPrefix {
        field,
        query,
        operator,
        minimum_should_match,
        analyzer,
        boost,
    })
}

fn parse_multi_match(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let map = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "multi_match must be an object".into(),
    })?;
    only_keys(
        pointer,
        map,
        "multi_match",
        &[
            "query",
            "fields",
            "type",
            "operator",
            "minimum_should_match",
            "tie_breaker",
            "analyzer",
            "boost",
        ],
    )?;
    let query = required_str(&pointer_for(pointer, "query"), map, "query")?;
    let fields = parse_fields(&pointer_for(pointer, "fields"), map.get("fields"))?;
    let kind = match map.get("type") {
        Some(value) => MultiMatchType::parse(&pointer_for(pointer, "type"), value)?,
        None => MultiMatchType::BestFields,
    };
    let operator = parse_operator(pointer, map)?;
    let minimum_should_match = match map.get("minimum_should_match") {
        Some(value) => Some(ShouldMatch::parse(
            &pointer_for(pointer, "minimum_should_match"),
            value,
        )?),
        None => None,
    };
    let tie_breaker = optional_number(pointer, map, "tie_breaker", 0.0)?;
    if tie_breaker < 0.0 {
        return Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, "tie_breaker"),
            detail: "tie_breaker must be non-negative".into(),
        });
    }
    let analyzer = optional_str(map, "analyzer");
    let boost = optional_number(pointer, map, "boost", 1.0)?;
    // A `fields` pattern is resolved against the mapping at execution time so a
    // wildcard expansion stays truthful to the live mapping.
    if fields.is_empty() {
        return Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, "fields"),
            detail: "multi_match needs at least one field".into(),
        });
    }
    let _ = mapping;
    Ok(QueryNode::MultiMatch {
        fields,
        query,
        kind,
        operator,
        minimum_should_match,
        tie_breaker,
        analyzer,
        boost,
    })
}

fn parse_query_string(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let map = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "query_string must be an object".into(),
    })?;
    only_keys(
        pointer,
        map,
        "query_string",
        &[
            "query",
            "default_field",
            "fields",
            "default_operator",
            "minimum_should_match",
            "analyzer",
            "boost",
            "time_zone",
        ],
    )?;
    let query = required_str(&pointer_for(pointer, "query"), map, "query")?;
    if map.contains_key("fields") && map.contains_key("default_field") {
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "query_string accepts [fields] or [default_field], not both".into(),
        });
    }
    let fields = match map.get("fields") {
        Some(value) => parse_fields(&pointer_for(pointer, "fields"), Some(value))?,
        None => Vec::new(),
    };
    let default_field = optional_str(map, "default_field");
    let default_operator = parse_operator(pointer, map)?;
    let minimum_should_match = match map.get("minimum_should_match") {
        Some(value) => Some(ShouldMatch::parse(
            &pointer_for(pointer, "minimum_should_match"),
            value,
        )?),
        None => None,
    };
    let analyzer = optional_str(map, "analyzer");
    let boost = optional_number(pointer, map, "boost", 1.0)?;
    if map.contains_key("time_zone") {
        let value = &map["time_zone"];
        if !value.is_string() {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, "time_zone"),
                detail: "time_zone must be a string".into(),
            });
        }
    }
    let _ = mapping;
    Ok(QueryNode::StringQuery {
        spec: Box::new(StringQuery {
            query,
            dialect: StringDialect::QueryString,
            fields,
            default_field,
            default_operator,
            minimum_should_match,
            analyzer,
            boost,
        }),
    })
}

fn parse_simple_query_string(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let map = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "simple_query_string must be an object".into(),
    })?;
    only_keys(
        pointer,
        map,
        "simple_query_string",
        &[
            "query",
            "default_field",
            "fields",
            "default_operator",
            "analyzer",
            "boost",
            "flags",
        ],
    )?;
    let query = required_str(&pointer_for(pointer, "query"), map, "query")?;
    if map.contains_key("fields") && map.contains_key("default_field") {
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "simple_query_string accepts [fields] or [default_field], not both".into(),
        });
    }
    let fields = match map.get("fields") {
        Some(value) => parse_fields(&pointer_for(pointer, "fields"), Some(value))?,
        None => Vec::new(),
    };
    let default_field = optional_str(map, "default_field");
    let default_operator = parse_operator(pointer, map)?;
    let analyzer = optional_str(map, "analyzer");
    let boost = optional_number(pointer, map, "boost", 1.0)?;
    if let Some(flags) = map.get("flags") {
        let flags = flags.as_str().ok_or_else(|| SearchError::ParsingError {
            pointer: pointer_for(pointer, "flags"),
            detail: "flags must be a string".into(),
        })?;
        for flag in flags.split('|') {
            if flag != "ALL" && flag != "NONE" && !flag.is_empty() {
                return Err(SearchError::UnsupportedOperation {
                    clause: "simple_query_string".into(),
                    detail: format!(
                        "flag [{flag}] is not implemented in this build; only ALL|NONE is \
                         accepted (matrix row OS-D6-031)"
                    ),
                });
            }
        }
    }
    let _ = mapping;
    Ok(QueryNode::StringQuery {
        spec: Box::new(StringQuery {
            query,
            dialect: StringDialect::Simple,
            fields,
            default_field,
            default_operator,
            minimum_should_match: None,
            analyzer,
            boost,
        }),
    })
}

fn parse_wildcard(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let (field, inner) = single_field_object(pointer, body, "wildcard")?;
    let at = pointer_for(pointer, &field);
    let (value, case_insensitive, boost) = match inner {
        Value::String(text) => (text, false, 1.0),
        Value::Object(map) => {
            only_keys(
                &at,
                &map,
                "wildcard",
                &["value", "wildcard", "case_insensitive", "boost"],
            )?;
            if map.contains_key("rewrite") {
                return Err(SearchError::UnsupportedOperation {
                    clause: "wildcard".into(),
                    detail: "parameter [rewrite] is not implemented; matrix row OS-D6-033".into(),
                });
            }
            let value = match (map.get("value"), map.get("wildcard")) {
                (Some(value), None) | (None, Some(value)) => value
                    .as_str()
                    .ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(&at, "value"),
                        detail: "a wildcard value must be a string".into(),
                    })?
                    .to_string(),
                (Some(_), Some(_)) => {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "wildcard accepts [value] or [wildcard], not both".into(),
                    })
                }
                (None, None) => {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "wildcard needs a value".into(),
                    })
                }
            };
            let case_insensitive = parse_optional_bool(&at, &map, "case_insensitive")?;
            let boost = optional_number(&at, &map, "boost", 1.0)?;
            (value, case_insensitive, boost)
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at,
                detail: format!("wildcard expects a string or object, got {}", json_kind(&other)),
            })
        }
    };
    Ok(QueryNode::Wildcard {
        field,
        value,
        case_insensitive,
        boost,
    })
}

fn parse_regexp(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let (field, inner) = single_field_object(pointer, body, "regexp")?;
    let at = pointer_for(pointer, &field);
    let (value, flags, case_insensitive, boost) = match inner {
        Value::String(text) => (text, RegexFlags::default(), false, 1.0),
        Value::Object(map) => {
            for key in map.keys() {
                match key.as_str() {
                    "value" | "regexp" | "flags" | "case_insensitive" | "boost" => {}
                    "max_determinized_states" | "rewrite" => {
                        return Err(SearchError::UnsupportedOperation {
                            clause: "regexp".into(),
                            detail: format!(
                                "parameter [{key}] is not implemented; matrix row OS-D6-034"
                            ),
                        })
                    }
                    other => {
                        return Err(SearchError::ParsingError {
                            pointer: pointer_for(&at, other),
                            detail: format!("unknown parameter [{other}] on a regexp clause"),
                        })
                    }
                }
            }
            let value = match (map.get("value"), map.get("regexp")) {
                (Some(value), None) | (None, Some(value)) => value
                    .as_str()
                    .ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(&at, "value"),
                        detail: "a regexp value must be a string".into(),
                    })?
                    .to_string(),
                (Some(_), Some(_)) => {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "regexp accepts [value] or [regexp], not both".into(),
                    })
                }
                (None, None) => {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "regexp needs a value".into(),
                    })
                }
            };
            let flags = match map.get("flags") {
                Some(value) => RegexFlags::parse(&pointer_for(&at, "flags"), value)?,
                None => RegexFlags::default(),
            };
            let case_insensitive = parse_optional_bool(&at, &map, "case_insensitive")?;
            let boost = optional_number(&at, &map, "boost", 1.0)?;
            (value, flags, case_insensitive, boost)
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at,
                detail: format!("regexp expects a string or object, got {}", json_kind(&other)),
            })
        }
    };
    Ok(QueryNode::Regexp {
        field,
        value,
        flags,
        case_insensitive,
        boost,
    })
}

fn parse_fuzzy(pointer: &str, body: &Value) -> Result<QueryNode, SearchError> {
    let (field, inner) = single_field_object(pointer, body, "fuzzy")?;
    let at = pointer_for(pointer, &field);
    let (value, fuzziness, prefix_length, max_expansions, transpositions, boost) = match inner {
        Value::String(text) => (text, Fuzziness::auto(), 0, 50, true, 1.0),
        Value::Object(map) => {
            for key in map.keys() {
                match key.as_str() {
                    "value" | "fuzziness" | "prefix_length" | "max_expansions"
                    | "transpositions" | "boost" => {}
                    "rewrite" => {
                        return Err(SearchError::UnsupportedOperation {
                            clause: "fuzzy".into(),
                            detail: "parameter [rewrite] is not implemented; matrix row OS-D6-035"
                                .into(),
                        })
                    }
                    other => {
                        return Err(SearchError::ParsingError {
                            pointer: pointer_for(&at, other),
                            detail: format!("unknown parameter [{other}] on a fuzzy clause"),
                        })
                    }
                }
            }
            let value = required_str(&pointer_for(&at, "value"), &map, "value")?;
            let fuzziness = match map.get("fuzziness") {
                Some(value) => Fuzziness::parse(&pointer_for(&at, "fuzziness"), value)?,
                None => Fuzziness::auto(),
            };
            let prefix_length = optional_u32(&at, &map, "prefix_length", 0)?;
            let max_expansions = optional_u32(&at, &map, "max_expansions", 50)?;
            let transpositions = match map.get("transpositions") {
                None => true,
                Some(Value::Bool(flag)) => *flag,
                Some(other) => {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(&at, "transpositions"),
                        detail: format!("transpositions must be a boolean, got {}", json_kind(other)),
                    })
                }
            };
            let boost = optional_number(&at, &map, "boost", 1.0)?;
            (
                value,
                fuzziness,
                prefix_length,
                max_expansions,
                transpositions,
                boost,
            )
        }
        other => {
            return Err(SearchError::ParsingError {
                pointer: at,
                detail: format!("fuzzy expects a string or object, got {}", json_kind(&other)),
            })
        }
    };
    Ok(QueryNode::Fuzzy {
        field,
        value,
        fuzziness,
        prefix_length,
        max_expansions,
        transpositions,
        boost,
    })
}

fn parse_dis_max(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let map = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "dis_max must be an object".into(),
    })?;
    only_keys(
        pointer,
        map,
        "dis_max",
        &["queries", "tie_breaker", "boost"],
    )?;
    let queries = match map.get("queries") {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                QueryNode::from_json_in(
                    mapping,
                    &pointer_for(&pointer_for(pointer, "queries"), &index.to_string()),
                    item,
                )
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, "queries"),
                detail: "dis_max needs a non-empty queries array".into(),
            })
        }
    };
    let tie_breaker = optional_number(pointer, map, "tie_breaker", 0.0)?;
    let boost = optional_number(pointer, map, "boost", 1.0)?;
    Ok(QueryNode::DisMax {
        queries,
        tie_breaker,
        boost,
    })
}

fn parse_boosting(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let map = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "boosting must be an object".into(),
    })?;
    only_keys(
        pointer,
        map,
        "boosting",
        &["positive", "negative", "negative_boost"],
    )?;
    let positive = match map.get("positive") {
        Some(value) => QueryNode::from_json_in(mapping, &pointer_for(pointer, "positive"), value)?,
        None => {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, "positive"),
                detail: "boosting needs a positive query".into(),
            })
        }
    };
    let negative = match map.get("negative") {
        Some(value) => QueryNode::from_json_in(mapping, &pointer_for(pointer, "negative"), value)?,
        None => {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, "negative"),
                detail: "boosting needs a negative query".into(),
            })
        }
    };
    let negative_boost = map
        .get("negative_boost")
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer_for(pointer, "negative_boost"),
            detail: "boosting needs negative_boost".into(),
        })
        .and_then(|value| number_param(&pointer_for(pointer, "negative_boost"), value))?;
    if !(0.0..=1.0).contains(&negative_boost) {
        return Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, "negative_boost"),
            detail: "negative_boost must be between 0 and 1".into(),
        });
    }
    Ok(QueryNode::Boosting {
        positive: Box::new(positive),
        negative: Box::new(negative),
        negative_boost,
    })
}

/// Documented query families this increment refuses by name, with the matrix
/// row each refusal cites.
pub fn refused_query_family(name: &str) -> Option<&'static str> {
    match name {
        "script" | "script_score" => Some("OS-D6-009"),
        "function_score" => Some("OS-D6-024"),
        "parent_id" => Some("OS-D6-025"),
        "geo_distance" | "geo_bounding_box" | "geo_polygon" | "geo_shape"
        | "geo_distance_feature" => Some("OS-D6-026"),
        "span_near" | "span_term" | "span_or" | "span_not" | "span_first" | "span_multi"
        | "span_containing" | "span_within" | "intervals" => Some("OS-D6-027"),
        "more_like_this" | "percolate" | "rank_feature" | "rank_features" | "pinned"
        | "distance_feature" | "wrapper" => Some("OS-D6-028"),
        _ => None,
    }
}

fn only_keys(
    pointer: &str,
    map: &Map<String, Value>,
    node: &str,
    allowed: &[&str],
) -> Result<(), SearchError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: format!("unknown parameter [{key}] on a {node} clause"),
            });
        }
    }
    Ok(())
}

fn required_str(
    pointer: &str,
    map: &Map<String, Value>,
    key: &str,
) -> Result<String, SearchError> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("{key} must be a string"),
        })
}

fn optional_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_string)
}

fn optional_u32(
    pointer: &str,
    map: &Map<String, Value>,
    key: &str,
    default: u32,
) -> Result<u32, SearchError> {
    match map.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: format!("{key} must be a non-negative integer"),
            }),
    }
}

fn optional_number(
    pointer: &str,
    map: &Map<String, Value>,
    key: &str,
    default: f32,
) -> Result<f32, SearchError> {
    match map.get(key) {
        None => Ok(default),
        Some(value) => number_param(&pointer_for(pointer, key), value),
    }
}

fn parse_fields(
    pointer: &str,
    value: Option<&Value>,
) -> Result<Vec<MultiMatchField>, SearchError> {
    let value = value.ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "fields is required".into(),
    })?;
    match value {
        Value::String(text) => Ok(vec![MultiMatchField::parse(pointer, text)?]),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let at = pointer_for(pointer, &index.to_string());
                let text = item.as_str().ok_or_else(|| SearchError::ParsingError {
                    pointer: at.clone(),
                    detail: "a field pattern must be a string".into(),
                })?;
                MultiMatchField::parse(&at, text)
            })
            .collect(),
        other => Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("fields must be a string or array, got {}", json_kind(other)),
        }),
    }
}

fn parse_bool(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "bool must be an object".into(),
    })?;
    let mut must = Vec::new();
    let mut filter = Vec::new();
    let mut should = Vec::new();
    let mut must_not = Vec::new();
    let mut minimum_should_match = None;
    let mut boost = 1.0;
    for (key, value) in object {
        let at = pointer_for(pointer, key);
        match key.as_str() {
            "must" => must = parse_clause_list(mapping, &at, value)?,
            "filter" => filter = parse_clause_list(mapping, &at, value)?,
            "should" => should = parse_clause_list(mapping, &at, value)?,
            "must_not" => must_not = parse_clause_list(mapping, &at, value)?,
            "minimum_should_match" => {
                minimum_should_match = Some(ShouldMatch::parse(&at, value)?)
            }
            "boost" => boost = number_param(&at, value)?,
            other => {
                return Err(SearchError::ParsingError {
                    pointer: at,
                    detail: format!("unknown parameter [{other}] on a bool clause"),
                });
            }
        }
    }
    Ok(QueryNode::Bool {
        must,
        filter,
        should,
        must_not,
        minimum_should_match,
        boost,
    })
}

fn parse_constant_score(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    body: &Value,
) -> Result<QueryNode, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "constant_score must be an object".into(),
    })?;
    let mut filter = None;
    let mut boost = 1.0;
    for (key, value) in object {
        match key.as_str() {
            "filter" => {
                filter = Some(Box::new(QueryNode::from_json_in(
                    mapping,
                    &pointer_for(pointer, key),
                    value,
                )?))
            }
            "boost" => boost = number_param(&pointer_for(pointer, key), value)?,
            other => {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, other),
                    detail: format!("unknown parameter [{other}] on a constant_score clause"),
                });
            }
        }
    }
    Ok(QueryNode::ConstantScore {
        filter: filter.ok_or_else(|| SearchError::ParsingError {
            pointer: pointer_for(pointer, "filter"),
            detail: "constant_score needs a filter".into(),
        })?,
        boost,
    })
}

fn parse_clause_list(
    mapping: Option<&crate::mapping::IndexMapping>,
    pointer: &str,
    value: &Value,
) -> Result<Vec<QueryNode>, SearchError> {
    match value {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                QueryNode::from_json_in(mapping, &pointer_for(pointer, &index.to_string()), item)
            })
            .collect(),
        Value::Object(_) => Ok(vec![QueryNode::from_json_in(mapping, pointer, value)?]),
        other => Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("expected a clause or an array of clauses, got {}", json_kind(other)),
        }),
    }
}

fn single_field_object(
    pointer: &str,
    body: &Value,
    node: &str,
) -> Result<(String, Value), SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: format!("{node} must be an object"),
    })?;
    if object.len() != 1 {
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("{node} supports exactly one field"),
        });
    }
    let (field, inner) = object.iter().next().expect("one entry");
    Ok((field.clone(), inner.clone()))
}

/// Append one reference token to an RFC 6901 pointer.
pub fn pointer_for(pointer: &str, token: &str) -> String {
    let escaped = token.replace('~', "~0").replace('/', "~1");
    format!("{pointer}/{escaped}")
}

/// A short JSON kind name for messages.
pub fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `sort` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

/// Where documents without a sort value go (`_last`, `_first`, or a value).
#[derive(Debug, Clone, PartialEq)]
pub enum Missing {
    Last,
    First,
    Value(TermValue),
}

impl Missing {
    /// The two documented spellings (`_last`, `_first`).
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "_last" => Some(Self::Last),
            "_first" => Some(Self::First),
            _ => None,
        }
    }
}

/// How a multi-valued sort field is reduced (`FR-OS-603`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortMode {
    #[default]
    Min,
    Max,
    Sum,
    Avg,
    Median,
}

impl SortMode {
    pub fn parse(pointer: &str, value: &str) -> Result<Self, SearchError> {
        match value {
            "min" => Ok(Self::Min),
            "max" => Ok(Self::Max),
            "sum" => Ok(Self::Sum),
            "avg" => Ok(Self::Avg),
            "median" => Ok(Self::Median),
            other => Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "mode must be min|max|sum|avg|median, got [{other}]"
                ),
            }),
        }
    }

    /// Reduce the stored values of one document. This build stores at most one
    /// doc value per document, so every mode returns that value; the reduction
    /// is still the documented one for the day a column holds more.
    pub fn reduce(self, mut values: Vec<f64>) -> Option<f64> {
        if values.is_empty() {
            return None;
        }
        values.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
        Some(match self {
            Self::Min => values[0],
            Self::Max => *values.last().expect("non-empty"),
            Self::Sum => values.iter().sum(),
            Self::Avg => values.iter().sum::<f64>() / values.len() as f64,
            Self::Median => {
                let mid = values.len() / 2;
                if values.len() % 2 == 0 {
                    (values[mid - 1] + values[mid]) / 2.0
                } else {
                    values[mid]
                }
            }
        })
    }
}

/// One sort clause: `_score`, `_doc`, or a mapped field.
#[derive(Debug, Clone, PartialEq)]
pub enum SortKind {
    Score,
    Doc,
    Field(String),
}

/// One parsed `sort` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct SortSpec {
    pub kind: SortKind,
    pub order: SortOrder,
    pub missing: Missing,
    pub mode: SortMode,
}

impl SortSpec {
    pub fn score() -> Self {
        Self {
            kind: SortKind::Score,
            order: SortOrder::Desc,
            missing: Missing::Last,
            mode: SortMode::Min,
        }
    }

    pub fn doc() -> Self {
        Self {
            kind: SortKind::Doc,
            order: SortOrder::Asc,
            missing: Missing::Last,
            mode: SortMode::Min,
        }
    }
}

/// `_source` filtering. Filtering is applied on read; the stored bytes are
/// never rewritten (`FR-OS-313`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFilter {
    pub enabled: bool,
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
}

impl Default for SourceFilter {
    fn default() -> Self {
        Self::all()
    }
}

impl SourceFilter {
    pub fn all() -> Self {
        Self {
            enabled: true,
            includes: Vec::new(),
            excludes: Vec::new(),
        }
    }

    pub fn disabled() -> Self {
        Self {
            enabled: false,
            includes: Vec::new(),
            excludes: Vec::new(),
        }
    }

    /// Parse the `_source` body value (`false`, a string, an array, or an
    /// `{includes, excludes}` object).
    pub fn from_json(pointer: &str, value: &Value) -> Result<Self, SearchError> {
        match value {
            Value::Bool(false) => Ok(Self::disabled()),
            Value::Bool(true) => Ok(Self::all()),
            Value::String(pattern) => Ok(Self {
                enabled: true,
                includes: vec![pattern.clone()],
                excludes: Vec::new(),
            }),
            Value::Array(items) => Ok(Self {
                enabled: true,
                includes: items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        item.as_str().map(str::to_string).ok_or_else(|| {
                            SearchError::ParsingError {
                                pointer: pointer_for(pointer, &index.to_string()),
                                detail: "a _source include must be a string".into(),
                            }
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                excludes: Vec::new(),
            }),
            Value::Object(map) => {
                let mut filter = Self::all();
                for (key, value) in map {
                    match key.as_str() {
                        "includes" => filter.includes = string_list(&pointer_for(pointer, key), value)?,
                        "excludes" => filter.excludes = string_list(&pointer_for(pointer, key), value)?,
                        other => {
                            return Err(SearchError::ParsingError {
                                pointer: pointer_for(pointer, other),
                                detail: format!("unknown _source parameter [{other}]"),
                            });
                        }
                    }
                }
                Ok(filter)
            }
            other => Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!(
                    "_source must be a boolean, string, array or object, got {}",
                    json_kind(other)
                ),
            }),
        }
    }
}

fn string_list(pointer: &str, value: &Value) -> Result<Vec<String>, SearchError> {
    match value {
        Value::String(text) => Ok(vec![text.clone()]),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                item.as_str().map(str::to_string).ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, &index.to_string()),
                    detail: "expected a string".into(),
                })
            })
            .collect(),
        other => Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("expected a string or array of strings, got {}", json_kind(other)),
        }),
    }
}

/// `track_total_hits`: exact, disabled, or capped at an integer (`FR-OS-616`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackTotal {
    /// Exact count, `relation: eq`.
    Exact,
    /// Do not count beyond the returned page; `relation: gte` when truncated.
    Disabled,
    /// Count at most `n`; `relation: gte` when the exact count exceeds `n`.
    Cap(u32),
}

impl Default for TrackTotal {
    fn default() -> Self {
        Self::Exact
    }
}

impl TrackTotal {
    /// The reported `hits.total.value`/`relation` for an exact match count.
    pub fn report(&self, total: usize, from: u32, size: u32) -> (u64, &'static str) {
        match *self {
            Self::Exact => (total as u64, "eq"),
            Self::Disabled => {
                let window = from as u64 + size as u64;
                if total as u64 <= window {
                    (total as u64, "eq")
                } else {
                    (window, "gte")
                }
            }
            Self::Cap(cap) => {
                if total as u64 <= cap as u64 {
                    (total as u64, "eq")
                } else {
                    (cap as u64, "gte")
                }
            }
        }
    }
}

/// A `pit` body reference: the id of an open point-in-time and the keep-alive
/// that renews it (`FR-OS-604`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PitRef {
    pub id: String,
    pub keep_alive: Option<String>,
}

/// A parsed `_search` request for Increment 1/2.
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: QueryNode,
    /// True when the body declared `query`. A pure top-level `knn` request must
    /// not inherit the default `match_all` as an extra scored clause.
    pub query_explicit: bool,
    /// True when the body or a query parameter declared `size`, so a pure-k-NN
    /// request can default its page to the largest `k` without overriding an
    /// explicit size.
    pub size_explicit: bool,
    /// The `knn` clause(s) of the body (`FR-OS-803`).
    pub knn: Vec<crate::vector::query::KnnClause>,
    pub from: u32,
    pub size: u32,
    pub sort: Vec<SortSpec>,
    pub source: SourceFilter,
    pub aggs: std::collections::BTreeMap<String, crate::aggs::Aggregation>,
    pub timeout: Option<std::time::Duration>,
    pub explain: bool,
    pub track_total_hits: TrackTotal,
    pub terminate_after: Option<u32>,
    pub search_after: Option<Vec<TermValue>>,
    /// A pinned point-in-time this request searches (`FR-OS-604`). When set,
    /// the request runs over the PIT's pinned generation, not the live one.
    pub pit: Option<PitRef>,
    /// `?search_pipeline=`: accepted and reported; no processor registry exists
    /// before Increment 11, so a named id is refused by name (`FR-OS-619`).
    pub search_pipeline: Option<String>,
    /// The raw body length, charged to the `in_flight_requests` breaker.
    pub body_bytes: usize,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: QueryNode::match_all(),
            query_explicit: false,
            size_explicit: false,
            knn: Vec::new(),
            from: 0,
            size: 10,
            sort: vec![SortSpec::score()],
            source: SourceFilter::all(),
            aggs: std::collections::BTreeMap::new(),
            timeout: None,
            explain: false,
            track_total_hits: TrackTotal::Exact,
            terminate_after: None,
            search_after: None,
            pit: None,
            search_pipeline: None,
            body_bytes: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(body: Value) -> QueryNode {
        QueryNode::from_json("", &body).expect("parses")
    }

    /// T044: every Increment-1 node round-trips through JSON.
    #[test]
    fn increment_1_nodes_round_trip_through_json() {
        let nodes = vec![
            node(json!({"match_all": {}})),
            node(json!({"match_all": {"boost": 2.5}})),
            node(json!({"term": {"kind": "book"}})),
            node(json!({"term": {"kind": {"value": "book", "boost": 3.0, "case_insensitive": true}}})),
            node(json!({"terms": {"kind": ["book", "film", 7]}})),
            node(json!({"ids": {"values": ["a", "b"]}})),
            node(json!({"range": {"year": {"gte": 2000, "lt": 2020, "format": "yyyy"}}})),
            node(json!({"exists": {"field": "title"}})),
            node(json!({"match": {"title": {"query": "quick fox", "operator": "and", "analyzer": "standard"}}})),
            node(json!({"match_phrase": {"title": {"query": "quick fox", "slop": 2}}})),
            node(json!({"bool": {"must": [{"term": {"a": "b"}}], "should": [{"term": {"c": "d"}}], "must_not": [{"match_all": {}}], "minimum_should_match": 1}})),
            node(json!({"constant_score": {"filter": {"term": {"kind": "book"}}, "boost": 4.0}})),
        ];
        for node in nodes {
            let encoded = node.to_json();
            let decoded = QueryNode::from_json("", &encoded)
                .unwrap_or_else(|error| panic!("{encoded}: {error}"));
            assert_eq!(decoded, node, "{encoded}");
            assert_eq!(
                QueryNode::from_json("", &decoded.to_json()).unwrap(),
                node,
                "second round trip is stable"
            );
        }
    }

    /// `T086`: the AST round-trip is a property of composition, not a fixture.
    ///
    /// Leaves, compounds and mutation operators are combined in a deterministic
    /// sweep (no RNG): each generated tree must survive
    /// `JSON -> node -> JSON -> node` unchanged, including a second round trip.
    #[test]
    fn composed_query_trees_round_trip_through_json() {
        let leaves = [
            json!({"match_all": {}}),
            json!({"term": {"kind": "book"}}),
            json!({"match": {"title": "quick fox"}}),
            json!({"range": {"year": {"gte": 2000}}}),
            json!({"exists": {"field": "title"}}),
            json!({"wildcard": {"kind": "bo*k"}}),
            json!({"fuzzy": {"title": {"value": "quik", "fuzziness": 1}}}),
        ];
        #[derive(Clone, Copy)]
        enum Shape {
            Must,
            Should,
            MustNot,
            Filter,
        }
        let shapes = [Shape::Must, Shape::Should, Shape::MustNot, Shape::Filter];
        let mut generated = 0usize;
        for (index, leaf) in leaves.iter().enumerate() {
            for shape in shapes {
                for boost in [1.0f32, 2.5] {
                    let mut body = serde_json::Map::new();
                    let clause = match shape {
                        Shape::Must => "must",
                        Shape::Should => "should",
                        Shape::MustNot => "must_not",
                        Shape::Filter => "filter",
                    };
                    body.insert(clause.into(), json!([leaf, leaves[(index + 1) % leaves.len()]]));
                    if boost != 1.0 {
                        body.insert("boost".into(), json!(boost));
                    }
                    let wrapped = match index % 3 {
                        0 => json!({ "bool": body }),
                        1 => json!({ "dis_max": { "queries": [leaf, leaves[(index + 2) % leaves.len()]], "tie_breaker": 0.3 } }),
                        _ => json!({ "constant_score": { "filter": leaf, "boost": boost } }),
                    };
                    let first = QueryNode::from_json("", &wrapped)
                        .unwrap_or_else(|error| panic!("{wrapped}: {error}"));
                    let decoded = QueryNode::from_json("", &first.to_json())
                        .unwrap_or_else(|error| panic!("{}: {error}", first.to_json()));
                    assert_eq!(decoded, first, "{}", first.to_json());
                    assert_eq!(
                        QueryNode::from_json("", &decoded.to_json()).unwrap(),
                        first,
                        "second round trip is stable"
                    );
                    generated += 1;
                }
            }
        }
        assert_eq!(generated, leaves.len() * shapes.len() * 2);
    }

    /// T044: an unlisted node name is refused by name.
    ///
    /// `wildcard` is a real node since Increment 2 (`T080`), so the probe names
    /// a clause outside every increment's set to keep the assertion strength.
    #[test]
    fn an_unlisted_node_name_is_refused() {
        let error = QueryNode::from_json("/query", &json!({"unlisted": {"f": "a*"}})).unwrap_err();
        assert!(
            matches!(
                error,
                SearchError::UnknownQueryType { ref name, ref pointer }
                    if name == "unlisted" && pointer == "/query/unlisted"
            ),
            "{error}"
        );
    }

    /// T044: an unknown parameter carries the JSON pointer to the fault.
    #[test]
    fn an_unknown_parameter_carries_its_pointer() {
        let error = QueryNode::from_json(
            "/query",
            &json!({"match": {"title": {"query": "x", "fuzziness": "AUTO"}}}),
        )
        .unwrap_err();
        match error {
            SearchError::ParsingError { pointer, .. } => {
                assert_eq!(pointer, "/query/match/title/fuzziness");
            }
            other => panic!("expected ParsingError, got {other:?}"),
        }
    }

    /// T044: a bool with no clauses is `match_all`, and an empty `must_not` has
    /// no effect.
    #[test]
    fn an_empty_bool_matches_all() {
        let empty = node(json!({"bool": {}}));
        assert!(matches!(
            empty,
            QueryNode::Bool {
                ref must,
                ref filter,
                ref should,
                ref must_not,
                ..
            } if must.is_empty() && filter.is_empty() && should.is_empty() && must_not.is_empty()
        ));
    }
}
