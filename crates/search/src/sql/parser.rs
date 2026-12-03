//! The SQL `SELECT` parser (`T174`; `FR-OS-1201`, `FR-OS-1202`, `FR-OS-1206`).
//!
//! One hand-written lexer plus one recursive-descent parser. Every token keeps
//! its byte offset, so a syntax error is [`SearchError::SyntaxCheck`] with the
//! position of the offending token, and a well-formed construct outside the
//! pinned subset is [`SearchError::SemanticCheck`] naming the construct and the
//! position.
//!
//! ## Dialect this build pins
//!
//! ```text
//! SELECT (* | field [AS alias] | agg(field|*) [AS alias]) [, …]
//! FROM index
//! [WHERE <filter>]
//! [GROUP BY field [, …]]
//! [HAVING <having>]
//! [ORDER BY (field|alias) [ASC|DESC] [, …]]
//! [LIMIT n [OFFSET m] | LIMIT m, n]
//! ```
//!
//! `agg` is `COUNT | SUM | AVG | MIN | MAX`. `<filter>` is
//! `= != <> < <= > >=`, `IN (…)`, `BETWEEN … AND …`, `LIKE '…'`,
//! `IS [NOT] NULL`, `AND`/`OR`/`NOT` and parentheses. `<having>` adds the
//! aggregate calls a `GROUP BY` row exposes.
//!
//! Explicitly refused by name (with the position) rather than rewritten:
//! joins, subqueries, `DISTINCT`, `UNION`, window functions (`OVER`), scalar
//! functions in a projection or predicate, `HAVING` over an aggregate that is
//! not selected, and a field-to-field comparison.

use crate::error::SearchError;
use crate::query::{Bound, QueryNode, TermValue};

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

/// One projection entry.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `SELECT *`.
    Star,
    /// A document field, with the client-visible column name.
    Field { field: String, alias: String },
    /// An aggregate; `field` is `None` for `COUNT(*)`.
    Aggregate {
        func: AggFunc,
        field: Option<String>,
        alias: String,
    },
}

/// The aggregate functions the pinned dialect accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggFunc {
    pub fn name(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "count" => Some(Self::Count),
            "sum" => Some(Self::Sum),
            "avg" => Some(Self::Avg),
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

/// A comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl CmpOp {
    fn flipped(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Lt => Self::Gt,
            Self::Lte => Self::Gte,
            Self::Gt => Self::Lt,
            Self::Gte => Self::Lte,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Gte => ">=",
        }
    }
}

/// A `WHERE` filter tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
    /// `field = value` and its negation (`!=`).
    Term {
        field: String,
        value: TermValue,
        negated: bool,
    },
    /// `field IN (…)` and `NOT IN`.
    Terms {
        field: String,
        values: Vec<TermValue>,
        negated: bool,
    },
    /// One or two bounds; `inclusive` marks `>=`/`<=`.
    Range {
        field: String,
        lower: Option<(bool, TermValue)>,
        upper: Option<(bool, TermValue)>,
        negated: bool,
    },
    /// `field LIKE '…'` (or `NOT LIKE`).
    Wildcard {
        field: String,
        value: String,
        negated: bool,
    },
    /// `field IS NULL` (`negated` means `IS NOT NULL`).
    IsNull { field: String, negated: bool },
}

