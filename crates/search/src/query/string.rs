//! `query_string` / `simple_query_string` lowering (`T080`; `FR-OS-602`).
//!
//! Both clauses are a real mini-parser over the query text, not a substring
//! match: `field:value`, unary `+`/`-`, `NOT`, `AND`/`OR`, parentheses, quoted
//! phrases, `*`/`?` wildcards, `[a TO b]`/`{a TO b}` ranges, `~N` fuzziness and
//! `^boost`. The parser lowers the text into the one [`QueryNode`] tree at parse
//! time (the AST keeps the original text for `_explain`), so the executor has a
//! single representation and nothing is silently dropped.
//!
//! A term that cannot be parsed is [`SearchError::ParsingError`] naming the
//! **byte offset** in the query string where the parser stopped.

use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};

use super::ast::{
    Bound, Fuzziness, MultiMatchField, Operator, QueryNode, ShouldMatch, TermValue,
};

/// Everything one `query_string`/`simple_query_string` clause carries.
pub struct StringSpec<'a> {
    pub query: &'a str,
    pub fields: Vec<MultiMatchField>,
    pub default_field: Option<&'a str>,
    pub default_operator: Operator,
    pub minimum_should_match: Option<ShouldMatch>,
    pub analyzer: Option<&'a str>,
    pub boost: f32,
    pub mapping: Option<&'a IndexMapping>,
}

/// Lower a `query_string` body.
pub fn lower_query_string(spec: StringSpec<'_>) -> Result<QueryNode, SearchError> {
    lower(spec, Dialect::QueryString)
}

/// Lower a `simple_query_string` body.
pub fn lower_simple_query_string(spec: StringSpec<'_>) -> Result<QueryNode, SearchError> {
    lower(spec, Dialect::Simple)
}

fn lower(spec: StringSpec<'_>, dialect: Dialect) -> Result<QueryNode, SearchError> {
    let mut parser = Parser {
        src: spec.query,
        bytes: spec.query.as_bytes(),
        pos: 0,
        dialect,
        spec: &spec,
        group_fields: None,
    };
    parser.skip_ws();
    if parser.eof() {
        return Err(parser.error(0, "the query string is empty"));
    }
    let node = parser.parse_or()?;
    parser.skip_ws();
    if !parser.eof() {
        return Err(parser.error(parser.pos, "unexpected trailing input"));
    }
    let node = if (spec.boost - 1.0).abs() < f32::EPSILON {
        node
    } else {
        node.boosted(spec.boost)
    };
    Ok(match spec.minimum_should_match.clone() {
        Some(minimum) => apply_minimum(node, minimum),
        None => node,
    })
}

/// Set the top-level `minimum_should_match` on the lowered bool.
fn apply_minimum(node: QueryNode, minimum: ShouldMatch) -> QueryNode {
    match node {
        QueryNode::Bool {
            must,
            filter,
            should,
            must_not,
            boost,
            ..
        } => {
            if should.is_empty() {
                // `minimum_should_match` without should clauses is a no-op in
                // the documented semantics; keep the tree intact.
                return QueryNode::Bool {
                    must,
                    filter,
                    should,
                    must_not,
                    minimum_should_match: None,
                    boost,
                };
            }
            QueryNode::Bool {
                must,
                filter,
                should,
                must_not,
                minimum_should_match: Some(minimum),
                boost,
            }
        }
        other => other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    QueryString,
    Simple,
}

/// How a clause joined the surrounding bool.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Modifier {
    None,
    Must,
    MustNot,
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    dialect: Dialect,
    spec: &'a StringSpec<'a>,
    /// `field:(a OR b)`: the field patterns in force while the group is parsed.
    group_fields: Option<Vec<MultiMatchField>>,
}

impl<'a> Parser<'a> {
    fn error(&self, offset: usize, detail: impl Into<String>) -> SearchError {
        SearchError::ParsingError {
            pointer: format!("/query_string/offset/{offset}"),
            detail: format!("{} at byte offset {offset}", detail.into()),
        }
    }

    fn eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        Some(byte)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn starts_word(&self, word: &str) -> bool {
        let rest = &self.src[self.pos..];
        if !rest.starts_with(word) {
            return false;
        }
        match rest.as_bytes().get(word.len()) {
            None => true,
            Some(byte) => !is_word_byte(*byte),
        }
    }

