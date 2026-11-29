//! The in-house PromQL / MetricsQL lexer (`021` T084; FR-061; R9).
//!
//! One pass over the source produces a token stream with byte offsets and
//! 1-based line/column positions, so every refusal can point at the construct
//! that caused it. The token set is exactly what the accepted matrix needs:
//! identifiers (metric/label/function names), numbers, strings, durations
//! (`5m`, `1h30m`), punctuation, the comparison/arithmetic operators, and the
//! reserved words (`and`, `or`, `unless`, `bool`, `by`, `without`, `on`,
//! `ignoring`, `group_left`, `group_right`, `offset`).
//!
//! MetricsQL selection operators (`default`, `if`, `ifnot`) are **not** reserved
//! words: they lex as identifiers and the parser promotes them to binary
//! operators only in operator position, so the lowering pass can refuse them by
//! name (`021` FR-062/FR-063).

use crate::error::TimeseriesError;

/// A source position, 1-based for line and column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Position {
    pub offset: usize,
    pub line: u32,
    pub column: u32,
}

impl std::fmt::Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {} column {}", self.line, self.column)
    }
}

/// One lexical token.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    Number(f64),
    /// A string literal with escapes already decoded.
    String(String),
    /// A duration literal in milliseconds.
    Duration(i64),
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Colon,
    At,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Eq,
    NotEq,
    Gt,
    Lt,
    Ge,
    Le,
    RegexMatch,
    RegexNotMatch,
    /// Reserved words.
    And,
    Or,
    Unless,
    Bool,
    By,
    Without,
    On,
    Ignoring,
    GroupLeft,
    GroupRight,
    Offset,
    Eof,
}

impl TokenKind {
    /// A short human-readable name, used in syntax errors.
    pub fn describe(&self) -> String {
        match self {
            Self::Ident(name) => format!("identifier `{name}`"),
            Self::Number(value) => format!("number `{value}`"),
            Self::String(value) => format!("string `\"{value}\"`"),
            Self::Duration(ms) => format!("duration `{ms}ms`"),
            other => format!("`{}`", other.symbol()),
        }
    }

    fn symbol(&self) -> &'static str {
        match self {
            Self::LParen => "(",
            Self::RParen => ")",
            Self::LBrace => "{",
            Self::RBrace => "}",
            Self::LBracket => "[",
            Self::RBracket => "]",
            Self::Comma => ",",
            Self::Colon => ":",
            Self::At => "@",
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Star => "*",
            Self::Slash => "/",
            Self::Percent => "%",
            Self::Caret => "^",
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Ge => ">=",
            Self::Le => "<=",
            Self::RegexMatch => "=~",
            Self::RegexNotMatch => "!~",
            Self::And => "and",
            Self::Or => "or",
            Self::Unless => "unless",
            Self::Bool => "bool",
            Self::By => "by",
            Self::Without => "without",
            Self::On => "on",
            Self::Ignoring => "ignoring",
            Self::GroupLeft => "group_left",
            Self::GroupRight => "group_right",
            Self::Offset => "offset",
            Self::Eof => "end of input",
            Self::Ident(_) | Self::Number(_) | Self::String(_) | Self::Duration(_) => "",
        }
    }

    /// Whether the token is a reserved word.
    pub fn is_reserved(&self) -> bool {
        matches!(
            self,
            Self::And
                | Self::Or
                | Self::Unless
                | Self::Bool
                | Self::By
                | Self::Without
                | Self::On
                | Self::Ignoring
                | Self::GroupLeft
                | Self::GroupRight
                | Self::Offset
        )
    }
}

/// A token with its source span.
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    pub pos: Position,
    /// End offset (exclusive) into the source.
    pub end: usize,
}