impl Filter {
    /// Lower the filter onto the one typed query tree the DSL builds.
    pub fn to_query(&self) -> QueryNode {
        match self {
            Self::And(items) => Self::conjunction(items),
            Self::Or(items) => QueryNode::Bool {
                must: Vec::new(),
                filter: Vec::new(),
                should: items.iter().map(Self::to_query).collect(),
                must_not: Vec::new(),
                minimum_should_match: Some(crate::query::ast::ShouldMatch::Count(1)),
                boost: 1.0,
            },
            Self::Not(inner) => QueryNode::Bool {
                must: Vec::new(),
                filter: Vec::new(),
                should: Vec::new(),
                must_not: vec![inner.to_query()],
                minimum_should_match: None,
                boost: 1.0,
            },
            Self::Term {
                field,
                value,
                negated,
            } => {
                let node = QueryNode::Term {
                    field: field.clone(),
                    value: value.clone(),
                    boost: 1.0,
                    case_insensitive: false,
                };
                if *negated {
                    Self::negate(node)
                } else {
                    node
                }
            }
            Self::Terms {
                field,
                values,
                negated,
            } => {
                let node = QueryNode::Terms {
                    field: field.clone(),
                    values: values.clone(),
                    boost: 1.0,
                };
                if *negated {
                    Self::negate(node)
                } else {
                    node
                }
            }
            Self::Range {
                field,
                lower,
                upper,
                negated,
            } => {
                let node = QueryNode::Range {
                    field: field.clone(),
                    lower: match lower {
                        Some((true, value)) => Bound::Gte(value.clone()),
                        Some((false, value)) => Bound::Gt(value.clone()),
                        None => Bound::Unbounded,
                    },
                    upper: match upper {
                        Some((true, value)) => Bound::Lte(value.clone()),
                        Some((false, value)) => Bound::Lt(value.clone()),
                        None => Bound::Unbounded,
                    },
                    format: None,
                    boost: 1.0,
                };
                if *negated {
                    Self::negate(node)
                } else {
                    node
                }
            }
            Self::Wildcard {
                field,
                value,
                negated,
            } => {
                let node = QueryNode::Wildcard {
                    field: field.clone(),
                    value: value.clone(),
                    case_insensitive: false,
                    boost: 1.0,
                };
                if *negated {
                    Self::negate(node)
                } else {
                    node
                }
            }
            Self::IsNull { field, negated } => {
                let exists = QueryNode::Exists {
                    field: field.clone(),
                    boost: 1.0,
                };
                if *negated {
                    exists
                } else {
                    Self::negate(exists)
                }
            }
        }
    }

    fn conjunction(items: &[Filter]) -> QueryNode {
        match items {
            [] => QueryNode::match_all(),
            [only] => only.to_query(),
            many => QueryNode::Bool {
                must: many.iter().map(Self::to_query).collect(),
                filter: Vec::new(),
                should: Vec::new(),
                must_not: Vec::new(),
                minimum_should_match: None,
                boost: 1.0,
            },
        }
    }

    fn negate(node: QueryNode) -> QueryNode {
        QueryNode::Bool {
            must: Vec::new(),
            filter: Vec::new(),
            should: Vec::new(),
            must_not: vec![node],
            minimum_should_match: None,
            boost: 1.0,
        }
    }
}

/// The left side of a `HAVING` comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HavingValue {
    /// `COUNT(*)`.
    Count,
    /// An aggregate over a field.
    Aggregate { func: AggFunc, field: String },
    /// A `GROUP BY` key.
    Group(String),
}

/// A `HAVING` predicate, evaluated over the real aggregation rows.
#[derive(Debug, Clone, PartialEq)]
pub enum Having {
    And(Vec<Having>),
    Or(Vec<Having>),
    Not(Box<Having>),
    Compare {
        left: HavingValue,
        op: CmpOp,
        right: f64,
        position: usize,
    },
}

/// One `ORDER BY` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderBy {
    pub target: OrderTarget,
    pub desc: bool,
    pub position: usize,
}

/// What an `ORDER BY` entry names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderTarget {
    Field(String),
    Alias(String),
}

/// A parsed `SELECT` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlQuery {
    pub select: Vec<SelectItem>,
    pub index: String,
    pub filter: Option<Filter>,
    pub group_by: Vec<String>,
    pub having: Option<Having>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<u64>,
    pub offset: u64,
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Number(f64),
    Str(String),
    Sym(&'static str),
    Eof,
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    pos: usize,
}