    fn parse_or(&mut self) -> Result<QueryNode, SearchError> {
        let mut clauses = vec![self.parse_and()?];
        loop {
            self.skip_ws();
            let is_or = match self.dialect {
                Dialect::QueryString => self.starts_word("OR"),
                Dialect::Simple => self.peek() == Some(b'|'),
            };
            if !is_or {
                break;
            }
            if self.dialect == Dialect::QueryString {
                self.pos += 2;
            } else {
                self.pos += 1;
            }
            clauses.push(self.parse_and()?);
        }
        if clauses.len() == 1 {
            return Ok(clauses.pop().expect("one clause"));
        }
        Ok(QueryNode::Bool {
            must: Vec::new(),
            filter: Vec::new(),
            should: clauses,
            must_not: Vec::new(),
            minimum_should_match: Some(ShouldMatch::Count(1)),
            boost: 1.0,
        })
    }

    fn parse_and(&mut self) -> Result<QueryNode, SearchError> {
        let mut must = Vec::new();
        let mut should = Vec::new();
        let mut must_not = Vec::new();
        let mut all_must = self.spec.default_operator == Operator::And;
        let mut count = 0usize;

        loop {
            self.skip_ws();
            if self.eof() || self.peek() == Some(b')') {
                break;
            }
            if self.dialect == Dialect::QueryString && self.starts_word("OR") {
                break;
            }
            if self.dialect == Dialect::Simple && self.peek() == Some(b'|') {
                break;
            }
            let explicit_and = if self.dialect == Dialect::QueryString {
                self.starts_word("AND")
            } else {
                false
            };
            if explicit_and {
                if count == 0 {
                    return Err(self.error(self.pos, "[AND] needs a left-hand clause"));
                }
                self.pos += 3;
                // An explicit `AND` makes the clauses to its left required, not
                // optional: `a AND b` is `must` even when the default operator
                // is `OR`.
                if !all_must {
                    must.append(&mut should);
                    all_must = true;
                }
                self.skip_ws();
            }
            let (modifier, node) = self.parse_unary()?;
            count += 1;
            match modifier {
                Modifier::Must => must.push(node),
                Modifier::MustNot => must_not.push(node),
                Modifier::None => {
                    if all_must || explicit_and {
                        must.push(node);
                    } else {
                        should.push(node);
                    }
                }
            }
        }

        if count == 0 {
            return Err(self.error(self.pos, "expected a clause"));
        }
        if must.len() + should.len() + must_not.len() == 1 && must_not.is_empty() {
            return Ok(must.pop().or_else(|| should.pop()).expect("one clause"));
        }
        if must.is_empty() && should.is_empty() && !must_not.is_empty() {
            // `-x` alone: every document except the matching ones.
            return Ok(QueryNode::Bool {
                must,
                filter: Vec::new(),
                should,
                must_not,
                minimum_should_match: None,
                boost: 1.0,
            });
        }
        let minimum_should_match = if should.is_empty() {
            None
        } else {
            Some(ShouldMatch::Count(1))
        };
        Ok(QueryNode::Bool {
            must,
            filter: Vec::new(),
            should,
            must_not,
            minimum_should_match,
            boost: 1.0,
        })
    }

    fn parse_unary(&mut self) -> Result<(Modifier, QueryNode), SearchError> {
        self.skip_ws();
        let mut modifier = Modifier::None;
        match self.peek() {
            Some(b'+') => {
                self.pos += 1;
                modifier = Modifier::Must;
            }
            Some(b'-') => {
                self.pos += 1;
                modifier = Modifier::MustNot;
            }
            _ => {}
        }
        self.skip_ws();
        if self.dialect == Dialect::QueryString && self.starts_word("NOT") {
            self.pos += 3;
            modifier = Modifier::MustNot;
            self.skip_ws();
        }
        let node = self.parse_primary()?;
        Ok((modifier, node))
    }