/// Tokenize a query. A lexing failure names the construct and its position.
pub fn tokenize(input: &str) -> Result<Vec<Token>, TimeseriesError> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut line = 1u32;
    let mut column = 1u32;
    // Inside `[...]` a `:` separates a range window from a subquery step and can
    // never start a metric name, so it is always a colon token there.
    let mut bracket_depth = 0usize;

    let position = |offset: usize, line: u32, column: u32| Position {
        offset,
        line,
        column,
    };

    while index < bytes.len() {
        let byte = bytes[index];
        // Whitespace.
        if byte == b'\n' {
            index += 1;
            line += 1;
            column = 1;
            continue;
        }
        if byte.is_ascii_whitespace() {
            index += 1;
            column += 1;
            continue;
        }
        // Comments (`#` to end of line), as Prometheus allows.
        if byte == b'#' {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        let start = index;
        let pos = position(index, line, column);

        // Identifiers: `[a-zA-Z_:][a-zA-Z0-9_:]*`. A leading `:` is only a
        // metric-name character outside brackets (see `bracket_depth`).
        if byte.is_ascii_alphabetic() || byte == b'_' || (byte == b':' && bracket_depth == 0) {
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric()
                    || bytes[index] == b'_'
                    || bytes[index] == b':')
            {
                index += 1;
            }
            let text = &input[start..index];
            column += (index - start) as u32;
            let kind = match text {
                "and" => TokenKind::And,
                "or" => TokenKind::Or,
                "unless" => TokenKind::Unless,
                "bool" => TokenKind::Bool,
                "by" => TokenKind::By,
                "without" => TokenKind::Without,
                "on" => TokenKind::On,
                "ignoring" => TokenKind::Ignoring,
                "group_left" => TokenKind::GroupLeft,
                "group_right" => TokenKind::GroupRight,
                "offset" => TokenKind::Offset,
                other => TokenKind::Ident(other.to_string()),
            };
            tokens.push(Token {
                kind,
                text: text.to_string(),
                pos,
                end: index,
            });
            continue;
        }

        // Numbers, including durations when a unit follows immediately.
        if byte.is_ascii_digit()
            || (byte == b'.' && index + 1 < bytes.len() && bytes[index + 1].is_ascii_digit())
        {
            let number_start = index;
            let mut seen_dot = false;
            let mut seen_exponent = false;
            while index < bytes.len() {
                let current = bytes[index];
                if current.is_ascii_digit() {
                    index += 1;
                } else if current == b'.' && !seen_dot && !seen_exponent {
                    seen_dot = true;
                    index += 1;
                } else if (current == b'e' || current == b'E') && !seen_exponent {
                    seen_exponent = true;
                    index += 1;
                    if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
                        index += 1;
                    }
                } else {
                    break;
                }
            }
            let number_text = &input[number_start..index];
            // A duration is a run of `<int><unit>` groups with no decimal point
            // and no exponent: `5m`, `1h30m`, `250ms`.
            if !seen_dot && !seen_exponent && index < bytes.len() && is_unit_start(bytes[index]) {
                let (duration, consumed) = lex_duration(input, number_start, pos)?;
                column += consumed as u32;
                index = number_start + consumed;
                tokens.push(Token {
                    kind: TokenKind::Duration(duration),
                    text: input[number_start..index].to_string(),
                    pos,
                    end: index,
                });
                continue;
            }
            let value: f64 = number_text
                .parse()
                .map_err(|_| TimeseriesError::PromqlSyntax {
                    construct: number_text.to_string(),
                    reason: "not a number".into(),
                    offset: pos.offset,
                    line: pos.line,
                    column: pos.column,
                })?;
            column += (index - start) as u32;
            tokens.push(Token {
                kind: TokenKind::Number(value),
                text: number_text.to_string(),
                pos,
                end: index,
            });
            continue;
        }

        // Strings: double- or single-quoted with the Prometheus escapes.
        if byte == b'"' || byte == b'\'' {
            let quote = byte;
            index += 1;
            let mut value = String::new();
            let mut closed = false;
            while index < bytes.len() {
                let current = bytes[index];
                if current == quote {
                    index += 1;
                    closed = true;
                    break;
                }
                if current == b'\\' {
                    index += 1;
                    let Some(escaped) = bytes.get(index).copied() else {
                        break;
                    };
                    value.push(match escaped {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'\\' => '\\',
                        b'"' => '"',
                        b'\'' => '\'',
                        other => other as char,
                    });
                    index += 1;
                    continue;
                }
                value.push(current as char);
                index += 1;
            }
            if !closed {
                return Err(TimeseriesError::PromqlSyntax {
                    construct: input[start..].to_string(),
                    reason: "unterminated string literal".into(),
                    offset: pos.offset,
                    line: pos.line,
                    column: pos.column,
                });
            }
            column += (index - start) as u32;
            tokens.push(Token {
                kind: TokenKind::String(value),
                text: input[start..index].to_string(),
                pos,
                end: index,
            });
            continue;
        }

        // Operators and punctuation; longest match first.
        let two = |next: u8| index + 1 < bytes.len() && bytes[index + 1] == next;
        let (kind, width) = match byte {
            b'(' => (TokenKind::LParen, 1),
            b')' => (TokenKind::RParen, 1),
            b'{' => (TokenKind::LBrace, 1),
            b'}' => (TokenKind::RBrace, 1),
            b'[' => {
                bracket_depth += 1;
                (TokenKind::LBracket, 1)
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                (TokenKind::RBracket, 1)
            }
            b',' => (TokenKind::Comma, 1),
            b':' => (TokenKind::Colon, 1),
            b'@' => (TokenKind::At, 1),
            b'+' => (TokenKind::Plus, 1),
            b'-' => (TokenKind::Minus, 1),
            b'*' => (TokenKind::Star, 1),
            b'/' => (TokenKind::Slash, 1),
            b'%' => (TokenKind::Percent, 1),
            b'^' => (TokenKind::Caret, 1),
            b'=' if two(b'~') => (TokenKind::RegexMatch, 2),
            b'=' if two(b'=') => (TokenKind::Eq, 2),
            b'=' => (TokenKind::Eq, 1),
            b'!' if two(b'~') => (TokenKind::RegexNotMatch, 2),
            b'!' if two(b'=') => (TokenKind::NotEq, 2),
            b'>' if two(b'=') => (TokenKind::Ge, 2),
            b'>' => (TokenKind::Gt, 1),
            b'<' if two(b'=') => (TokenKind::Le, 2),
            b'<' => (TokenKind::Lt, 1),
            other => {
                return Err(TimeseriesError::PromqlSyntax {
                    construct: (other as char).to_string(),
                    reason: "unexpected character".into(),
                    offset: pos.offset,
                    line: pos.line,
                    column: pos.column,
                });
            }
        };
        index += width;
        column += width as u32;
        tokens.push(Token {
            kind,
            text: input[start..index].to_string(),
            pos,
            end: index,
        });
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        text: String::new(),
        pos: position(index, line, column),
        end: index,
    });
    Ok(tokens)
}

