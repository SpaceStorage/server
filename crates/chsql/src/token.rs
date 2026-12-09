//! Tokens (`contracts/chsql-ast.md` §2.1).

pub use crate::span::Span;

/// Reserved words the W1 grammar branches on. Everything else — including
/// ClickHouse engine and type names — lexes as [`TokenKind::Ident`] and is
/// compared case-insensitively by the parser that owns it, so adding a keyword
/// never silently changes a column name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    Create,
    Table,
    If,
    Not,
    Exists,
    Engine,
    Partition,
    By,
    Order,
    Primary,
    Key,
    Settings,
    Default,
    Comment,
    Drop,
    Sync,
    Insert,
    Into,
    Values,
    Select,
    From,
    Where,
    Limit,
    Offset,
    Format,
    As,
    Asc,
    Desc,
    Nulls,
    First,
    Last,
    And,
    Or,
    Between,
    In,
    Explain,
    Distinct,
    Group,
    Having,
    Prewhere,
    With,
    Rollup,
    Cube,
    Totals,
    Ties,
    Except,
    Union,
    All,
    Recursive,
    Join,
    Inner,
    Left,
    Right,
    Full,
    Cross,
    Semi,
    Anti,
    Global,
    Asof,
    On,
}

impl Keyword {
    /// Case-insensitive keyword lookup. A word that is not reserved is `None`
    /// and stays an identifier.
    pub fn from_word(word: &str) -> Option<Self> {
        match word.to_ascii_uppercase().as_str() {
            "CREATE" => Some(Self::Create),
            "TABLE" => Some(Self::Table),
            "IF" => Some(Self::If),
            "NOT" => Some(Self::Not),
            "EXISTS" => Some(Self::Exists),
            "ENGINE" => Some(Self::Engine),
            "PARTITION" => Some(Self::Partition),
            "BY" => Some(Self::By),
            "ORDER" => Some(Self::Order),
            "PRIMARY" => Some(Self::Primary),
            "KEY" => Some(Self::Key),
            "SETTINGS" => Some(Self::Settings),
            "DEFAULT" => Some(Self::Default),
            "COMMENT" => Some(Self::Comment),
            "DROP" => Some(Self::Drop),
            "SYNC" => Some(Self::Sync),
            "INSERT" => Some(Self::Insert),
            "INTO" => Some(Self::Into),
            "VALUES" => Some(Self::Values),
            "SELECT" => Some(Self::Select),
            "FROM" => Some(Self::From),
            "WHERE" => Some(Self::Where),
            "LIMIT" => Some(Self::Limit),
            "OFFSET" => Some(Self::Offset),
            "FORMAT" => Some(Self::Format),
            "AS" => Some(Self::As),
            "ASC" => Some(Self::Asc),
            "DESC" => Some(Self::Desc),
            "NULLS" => Some(Self::Nulls),
            "FIRST" => Some(Self::First),
            "LAST" => Some(Self::Last),
            "AND" => Some(Self::And),
            "OR" => Some(Self::Or),
            "BETWEEN" => Some(Self::Between),
            "IN" => Some(Self::In),
            "EXPLAIN" => Some(Self::Explain),
            "DISTINCT" => Some(Self::Distinct),
            "GROUP" => Some(Self::Group),
            "HAVING" => Some(Self::Having),
            "PREWHERE" => Some(Self::Prewhere),
            "WITH" => Some(Self::With),
            "ROLLUP" => Some(Self::Rollup),
            "CUBE" => Some(Self::Cube),
            "TOTALS" => Some(Self::Totals),
            "TIES" => Some(Self::Ties),
            "EXCEPT" => Some(Self::Except),
            "UNION" => Some(Self::Union),
            "ALL" => Some(Self::All),
            "RECURSIVE" => Some(Self::Recursive),
            "JOIN" => Some(Self::Join),
            "INNER" => Some(Self::Inner),
            "LEFT" => Some(Self::Left),
            "RIGHT" => Some(Self::Right),
            "FULL" => Some(Self::Full),
            "CROSS" => Some(Self::Cross),
            "SEMI" => Some(Self::Semi),
            "ANTI" => Some(Self::Anti),
            "GLOBAL" => Some(Self::Global),
            "ASOF" => Some(Self::Asof),
            "ON" => Some(Self::On),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "CREATE",
            Self::Table => "TABLE",
            Self::If => "IF",
            Self::Not => "NOT",
            Self::Exists => "EXISTS",
            Self::Engine => "ENGINE",
            Self::Partition => "PARTITION",
            Self::By => "BY",
            Self::Order => "ORDER",
            Self::Primary => "PRIMARY",
            Self::Key => "KEY",
            Self::Settings => "SETTINGS",
            Self::Default => "DEFAULT",
            Self::Comment => "COMMENT",
            Self::Drop => "DROP",
            Self::Sync => "SYNC",
            Self::Insert => "INSERT",
            Self::Into => "INTO",
            Self::Values => "VALUES",
            Self::Select => "SELECT",
            Self::From => "FROM",
            Self::Where => "WHERE",
            Self::Limit => "LIMIT",
            Self::Offset => "OFFSET",
            Self::Format => "FORMAT",
            Self::As => "AS",
            Self::Asc => "ASC",
            Self::Desc => "DESC",
            Self::Nulls => "NULLS",
            Self::First => "FIRST",
            Self::Last => "LAST",
            Self::And => "AND",
            Self::Or => "OR",
            Self::Between => "BETWEEN",
            Self::In => "IN",
            Self::Explain => "EXPLAIN",
            Self::Distinct => "DISTINCT",
            Self::Group => "GROUP",
            Self::Having => "HAVING",
            Self::Prewhere => "PREWHERE",
            Self::With => "WITH",
            Self::Rollup => "ROLLUP",
            Self::Cube => "CUBE",
            Self::Totals => "TOTALS",
            Self::Ties => "TIES",
            Self::Except => "EXCEPT",
            Self::Union => "UNION",
            Self::All => "ALL",
            Self::Recursive => "RECURSIVE",
            Self::Join => "JOIN",
            Self::Inner => "INNER",
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
            Self::Full => "FULL",
            Self::Cross => "CROSS",
            Self::Semi => "SEMI",
            Self::Anti => "ANTI",
            Self::Global => "GLOBAL",
            Self::Asof => "ASOF",
            Self::On => "ON",
        }
    }
}