    fn parse_primary(&mut self) -> Result<QueryNode, SearchError> {
        self.skip_ws();
        match self.peek() {
            Some(b'(') => {
                self.pos += 1;
                let node = self.parse_or()?;
                self.skip_ws();
                if self.peek() != Some(b')') {
                    return Err(self.error(self.pos, "unbalanced [)]"));
                }
                self.pos += 1;
                return Ok(node);
            }
            None => return Err(self.error(self.pos, "expected a clause")),
            _ => {}
        }

        // `field:` — a bare word immediately followed by `:` (no whitespace).
        let saved = self.pos;
        let word = self.read_bare();
        if !word.is_empty() && self.peek() == Some(b':') {
            self.pos += 1;
            self.skip_ws();
            let fields: Vec<MultiMatchField> = self
                .expand_patterns(&[word])
                .into_iter()
                .map(MultiMatchField::plain)
                .collect();
            let previous = self.group_fields.replace(fields);
            let node = self.parse_primary()?;
            self.group_fields = previous;
            return Ok(node);
        }
        self.pos = saved;

        match self.peek() {
            Some(b'"') => {
                let at = self.pos;
                let phrase = self.read_quoted()?;
                if phrase.is_empty() {
                    return Err(self.error(at, "an empty quoted phrase is not a clause"));
                }
                self.lower_value(&phrase, ValueKind::Phrase, 1.0, at)
            }
            Some(b'[') | Some(b'{') => self.parse_range(),
            _ => {
                let at = self.pos;
                let mut token = self.read_bare();
                if token.is_empty() {
                    return Err(self.error(self.pos, "expected a term"));
                }
                let mut value_boost = 1.0f32;
                let mut fuzzy = None;
                if let Some((head, boost)) = split_boost(&token) {
                    value_boost = boost.parse().map_err(|_| {
                        self.error(at, format!("boost [{boost}] is not a number"))
                    })?;
                    token = head.to_string();
                }
                if self.dialect == Dialect::Simple {
                    if let Some((head, distance)) = split_fuzzy(&token) {
                        let distance: u32 = distance.parse().map_err(|_| {
                            self.error(at, format!("fuzziness [{distance}] is not an integer"))
                        })?;
                        if distance > 2 {
                            return Err(self.error(at, "fuzziness is at most 2"));
                        }
                        fuzzy = Some(distance);
                        token = head.to_string();
                    }
                }
                if token.is_empty() {
                    return Err(self.error(at, "expected a term"));
                }
                let kind = if fuzzy.is_some() {
                    ValueKind::Fuzzy(fuzzy.expect("checked"))
                } else if token.contains('*') || token.contains('?') {
                    ValueKind::Wildcard
                } else {
                    ValueKind::Term
                };
                self.lower_value(&token, kind, value_boost, at)
            }
        }
    }

    fn parse_range(&mut self) -> Result<QueryNode, SearchError> {
        let at = self.pos;
        let inclusive_low = self.peek() == Some(b'[');
        self.pos += 1;
        let start = self.pos;
        // `[a TO b]`, `{a TO b}`, and the mixed forms `[a TO b}` / `{a TO b]`
        // are all legal; each bracket sets its own end's inclusivity.
        let mut inclusive_high = None;
        while let Some(byte) = self.peek() {
            if byte == b']' || byte == b'}' {
                inclusive_high = Some(byte == b']');
                break;
            }
            self.pos += 1;
        }
        let Some(inclusive_high) = inclusive_high else {
            return Err(self.error(at, "unterminated range"));
        };
        let body = &self.src[start..self.pos];
        self.pos += 1;
        let (low, high) = body.split_once(" TO ").ok_or_else(|| {
            self.error(at, "a range needs [lower TO upper]")
        })?;
        let low = low.trim();
        let high = high.trim();
        let fields = self.fields_in_force();
        let mut nodes = Vec::with_capacity(fields.len());
        for (field, field_boost) in fields {
            nodes.push(self.range_node(
                &field,
                low,
                high,
                inclusive_low,
                inclusive_high,
                1.0 * field_boost,
                at,
            )?);
        }
        Ok(combine_fields(nodes))
    }

