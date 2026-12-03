//! The bounded native script grammar (`T171`;
//! `contracts/query-ast-v1.md` §5).
//!
//! One tokenizer, one Pratt parser and one typed [`Expr`] tree. The grammar is
//! deliberately smaller than Painless: there are no statements, no function or
//! class definitions, no loops, no assignment and no IO. A construct outside
//! the grammar is refused at parse time with its byte offset and name, never
//! interpreted. The node budget is enforced while the tree is built, so a
//! pathological source cannot allocate an unbounded tree before it is refused.

use serde_json::Value as Json;

use crate::error::SearchError;

/// The most AST nodes one script source may build (`FR-OS-1909`).
pub const MAX_NODES: usize = 1024;

/// The scanner refused a construct before it became a token.
const REFUSED_KEYWORDS: &[&str] = &[
    "def", "for", "while", "do", "class", "new", "import", "try", "catch", "throw", "return",
    "function",
];

/// One identifier path segment or a function name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident(pub String);

/// A literal script value.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

/// A unary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Negate,
}

/// A binary operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Coalesce,
}

impl BinaryOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Or => "||",
            Self::And => "&&",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Rem => "%",
            Self::Coalesce => "??",
        }
    }
}

/// The bounded expression tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Path(Vec<String>),
    Index(Box<Expr>, Box<Expr>),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call { name: String, args: Vec<Expr> },
    List(Vec<Expr>),
}