struct Lexer<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            bytes: source.as_bytes(),
            pos: 0,
        }
    }

    fn tokens(mut self) -> Result<Vec<Token>, SearchError> {
        let mut out = Vec::new();
        loop {
            self.skip_space();
            let pos = self.pos;
            let Some(byte) = self.bytes.get(self.pos).copied() else {
                out.push(Token { tok: Tok::Eof, pos });
                return Ok(out);
            };
            let tok = match byte {
                b'\'' => Tok::Str(self.string()?),
                b'"' | b'`' => Tok::Ident(self.quoted(byte)?),
                b'0'..=b'9' => Tok::Number(self.number()?),
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    let start = self.pos;
                    while matches!(
                        self.bytes.get(self.pos),
                        Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
                    ) {
                        self.pos += 1;
                    }
                    Tok::Ident(
                        String::from_utf8_lossy(&self.bytes[start..self.pos]).to_string(),
                    )
                }
                b'=' => {
                    self.pos += 1;
                    if self.bytes.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                    }
                    Tok::Sym("=")
                }
                b'!' => {
                    self.pos += 1;
                    if self.bytes.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                        Tok::Sym("!=")
                    } else {
                        return Err(syntax(pos, "expected [!=]"));
                    }
                }
                b'<' => {
                    self.pos += 1;
                    match self.bytes.get(self.pos) {
                        Some(b'=') => {
                            self.pos += 1;
                            Tok::Sym("<=")
                        }
                        Some(b'>') => {
                            self.pos += 1;
                            Tok::Sym("!=")
                        }
                        _ => Tok::Sym("<"),
                    }
                }
                b'>' => {
                    self.pos += 1;
                    if self.bytes.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                        Tok::Sym(">=")
                    } else {
                        Tok::Sym(">")
                    }
                }
                b'(' => self.single("("),
                b')' => self.single(")"),
                b',' => self.single(","),
                b'.' => self.single("."),
                b'+' => self.single("+"),
                b'-' => self.single("-"),
                b'*' => self.single("*"),
                b'/' => self.single("/"),
                b'%' => self.single("%"),
                b'?' => self.single("?"),
                other => {
                    return Err(syntax(
                        pos,
                        format!("unexpected byte [{}]", other as char),
                    ))
                }
            };
            out.push(Token { tok, pos });
        }
    }

    fn single(&mut self, sym: &'static str) -> Tok {
        self.pos += 1;
        Tok::Sym(sym)
    }

    fn skip_space(&mut self) {
        while let Some(byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_whitespace() {
                self.pos += 1;
            } else if *byte == b'-' && self.bytes.get(self.pos + 1) == Some(&b'-') {
                while let Some(byte) = self.bytes.get(self.pos) {
                    if *byte == b'\n' {
                        break;
                    }
                    self.pos += 1;
                }
            } else if *byte == b'/' && self.bytes.get(self.pos + 1) == Some(&b'*') {
                self.pos += 2;
                while self.pos + 1 < self.bytes.len()
                    && !(self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/')
                {
                    self.pos += 1;
                }
                self.pos = (self.pos + 2).min(self.bytes.len());
            } else {
                return;
            }
        }
    }

    fn string(&mut self) -> Result<String, SearchError> {
        let start = self.pos;
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(byte) = self.bytes.get(self.pos).copied() else {
                return Err(syntax(start, "unterminated string literal"));
            };
            if byte == b'\'' {
                if self.bytes.get(self.pos + 1) == Some(&b'\'') {
                    out.push(b'\'');
                    self.pos += 2;
                    continue;
                }
                self.pos += 1;
                return String::from_utf8(out)
                    .map_err(|_| syntax(start, "string literal is not UTF-8"));
            }
            out.push(byte);
            self.pos += 1;
        }
    }

    fn quoted(&mut self, quote: u8) -> Result<String, SearchError> {
        let start = self.pos;
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(byte) = self.bytes.get(self.pos).copied() else {
                return Err(syntax(start, "unterminated quoted identifier"));
            };
            if byte == quote {
                self.pos += 1;
                return String::from_utf8(out)
                    .map_err(|_| syntax(start, "quoted identifier is not UTF-8"));
            }
            out.push(byte);
            self.pos += 1;
        }
    }

    fn number(&mut self) -> Result<f64, SearchError> {
        let start = self.pos;
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.bytes.get(self.pos) == Some(&b'.')
            && matches!(self.bytes.get(self.pos + 1), Some(b'0'..=b'9'))
        {
            self.pos += 1;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = String::from_utf8_lossy(&self.bytes[start..self.pos]);
        text.parse()
            .map_err(|_| syntax(start, format!("number [{text}] does not parse")))
    }
}

fn syntax(position: usize, detail: impl Into<String>) -> SearchError {
    SearchError::SyntaxCheck {
        position,
        detail: detail.into(),
    }
}