    fn range_node(
        &self,
        field: &str,
        low: &str,
        high: &str,
        inclusive_low: bool,
        inclusive_high: bool,
        boost: f32,
        at: usize,
    ) -> Result<QueryNode, SearchError> {
        let ty = self.field_type(field);
        let bound = |text: &str| -> Result<Bound, SearchError> {
            if text == "*" {
                return Ok(Bound::Unbounded);
            }
            Ok(Bound::Gte(self.term_value(ty, text, at)?))
        };
        let lower = bound(low)?;
        let upper = match bound(high)? {
            Bound::Unbounded => Bound::Unbounded,
            Bound::Gte(value) => Bound::Lte(value),
            other => other,
        };
        // `{`/`}` exclude the endpoints; `Gte`/`Lte` become `Gt`/`Lt`.
        let lower = if inclusive_low {
            lower
        } else {
            match lower {
                Bound::Gte(value) => Bound::Gt(value),
                other => other,
            }
        };
        let upper = if inclusive_high {
            upper
        } else {
            match upper {
                Bound::Lte(value) => Bound::Lt(value),
                other => other,
            }
        };
        Ok(QueryNode::Range {
            field: field.to_string(),
            lower,
            upper,
            format: None,
            boost,
        })
    }

    fn term_value(
        &self,
        ty: Option<FieldTypeId>,
        text: &str,
        at: usize,
    ) -> Result<TermValue, SearchError> {
        Ok(match ty {
            Some(FieldTypeId::Long)
            | Some(FieldTypeId::Integer)
            | Some(FieldTypeId::Double)
            | Some(FieldTypeId::Float) => {
                if let Ok(int) = text.parse::<i64>() {
                    TermValue::Int(int)
                } else if let Ok(float) = text.parse::<f64>() {
                    TermValue::Float(float)
                } else {
                    return Err(self.error(
                        at,
                        format!("[{text}] is not numeric for the mapped field"),
                    ));
                }
            }
            Some(FieldTypeId::Boolean) => match text {
                "true" => TermValue::Bool(true),
                "false" => TermValue::Bool(false),
                other => {
                    return Err(self.error(at, format!("[{other}] is not a boolean")));
                }
            },
            _ => TermValue::Str(text.to_string()),
        })
    }

    fn lower_value(
        &self,
        value: &str,
        kind: ValueKind,
        boost: f32,
        at: usize,
    ) -> Result<QueryNode, SearchError> {
        let fields = self.fields_in_force();
        let mut nodes = Vec::with_capacity(fields.len());
        for (field, field_boost) in fields {
            let ty = self.field_type(&field);
            let boost = boost * field_boost;
            nodes.push(match kind {
                ValueKind::Phrase => self.phrase_node(&field, ty, value, boost),
                ValueKind::Term => self.term_node(&field, ty, value, boost, at)?,
                ValueKind::Wildcard => self.wildcard_node(&field, ty, value, boost),
                ValueKind::Fuzzy(distance) => self.fuzzy_node(&field, ty, value, distance, boost),
            });
        }
        Ok(combine_fields(nodes))
    }

    fn phrase_node(
        &self,
        field: &str,
        ty: Option<FieldTypeId>,
        value: &str,
        boost: f32,
    ) -> QueryNode {
        match ty {
            Some(FieldTypeId::Text) | Some(FieldTypeId::MatchOnlyText) | None => {
                QueryNode::MatchPhrase {
                    field: field.to_string(),
                    query: value.to_string(),
                    slop: 0,
                    analyzer: self.spec.analyzer.map(str::to_string),
                    boost,
                }
            }
            _ => QueryNode::Term {
                field: field.to_string(),
                value: TermValue::Str(value.to_string()),
                boost,
                case_insensitive: false,
            },
        }
    }

    fn term_node(
        &self,
        field: &str,
        ty: Option<FieldTypeId>,
        value: &str,
        boost: f32,
        at: usize,
    ) -> Result<QueryNode, SearchError> {
        Ok(match ty {
            Some(FieldTypeId::Text) | Some(FieldTypeId::MatchOnlyText) | None => QueryNode::Match {
                field: field.to_string(),
                query: value.to_string(),
                operator: Operator::Or,
                minimum_should_match: None,
                analyzer: self.spec.analyzer.map(str::to_string),
                boost,
            },
            _ => QueryNode::Term {
                field: field.to_string(),
                value: self.term_value(ty, value, at)?,
                boost,
                case_insensitive: false,
            },
        })
    }

