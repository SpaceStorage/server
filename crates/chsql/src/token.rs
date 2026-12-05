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
    Comma,
    Dot,
    Semicolon,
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