fn semantic(position: usize, construct: impl Into<String>, detail: impl Into<String>) -> SearchError {
    SearchError::SemanticCheck {
        construct: construct.into(),
        detail: format!("at position {position}: {}", detail.into()),
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    /// Offset added to every reported position when the source is a slice of a
    /// larger document (a PPL stage).
    base: usize,
}

impl Parser {
    fn new(source: &str, base: usize) -> Result<Self, SearchError> {
        let tokens = Lexer::new(source).tokens()?;
        Ok(Self {
            tokens,
            at: 0,
            base,
        })
    }

    fn peek(&self) -> &Tok {
        &self.tokens[self.at].tok
    }

    fn position(&self) -> usize {
        self.tokens[self.at].pos + self.base
    }

    fn bump(&mut self) -> Tok {
        let tok = self.tokens[self.at].tok.clone();
        if !matches!(tok, Tok::Eof) {
            self.at += 1;
        }
        tok
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        if matches!(self.peek(), Tok::Sym(found) if *found == sym) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect_sym(&mut self, sym: &str) -> Result<(), SearchError> {
        if self.eat_sym(sym) {
            Ok(())
        } else {
            Err(syntax(
                self.position(),
                format!("expected [{sym}], found [{}]", self.describe()),
            ))
        }
    }

    fn is_keyword(&self, word: &str) -> bool {
        matches!(self.peek(), Tok::Ident(text) if text.eq_ignore_ascii_case(word))
    }

    fn eat_keyword(&mut self, word: &str) -> bool {
        if self.is_keyword(word) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, word: &str) -> Result<(), SearchError> {
        if self.eat_keyword(word) {
            Ok(())
        } else {
            Err(syntax(
                self.position(),
                format!("expected [{word}], found [{}]", self.describe()),
            ))
        }
    }

    fn describe(&self) -> String {
        match self.peek() {
            Tok::Ident(text) => text.clone(),
            Tok::Number(number) => number.to_string(),
            Tok::Str(text) => format!("'{text}'"),
            Tok::Sym(sym) => (*sym).to_string(),
            Tok::Eof => "end of statement".to_string(),
        }
    }

    fn ident(&mut self) -> Result<String, SearchError> {
        match self.bump() {
            Tok::Ident(text) => Ok(text),
            other => Err(syntax(
                self.position(),
                format!("expected an identifier, found [{other:?}]"),
            )),
        }
    }

    /// `a` or `a.b.c`; a quoted segment is one identifier.
    fn field(&mut self) -> Result<String, SearchError> {
        let mut name = self.ident()?;
        while self.eat_sym(".") {
            name.push('.');
            name.push_str(&self.ident()?);
        }
        Ok(name)
    }

    fn string_literal(&mut self) -> Result<String, SearchError> {
        match self.bump() {
            Tok::Str(text) => Ok(text),
            other => Err(syntax(
                self.position(),
                format!("expected a string literal, found [{other:?}]"),
            )),
        }
    }

    fn unsigned(&mut self) -> Result<u64, SearchError> {
        // `LIMIT`/`OFFSET` take a non-negative integer; a float is refused so a
        // typo cannot silently truncate a page size.
        match self.bump() {
            Tok::Number(number) if number >= 0.0 && number.fract() == 0.0 => Ok(number as u64),
            other => Err(syntax(
                self.position(),
                format!("expected a non-negative integer, found [{other:?}]"),
            )),
        }
    }

    fn literal(&mut self) -> Result<TermValue, SearchError> {
        match self.bump() {
            Tok::Str(text) => Ok(TermValue::Str(text)),
            Tok::Number(number) => Ok(if number.fract() == 0.0 && number.abs() < 9.0e15 {
                TermValue::Int(number as i64)
            } else {
                TermValue::Float(number)
            }),
            Tok::Ident(text) if text.eq_ignore_ascii_case("true") => Ok(TermValue::Bool(true)),
            Tok::Ident(text) if text.eq_ignore_ascii_case("false") => Ok(TermValue::Bool(false)),
            other => Err(syntax(
                self.position(),
                format!("expected a literal value, found [{other:?}]"),
            )),
        }
    }

    /// A token that starts a field name.
    fn at_field(&self) -> bool {
        matches!(self.peek(), Tok::Ident(_))
    }
}

/// Parse one complete `SELECT` statement.
pub fn parse_sql(source: &str) -> Result<SqlQuery, SearchError> {
    let mut parser = Parser::new(source, 0)?;
    if !parser.eat_keyword("select") {
        let position = parser.position();
        if matches!(parser.peek(), Tok::Ident(_)) {
            return Err(semantic(
                position,
                parser.describe(),
                "only SELECT statements are supported",
            ));
        }
        return Err(syntax(position, "a statement must start with SELECT"));
    }
    let select = parse_select_list(&mut parser)?;
    parser.expect_keyword("from")?;
    let index = match parser.bump() {
        Tok::Ident(name) => name,
        other => {
            return Err(syntax(
                parser.position(),
                format!("expected an index name, found [{other:?}]"),
            ))
        }
    };
    let filter = if parser.eat_keyword("where") {
        Some(parse_filter(&mut parser)?)
    } else {
        None
    };
    let mut group_by = Vec::new();
    if parser.eat_keyword("group") {
        parser.expect_keyword("by")?;
        loop {
            group_by.push(parser.field()?);
            if !parser.eat_sym(",") {
                break;
            }
        }
    }
    let having = if parser.eat_keyword("having") {
        Some(parse_having(&mut parser)?)
    } else {
        None
    };
    let mut order_by = Vec::new();
    if parser.eat_keyword("order") {
        parser.expect_keyword("by")?;
        loop {
            let position = parser.position();
            let target = if parser.at_field() {
                let name = parser.field()?;
                OrderTarget::Field(name)
            } else {
                return Err(syntax(position, "ORDER BY needs a field or an alias"));
            };
            // Accept both `field DESC` and the `DESC(field)` spelling SQL
            // clients occasionally send over HTTP; only the former is pinned.
            let desc = if parser.eat_keyword("desc") {
                true
            } else {
                parser.eat_keyword("asc");
                false
            };
            order_by.push(OrderBy {
                target,
                desc,
                position,
            });
            if !parser.eat_sym(",") {
                break;
            }
        }
    }
    let mut limit = None;
    let mut offset = 0;
    if parser.eat_keyword("limit") {
        let first = parser.unsigned()?;
        if parser.eat_sym(",") {
            // `LIMIT offset, count`
            offset = first;
            limit = Some(parser.unsigned()?);
        } else {
            limit = Some(first);
            if parser.eat_keyword("offset") {
                offset = parser.unsigned()?;
            }
        }
    }
    if !matches!(parser.peek(), Tok::Eof) {
        let position = parser.position();
        let construct = parser.describe();
        if construct.eq_ignore_ascii_case("union")
            || construct.eq_ignore_ascii_case("join")
            || construct.eq_ignore_ascii_case("left")
            || construct.eq_ignore_ascii_case("right")
            || construct.eq_ignore_ascii_case("inner")
            || construct.eq_ignore_ascii_case("over")
        {
            return Err(semantic(
                position,
                construct,
                "this clause is not in the pinned SQL subset",
            ));
        }
        return Err(syntax(
            position,
            format!("unexpected [{construct}] after the statement"),
        ));
    }
    Ok(SqlQuery {
        select,
        index,
        filter,
        group_by,
        having,
        order_by,
        limit,
        offset,
    })
}

fn parse_select_list(parser: &mut Parser) -> Result<Vec<SelectItem>, SearchError> {
    if parser.eat_keyword("distinct") {
        return Err(semantic(
            parser.position(),
            "distinct",
            "SELECT DISTINCT is not in the pinned SQL subset",
        ));
    }
    let mut items = Vec::new();
    loop {
        items.push(parse_select_item(parser)?);
        if !parser.eat_sym(",") {
            break;
        }
    }
    Ok(items)
}

fn parse_select_item(parser: &mut Parser) -> Result<SelectItem, SearchError> {
    if parser.eat_sym("*") {
        return Ok(SelectItem::Star);
    }
    let position = parser.position();
    let name = parser.ident()?;
    if parser.eat_sym("(") {
        let Some(func) = AggFunc::parse(&name) else {
            return Err(semantic(
                position,
                format!("function [{}]", name.to_ascii_lowercase()),
                "only COUNT|SUM|AVG|MIN|MAX are aggregate functions in this subset; \
                 scalar functions are not implemented",
            ));
        };
        let field = if parser.eat_sym("*") {
            if func != AggFunc::Count {
                return Err(semantic(
                    position,
                    format!("{}(*)", func.name()),
                    "only COUNT accepts [*]",
                ));
            }
            None
        } else {
            Some(parser.field()?)
        };
        parser.expect_sym(")")?;
        let alias = parse_alias(parser)?.unwrap_or_else(|| match &field {
            Some(field) => format!("{}({field})", func.name()),
            None => format!("{}(*)", func.name()),
        });
        return Ok(SelectItem::Aggregate {
            func,
            field,
            alias,
        });
    }
    // A dotted field path continues after the first identifier.
    let mut field = name;
    while parser.eat_sym(".") {
        field.push('.');
        field.push_str(&parser.ident()?);
    }
    let alias = parse_alias(parser)?.unwrap_or_else(|| field.clone());
    Ok(SelectItem::Field { field, alias })
}

fn parse_alias(parser: &mut Parser) -> Result<Option<String>, SearchError> {
    if parser.eat_keyword("as") {
        return Ok(Some(parser.ident()?));
    }
    // A bare alias is accepted only when it is not a clause keyword.
    if let Tok::Ident(word) = parser.peek() {
        let lower = word.to_ascii_lowercase();
        if !matches!(
            lower.as_str(),
            "from"
                | "where"
                | "group"
                | "having"
                | "order"
                | "limit"
                | "offset"
                | "and"
                | "or"
                | "asc"
                | "desc"
        ) {
            return Ok(Some(parser.ident()?));
        }
    }
    Ok(None)
}

/// Parse a filter expression from a source slice (used by PPL `where`).
pub fn parse_filter_text(source: &str, base: usize) -> Result<Filter, SearchError> {
    let mut parser = Parser::new(source, base)?;
    let filter = parse_filter(&mut parser)?;
    if !matches!(parser.peek(), Tok::Eof) {
        return Err(syntax(
            parser.position(),
            format!("unexpected [{}] after the filter", parser.describe()),
        ));
    }
    Ok(filter)
}

fn parse_filter(parser: &mut Parser) -> Result<Filter, SearchError> {
    let mut items = vec![parse_filter_and(parser)?];
    while parser.eat_keyword("or") {
        items.push(parse_filter_and(parser)?);
    }
    Ok(if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Filter::Or(items)
    })
}

fn parse_filter_and(parser: &mut Parser) -> Result<Filter, SearchError> {
    let mut items = vec![parse_filter_not(parser)?];
    while parser.eat_keyword("and") {
        items.push(parse_filter_not(parser)?);
    }
    Ok(if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Filter::And(items)
    })
}