    fn wildcard_node(
        &self,
        field: &str,
        ty: Option<FieldTypeId>,
        value: &str,
        boost: f32,
    ) -> QueryNode {
        QueryNode::Wildcard {
            field: field.to_string(),
            value: value.to_string(),
            case_insensitive: matches!(
                ty,
                Some(FieldTypeId::Keyword) | Some(FieldTypeId::Wildcard) | None
            ),
            boost,
        }
    }

    fn fuzzy_node(
        &self,
        field: &str,
        ty: Option<FieldTypeId>,
        value: &str,
        distance: u32,
        boost: f32,
    ) -> QueryNode {
        let _ = ty;
        QueryNode::Fuzzy {
            field: field.to_string(),
            value: value.to_string(),
            fuzziness: Fuzziness::Fixed(distance),
            prefix_length: 0,
            max_expansions: 50,
            transpositions: true,
            boost,
        }
    }

    fn fields_in_force(&self) -> Vec<(String, f32)> {
        let patterns: Vec<MultiMatchField> = match &self.group_fields {
            Some(fields) => fields.clone(),
            None if !self.spec.fields.is_empty() => self.spec.fields.clone(),
            None => vec![MultiMatchField::plain(
                self.spec.default_field.unwrap_or("*"),
            )],
        };
        let mut out = Vec::new();
        for pattern in patterns {
            for field in self.expand_patterns(&[pattern.field.clone()]) {
                out.push((field, pattern.boost));
            }
        }
        out.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.partial_cmp(&right.1).unwrap_or(std::cmp::Ordering::Equal))
        });
        out.dedup();
        out
    }

    fn expand_patterns(&self, patterns: &[String]) -> Vec<String> {
        let Some(mapping) = self.spec.mapping else {
            return patterns.to_vec();
        };
        let mut out = Vec::new();
        for pattern in patterns {
            if pattern.contains('*') || pattern.contains('?') {
                let mut matched: Vec<String> = mapping
                    .leaf_paths()
                    .into_iter()
                    .filter(|path| glob_match(pattern, path) && textual_path(mapping, path))
                    .collect();
                matched.sort();
                matched.dedup();
                out.extend(matched);
            } else {
                out.push(pattern.clone());
            }
        }
        out
    }

    fn field_type(&self, field: &str) -> Option<FieldTypeId> {
        self.spec
            .mapping
            .and_then(|mapping| mapping.effective_field(field))
            .map(|(_, mapper)| mapper.field_type)
    }

    /// Read a bare token, honouring `\` escapes. `*`, `?`, `.`, `:` and `-`
    /// stay in the token; whitespace, parentheses, quotes and range brackets
    /// end it.
    fn read_bare(&mut self) -> String {
        let mut out = String::new();
        while let Some(byte) = self.peek() {
            match byte {
                b'\\' => {
                    self.pos += 1;
                    if let Some(escaped) = self.bump() {
                        out.push(escaped as char);
                    }
                }
                b' ' | b'\t' | b'\n' | b'\r' | b'(' | b')' | b'"' | b'[' | b']' | b'{' | b'}' => {
                    break
                }
                b'|' if self.dialect == Dialect::Simple => break,
                b':' => break,
                _ => {
                    // Multi-byte UTF-8: copy the whole character.
                    let start = self.pos;
                    let character = self.src[start..].chars().next().expect("one char");
                    self.pos += character.len_utf8();
                    out.push(character);
                }
            }
        }
        out
    }

    fn read_quoted(&mut self) -> Result<String, SearchError> {
        let at = self.pos;
        debug_assert_eq!(self.peek(), Some(b'"'));
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Err(self.error(at, "unterminated quoted phrase")),
                Some(b'\\') => {
                    if let Some(escaped) = self.bump() {
                        out.push(escaped as char);
                    }
                }
                Some(b'"') => return Ok(out),
                Some(_) => {
                    self.pos -= 1;
                    let character = self.src[self.pos..].chars().next().expect("one char");
                    self.pos += character.len_utf8();
                    out.push(character);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ValueKind {
    Term,
    Phrase,
    Wildcard,
    Fuzzy(u32),
}

fn split_boost(token: &str) -> Option<(&str, &str)> {
    // `^` only introduces a boost when a number follows the last `^`.
    let (head, boost) = token.rsplit_once('^')?;
    if head.is_empty() || boost.parse::<f32>().is_err() {
        return None;
    }
    Some((head, boost))
}

fn split_fuzzy(token: &str) -> Option<(&str, &str)> {
    let (head, distance) = token.rsplit_once('~')?;
    if head.is_empty() {
        return None;
    }
    if distance.is_empty() {
        return Some((head, "1"));
    }
    if distance.chars().all(|character| character.is_ascii_digit()) {
        return Some((head, distance));
    }
    None
}

fn combine_fields(mut nodes: Vec<QueryNode>) -> QueryNode {
    match nodes.len() {
        0 => QueryNode::Bool {
            must: Vec::new(),
            filter: Vec::new(),
            should: Vec::new(),
            must_not: Vec::new(),
            minimum_should_match: Some(ShouldMatch::Count(1)),
            boost: 1.0,
        },
        1 => nodes.pop().expect("one node"),
        _ => QueryNode::Bool {
            must: Vec::new(),
            filter: Vec::new(),
            should: nodes,
            must_not: Vec::new(),
            minimum_should_match: Some(ShouldMatch::Count(1)),
            boost: 1.0,
        },
    }
}

pub(crate) fn searchable_path(mapping: &IndexMapping, path: &str) -> bool {
    match mapping
        .effective_field(path)
        .map(|(_, mapper)| mapper.field_type)
    {
        Some(FieldTypeId::Text)
        | Some(FieldTypeId::MatchOnlyText)
        | Some(FieldTypeId::Keyword)
        | Some(FieldTypeId::ConstantKeyword)
        | Some(FieldTypeId::Wildcard)
        | Some(FieldTypeId::Ip)
        | Some(FieldTypeId::Long)
        | Some(FieldTypeId::Integer)
        | Some(FieldTypeId::Double)
        | Some(FieldTypeId::Float)
        | Some(FieldTypeId::Date)
        | Some(FieldTypeId::Boolean) => true,
        _ => false,
    }
}

/// Fields a wildcard pattern may select for a free-text term.
///
/// A numeric/date/boolean field is only queried when the clause names it
/// explicitly (then a non-numeric term is a `parsing_exception`); `*` must not
/// turn `title:book` into a numeric parse of `book`.
fn textual_path(mapping: &IndexMapping, path: &str) -> bool {
    matches!(
        mapping
            .effective_field(path)
            .map(|(_, mapper)| mapper.field_type),
        Some(FieldTypeId::Text)
            | Some(FieldTypeId::MatchOnlyText)
            | Some(FieldTypeId::Keyword)
            | Some(FieldTypeId::ConstantKeyword)
            | Some(FieldTypeId::Wildcard)
            | Some(FieldTypeId::Ip)
    )
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

/// `*`/`?` glob match over a field path.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star: Option<(usize, usize)> = None;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((star_pi, star_ti)) = star {
            pi = star_pi + 1;
            ti = star_ti + 1;
            star = Some((star_pi, star_ti + 1));
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mapping() -> IndexMapping {
        IndexMapping::from_json(&json!({
            "properties": {
                "title": {"type": "text"},
                "tag": {"type": "keyword"},
                "year": {"type": "integer"},
                "author": {"properties": {"name": {"type": "keyword"}}}
            },
            "dynamic": false
        }))
        .unwrap()
    }

    fn spec<'a>(query: &'a str, mapping: &'a IndexMapping) -> StringSpec<'a> {
        StringSpec {
            query,
            fields: Vec::new(),
            default_field: Some("title"),
            default_operator: Operator::Or,
            minimum_should_match: None,
            analyzer: None,
            boost: 1.0,
            mapping: Some(mapping),
        }
    }

    #[test]
    fn a_field_value_pair_lowers_to_a_term_or_match() {
        let mapping = mapping();
        let node = lower_query_string(spec("tag:book", &mapping)).unwrap();
        assert!(matches!(node, QueryNode::Term { ref field, .. } if field == "tag"));
        let node = lower_query_string(spec("title:book", &mapping)).unwrap();
        assert!(matches!(node, QueryNode::Match { ref field, .. } if field == "title"));
    }

    #[test]
    fn and_or_and_parentheses_compose_a_bool() {
        let mapping = mapping();
        let node = lower_query_string(spec("tag:a AND (tag:b OR tag:c)", &mapping)).unwrap();
        match node {
            QueryNode::Bool { ref must, ref should, .. } => {
                // `a AND (...)`: both sides are required, so the group's `OR`
                // stays inside its own bool and the outer node has no `should`.
                assert_eq!(must.len(), 2);
                assert!(should.is_empty());
                match &must[1] {
                    QueryNode::Bool { should, .. } => assert_eq!(should.len(), 2),
                    other => panic!("expected the group bool, got {other:?}"),
                }
            }
            other => panic!("expected bool, got {other:?}"),
        }
    }

    #[test]
    fn not_and_minus_exclude() {
        let mapping = mapping();
        for query in ["NOT tag:a", "-tag:a"] {
            let node = lower_query_string(spec(query, &mapping)).unwrap();
            assert!(
                matches!(node, QueryNode::Bool { ref must_not, .. } if must_not.len() == 1),
                "{query}: {node:?}"
            );
        }
    }

    #[test]
    fn a_quoted_phrase_lowers_to_match_phrase() {
        let mapping = mapping();
        let node = lower_query_string(spec("title:\"quick fox\"", &mapping)).unwrap();
        assert!(matches!(node, QueryNode::MatchPhrase { .. }), "{node:?}");
    }

    #[test]
    fn wildcards_and_ranges_lower_to_their_nodes() {
        let mapping = mapping();
        let node = lower_query_string(spec("tag:a*", &mapping)).unwrap();
        assert!(matches!(node, QueryNode::Wildcard { .. }), "{node:?}");
        let node = lower_query_string(spec("year:[2000 TO 2020]", &mapping)).unwrap();
        match node {
            QueryNode::Range { ref field, ref lower, ref upper, .. } => {
                assert_eq!(field, "year");
                assert_eq!(lower, &Bound::Gte(TermValue::Int(2000)));
                assert_eq!(upper, &Bound::Lte(TermValue::Int(2020)));
            }
            other => panic!("expected range, got {other:?}"),
        }
    }

    #[test]
    fn an_unterminated_phrase_names_the_byte_offset() {
        let mapping = mapping();
        let error = lower_query_string(spec("title:\"oops", &mapping)).unwrap_err();
        match error {
            SearchError::ParsingError { ref pointer, ref detail } => {
                assert!(pointer.contains("offset/6"), "{pointer}");
                assert!(detail.contains("byte offset 6"), "{detail}");
            }
            other => panic!("expected ParsingError, got {other:?}"),
        }
    }

    #[test]
    fn the_default_operator_decides_implicit_joins() {
        let mapping = mapping();
        let mut spec = spec("alpha beta", &mapping);
        spec.default_operator = Operator::And;
        let node = lower_query_string(spec).unwrap();
        assert!(
            matches!(node, QueryNode::Bool { ref must, .. } if must.len() == 2),
            "{node:?}"
        );
    }

    #[test]
    fn a_wildcard_field_pattern_expands_over_leaf_paths() {
        let mapping = mapping();
        let mut spec = spec("book", &mapping);
        spec.default_field = None;
        let node = lower_query_string(spec).unwrap();
        assert!(matches!(node, QueryNode::Bool { .. }), "{node:?}");
    }

    #[test]
    fn glob_matching_is_greedy_across_segments() {
        assert!(glob_match("author.*", "author.name"));
        assert!(glob_match("*", "a.b.c"));
        assert!(glob_match("tit?e", "title"));
        assert!(!glob_match("author.*", "title"));
    }

    #[test]
    fn simple_query_string_uses_pipe_and_plus() {
        let mapping = mapping();
        let node = lower_simple_query_string(StringSpec {
            fields: Vec::new(),
            default_field: Some("tag"),
            ..spec("a | b", &mapping)
        })
        .unwrap();
        match node {
            QueryNode::Bool { ref should, .. } => assert_eq!(should.len(), 2),
            other => panic!("expected bool, got {other:?}"),
        }

        let node = lower_simple_query_string(StringSpec {
            fields: Vec::new(),
            default_field: Some("tag"),
            ..spec("+a -b", &mapping)
        })
        .unwrap();
        match node {
            QueryNode::Bool {
                ref must,
                ref must_not,
                ..
            } => {
                assert_eq!(must.len(), 1);
                assert_eq!(must_not.len(), 1);
            }
            other => panic!("expected bool, got {other:?}"),
        }
    }
}
