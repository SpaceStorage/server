//! The in-house PromQL / MetricsQL parser (`021` T084; FR-061; R9).
//!
//! A precedence-climbing parser over the token stream from [`crate::promql::lexer`].
//! Precedence, lowest first:
//!
//! ```text
//! or
//! and / unless / default / if / ifnot
//! == != > < >= <=
//! + -
//! * / %
//! ^            (right-associative)
//! unary + -
//! primary / postfix `[w]`, `[w:s]`, `offset`, `@`
//! ```
//!
//! Aggregations accept their grouping clause before or after the argument list
//! (`sum by (job) (x)` and `sum(x) by (job)`), exactly as Prometheus does. A
//! name the fence does not cover still parses — as a [`Call`](ExprKind::Call)
//! with that name, or as the `Selection` binary operator — so the lowering pass
//! can refuse it by name (`021` FR-063).

use crate::error::TimeseriesError;
use crate::promql::ast::{
    AtSpec, BinOp, Card, Expr, ExprKind, GroupingSpec, MatchSpec, MatchingSpec, VectorSelector,
};
use crate::promql::lexer::{Position, Token, TokenKind, tokenize};

/// The 18 fence aggregations (`021` FR-061/FR-062).
pub const AGGREGATIONS: &[&str] = &[
    "sum",
    "avg",
    "min",
    "max",
    "count",
    "stddev",
    "stdvar",
    "topk",
    "bottomk",
    "quantile",
    "count_values",
    "group",
    "median",
    "any",
    "limitk",
    "sum2",
    "geomean",
    "zscore",
];

/// Aggregations that take a parameter expression before the grouped expression.
pub fn aggregation_takes_parameter(name: &str) -> bool {
    matches!(
        name,
        "topk" | "bottomk" | "limitk" | "quantile" | "count_values"
    )
}

/// Parse a full query.
pub fn parse(input: &str) -> Result<Expr, TimeseriesError> {
    let tokens = tokenize(input)?;
    let mut parser = Parser {
        tokens,
        index: 0,
        source: input,
    };
    let expr = parser.expression(0)?;
    if !matches!(parser.peek().kind, TokenKind::Eof) {
        return Err(parser.syntax(
            format!(
                "trailing input after the expression: `{}`",
                parser.peek().text
            ),
            parser.peek().pos,
        ));
    }
    Ok(expr)
}