fn is_unit_start(byte: u8) -> bool {
    // A digit run followed immediately by a letter is always a duration
    // attempt; an unknown unit is then refused by `lex_duration` (so `5x` and
    // `m[5x]` fail as named syntax errors rather than lexing as `5` + `x`).
    byte.is_ascii_alphabetic()
}

/// Parse a compound duration (`1h30m`) starting at `start`; returns the value in
/// milliseconds and how many bytes were consumed.
fn lex_duration(input: &str, start: usize, pos: Position) -> Result<(i64, usize), TimeseriesError> {
    let bytes = input.as_bytes();
    let mut index = start;
    let mut total: i64 = 0;
    let mut groups = 0usize;
    loop {
        if index >= bytes.len() || !bytes[index].is_ascii_digit() {
            break;
        }
        let digits_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let amount: i64 =
            input[digits_start..index]
                .parse()
                .map_err(|_| TimeseriesError::PromqlSyntax {
                    construct: input[start..index].to_string(),
                    reason: "duration component is not an integer".into(),
                    offset: pos.offset,
                    line: pos.line,
                    column: pos.column,
                })?;
        let unit_start = index;
        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        let unit = &input[unit_start..index];
        let factor: i64 = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            "w" => 604_800_000,
            "y" => 31_536_000_000,
            _ => {
                return Err(TimeseriesError::PromqlSyntax {
                    construct: format!("{amount}{unit}"),
                    reason: "unknown duration unit (ms, s, m, h, d, w, y)".into(),
                    offset: pos.offset,
                    line: pos.line,
                    column: pos.column,
                });
            }
        };
        total = total.saturating_add(amount.saturating_mul(factor));
        groups += 1;
        if index >= bytes.len() || !bytes[index].is_ascii_digit() {
            break;
        }
    }
    if groups == 0 {
        return Err(TimeseriesError::PromqlSyntax {
            construct: input[start..].to_string(),
            reason: "expected a duration".into(),
            offset: pos.offset,
            line: pos.line,
            column: pos.column,
        });
    }
    Ok((total, index - start))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T084 (FR-061): the lexer covers the pinned token set with positions and
    /// refuses an unexpected character naming where it is.
    #[test]
    fn t084_tokens_durations_strings_and_positions() {
        let tokens =
            tokenize("sum by (job) (rate(http_requests_total{host=~\"h.\"}[5m])) @ 1700").unwrap();
        let kinds: Vec<&TokenKind> = tokens.iter().map(|token| &token.kind).collect();
        assert!(matches!(kinds[0], TokenKind::Ident(name) if name == "sum"));
        assert_eq!(kinds[1], &TokenKind::By);
        assert_eq!(kinds[2], &TokenKind::LParen);
        assert!(matches!(kinds[3], TokenKind::Ident(name) if name == "job"));
        assert_eq!(kinds[4], &TokenKind::RParen);
        assert_eq!(kinds[5], &TokenKind::LParen);
        assert!(matches!(kinds[6], TokenKind::Ident(name) if name == "rate"));
        assert!(matches!(&tokens[8].kind, TokenKind::Ident(name) if name == "http_requests_total"));
        assert_eq!(tokens[9].kind, TokenKind::LBrace);
        assert!(matches!(&tokens[10].kind, TokenKind::Ident(name) if name == "host"));
        assert_eq!(tokens[11].kind, TokenKind::RegexMatch);
        assert_eq!(tokens[12].kind, TokenKind::String("h.".into()));
        assert_eq!(tokens[13].kind, TokenKind::RBrace);
        assert_eq!(tokens[14].kind, TokenKind::LBracket);
        assert_eq!(tokens[15].kind, TokenKind::Duration(300_000));
        assert_eq!(tokens[16].kind, TokenKind::RBracket);
        assert_eq!(tokens[17].kind, TokenKind::RParen);
        assert_eq!(tokens[18].kind, TokenKind::RParen);
        assert_eq!(tokens[19].kind, TokenKind::At);
        assert_eq!(tokens[20].kind, TokenKind::Number(1700.0));
        assert_eq!(tokens[21].kind, TokenKind::Eof);
        // Positions are 1-based and point at the token's first byte.
        assert_eq!(tokens[0].pos.line, 1);
        assert_eq!(tokens[0].pos.column, 1);
        assert_eq!(tokens[1].pos.column, 5);

        // Compound durations and the unit table.
        let durations = |text: &str| match &tokenize(text).unwrap()[0].kind {
            TokenKind::Duration(ms) => *ms,
            other => panic!("expected duration, got {other:?}"),
        };
        assert_eq!(durations("250ms"), 250);
        assert_eq!(durations("1h30m"), 5_400_000);
        assert_eq!(durations("1d"), 86_400_000);
        assert_eq!(durations("1w"), 604_800_000);
        assert_eq!(durations("1y"), 31_536_000_000);
        // `5m` then a metric name is two tokens, not one duration.
        let two = tokenize("5m").unwrap();
        assert_eq!(two.len(), 2);

        // Strings decode escapes; comments are skipped.
        let quoted = tokenize("\"a\\\"b\" # comment\n'c'").unwrap();
        assert_eq!(quoted[0].kind, TokenKind::String("a\"b".into()));
        assert_eq!(quoted[1].kind, TokenKind::String("c".into()));
        assert_eq!(quoted[1].pos.line, 2);

        // An unexpected character names its position.
        let error = tokenize("sum(\n  $)").unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::PromqlSyntax {
                line: 2,
                column: 3,
                ..
            }
        ));
        assert!(error.to_string().contains("promql_syntax"));
        assert!(tokenize("m[5x]").is_err());
        assert!(tokenize("\"open").is_err());
    }
}