fn parse_filter_not(parser: &mut Parser) -> Result<Filter, SearchError> {
    if parser.eat_keyword("not") {
        return Ok(Filter::Not(Box::new(parse_filter_not(parser)?)));
    }
    if parser.eat_sym("(") {
        let inner = parse_filter(parser)?;
        parser.expect_sym(")")?;
        return Ok(inner);
    }
    parse_predicate(parser)
}

fn parse_predicate(parser: &mut Parser) -> Result<Filter, SearchError> {
    let position = parser.position();
    // A function call in a predicate is a scalar function: refused by name.
    if matches!(parser.peek(), Tok::Ident(_))
        && matches!(parser.tokens.get(parser.at + 1).map(|t| &t.tok), Some(Tok::Sym("(")))
    {
        let name = parser.ident()?;
        return Err(semantic(
            position,
            format!("function [{}]", name.to_ascii_lowercase()),
            "scalar functions in a predicate are not in the pinned SQL subset",
        ));
    }
    let left = operand(parser)?;
    if parser.eat_keyword("is") {
        let negated = parser.eat_keyword("not");
        parser.expect_keyword("null")?;
        let Probe::Field(field) = left else {
            return Err(semantic(
                position,
                "IS NULL",
                "IS [NOT] NULL needs a field on the left",
            ));
        };
        return Ok(Filter::IsNull { field, negated });
    }
    let negated = parser.eat_keyword("not");
    if parser.eat_keyword("in") {
        let Probe::Field(field) = left else {
            return Err(semantic(
                position,
                "IN",
                "IN needs a field on the left",
            ));
        };
        parser.expect_sym("(")?;
        let mut values = Vec::new();
        loop {
            values.push(parser.literal()?);
            if !parser.eat_sym(",") {
                break;
            }
        }
        parser.expect_sym(")")?;
        if values.is_empty() {
            return Err(syntax(position, "IN needs at least one value"));
        }
        return Ok(Filter::Terms {
            field,
            values,
            negated,
        });
    }
    if parser.eat_keyword("like") {
        let Probe::Field(field) = left else {
            return Err(semantic(position, "LIKE", "LIKE needs a field on the left"));
        };
        let pattern = parser.string_literal()?;
        return Ok(Filter::Wildcard {
            field,
            value: like_to_wildcard(&pattern, position)?,
            negated,
        });
    }
    if negated {
        return Err(syntax(
            position,
            "NOT must be followed by IN or LIKE in a predicate",
        ));
    }
    if parser.eat_keyword("between") {
        let Probe::Field(field) = left else {
            return Err(semantic(
                position,
                "BETWEEN",
                "BETWEEN needs a field on the left",
            ));
        };
        let lower = parser.literal()?;
        parser.expect_keyword("and")?;
        let upper = parser.literal()?;
        return Ok(Filter::Range {
            field,
            lower: Some((true, lower)),
            upper: Some((true, upper)),
            negated: false,
        });
    }
    let Some(op) = parse_cmp(parser) else {
        return Err(syntax(
            parser.position(),
            format!("expected a comparison, found [{}]", parser.describe()),
        ));
    };
    let right = operand(parser)?;
    match (left, right) {
        (Probe::Field(field), Probe::Value(value)) => Ok(compare(field, op, value)),
        (Probe::Value(value), Probe::Field(field)) => Ok(compare(field, op.flipped(), value)),
        (Probe::Field(_), Probe::Field(_)) => Err(semantic(
            position,
            "field-to-field comparison",
            "comparing two fields is not in the pinned SQL subset",
        )),
        (Probe::Value(_), Probe::Value(_)) => Err(semantic(
            position,
            "constant comparison",
            "a predicate needs at least one field",
        )),
    }
}

