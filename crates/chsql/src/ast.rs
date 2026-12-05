//! W1 AST (`contracts/chsql-ast.md` §4).
//!
//! Every statement carries its [`Span`]; expressions carry one too, because a
//! refusal must point at the operator that was refused. Names keep their case.

pub use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub struct Statement<T> {
    pub node: T,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StatementKind {
    CreateTable(CreateTable),
    DropTable(DropTable),
    Insert(Insert),
    Select(Select),
    /// `EXPLAIN <statement>`: parsed and constructed in W1. Lowering delegates to
    /// the inner plan, so `EXPLAIN <refused statement>` reports the same code and
    /// identifier as executing it (`contracts/ir-lowering.md` §2).
    Explain(Box<Statement<StatementKind>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualifiedName {
    /// One part (table) or two (`database.table`). Three-part names are refused
    /// by the parser before this type exists.
    pub parts: Vec<Ident>,
    pub span: Span,
}

impl QualifiedName {
    pub fn database(&self) -> Option<&str> {
        match self.parts.len() {
            2 => Some(self.parts[0].name.as_str()),
            _ => None,
        }
    }

    pub fn table(&self) -> &str {
        &self.parts[self.parts.len() - 1].name
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    pub name: String,
    pub quoted: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub if_not_exists: bool,
    pub name: QualifiedName,
    pub columns: Vec<ColumnDef>,
    pub engine: EngineClause,
    pub partition_by: Option<PartitionExpr>,
    pub order_by: Vec<Ident>,
    pub primary_key: Option<Vec<Ident>>,
    pub settings: Vec<Setting>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineClause {
    /// The engine name as written (`MergeTree` is the only accepted one).
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: Ident,
    pub ty: TypeName,
    pub default: Option<Literal>,
    pub comment: Option<String>,
    pub span: Span,
}

/// The 13 W1 type productions (`contracts/chsql-ast.md` §3.2). A refused type
/// never reaches this enum: `parser::types` returns `48` naming it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeName {
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Int8,
    Int16,
    Int32,
    Int64,
    Float64,
    String,
    Date,
    DateTime,
    FixedString(u64),
}

impl TypeName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UInt8 => "UInt8",
            Self::UInt16 => "UInt16",
            Self::UInt32 => "UInt32",
            Self::UInt64 => "UInt64",
            Self::Int8 => "Int8",
            Self::Int16 => "Int16",
            Self::Int32 => "Int32",
            Self::Int64 => "Int64",
            Self::Float64 => "Float64",
            Self::String => "String",
            Self::Date => "Date",
            Self::DateTime => "DateTime",
            Self::FixedString(_) => "FixedString",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartitionExpr {
    ToYYYYMM(Ident),
    ToYYYYMMDD(Ident),
    /// `PARTITION BY col`; accepted only when the column is `Date`/`DateTime`
    /// (`contracts/chsql-ast.md` §3.1), refused `53` by `sema` otherwise.
    Column(Ident),
}

impl PartitionExpr {
    pub fn column(&self) -> &Ident {
        match self {
            Self::ToYYYYMM(column) | Self::ToYYYYMMDD(column) | Self::Column(column) => column,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub name: Ident,
    pub value: Literal,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DropTable {
    pub if_exists: bool,
    pub name: QualifiedName,
    /// `SYNC` is accepted as a no-op: a W1 drop is synchronous.
    pub sync: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: QualifiedName,
    pub columns: Option<Vec<Ident>>,
    pub source: InsertSource,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    /// `INSERT INTO t SELECT …` — W1 accepts it and lowers to
    /// `Insert { input: Project { Scan } }`.
    Select(Box<Select>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub projection: Vec<SelectItem>,
    pub from: QualifiedName,
    pub filter: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub settings: Vec<Setting>,
    pub format: Option<Format>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    Column { name: Ident, alias: Option<Ident> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub column: Ident,
    pub direction: Direction,
    pub nulls: NullsOrder,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrder {
    Default,
    First,
    Last,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Native,
    RowBinary,
    Csv,
    Tsv,
    JsonEachRow,
}

impl Format {
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "native" => Some(Self::Native),
            "rowbinary" => Some(Self::RowBinary),
            "csv" => Some(Self::Csv),
            "tsv" => Some(Self::Tsv),
            "jsoneachrow" => Some(Self::JsonEachRow),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::RowBinary => "RowBinary",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::JsonEachRow => "JSONEachRow",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal, Span),
    /// One or two parts; a three-part name is refused by the parser.
    Column(QualifiedName),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        span: Span,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
        span: Span,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Self::Literal(_, span)
            | Self::Unary { span, .. }
            | Self::Binary { span, .. }
            | Self::Between { span, .. }
            | Self::InList { span, .. } => *span,
            Self::Column(name) => name.span,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

impl BinaryOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq | Self::NotEq | Self::Lt | Self::LtEq | Self::Gt | Self::GtEq
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// `i128` so both `UInt64::MAX` and `Int64::MIN` round-trip before `sema`
    /// narrows to the target domain.
    Integer(i128),
    Float(f64),
    String(String),
    /// Days since 1970-01-01.
    Date(i32),
    /// Seconds since epoch, UTC.
    DateTime(i64),
    /// Only valid inside an `IN` list under W1 rules; a value position refuses it.
    Null,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(name: &str, start: u32) -> Ident {
        Ident {
            name: name.into(),
            quoted: false,
            span: Span::new(start as usize, start as usize + name.len()),
        }
    }

    fn qualified(name: &str, start: u32) -> QualifiedName {
        let part = ident(name, start);
        QualifiedName {
            span: part.span,
            parts: vec![part],
        }
    }

    fn expr() -> Expr {
        Expr::Literal(Literal::Integer(1), Span::new(0, 1))
    }

    /// T009: construct one of each statement and assert every node carries a
    /// non-empty span.
    #[test]
    fn every_ast_node_carries_its_span() {
        let span = Span::new(0, 10);
        let select = Select {
            projection: vec![SelectItem::Column {
                name: ident("a", 0),
                alias: None,
            }],
            from: qualified("t", 3),
            filter: Some(expr()),
            order_by: vec![OrderItem {
                column: ident("a", 0),
                direction: Direction::Asc,
                nulls: NullsOrder::Default,
                span: Span::new(0, 1),
            }],
            limit: Some(1),
            offset: Some(0),
            settings: vec![],
            format: Some(Format::Tsv),
            span,
        };
        let statements = vec![
            Statement {
                node: StatementKind::CreateTable(CreateTable {
                    if_not_exists: false,
                    name: qualified("t", 0),
                    columns: vec![ColumnDef {
                        name: ident("a", 0),
                        ty: TypeName::Int32,
                        default: None,
                        comment: None,
                        span: Span::new(0, 2),
                    }],
                    engine: EngineClause {
                        name: "MergeTree".into(),
                        span: Span::new(0, 9),
                    },
                    partition_by: None,
                    order_by: vec![ident("a", 0)],
                    primary_key: None,
                    settings: vec![],
                    span,
                }),
                span,
            },
            Statement {
                node: StatementKind::DropTable(DropTable {
                    if_exists: true,
                    name: qualified("t", 0),
                    sync: true,
                    span,
                }),
                span,
            },
            Statement {
                node: StatementKind::Insert(Insert {
                    table: qualified("t", 0),
                    columns: Some(vec![ident("a", 0)]),
                    source: InsertSource::Values(vec![vec![expr()]]),
                    span,
                }),
                span,
            },
            Statement {
                node: StatementKind::Select(select.clone()),
                span,
            },
            Statement {
                node: StatementKind::Explain(Box::new(Statement {
                    node: StatementKind::Select(select.clone()),
                    span,
                })),
                span,
            },
        ];
        for statement in statements {
            assert!(statement.span.start < statement.span.end, "{statement:?}");
        }
        assert!(expr().span().start < expr().span().end);
        assert!(select.span.start < select.span.end);
    }
}
