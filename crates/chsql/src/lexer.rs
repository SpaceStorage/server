//! Lexer (`contracts/chsql-ast.md` §2). Context-free: it never decides whether a
//! string literal is a `Date`; `sema` does that against the column domain.

use crate::refusal::{ClickHouseError, SYNTAX_ERROR};
use crate::span::Span;
use crate::token::{Keyword, Token, TokenKind};

/// Tokenise one statement. The returned vector always ends with
/// [`TokenKind::Eof`]; comments are returned as [`TokenKind::Comment`] so the
/// parser can skip them (and a test can assert they were seen, not swallowed).
pub fn lex(sql: &str) -> Result<Vec<Token>, ClickHouseError> {
    let chars: Vec<(usize, char)> = sql.char_indices().collect();
    let byte_len = sql.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    let peek = |i: usize| -> Option<char> { chars.get(i).map(|(_, c)| *c) };
    let end_at = |j: usize| -> usize {
        if j < chars.len() {
            chars[j].0
        } else {
            byte_len
        }
    };

    while i < chars.len() {
        let (start, c) = chars[i];
        match c {
            c if c.is_whitespace() => {
                i += 1;
                continue;
            }
            '#' => {
                let mut j = i + 1;
                while j < chars.len() && chars[j].1 != '\n' {
                    j += 1;
                }
                tokens.push(Token::new(
                    TokenKind::Comment,
                    Span::new(start, end_at(j)),
                    &sql[start..end_at(j)],
                ));
                i = j;
                continue;
            }
            '-' if peek(i + 1) == Some('-') => {
                let mut j = i + 2;
                while j < chars.len() && chars[j].1 != '\n' {
                    j += 1;
                }
                tokens.push(Token::new(
                    TokenKind::Comment,
                    Span::new(start, end_at(j)),
                    &sql[start..end_at(j)],
                ));
                i = j;
                continue;
            }
            '/' if peek(i + 1) == Some('*') => {
                let mut j = i + 2;
                let mut closed = false;
                while j < chars.len() {
                    if chars[j].1 == '*' && peek(j + 1) == Some('/') {
                        j += 2;
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                if !closed {
                    return Err(ClickHouseError::syntax(
                        "unterminated block comment",
                        Span::new(start, end_at(j)),
                    ));
                }
                tokens.push(Token::new(
                    TokenKind::Comment,
                    Span::new(start, end_at(j)),
                    &sql[start..end_at(j)],
                ));
                i = j;
                continue;
            }
            '\'' => {
                let mut text = String::new();
                let mut j = i + 1;
                let mut closed = false;
                while j < chars.len() {
                    let ch = chars[j].1;
                    if ch == '\'' {
                        if peek(j + 1) == Some('\'') {
                            text.push('\'');
                            j += 2;
                            continue;
                        }
                        j += 1;
                        closed = true;
                        break;
                    }
                    if ch == '\\' {
                        match peek(j + 1) {
                            Some(escaped) => {
                                text.push(unescape(escaped));
                                j += 2;
                                continue;
                            }
                            None => break,
                        }
                    }
                    text.push(ch);
                    j += 1;
                }
                if !closed {
                    return Err(ClickHouseError::syntax(
                        "unterminated string literal",
                        Span::new(start, end_at(chars.len())),
                    ));
                }
                tokens.push(Token::new(
                    TokenKind::String,
                    Span::new(start, end_at(j)),
                    text,
                ));
                i = j;
                continue;
            }
            '"' | '`' => {
                let quote = c;
                let mut text = String::new();
                let mut j = i + 1;
                let mut closed = false;
                while j < chars.len() {
                    let ch = chars[j].1;
                    if ch == quote {
                        if peek(j + 1) == Some(quote) {
                            text.push(quote);
                            j += 2;
                            continue;
                        }
                        j += 1;
                        closed = true;
                        break;
                    }
                    if ch == '\\' {
                        match peek(j + 1) {
                            Some(escaped) => {
                                text.push(escaped);
                                j += 2;
                                continue;
                            }
                            None => break,
                        }
                    }
                    text.push(ch);
                    j += 1;
                }
                if !closed {
                    return Err(ClickHouseError::syntax(
                        "unterminated quoted identifier",
                        Span::new(start, end_at(chars.len())),
                    ));
                }
                tokens.push(Token::new(
                    TokenKind::QuotedIdent,
                    Span::new(start, end_at(j)),
                    text,
                ));
                i = j;
                continue;
            }
            c if c.is_ascii_digit() => {
                let mut j = i;
                let mut is_float = false;
                if c == '0' && matches!(peek(i + 1), Some('x') | Some('X')) {
                    j = i + 2;
                    let mut saw_digit = false;
                    while j < chars.len() && chars[j].1.is_ascii_hexdigit() {
                        saw_digit = true;
                        j += 1;
                    }
                    if !saw_digit {
                        return Err(ClickHouseError::syntax(
                            "hex literal without digits",
                            Span::new(start, end_at(j)),
                        ));
                    }
                } else {
                    while j < chars.len() && chars[j].1.is_ascii_digit() {
                        j += 1;
                    }
                    if peek(j) == Some('.') {
                        is_float = true;
                        j += 1;
                        while j < chars.len() && chars[j].1.is_ascii_digit() {
                            j += 1;
                        }
                    }
                    if matches!(peek(j), Some('e') | Some('E')) {
                        let mut k = j + 1;
                        if matches!(peek(k), Some('+') | Some('-')) {
                            k += 1;
                        }
                        if k < chars.len() && chars[k].1.is_ascii_digit() {
                            is_float = true;
                            j = k;
                            while j < chars.len() && chars[j].1.is_ascii_digit() {
                                j += 1;
                            }
                        }
                    }
                }
                let text = &sql[start..end_at(j)];
                tokens.push(Token::new(
                    if is_float {
                        TokenKind::Float
                    } else {
                        TokenKind::Integer
                    },
                    Span::new(start, end_at(j)),
                    text,
                ));
                i = j;
                continue;
            }
            c if c.is_alphanumeric() || c == '_' => {
                let mut j = i + 1;
                while j < chars.len() {
                    let ch = chars[j].1;
                    if ch.is_alphanumeric() || ch == '_' {
                        j += 1;
                    } else {
                        break;
                    }
                }
                let text = &sql[start..end_at(j)];
                let kind = match Keyword::from_word(text) {
                    Some(keyword) => TokenKind::Keyword(keyword),
                    None => TokenKind::Ident,
                };
                tokens.push(Token::new(kind, Span::new(start, end_at(j)), text));
                i = j;
                continue;
            }
            '(' => one(&mut tokens, TokenKind::LParen, start, end_at(i + 1), "("),
            ')' => one(&mut tokens, TokenKind::RParen, start, end_at(i + 1), ")"),
            '[' => one(&mut tokens, TokenKind::LBracket, start, end_at(i + 1), "["),
            ']' => one(&mut tokens, TokenKind::RBracket, start, end_at(i + 1), "]"),
            ',' => one(&mut tokens, TokenKind::Comma, start, end_at(i + 1), ","),
            '.' => one(&mut tokens, TokenKind::Dot, start, end_at(i + 1), "."),
            ';' => one(
                &mut tokens,
                TokenKind::Semicolon,
                start,
                end_at(i + 1),
                ";",
            ),
            '{' => one(&mut tokens, TokenKind::LBrace, start, end_at(i + 1), "{"),
            '}' => one(&mut tokens, TokenKind::RBrace, start, end_at(i + 1), "}"),
            ':' => {
                if peek(i + 1) == Some(':') {
                    one(
                        &mut tokens,
                        TokenKind::DoubleColon,
                        start,
                        end_at(i + 2),
                        "::",
                    );
                    i += 1;
                } else {
                    one(&mut tokens, TokenKind::Colon, start, end_at(i + 1), ":");
                }
            }
            '*' => one(&mut tokens, TokenKind::Star, start, end_at(i + 1), "*"),
            '+' => one(&mut tokens, TokenKind::Plus, start, end_at(i + 1), "+"),
            '%' => one(&mut tokens, TokenKind::Percent, start, end_at(i + 1), "%"),
            '/' => one(&mut tokens, TokenKind::Slash, start, end_at(i + 1), "/"),
            '-' => one(&mut tokens, TokenKind::Minus, start, end_at(i + 1), "-"),
            '=' => {
                if peek(i + 1) == Some('=') {
                    one(&mut tokens, TokenKind::Eq, start, end_at(i + 2), "==");
                    i += 1;
                } else {
                    one(&mut tokens, TokenKind::Eq, start, end_at(i + 1), "=");
                }
            }
            '!' if peek(i + 1) == Some('=') => {
                one(&mut tokens, TokenKind::NotEq, start, end_at(i + 2), "!=");
                i += 1;
            }
            '<' => {
                if peek(i + 1) == Some('=') {
                    one(&mut tokens, TokenKind::LtEq, start, end_at(i + 2), "<=");
                    i += 1;
                } else if peek(i + 1) == Some('>') {
                    one(&mut tokens, TokenKind::NotEq, start, end_at(i + 2), "<>");
                    i += 1;
                } else {
                    one(&mut tokens, TokenKind::Lt, start, end_at(i + 1), "<");
                }
            }
            '>' => {
                if peek(i + 1) == Some('=') {
                    one(&mut tokens, TokenKind::GtEq, start, end_at(i + 2), ">=");
                    i += 1;
                } else {
                    one(&mut tokens, TokenKind::Gt, start, end_at(i + 1), ">");
                }
            }
            other => {
                return Err(ClickHouseError::at(
                    SYNTAX_ERROR,
                    format!("unexpected character '{other}'"),
                    Span::new(start, end_at(i + 1)),
                ));
            }
        }
        i += 1;
    }

    tokens.push(Token::new(
        TokenKind::Eof,
        Span::new(byte_len, byte_len),
        "",
    ));
    Ok(tokens)
}

fn one(tokens: &mut Vec<Token>, kind: TokenKind, start: usize, end: usize, text: &str) {
    tokens.push(Token::new(kind, Span::new(start, end), text));
}

fn unescape(c: char) -> char {
    match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        other => other,
    }
}

/// Parse a lexed integer literal into an `i128`. `0x` hex is accepted; a value
/// that does not fit `i128` is `None` (the caller refuses it `36`).
pub fn parse_integer(text: &str) -> Option<i128> {
    let text = text.trim();
    if let Some(hex) = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
    {
        i128::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<i128>().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<TokenKind> {
        lex(sql)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind != TokenKind::Comment)
            .map(|t| t.kind)
            .collect()
    }

    /// T005: every W1 token kind is produced, including both quoting styles,
    /// hex integers, floats, `''` escapes, all comparison operators and the
    /// arithmetic/punctuation set.
    #[test]
    fn lexer_covers_every_token_kind() {
        let sql = "a `b` \"c\" 12 0xff 1.5e3 'str' ( ) , . ; * + - / % = == != <> < <= > >= ";
        let want = vec![
            TokenKind::Ident,
            TokenKind::QuotedIdent,
            TokenKind::QuotedIdent,
            TokenKind::Integer,
            TokenKind::Integer,
            TokenKind::Float,
            TokenKind::String,
            TokenKind::LParen,
            TokenKind::RParen,
            TokenKind::Comma,
            TokenKind::Dot,
            TokenKind::Semicolon,
            TokenKind::Star,
            TokenKind::Plus,
            TokenKind::Minus,
            TokenKind::Slash,
            TokenKind::Percent,
            TokenKind::Eq,
            TokenKind::Eq,
            TokenKind::NotEq,
            TokenKind::NotEq,
            TokenKind::Lt,
            TokenKind::LtEq,
            TokenKind::Gt,
            TokenKind::GtEq,
            TokenKind::Eof,
        ];
        assert_eq!(kinds(sql), want);

        // Reserved words are keywords; ordinary names are identifiers.
        assert_eq!(
            kinds("SELECT a FROM t"),
            vec![
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Ident,
                TokenKind::Keyword(Keyword::From),
                TokenKind::Ident,
                TokenKind::Eof
            ]
        );

        // `''` and backslash escapes.
        let tokens = lex("'it''s a \\'quote\\''").unwrap();
        assert_eq!(tokens[0].text, "it's a 'quote'");
        // Identifiers keep their case (ClickHouse compares case-sensitively).
        assert_eq!(lex("AbC").unwrap()[0].text, "AbC");
        assert_eq!(parse_integer("0xff"), Some(255));
    }

    /// T005: an unterminated string is `62 SYNTAX_ERROR` anchored at the opening
    /// quote, never a panic and never a dropped token.
    #[test]
    fn unterminated_string_is_62_at_opening_span() {
        let err = lex("SELECT 'abc").unwrap_err();
        assert_eq!(err.code, SYNTAX_ERROR);
        assert_eq!(err.span, Some(Span::new(7, 11)));
        assert!(err.message.contains("unterminated"), "{}", err.message);

        let err = lex("SELECT `abc").unwrap_err();
        assert_eq!(err.code, SYNTAX_ERROR);
        assert_eq!(err.span.map(|s| s.start), Some(7));

        let err = lex("SELECT /* abc").unwrap_err();
        assert_eq!(err.code, SYNTAX_ERROR);
        assert_eq!(err.span.map(|s| s.start), Some(7));
    }

    /// T005: `--`, `#` and `/* */` are skipped, and a block comment does not
    /// nest (ClickHouse does not nest).
    #[test]
    fn comments_hash_dash_and_block_are_skipped_without_nesting() {
        assert_eq!(
            kinds("SELECT 1 -- tail\n"),
            vec![
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Integer,
                TokenKind::Eof
            ]
        );
        assert_eq!(
            kinds("SELECT 1 # tail\n"),
            vec![
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Integer,
                TokenKind::Eof
            ]
        );
        // The inner `/*` opens nothing; the first `*/` closes the comment, so
        // the trailing `1` is a real token.
        let tokens = lex("SELECT /* a /* b */ 1").unwrap();
        let kept: Vec<_> = tokens
            .iter()
            .filter(|t| t.kind != TokenKind::Comment)
            .map(|t| t.kind.clone())
            .collect();
        assert_eq!(
            kept,
            vec![
                TokenKind::Keyword(Keyword::Select),
                TokenKind::Integer,
                TokenKind::Eof
            ]
        );
    }

    /// T005: spans are byte offsets, not character offsets, for multi-byte text.
    #[test]
    fn span_offsets_are_byte_offsets_in_utf8() {
        let sql = "SELECT \"héllo\" FROM t";
        let tokens = lex(sql).unwrap();
        let quoted = &tokens[1];
        assert_eq!(quoted.text, "héllo");
        assert_eq!(quoted.span, Span::new(7, 15));
        assert_eq!(&sql[7..15], "\"héllo\"");
        // An unquoted multi-byte identifier is one token with byte spans.
        let tokens = lex("SELECT é FROM t").unwrap();
        assert_eq!(tokens[1].kind, TokenKind::Ident);
        assert_eq!(tokens[1].span, Span::new(7, 9));
    }
}