/// The W1 token set (`contracts/chsql-ast.md` §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    /// Backtick- or double-quote-quoted identifier; equivalent to [`Self::Ident`].
    QuotedIdent,
    Keyword(Keyword),
    Integer,
    Float,
    /// Single-quoted text. `DateLit`/`DateTimeLit` are produced by `sema`, not
    /// the lexer — the lexer stays context-free.
    String,
    LParen,
    RParen,
    /// `[` opening an array literal (`025` T166).
    LBracket,
    /// `]` closing an array literal.
    RBracket,
    Comma,
    Dot,
    Semicolon,
    /// `{` opening a query parameter (`{name:Type}`).
    LBrace,
    /// `}` closing a query parameter.
    RBrace,
    /// `:` separating a parameter name from its type.
    Colon,
    /// `::` explicit cast (`025` FR-CH-057).
    DoubleColon,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    /// A comment; skipped by the parser but kept so a test can assert skipping.
    Comment,
    Eof,
}

/// One token with its byte span and source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    /// The token's source text, unescaped for quoted identifiers and strings.
    pub text: String,
}

impl Token {
    pub fn new(kind: TokenKind, span: Span, text: impl Into<String>) -> Self {
        Self {
            kind,
            span,
            text: text.into(),
        }
    }

    /// The token's source spelling, upper-cased for keyword comparison. An
    /// identifier is compared case-sensitively by callers that need ClickHouse
    /// semantics; this helper is only for reserved-word checks.
    pub fn word_upper(&self) -> String {
        self.text.to_ascii_uppercase()
    }
}