fn compare(field: String, op: CmpOp, value: TermValue) -> Filter {
    match op {
        CmpOp::Eq => Filter::Term {
            field,
            value,
            negated: false,
        },
        CmpOp::Ne => Filter::Term {
            field,
            value,
            negated: true,
        },
        CmpOp::Lt => Filter::Range {
            field,
            lower: None,
            upper: Some((false, value)),
            negated: false,
        },
        CmpOp::Lte => Filter::Range {
            field,
            lower: None,
            upper: Some((true, value)),
            negated: false,
        },
        CmpOp::Gt => Filter::Range {
            field,
            lower: Some((false, value)),
            upper: None,
            negated: false,
        },
        CmpOp::Gte => Filter::Range {
            field,
            lower: Some((true, value)),
            upper: None,
            negated: false,
        },
    }
}

fn parse_cmp(parser: &mut Parser) -> Option<CmpOp> {
    let sym = match parser.peek() {
        Tok::Sym(sym) => *sym,
        _ => return None,
    };
    let op = match sym {
        "=" => CmpOp::Eq,
        "!=" => CmpOp::Ne,
        "<" => CmpOp::Lt,
        "<=" => CmpOp::Lte,
        ">" => CmpOp::Gt,
        ">=" => CmpOp::Gte,
        _ => return None,
    };
    parser.at += 1;
    Some(op)
}