struct Parser<'a> {
    tokens: Vec<Token>,
    index: usize,
    source: &'a str,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &Token {
        &self.tokens[self.index]
    }

    fn next(&mut self) -> Token {
        let token = self.tokens[self.index].clone();
        if self.index + 1 < self.tokens.len() {
            self.index += 1;
        }
        token
    }

    fn syntax(&self, reason: impl Into<String>, pos: Position) -> TimeseriesError {
        TimeseriesError::PromqlSyntax {
            construct: self.peek().text.clone(),
            reason: reason.into(),
            offset: pos.offset,
            line: pos.line,
            column: pos.column,
        }
    }

    fn expect(&mut self, kind: TokenKind) -> Result<Token, TimeseriesError> {
        if std::mem::discriminant(&self.peek().kind) == std::mem::discriminant(&kind) {
            Ok(self.next())
        } else {
            let pos = self.peek().pos;
            Err(self.syntax(
                format!(
                    "expected {}, found {}",
                    kind.describe(),
                    self.peek().kind.describe()
                ),
                pos,
            ))
        }
    }

    fn expression(&mut self, minimum: u8) -> Result<Expr, TimeseriesError> {
        let start = self.peek().pos.offset;
        let start_pos = self.peek().pos;
        let mut lhs = self.unary()?;
        // Postfix modifiers bind tighter than any binary operator.
        lhs = self.postfix(lhs)?;

        while let Some(operator) = self.peek_binary_operator() {
            let power = operator_power(&operator);
            if power < minimum {
                break;
            }
            let _op_token = self.next();
            let bool_modifier = self.accept_bool();
            let matching = self.vector_matching()?;
            // `^` is right-associative.
            let next_minimum = if power == 6 { power } else { power + 1 };
            let rhs = self.expression(next_minimum)?;
            let end = self.peek().pos.offset;
            let text = self
                .source
                .get(start..end)
                .unwrap_or_default()
                .trim()
                .to_string();
            lhs = Expr::new(
                ExprKind::Binary {
                    op: operator,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                    bool_modifier,
                    matching,
                },
                text,
                start_pos,
            );
        }
        Ok(lhs)
    }

    /// MetricsQL selection operators are identifiers in operator position; they
    /// are only promoted here so lowering can refuse them by name.
    fn peek_binary_operator(&self) -> Option<BinOp> {
        let token = self.peek();
        let op = match &token.kind {
            TokenKind::Or => BinOp::Or,
            TokenKind::And => BinOp::And,
            TokenKind::Unless => BinOp::Unless,
            TokenKind::Plus => BinOp::Add,
            TokenKind::Minus => BinOp::Sub,
            TokenKind::Star => BinOp::Mul,
            TokenKind::Slash => BinOp::Div,
            TokenKind::Percent => BinOp::Mod,
            TokenKind::Caret => BinOp::Pow,
            TokenKind::Eq if token.text == "==" => BinOp::Eq,
            TokenKind::NotEq => BinOp::Neq,
            TokenKind::Gt => BinOp::Gt,
            TokenKind::Lt => BinOp::Lt,
            TokenKind::Ge => BinOp::Ge,
            TokenKind::Le => BinOp::Le,
            TokenKind::Ident(name) if matches!(name.as_str(), "default" | "if" | "ifnot") => {
                BinOp::Selection(name.clone())
            }
            _ => return None,
        };
        Some(op)
    }

    fn accept_bool(&mut self) -> bool {
        if matches!(self.peek().kind, TokenKind::Bool) {
            self.next();
            true
        } else {
            false
        }
    }

    /// Parse `on(…)` / `ignoring(…)` and an optional `group_left`/`group_right`
    /// share clause.
    fn vector_matching(&mut self) -> Result<MatchingSpec, TimeseriesError> {
        let mut matching = MatchingSpec::default();
        match self.peek().kind {
            TokenKind::On => {
                self.next();
                matching.on = Some(self.label_list()?);
            }
            TokenKind::Ignoring => {
                self.next();
                matching.ignoring = self.label_list()?;
            }
            _ => {}
        }
        match self.peek().kind {
            TokenKind::GroupLeft => {
                self.next();
                matching.card = Card::ManyToOne;
            }
            TokenKind::GroupRight => {
                self.next();
                matching.card = Card::OneToMany;
            }
            _ => {}
        }
        if matching.card != Card::OneToOne && matches!(self.peek().kind, TokenKind::LParen) {
            matching.include = self.label_list()?;
        }
        Ok(matching)
    }

    fn label_list(&mut self) -> Result<Vec<String>, TimeseriesError> {
        self.expect(TokenKind::LParen)?;
        let mut labels = Vec::new();
        loop {
            let token = self.next();
            match token.kind {
                TokenKind::Ident(name) => labels.push(name),
                TokenKind::RParen if labels.is_empty() => {
                    return Err(self.syntax("expected at least one label name", token.pos));
                }
                other => {
                    return Err(self.syntax(
                        format!("expected a label name, found {}", other.describe()),
                        token.pos,
                    ));
                }
            }
            match self.peek().kind {
                TokenKind::Comma => {
                    self.next();
                }
                TokenKind::RParen => {
                    self.next();
                    break;
                }
                _ => {
                    let pos = self.peek().pos;
                    return Err(self.syntax("expected `,` or `)`", pos));
                }
            }
        }
        Ok(labels)
    }

    fn unary(&mut self) -> Result<Expr, TimeseriesError> {
        let pos = self.peek().pos;
        match self.peek().kind {
            TokenKind::Minus => {
                self.next();
                let start = pos.offset;
                let expr = self.unary()?;
                let end = self.peek().pos.offset;
                let text = self
                    .source
                    .get(start..end)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                Ok(Expr::new(
                    ExprKind::Unary {
                        negate: true,
                        expr: Box::new(expr),
                    },
                    text,
                    pos,
                ))
            }
            TokenKind::Plus => {
                self.next();
                let start = pos.offset;
                let expr = self.unary()?;
                let end = self.peek().pos.offset;
                let text = self
                    .source
                    .get(start..end)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                Ok(Expr::new(
                    ExprKind::Unary {
                        negate: false,
                        expr: Box::new(expr),
                    },
                    text,
                    pos,
                ))
            }
            _ => self.primary(),
        }
    }

    fn primary(&mut self) -> Result<Expr, TimeseriesError> {
        let token = self.next();
        let pos = token.pos;
        match token.kind {
            TokenKind::Number(value) => Ok(Expr::new(ExprKind::Number(value), token.text, pos)),
            TokenKind::String(value) => Ok(Expr::new(ExprKind::String(value), token.text, pos)),
            TokenKind::LParen => {
                let inner = self.expression(0)?;
                let close = self.expect(TokenKind::RParen)?;
                let text = &self.source[pos.offset..close.end];
                Ok(Expr::new(inner.kind, text.to_string(), pos))
            }
            TokenKind::LBrace => {
                let selector = self.selector_braces(VectorSelector::default())?;
                Ok(Expr::new(ExprKind::Vector(selector), token.text, pos))
            }
            TokenKind::Ident(name) => self.identifier_expression(name, token.text, pos),
            other => Err(self.syntax(
                format!("expected an expression, found {}", other.describe()),
                pos,
            )),
        }
    }

    fn identifier_expression(
        &mut self,
        name: String,
        text: String,
        pos: Position,
    ) -> Result<Expr, TimeseriesError> {
        if matches!(self.peek().kind, TokenKind::LParen)
            || matches!(self.peek().kind, TokenKind::By | TokenKind::Without)
        {
            // An aggregation if the name is one of the 18; otherwise a call.
            if AGGREGATIONS.contains(&name.as_str()) {
                return self.aggregation(name, text, pos);
            }
            self.expect(TokenKind::LParen)?;
            let args = self.arguments()?;
            let end = self.peek().pos.offset;
            let text = self.source[pos.offset..end].trim().to_string();
            return Ok(Expr::new(ExprKind::Call { name, args }, text, pos));
        }
        // A bare identifier is a metric name.
        let mut selector = VectorSelector {
            metric: Some(name),
            matchers: Vec::new(),
        };
        if matches!(self.peek().kind, TokenKind::LBrace) {
            self.next();
            selector = self.selector_braces(selector)?;
        }
        let end = self.peek().pos.offset;
        let text = self.source[pos.offset..end].trim().to_string();
        Ok(Expr::new(ExprKind::Vector(selector), text, pos))
    }

    fn aggregation(
        &mut self,
        op: String,
        name_text: String,
        pos: Position,
    ) -> Result<Expr, TimeseriesError> {
        let mut grouping = GroupingSpec::None;
        // Grouping may precede the argument list.
        if matches!(self.peek().kind, TokenKind::By | TokenKind::Without) {
            grouping = self.grouping_clause()?;
        }
        self.expect(TokenKind::LParen)?;
        let mut args = self.arguments()?;
        // Grouping may also follow it.
        if matches!(self.peek().kind, TokenKind::By | TokenKind::Without) {
            if grouping != GroupingSpec::None {
                return Err(self.syntax("duplicate grouping clause", pos));
            }
            grouping = self.grouping_clause()?;
        }
        let takes_parameter = aggregation_takes_parameter(&op);
        let (param, expr) = if takes_parameter {
            if args.len() != 2 {
                return Err(self.syntax(
                    format!("{op} takes a parameter and a grouped expression"),
                    pos,
                ));
            }
            let expr = args.pop().expect("two args");
            let param = args.pop().expect("two args");
            (Some(Box::new(param)), expr)
        } else {
            if args.len() != 1 {
                return Err(self.syntax(format!("{op} takes exactly one expression"), pos));
            }
            (None, args.pop().expect("one arg"))
        };
        let end = self.peek().pos.offset;
        let text = self.source[pos.offset..end].trim().to_string();
        let _ = name_text;
        Ok(Expr::new(
            ExprKind::Aggregate {
                op,
                param,
                expr: Box::new(expr),
                grouping,
            },
            text,
            pos,
        ))
    }

    fn grouping_clause(&mut self) -> Result<GroupingSpec, TimeseriesError> {
        let token = self.next();
        let labels = self.label_list()?;
        Ok(match token.kind {
            TokenKind::By => GroupingSpec::By(labels),
            TokenKind::Without => GroupingSpec::Without(labels),
            _ => unreachable!("guarded by the caller"),
        })
    }

    fn arguments(&mut self) -> Result<Vec<Expr>, TimeseriesError> {
        let mut args = Vec::new();
        if matches!(self.peek().kind, TokenKind::RParen) {
            self.next();
            return Ok(args);
        }
        loop {
            args.push(self.expression(0)?);
            match self.peek().kind {
                TokenKind::Comma => {
                    self.next();
                    // Allow a trailing comma before `)`.
                    if matches!(self.peek().kind, TokenKind::RParen) {
                        self.next();
                        break;
                    }
                }
                TokenKind::RParen => {
                    self.next();
                    break;
                }
                _ => {
                    let pos = self.peek().pos;
                    return Err(self.syntax("expected `,` or `)`", pos));
                }
            }
        }
        Ok(args)
    }

    fn selector_braces(
        &mut self,
        mut selector: VectorSelector,
    ) -> Result<VectorSelector, TimeseriesError> {
        if matches!(self.peek().kind, TokenKind::RBrace) {
            return Err(self.syntax("empty matcher set `{}` is refused", self.peek().pos));
        }
        loop {
            let token = self.next();
            let name = match token.kind {
                TokenKind::Ident(name) => name,
                other => {
                    return Err(self.syntax(
                        format!("expected a label name, found {}", other.describe()),
                        token.pos,
                    ));
                }
            };
            let op_token = self.next();
            let op = match op_token.kind {
                TokenKind::Eq if op_token.text == "=" => "=",
                TokenKind::Eq if op_token.text == "==" => {
                    return Err(self.syntax("matchers use `=`, not `==`", op_token.pos));
                }
                TokenKind::NotEq => "!=",
                TokenKind::RegexMatch => "=~",
                TokenKind::RegexNotMatch => "!~",
                other => {
                    return Err(self.syntax(
                        format!(
                            "expected a matcher operator (=, !=, =~, !~), found {}",
                            other.describe()
                        ),
                        op_token.pos,
                    ));
                }
            };
            let value_token = self.next();
            let value = match value_token.kind {
                TokenKind::String(value) => value,
                other => {
                    return Err(self.syntax(
                        format!(
                            "expected a quoted matcher value, found {}",
                            other.describe()
                        ),
                        value_token.pos,
                    ));
                }
            };
            selector.matchers.push(MatchSpec {
                name,
                op: op.to_string(),
                value,
            });
            match self.peek().kind {
                TokenKind::Comma => {
                    self.next();
                    if matches!(self.peek().kind, TokenKind::RBrace) {
                        self.next();
                        break;
                    }
                }
                TokenKind::RBrace => {
                    self.next();
                    break;
                }
                _ => {
                    let pos = self.peek().pos;
                    return Err(self.syntax("expected `,` or `}`", pos));
                }
            }
        }
        Ok(selector)
    }

    /// Postfix `[window]`, `[window:step]`, `offset <duration>` and `@`.
    fn postfix(&mut self, mut expr: Expr) -> Result<Expr, TimeseriesError> {
        loop {
            match self.peek().kind {
                TokenKind::LBracket => {
                    let open = self.next().pos;
                    let window_token = self.next();
                    let window_ms = duration_ms(window_token.kind, open)?;
                    let step_ms = if matches!(self.peek().kind, TokenKind::Colon) {
                        self.next();
                        if matches!(self.peek().kind, TokenKind::RBracket) {
                            None
                        } else {
                            let step_token = self.next();
                            Some(duration_ms(step_token.kind, step_token.pos)?)
                        }
                    } else {
                        None
                    };
                    self.expect(TokenKind::RBracket)?;
                    let end = self.peek().pos.offset;
                    let pos = expr.pos;
                    let text = self.source[pos.offset..end].trim().to_string();
                    expr = match step_ms {
                        Some(step_ms) => Expr::new(
                            ExprKind::Subquery {
                                expr: Box::new(expr),
                                window_ms,
                                step_ms,
                            },
                            text,
                            pos,
                        ),
                        None => {
                            if !matches!(&expr.kind, ExprKind::Vector(_)) {
                                return Err(self.syntax(
                                    "a range selector applies to a vector selector; use a subquery `[w:s]` for an expression",
                                    open,
                                ));
                            }
                            Expr::new(
                                ExprKind::Matrix {
                                    expr: Box::new(expr),
                                    window_ms,
                                },
                                text,
                                pos,
                            )
                        }
                    };
                }
                TokenKind::Offset => {
                    self.next();
                    let token = self.next();
                    let positive = match token.kind {
                        TokenKind::Duration(ms) => ms,
                        TokenKind::Minus => {
                            // `offset -5m` shifts the evaluation forward.
                            let inner = self.next();
                            -duration_ms(inner.kind, token.pos)?
                        }
                        other => {
                            return Err(self.syntax(
                                format!(
                                    "expected a duration after `offset`, found {}",
                                    other.describe()
                                ),
                                token.pos,
                            ));
                        }
                    };
                    let end = self.peek().pos.offset;
                    let pos = expr.pos;
                    let text = self.source[pos.offset..end].trim().to_string();
                    expr = Expr::new(
                        ExprKind::Offset {
                            expr: Box::new(expr),
                            offset_ms: positive,
                        },
                        text,
                        pos,
                    );
                }
                TokenKind::At => {
                    self.next();
                    let token = self.next();
                    let at = match token.kind {
                        TokenKind::Number(seconds) => AtSpec::Timestamp((seconds * 1000.0) as i64),
                        TokenKind::Minus => {
                            let inner = self.next();
                            match inner.kind {
                                TokenKind::Number(seconds) => {
                                    AtSpec::Timestamp(-((seconds * 1000.0) as i64))
                                }
                                other => {
                                    return Err(self.syntax(
                                        format!("expected a timestamp, found {}", other.describe()),
                                        inner.pos,
                                    ));
                                }
                            }
                        }
                        TokenKind::Ident(name) if name == "start" || name == "end" => {
                            self.expect(TokenKind::LParen)?;
                            self.expect(TokenKind::RParen)?;
                            if name == "start" {
                                AtSpec::Start
                            } else {
                                AtSpec::End
                            }
                        }
                        other => {
                            return Err(self.syntax(
                                format!(
                                    "expected a timestamp or start()/end(), found {}",
                                    other.describe()
                                ),
                                token.pos,
                            ));
                        }
                    };
                    let end = self.peek().pos.offset;
                    let pos = expr.pos;
                    let text = self.source[pos.offset..end].trim().to_string();
                    expr = Expr::new(
                        ExprKind::At {
                            expr: Box::new(expr),
                            at,
                        },
                        text,
                        pos,
                    );
                }
                _ => break,
            }
        }
        Ok(expr)
    }
}