impl Expr {
    /// The number of nodes in the tree (used by the budget test).
    pub fn node_count(&self) -> usize {
        1 + match self {
            Self::Literal(_) | Self::Path(_) => 0,
            Self::Index(target, index) => target.node_count() + index.node_count(),
            Self::Unary(_, inner) => inner.node_count(),
            Self::Binary(_, left, right) => left.node_count() + right.node_count(),
            Self::Ternary(condition, then, otherwise) => {
                condition.node_count() + then.node_count() + otherwise.node_count()
            }
            Self::Call { args, .. } => args.iter().map(Self::node_count).sum(),
            Self::List(items) => items.iter().map(Self::node_count).sum(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum TokenKind {
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),
    True,
    False,
    Null,
    Punct(&'static str),
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
struct Token {
    kind: TokenKind,
    offset: usize,
}

fn script_parse(offset: usize, construct: impl Into<String>, detail: impl Into<String>) -> SearchError {
    SearchError::ScriptParse {
        offset,
        construct: construct.into(),
        detail: detail.into(),
    }
}

/// Split `source` into tokens, refusing statement-level constructs by name.
pub fn tokenize(source: &str) -> Result<Vec<Token>, SearchError> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        let offset = index;
        // String literal with `'` or `"`; `\` escapes the next byte.
        if byte == b'\'' || byte == b'"' {
            let quote = byte;
            index += 1;
            let mut text = String::new();
            let mut closed = false;
            while index < bytes.len() {
                let current = bytes[index];
                if current == b'\\' && index + 1 < bytes.len() {
                    text.push(bytes[index + 1] as char);
                    index += 2;
                    continue;
                }
                if current == quote {
                    index += 1;
                    closed = true;
                    break;
                }
                text.push(current as char);
                index += 1;
            }
            if !closed {
                return Err(script_parse(offset, "string literal", "unterminated string"));
            }
            tokens.push(Token {
                kind: TokenKind::Str(text),
                offset,
            });
            continue;
        }
        // Number: integer or decimal with optional exponent notation.
        if byte.is_ascii_digit() || (byte == b'-' && bytes.get(index + 1).is_some_and(|b| b.is_ascii_digit()) && tokens.is_empty()) {
            let start = index;
            if bytes[index] == b'-' {
                index += 1;
            }
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            let mut float = false;
            if index < bytes.len() && bytes[index] == b'.' && bytes.get(index + 1).is_some_and(|b| b.is_ascii_digit()) {
                float = true;
                index += 1;
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
            }
            if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
                float = true;
                index += 1;
                if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
                    index += 1;
                }
                while index < bytes.len() && bytes[index].is_ascii_digit() {
                    index += 1;
                }
            }
            let text = &source[start..index];
            let kind = if float {
                TokenKind::Float(text.parse().map_err(|_| {
                    script_parse(offset, "number literal", format!("[{text}] is not a number"))
                })?)
            } else {
                TokenKind::Int(text.parse().map_err(|_| {
                    script_parse(offset, "number literal", format!("[{text}] is not an integer"))
                })?)
            };
            tokens.push(Token { kind, offset });
            continue;
        }
        if byte.is_ascii_alphabetic() || byte == b'_' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            let text = &source[start..index];
            let lower = text.to_ascii_lowercase();
            if REFUSED_KEYWORDS.contains(&lower.as_str()) {
                return Err(script_parse(
                    offset,
                    lower,
                    "statement, definition and loop constructs are not expressible in the \
                     bounded script language",
                ));
            }
            let kind = match lower.as_str() {
                "true" => TokenKind::True,
                "false" => TokenKind::False,
                "null" => TokenKind::Null,
                _ => TokenKind::Ident(text.to_string()),
            };
            tokens.push(Token { kind, offset });
            continue;
        }
        // Multi-byte punctuation first.
        let rest = &source[index..];
        let two = rest.get(..2).unwrap_or("");
        if let Some(punct) = match two {
            "&&" => Some("&&"),
            "||" => Some("||"),
            "==" => Some("=="),
            "!=" => Some("!="),
            "<=" => Some("<="),
            ">=" => Some(">="),
            "??" => Some("??"),
            _ => None,
        } {
            tokens.push(Token {
                kind: TokenKind::Punct(punct),
                offset,
            });
            index += 2;
            continue;
        }
        let one = match byte {
            b'?' => Some("?"),
            b':' => Some(":"),
            b'<' => Some("<"),
            b'>' => Some(">"),
            b'+' => Some("+"),
            b'-' => Some("-"),
            b'*' => Some("*"),
            b'/' => Some("/"),
            b'%' => Some("%"),
            b'!' => Some("!"),
            b'(' => Some("("),
            b')' => Some(")"),
            b'[' => Some("["),
            b']' => Some("]"),
            b',' => Some(","),
            b'.' => Some("."),
            _ => None,
        };
        if let Some(punct) = one {
            tokens.push(Token {
                kind: TokenKind::Punct(punct),
                offset,
            });
            index += 1;
            continue;
        }
        if byte == b'=' {
            return Err(script_parse(
                offset,
                "assignment",
                "assignments are not expressible in the bounded script language",
            ));
        }
        if byte == b';' || byte == b'{' || byte == b'}' {
            return Err(script_parse(
                offset,
                "statement block",
                "statement blocks are not expressible in the bounded script language",
            ));
        }
        return Err(script_parse(
            offset,
            "character",
            format!("unexpected character [{}]", byte as char),
        ));
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        offset: source.len(),
    });
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    position: usize,
    nodes: usize,
    depth: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            position: 0,
            nodes: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.position.min(self.tokens.len() - 1)]
    }

    fn bump(&mut self) -> Token {
        let token = self.peek().clone();
        if self.position + 1 < self.tokens.len() {
            self.position += 1;
        }
        token
    }

    fn eat_punct(&mut self, text: &str) -> bool {
        if matches!(&self.peek().kind, TokenKind::Punct(found) if *found == text) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, text: &'static str) -> Result<(), SearchError> {
        let token = self.peek().clone();
        if matches!(&token.kind, TokenKind::Punct(found) if *found == text) {
            self.bump();
            Ok(())
        } else {
            Err(script_parse(
                token.offset,
                text,
                format!("expected [{text}]"),
            ))
        }
    }

    fn node<T>(&mut self, offset: usize, value: T) -> Result<T, SearchError> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(SearchError::ScriptBudget {
                budget: "ast nodes",
                limit: MAX_NODES,
                observed: self.nodes,
            });
        }
        let _ = offset;
        Ok(value)
    }

    fn expression(&mut self) -> Result<Expr, SearchError> {
        self.ternary()
    }

    fn ternary(&mut self) -> Result<Expr, SearchError> {
        let condition = self.coalesce()?;
        if self.eat_punct("?") {
            let then = self.expression()?;
            self.expect_punct(":")?;
            let otherwise = self.expression()?;
            let offset = 0;
            return self.node(offset, Expr::Ternary(Box::new(condition), Box::new(then), Box::new(otherwise)));
        }
        Ok(condition)
    }

    fn coalesce(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.logic_or()?;
        while self.eat_punct("??") {
            let right = self.logic_or()?;
            left = self.node(0, Expr::Binary(BinaryOp::Coalesce, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn logic_or(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.logic_and()?;
        while self.eat_punct("||") {
            let right = self.logic_and()?;
            left = self.node(0, Expr::Binary(BinaryOp::Or, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn logic_and(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.equality()?;
        while self.eat_punct("&&") {
            let right = self.equality()?;
            left = self.node(0, Expr::Binary(BinaryOp::And, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.comparison()?;
        loop {
            let op = if self.eat_punct("==") {
                Some(BinaryOp::Eq)
            } else if self.eat_punct("!=") {
                Some(BinaryOp::Ne)
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.comparison()?;
            left = self.node(0, Expr::Binary(op, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn comparison(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.additive()?;
        loop {
            let op = if self.eat_punct("<=") {
                Some(BinaryOp::Le)
            } else if self.eat_punct(">=") {
                Some(BinaryOp::Ge)
            } else if self.eat_punct("<") {
                Some(BinaryOp::Lt)
            } else if self.eat_punct(">") {
                Some(BinaryOp::Gt)
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.additive()?;
            left = self.node(0, Expr::Binary(op, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.multiplicative()?;
        loop {
            let op = if self.eat_punct("+") {
                Some(BinaryOp::Add)
            } else if self.eat_punct("-") {
                Some(BinaryOp::Sub)
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.multiplicative()?;
            left = self.node(0, Expr::Binary(op, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn multiplicative(&mut self) -> Result<Expr, SearchError> {
        let mut left = self.unary()?;
        loop {
            let op = if self.eat_punct("*") {
                Some(BinaryOp::Mul)
            } else if self.eat_punct("/") {
                Some(BinaryOp::Div)
            } else if self.eat_punct("%") {
                Some(BinaryOp::Rem)
            } else {
                None
            };
            let Some(op) = op else { break };
            let right = self.unary()?;
            left = self.node(0, Expr::Binary(op, Box::new(left), Box::new(right)))?;
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, SearchError> {
        self.depth += 1;
        if self.depth > 256 {
            return Err(SearchError::ScriptBudget {
                budget: "parse depth",
                limit: 256,
                observed: self.depth,
            });
        }
        let result = self.unary_inner();
        self.depth -= 1;
        result
    }

    fn unary_inner(&mut self) -> Result<Expr, SearchError> {
        if self.eat_punct("!") {
            let inner = self.unary()?;
            return self.node(0, Expr::Unary(UnaryOp::Not, Box::new(inner)));
        }
        if self.eat_punct("-") {
            let inner = self.unary()?;
            return self.node(0, Expr::Unary(UnaryOp::Negate, Box::new(inner)));
        }
        self.postfix()
    }

    fn postfix(&mut self) -> Result<Expr, SearchError> {
        let mut target = self.primary()?;
        loop {
            if self.eat_punct("[") {
                let index = self.expression()?;
                self.expect_punct("]")?;
                target = self.node(0, Expr::Index(Box::new(target), Box::new(index)))?;
                continue;
            }
            if self.eat_punct(".") {
                let token = self.bump();
                let TokenKind::Ident(name) = token.kind else {
                    return Err(script_parse(
                        token.offset,
                        "property access",
                        "expected a property name after [.]",
                    ));
                };
                target = self.node(
                    0,
                    Expr::Binary(
                        BinaryOp::Add,
                        Box::new(target),
                        Box::new(Expr::Path(vec![format!(".{name}")])),
                    ),
                )?;
                // The `.name` marker is folded by `fold_paths` after parsing.
                continue;
            }
            if self.eat_punct("(") {
                let Expr::Path(path) = &target else {
                    return Err(script_parse(
                        self.peek().offset,
                        "call",
                        "only a whitelisted function name can be called",
                    ));
                };
                let name = path.join(".");
                let mut args = Vec::new();
                if !self.eat_punct(")") {
                    loop {
                        args.push(self.expression()?);
                        if self.eat_punct(",") {
                            continue;
                        }
                        self.expect_punct(")")?;
                        break;
                    }
                }
                target = self.node(0, Expr::Call { name, args })?;
                continue;
            }
            break;
        }
        Ok(fold_paths(target))
    }

    fn primary(&mut self) -> Result<Expr, SearchError> {
        let token = self.bump();
        match token.kind {
            TokenKind::Int(value) => self.node(token.offset, Expr::Literal(Literal::Int(value))),
            TokenKind::Float(value) => self.node(token.offset, Expr::Literal(Literal::Float(value))),
            TokenKind::Str(value) => self.node(token.offset, Expr::Literal(Literal::Str(value))),
            TokenKind::True => self.node(token.offset, Expr::Literal(Literal::Bool(true))),
            TokenKind::False => self.node(token.offset, Expr::Literal(Literal::Bool(false))),
            TokenKind::Null => self.node(token.offset, Expr::Literal(Literal::Null)),
            TokenKind::Ident(name) => {
                if matches!(&self.peek().kind, TokenKind::Punct("(")) {
                    // A function call; the postfix loop consumes the args.
                    return self.node(token.offset, Expr::Path(vec![name]));
                }
                self.node(token.offset, Expr::Path(vec![name]))
            }
            TokenKind::Punct("(") => {
                let inner = self.expression()?;
                self.expect_punct(")")?;
                Ok(inner)
            }
            TokenKind::Punct("[") => {
                let mut items = Vec::new();
                if !self.eat_punct("]") {
                    loop {
                        items.push(self.expression()?);
                        if self.eat_punct(",") {
                            continue;
                        }
                        self.expect_punct("]")?;
                        break;
                    }
                }
                self.node(token.offset, Expr::List(items))
            }
            other => Err(script_parse(
                token.offset,
                "expression",
                format!("expected an expression, got {other:?}"),
            )),
        }
    }
}

/// Fold the `.name` markers produced by the postfix loop into [`Expr::Path`].
fn fold_paths(expr: Expr) -> Expr {
    match expr {
        Expr::Binary(BinaryOp::Add, left, right) => {
            let left = fold_paths(*left);
            let right = fold_paths(*right);
            match (&left, &right) {
                (Expr::Path(path), Expr::Path(marker))
                    if marker.len() == 1 && marker[0].starts_with('.') =>
                {
                    let mut path = path.clone();
                    path.push(marker[0][1..].to_string());
                    Expr::Path(path)
                }
                _ => Expr::Binary(BinaryOp::Add, Box::new(left), Box::new(right)),
            }
        }
        Expr::Index(target, index) => Expr::Index(
            Box::new(fold_paths(*target)),
            Box::new(fold_paths(*index)),
        ),
        Expr::Unary(op, inner) => Expr::Unary(op, Box::new(fold_paths(*inner))),
        Expr::Binary(op, left, right) => Expr::Binary(
            op,
            Box::new(fold_paths(*left)),
            Box::new(fold_paths(*right)),
        ),
        Expr::Ternary(condition, then, otherwise) => Expr::Ternary(
            Box::new(fold_paths(*condition)),
            Box::new(fold_paths(*then)),
            Box::new(fold_paths(*otherwise)),
        ),
        Expr::Call { name, args } => Expr::Call {
            name,
            args: args.into_iter().map(fold_paths).collect(),
        },
        Expr::List(items) => Expr::List(items.into_iter().map(fold_paths).collect()),
        other => other,
    }
}

/// Parse one script source into the bounded expression tree.
pub fn parse(source: &str) -> Result<Expr, SearchError> {
    let tokens = tokenize(source)?;
    let mut parser = Parser::new(tokens);
    let expr = parser.expression()?;
    let token = parser.peek().clone();
    if !matches!(token.kind, TokenKind::Eof) {
        return Err(script_parse(
            token.offset,
            "trailing input",
            "the script source must be one expression",
        ));
    }
    Ok(fold_paths(expr))
}

/// The whitelisted functions (`contracts/query-ast-v1.md` §5).
pub const FUNCTIONS: &[&str] = &[
    "abs",
    "ceil",
    "floor",
    "round",
    "sqrt",
    "log",
    "exp",
    "pow",
    "min",
    "max",
    "length",
    "substring",
    "toLowerCase",
    "toUpperCase",
    "trim",
    "split",
    "join",
    "replace",
    "contains",
    "size",
    "knn_score",
    "cosineSimilarity",
    "dotProduct",
    "l1norm",
    "l2norm",
    "toEpochMilli",
    "dateFormat",
];

/// True when `name` is a whitelisted function (case-sensitive, as documented).
pub fn is_function(name: &str) -> bool {
    FUNCTIONS.contains(&name)
}

/// The JSON shape of a compiled literal (used by tests and `_execute` refusals).
pub fn literal_json(literal: &Literal) -> Json {
    match literal {
        Literal::Null => Json::Null,
        Literal::Bool(value) => Json::Bool(*value),
        Literal::Int(value) => Json::from(*value),
        Literal::Float(value) => serde_json::Number::from_f64(*value)
            .map(Json::Number)
            .unwrap_or(Json::Null),
        Literal::Str(value) => Json::String(value.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_grammar_parses() {
        let expr = parse("params.a > 1 && ctx.kind == 'book' ? 'yes' : 'no'").expect("parses");
        assert!(matches!(expr, Expr::Ternary(..)));
        let expr = parse("length(trim(ctx.name)) + 2 * 3").expect("parses");
        assert!(matches!(expr, Expr::Binary(BinaryOp::Add, ..)));
        assert!(parse("[1, 2, 3][0]").is_ok());
        assert!(parse("doc['price'].value * 2").is_ok());
    }

    #[test]
    fn refused_constructs_carry_the_byte_offset_and_name() {
        for (source, construct) in [
            ("for (int i = 0; i < 2; i++) {}", "for"),
            ("def f() { 1 }", "def"),
            ("while (true) {}", "while"),
            ("new Object()", "new"),
            ("x = 1", "assignment"),
            ("try { 1 } catch (e) {}", "try"),
        ] {
            let error = parse(source).expect_err(source);
            assert_eq!(error.code(), "script_exception");
            let text = error.to_string();
            assert!(text.contains("byte ["), "{text}");
            assert!(text.contains(&format!("[{construct}]")), "{text}");
        }
    }

    #[test]
    fn the_node_budget_is_enforced_before_the_tree_can_grow() {
        let source = (0..1100).map(|_| "1").collect::<Vec<_>>().join("+");
        let error = parse(&source).expect_err("budget");
        assert_eq!(error.code(), "script_exception");
        assert!(error.to_string().contains("ast nodes"));
    }
}