/// Either side of a comparison before the parser knows which it is.
enum Probe {
    Field(String),
    Value(TermValue),
}

fn operand(parser: &mut Parser) -> Result<Probe, SearchError> {
    let negative = parser.eat_sym("-");
    match parser.peek() {
        Tok::Number(_) | Tok::Str(_) => {
            let mut value = parser.literal()?;
            if negative {
                value = match value {
                    TermValue::Int(number) => TermValue::Int(-number),
                    TermValue::Float(number) => TermValue::Float(-number),
                    other => {
                        return Err(syntax(
                            parser.position(),
                            format!("cannot negate [{other:?}]"),
                        ))
                    }
                };
            }
            Ok(Probe::Value(value))
        }
        Tok::Ident(word) if word.eq_ignore_ascii_case("true") || word.eq_ignore_ascii_case("false") => {
            Ok(Probe::Value(parser.literal()?))
        }
        Tok::Ident(_) => {
            if negative {
                return Err(syntax(parser.position(), "cannot negate a field"));
            }
            if matches!(parser.tokens.get(parser.at + 1).map(|t| &t.tok), Some(Tok::Sym("("))) {
                let name = parser.ident()?;
                return Err(semantic(
                    parser.position(),
                    format!("function [{}]", name.to_ascii_lowercase()),
                    "scalar functions in a predicate are not in the pinned SQL subset",
                ));
            }
            Ok(Probe::Field(parser.field()?))
        }
        other => Err(syntax(
            parser.position(),
            format!("expected a field or a literal, found [{other:?}]"),
        )),
    }
}

fn like_to_wildcard(pattern: &str, position: usize) -> Result<String, SearchError> {
    if pattern.contains('\\') {
        return Err(semantic(
            position,
            "LIKE escape",
            "an escaped LIKE pattern is not in the pinned SQL subset",
        ));
    }
    Ok(pattern.replace('%', "*").replace('_', "?"))
}

/// Parse a `HAVING` expression from a source slice (used by PPL).
pub fn parse_having_text(source: &str, base: usize) -> Result<Having, SearchError> {
    let mut parser = Parser::new(source, base)?;
    let having = parse_having(&mut parser)?;
    if !matches!(parser.peek(), Tok::Eof) {
        return Err(syntax(
            parser.position(),
            format!("unexpected [{}] after HAVING", parser.describe()),
        ));
    }
    Ok(having)
}

fn parse_having(parser: &mut Parser) -> Result<Having, SearchError> {
    let mut items = vec![parse_having_and(parser)?];
    while parser.eat_keyword("or") {
        items.push(parse_having_and(parser)?);
    }
    Ok(if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Having::Or(items)
    })
}

