//! CQL lexer.
//!
//! Handles quoted identifiers (`"MixedCase"`), string literals with `''`
//! escaping, blob literals, numbers (including exponents and signs), bind
//! markers (`?` positional, `:name` named) and CQL punctuation.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    /// Unquoted identifier or keyword; `text` is lower-cased.
    Ident(String),
    /// Double-quoted identifier; case preserved.
    QuotedIdent(String),
    /// Single-quoted string literal; already unescaped.
    String(String),
    /// `0x...` blob literal.
    Blob(Vec<u8>),
    /// Numeric literal, including sign and exponent.
    Number(String),
    /// Canonical `8-4-4-4-12` UUID literal.
    Uuid(String),
    BindMarker(Option<String>),
    Symbol(char),
    Operator(&'static str),
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    /// Byte offset in the original input (for error diagnostics).
    pub start: usize,
}

impl Token {
    pub fn is_keyword(&self, kw: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    pub fn ident(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::Ident(s) | TokenKind::QuotedIdent(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
    pub message: String,
    pub position: usize,
}

/// Length of a `8-4-4-4-12` UUID literal starting at `i`, if one is there.
fn uuid_len_at(input: &str, i: usize) -> Option<usize> {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let bytes = input.as_bytes();
    let mut at = i;
    for (index, size) in GROUPS.iter().enumerate() {
        if index > 0 {
            if bytes.get(at) != Some(&b'-') {
                return None;
            }
            at += 1;
        }
        if at + size > bytes.len() {
            return None;
        }
        if !bytes[at..at + size].iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        at += size;
    }
    Some(at - i)
}

fn err(message: impl Into<String>, position: usize) -> LexError {
    LexError {
        message: message.into(),
        position,
    }
}

pub fn lex(input: &str) -> Result<Vec<Token>, LexError> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                if i + 1 >= bytes.len() {
                    return Err(err("unterminated block comment", i));
                }
                i += 2;
            }
            b'\'' => {
                let start = i;
                i += 1;
                let mut out = String::new();
                loop {
                    if i >= bytes.len() {
                        return Err(err("unterminated string literal", start));
                    }
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            out.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        let ch = input[i..].chars().next().expect("char");
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::String(out),
                    start,
                });
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut out = String::new();
                loop {
                    if i >= bytes.len() {
                        return Err(err("unterminated quoted identifier", start));
                    }
                    if bytes[i] == b'"' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                            out.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        let ch = input[i..].chars().next().expect("char");
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                }
                tokens.push(Token {
                    kind: TokenKind::QuotedIdent(out),
                    start,
                });
            }
            b'$' if i + 1 < bytes.len() && bytes[i + 1] == b'$' => {
                // Dollar-quoted string: $$...$$ (Cassandra 4.0+, accepted).
                let start = i;
                i += 2;
                let Some(end) = input[i..].find("$$") else {
                    return Err(err("unterminated dollar-quoted string", start));
                };
                let text = input[i..i + end].to_string();
                i += end + 2;
                tokens.push(Token {
                    kind: TokenKind::String(text),
                    start,
                });
            }
            b'0' if i + 1 < bytes.len() && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') => {
                let start = i;
                i += 2;
                let begin = i;
                while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let hex = &input[begin..i];
                if hex.is_empty() || hex.len() % 2 != 0 {
                    return Err(err("malformed blob literal", start));
                }
                let mut out = Vec::with_capacity(hex.len() / 2);
                for pair in hex.as_bytes().chunks(2) {
                    let s = std::str::from_utf8(pair).unwrap_or("");
                    out.push(
                        u8::from_str_radix(s, 16)
                            .map_err(|_| err("malformed blob literal", start))?,
                    );
                }
                tokens.push(Token {
                    kind: TokenKind::Blob(out),
                    start,
                });
            }
            b'?' => {
                tokens.push(Token {
                    kind: TokenKind::BindMarker(None),
                    start: i,
                });
                i += 1;
            }
            b':' if i + 1 < bytes.len() && (bytes[i + 1] == b'_' || bytes[i + 1].is_ascii_alphabetic()) => {
                let start = i;
                i += 1;
                let begin = i;
                while i < bytes.len() && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                tokens.push(Token {
                    kind: TokenKind::BindMarker(Some(input[begin..i].to_ascii_lowercase())),
                    start,
                });
            }
            b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',' | b';' | b':'
            | b'*' | b'/' | b'%' | b'<' | b'>' | b'=' | b'!' => {
                let start = i;
                let two = if i + 1 < bytes.len() {
                    Some((b, bytes[i + 1]))
                } else {
                    None
                };
                let op = match two {
                    Some((b'<', b'=')) => Some("<="),
                    Some((b'>', b'=')) => Some(">="),
                    Some((b'<', b'>')) => Some("!="),
                    Some((b'!', b'=')) => Some("!="),
                    Some((b'+', b'=')) => Some("+="),
                    Some((b'-', b'=')) => Some("-="),
                    _ => None,
                };
                if let Some(op) = op {
                    tokens.push(Token {
                        kind: TokenKind::Operator(op),
                        start,
                    });
                    i += 2;
                } else {
                    tokens.push(Token {
                        kind: TokenKind::Symbol(b as char),
                        start,
                    });
                    i += 1;
                }
            }
            _ if uuid_len_at(input, i).is_some() => {
                let start = i;
                i += uuid_len_at(input, i).expect("checked");
                tokens.push(Token {
                    kind: TokenKind::Uuid(input[start..i].to_ascii_lowercase()),
                    start,
                });
            }
            _ if b.is_ascii_digit()
                || ((b == b'-' || b == b'+')
                    && i + 1 < bytes.len()
                    && (bytes[i + 1].is_ascii_digit()
                        || (bytes[i + 1] == b'.'
                            && i + 2 < bytes.len()
                            && bytes[i + 2].is_ascii_digit())))
                || (b == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()) =>
            {
                let start = i;
                // A leading sign is part of the literal only when directly
                // followed by a digit or a dot-digit.
                if b == b'-' || b == b'+' {
                    i += 1;
                }
                let int_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                    let save = i;
                    i += 1;
                    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
                        i += 1;
                    }
                    let exp_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == exp_start {
                        i = save;
                    }
                }
                if i == int_start {
                    return Err(err("malformed number", start));
                }
                tokens.push(Token {
                    kind: TokenKind::Number(input[start..i].to_string()),
                    start,
                });
            }
            b'+' | b'-' | b'.' => {
                tokens.push(Token {
                    kind: TokenKind::Symbol(b as char),
                    start: i,
                });
                i += 1;
            }
            _ if b == b'_' || b.is_ascii_alphabetic() => {
                let start = i;
                while i < bytes.len() && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                tokens.push(Token {
                    kind: TokenKind::Ident(input[start..i].to_ascii_lowercase()),
                    start,
                });
            }
            _ => {
                return Err(err(
                    format!("unexpected character `{}`", b as char),
                    i,
                ));
            }
        }
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        start: input.len(),
    });
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexes_strings_escapes_and_comments() {
        let t = lex("SELECT 'it''s' -- comment\nFROM t /* x */").unwrap();
        assert!(t[0].is_keyword("select"));
        assert_eq!(t[1].kind, TokenKind::String("it's".into()));
        assert!(t[2].is_keyword("from"));
        assert_eq!(t[3].kind, TokenKind::Ident("t".into()));
    }

    #[test]
    fn lexes_blob_numbers_and_markers() {
        let t = lex("0x00ff -12 1.5e3 ? :name").unwrap();
        assert_eq!(t[0].kind, TokenKind::Blob(vec![0, 255]));
        assert_eq!(t[1].kind, TokenKind::Number("-12".into()));
        assert_eq!(t[2].kind, TokenKind::Number("1.5e3".into()));
        assert_eq!(t[3].kind, TokenKind::BindMarker(None));
        assert_eq!(t[4].kind, TokenKind::BindMarker(Some("name".into())));
    }

    #[test]
    fn lexes_uuid_literals() {
        let t = lex("550e8400-e29b-41d4-a716-446655440000").unwrap();
        assert_eq!(
            t[0].kind,
            TokenKind::Uuid("550e8400-e29b-41d4-a716-446655440000".into())
        );
        // Hyphenated identifiers are not UUIDs and still lex as identifiers.
        let t = lex("not-a-uuid").unwrap();
        assert_eq!(t[0].kind, TokenKind::Ident("not".into()));
    }

    #[test]
    fn quoted_identifiers_preserve_case() {
        let t = lex("\"MyTable\"").unwrap();
        assert_eq!(t[0].kind, TokenKind::QuotedIdent("MyTable".into()));
    }

    #[test]
    fn unterminated_string_is_an_error() {
        assert!(lex("SELECT 'x").is_err());
    }
}