fn operator_power(op: &BinOp) -> u8 {
    match op {
        BinOp::Or => 1,
        BinOp::And | BinOp::Unless | BinOp::Selection(_) => 2,
        BinOp::Eq | BinOp::Neq | BinOp::Gt | BinOp::Lt | BinOp::Ge | BinOp::Le => 3,
        BinOp::Add | BinOp::Sub => 4,
        BinOp::Mul | BinOp::Div | BinOp::Mod => 5,
        BinOp::Pow => 6,
    }
}

fn duration_ms(kind: TokenKind, pos: Position) -> Result<i64, TimeseriesError> {
    match kind {
        TokenKind::Duration(ms) => Ok(ms),
        other => Err(TimeseriesError::PromqlSyntax {
            construct: other.describe(),
            reason: "expected a duration such as `5m`".into(),
            offset: pos.offset,
            line: pos.line,
            column: pos.column,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(text: &str) -> Expr {
        parse(text).unwrap_or_else(|error| panic!("{text}: {error}"))
    }

    /// T084 (FR-061): selectors, aggregations in both grouping positions,
    /// postfix modifiers, precedence and `^` right-associativity.
    #[test]
    fn t084_parses_the_accepted_syntax() {
        let vector = parse_ok("http_requests_total{job=\"api\",host=~\"h.\"}");
        match vector.kind {
            ExprKind::Vector(selector) => {
                assert_eq!(selector.metric.as_deref(), Some("http_requests_total"));
                assert_eq!(selector.matchers.len(), 2);
                assert_eq!(selector.matchers[1].op, "=~");
            }
            other => panic!("expected vector, got {other:?}"),
        }

        // Grouping before and after the arguments.
        for text in [
            "sum by (job) (http_requests_total)",
            "sum(http_requests_total) by (job)",
        ] {
            match parse_ok(text).kind {
                ExprKind::Aggregate {
                    op,
                    param,
                    grouping,
                    ..
                } => {
                    assert_eq!(op, "sum");
                    assert!(param.is_none());
                    assert_eq!(grouping, GroupingSpec::By(vec!["job".into()]));
                }
                other => panic!("expected aggregate, got {other:?}"),
            }
        }
        match parse_ok("topk(5, m) by (host)").kind {
            ExprKind::Aggregate { param, .. } => {
                assert!(
                    matches!(param.as_deref().map(|p| &p.kind), Some(ExprKind::Number(n)) if *n == 5.0)
                );
            }
            other => panic!("expected aggregate, got {other:?}"),
        }

        // Right-associative `^`, left-associative `-`.
        match parse_ok("2 ^ 3 ^ 2").kind {
            ExprKind::Binary { op, rhs, .. } => {
                assert_eq!(op, BinOp::Pow);
                assert!(matches!(rhs.kind, ExprKind::Binary { op: BinOp::Pow, .. }));
            }
            other => panic!("expected binary, got {other:?}"),
        }
        match parse_ok("1 - 2 - 3").kind {
            ExprKind::Binary { op, lhs, .. } => {
                assert_eq!(op, BinOp::Sub);
                assert!(matches!(lhs.kind, ExprKind::Binary { op: BinOp::Sub, .. }));
            }
            other => panic!("expected binary, got {other:?}"),
        }

        // Postfix matrix, subquery, offset (including negative) and `@`.
        assert!(matches!(
            parse_ok("m[5m]").kind,
            ExprKind::Matrix {
                window_ms: 300_000,
                ..
            }
        ));
        assert!(matches!(
            parse_ok("rate(m[5m])[30m:1m]").kind,
            ExprKind::Subquery {
                window_ms: 1_800_000,
                step_ms: 60_000,
                ..
            }
        ));
        match parse_ok("m[5m] offset -1h").kind {
            ExprKind::Offset {
                offset_ms, expr, ..
            } => {
                assert_eq!(offset_ms, -3_600_000);
                assert!(matches!(expr.kind, ExprKind::Matrix { .. }));
            }
            other => panic!("expected offset, got {other:?}"),
        }
        match parse_ok("m @ start()").kind {
            ExprKind::At {
                at: AtSpec::Start, ..
            } => {}
            other => panic!("expected @ start(), got {other:?}"),
        }
        match parse_ok("m @ 1700").kind {
            ExprKind::At {
                at: AtSpec::Timestamp(ms),
                ..
            } => assert_eq!(ms, 1_700_000),
            other => panic!("expected @ timestamp, got {other:?}"),
        }

        // Vector matching and `bool`.
        match parse_ok("m / on(job) group_left(host) n").kind {
            ExprKind::Binary { op, matching, .. } => {
                assert_eq!(op, BinOp::Div);
                assert_eq!(matching.on, Some(vec!["job".into()]));
                assert_eq!(matching.card, Card::ManyToOne);
                assert_eq!(matching.include, vec!["host".to_string()]);
            }
            other => panic!("expected binary, got {other:?}"),
        }
        match parse_ok("m > bool 1").kind {
            ExprKind::Binary {
                bool_modifier,
                op: BinOp::Gt,
                ..
            } => assert!(bool_modifier),
            other => panic!("expected bool comparison, got {other:?}"),
        }

        // MetricsQL selection operators parse as operators so lowering can
        // refuse them by name.
        match parse_ok("m default n").kind {
            ExprKind::Binary {
                op: BinOp::Selection(name),
                ..
            } => assert_eq!(name, "default"),
            other => panic!("expected selection operator, got {other:?}"),
        }

        // Syntax errors name the position; `{}` is refused.
        let error = parse("sum(").unwrap_err();
        assert!(error.to_string().contains("promql_syntax"));
        assert!(parse("{}").is_err());
        assert!(parse("m{a==\"b\"}").is_err());
        assert!(parse("m[5m:1m].x").is_err());
    }
}