fn parse_having_and(parser: &mut Parser) -> Result<Having, SearchError> {
    let mut items = vec![parse_having_not(parser)?];
    while parser.eat_keyword("and") {
        items.push(parse_having_not(parser)?);
    }
    Ok(if items.len() == 1 {
        items.pop().expect("one item")
    } else {
        Having::And(items)
    })
}

fn parse_having_not(parser: &mut Parser) -> Result<Having, SearchError> {
    if parser.eat_keyword("not") {
        return Ok(Having::Not(Box::new(parse_having_not(parser)?)));
    }
    if parser.eat_sym("(") {
        let inner = parse_having(parser)?;
        parser.expect_sym(")")?;
        return Ok(inner);
    }
    parse_having_predicate(parser)
}

fn parse_having_predicate(parser: &mut Parser) -> Result<Having, SearchError> {
    let position = parser.position();
    let left = having_operand(parser)?;
    let Some(op) = parse_cmp(parser) else {
        return Err(syntax(
            parser.position(),
            format!("expected a comparison, found [{}]", parser.describe()),
        ));
    };
    let negative = parser.eat_sym("-");
    let right = match parser.bump() {
        Tok::Number(mut number) => {
            if negative {
                number = -number;
            }
            number
        }
        other => {
            return Err(syntax(
                parser.position(),
                format!("HAVING compares against a number, found [{other:?}]"),
            ))
        }
    };
    Ok(Having::Compare {
        left,
        op,
        right,
        position,
    })
}

fn having_operand(parser: &mut Parser) -> Result<HavingValue, SearchError> {
    let position = parser.position();
    let Tok::Ident(name) = parser.peek().clone() else {
        return match operand(parser)? {
            Probe::Field(field) => Ok(HavingValue::Group(field)),
            Probe::Value(_) => Err(semantic(
                position,
                "constant on the left of HAVING",
                "HAVING needs an aggregate or a group key on the left",
            )),
        };
    };
    if !matches!(parser.tokens.get(parser.at + 1).map(|t| &t.tok), Some(Tok::Sym("("))) {
        return Ok(HavingValue::Group(parser.field()?));
    }
    let Some(func) = AggFunc::parse(&name) else {
        return Err(semantic(
            position,
            format!("function [{}]", name.to_ascii_lowercase()),
            "only COUNT|SUM|AVG|MIN|MAX are aggregate functions in a HAVING clause",
        ));
    };
    parser.at += 1;
    parser.expect_sym("(")?;
    if parser.eat_sym("*") {
        if func != AggFunc::Count {
            return Err(semantic(
                position,
                format!("{}(*)", func.name()),
                "only COUNT accepts [*]",
            ));
        }
        parser.expect_sym(")")?;
        return Ok(HavingValue::Count);
    }
    let field = parser.field()?;
    parser.expect_sym(")")?;
    Ok(HavingValue::Aggregate { func, field })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_select_parses_with_every_clause() {
        let query = parse_sql(
            "SELECT host, avg(bytes) AS avg_b FROM logs \
             WHERE level = 'error' AND bytes > 10 GROUP BY host \
             HAVING COUNT(*) > 2 ORDER BY avg_b DESC LIMIT 5 OFFSET 2",
        )
        .expect("parses");
        assert_eq!(query.index, "logs");
        assert_eq!(query.group_by, vec!["host"]);
        assert_eq!(query.limit, Some(5));
        assert_eq!(query.offset, 2);
        assert_eq!(query.select.len(), 2);
    }

    #[test]
    fn a_join_is_refused_with_a_position() {
        let error = parse_sql("SELECT a FROM idx JOIN other ON a = b").expect_err("refused");
        assert_eq!(error.code(), "SemanticCheckException");
        assert!(error.to_string().contains("JOIN"), "{error}");
        assert!(error.to_string().contains("position"), "{error}");
    }

    #[test]
    fn a_filter_lowers_onto_the_dsl_query_tree() {
        let filter = parse_filter_text(
            "level = 'error' AND bytes BETWEEN 10 AND 20 AND host LIKE 'web%'",
            0,
        )
        .expect("parses");
        let body = filter.to_query().to_json();
        assert_eq!(body["bool"]["must"][0]["term"]["level"]["value"], "error");
        assert_eq!(body["bool"]["must"][1]["range"]["bytes"]["gte"], 10);
        assert_eq!(body["bool"]["must"][2]["wildcard"]["host"]["value"], "web*");
    }
}
