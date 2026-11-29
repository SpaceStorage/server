//! The PromQL / MetricsQL abstract syntax tree (`021` T084; FR-061; R9).
//!
//! The AST is deliberately small: it is the *front end* of a lowering pass, not
//! an interpreter. Every node keeps the source text it was parsed from, so a
//! refusal can echo the construct text instead of naming only a token
//! (`021` FR-063/SC-008).
//!
//! Nodes that are outside the pinned 77-construct fence still parse into a
//! well-formed node (a [`Call`](ExprKind::Call) with an unknown name, or a
//! [`Binary`](ExprKind::Binary) with a selection operator). Lowering — not the
//! parser — is where the fence is enforced, because that is what makes
//! "no silent substitution" a single, testable rule.

use serde::{Deserialize, Serialize};

use crate::promql::lexer::Position;

/// A parsed expression plus the exact text it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    /// The source slice for this node, used for refusal text.
    pub text: String,
    pub pos: Position,
}

impl Expr {
    pub fn new(kind: ExprKind, text: impl Into<String>, pos: Position) -> Self {
        Self {
            kind,
            text: text.into(),
            pos,
        }
    }
}

/// One AST node.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    /// A scalar literal.
    Number(f64),
    /// A string literal (only meaningful as a `count_values` label and as a
    /// matcher value, both of which are parsed directly into their node).
    String(String),
    /// `metric{matchers}`.
    Vector(VectorSelector),
    /// `expr[window]` — a range vector over a selector.
    Matrix { expr: Box<Expr>, window_ms: i64 },
    /// `expr[window:step]` — a subquery.
    Subquery {
        expr: Box<Expr>,
        window_ms: i64,
        step_ms: i64,
    },
    /// A function call. An unknown name stays a call and is refused by the
    /// lowering pass (`021` FR-063).
    Call { name: String, args: Vec<Expr> },
    /// An aggregation, with its optional parameter expression and grouping.
    Aggregate {
        op: String,
        param: Option<Box<Expr>>,
        expr: Box<Expr>,
        grouping: GroupingSpec,
    },
    /// A binary operation with its optional `bool` and vector matching.
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        bool_modifier: bool,
        matching: MatchingSpec,
    },
    /// Unary `-` / `+`.
    Unary { negate: bool, expr: Box<Expr> },
    /// `expr @ <ts>`, `@ start()` or `@ end()`.
    At { expr: Box<Expr>, at: AtSpec },
    /// `expr offset <duration>` (a negative duration shifts forward).
    Offset { expr: Box<Expr>, offset_ms: i64 },
}

/// A vector selector: the metric name (as a `__name__` matcher) plus matchers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VectorSelector {
    /// `Some("metric")` when the selector was written with a bare metric name.
    pub metric: Option<String>,
    pub matchers: Vec<MatchSpec>,
}

/// One label matcher in source form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchSpec {
    pub name: String,
    /// `=`, `!=`, `=~`, `!~`.
    pub op: String,
    pub value: String,
}

/// Grouping clause of an aggregation (`by` / `without`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GroupingSpec {
    /// No clause: the whole vector is one group.
    #[default]
    None,
    By(Vec<String>),
    Without(Vec<String>),
}

/// The `@` modifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtSpec {
    /// `@ <seconds>` — a Unix timestamp in seconds.
    Timestamp(i64),
    /// `@ start()`.
    Start,
    /// `@ end()`.
    End,
}

/// Binary operators, including the three MetricsQL selection operators, which
/// parse but are refused by the lowering pass (`021` FR-062/FR-063).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Neq,
    Gt,
    Lt,
    Ge,
    Le,
    And,
    Or,
    Unless,
    /// `default` / `if` / `ifnot` — outside FR-062, refused at lowering.
    Selection(String),
}

impl BinOp {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Pow => "^",
            Self::Eq => "==",
            Self::Neq => "!=",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Ge => ">=",
            Self::Le => "<=",
            Self::And => "and",
            Self::Or => "or",
            Self::Unless => "unless",
            Self::Selection(name) => name,
        }
    }

    pub fn is_comparison(&self) -> bool {
        matches!(
            self,
            Self::Eq | Self::Neq | Self::Gt | Self::Lt | Self::Ge | Self::Le
        )
    }

    pub fn is_set(&self) -> bool {
        matches!(self, Self::And | Self::Or | Self::Unless)
    }

    pub fn is_selection(&self) -> bool {
        matches!(self, Self::Selection(_))
    }
}

/// Vector-matching cardinality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Card {
    #[default]
    OneToOne,
    /// `group_left`.
    ManyToOne,
    /// `group_right`.
    OneToMany,
}

/// Vector matching: `on` / `ignoring` plus an optional `group_*` with its
/// include list.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MatchingSpec {
    /// `Some(names)` for `on(...)`; `None` means the default full-label match.
    pub on: Option<Vec<String>>,
    pub ignoring: Vec<String>,
    pub card: Card,
    pub include: Vec<String>,
}

impl MatchingSpec {
    pub fn is_default(&self) -> bool {
        self.on.is_none()
            && self.ignoring.is_empty()
            && self.card == Card::OneToOne
            && self.include.is_empty()
    }
}
