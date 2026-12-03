//! The token model (`T024`, `FR-OS-501`; `contracts/analysis-v1.md` §1).
//!
//! A token carries its post-filter term, its absolute position, how many
//! positions it advances (`position_increment`, so a stopped token leaves a gap)
//! and how many positions it spans (`position_length`, for multi-word
//! expansions). Offsets are **byte** offsets into the original text.

/// The lexical kind of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Word,
    Number,
    Punctuation,
    Symbol,
    Email,
    Url,
    Ideographic,
    Emoji,
}

impl TokenKind {
    /// The `type` string reported by `_analyze`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Word => "<ALPHANUM>",
            Self::Number => "<NUM>",
            Self::Punctuation => "<PUNCTUATION>",
            Self::Symbol => "<SYMBOL>",
            Self::Email => "<EMAIL>",
            Self::Url => "<URL>",
            Self::Ideographic => "<IDEOGRAPHIC>",
            Self::Emoji => "<EMOJI>",
        }
    }

    /// Classify one segment of text.
    pub fn classify(text: &str) -> Self {
        if text.is_empty() {
            return Self::Symbol;
        }
        if text.chars().all(is_ideographic) {
            return Self::Ideographic;
        }
        if text.chars().any(is_ideographic) {
            return Self::Ideographic;
        }
        if text.chars().all(|ch| ch.is_ascii_digit()) {
            return Self::Number;
        }
        if text.chars().any(|ch| ch.is_alphabetic()) {
            return Self::Word;
        }
        if text.chars().all(|ch| ch.is_numeric()) {
            return Self::Number;
        }
        if text.chars().all(is_emoji) {
            return Self::Emoji;
        }
        Self::Symbol
    }
}

/// True for the CJK/Kana/Hangul ranges the `standard` tokenizer treats as
/// ideographic.
pub fn is_ideographic(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF      // Hiragana + Katakana
        | 0x3400..=0x4DBF    // CJK Extension A
        | 0x4E00..=0x9FFF    // CJK Unified Ideographs
        | 0xAC00..=0xD7AF    // Hangul syllables
        | 0xF900..=0xFAFF    // CJK compatibility ideographs
        | 0x20000..=0x2FA1F  // CJK extensions B+
    )
}

/// True for the emoji ranges.
pub fn is_emoji(ch: char) -> bool {
    matches!(ch as u32, 0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F)
}

/// One analysed token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// The post-filter term (UTF-8).
    pub term: String,
    /// Absolute position in the token stream; gaps are legal.
    pub position: u32,
    /// How many positions this token advances from the previous one (normally
    /// `1`; a `stop` filter leaves `2` or more).
    pub position_increment: u16,
    /// How many positions the token spans (`1` unless a synonym expands it).
    pub position_length: u16,
    /// Start byte offset into the **original** text.
    pub start_offset: u32,
    /// End byte offset into the **original** text (exclusive).
    pub end_offset: u32,
    /// The lexical kind.
    pub kind: TokenKind,
    /// Set by `keyword_marker`: a later `stemmer` leaves the term alone.
    pub keyword: bool,
    /// Set when a char filter could not remap this token's span exactly; a
    /// highlighter then declines the span instead of returning a wrong one.
    pub offsets_approximate: bool,
}

impl Token {
    /// A normal token at `position` spanning `start..end` in the original text.
    pub fn new(
        term: impl Into<String>,
        position: u32,
        start_offset: u32,
        end_offset: u32,
        kind: TokenKind,
    ) -> Self {
        Self {
            term: term.into(),
            position,
            position_increment: 1,
            position_length: 1,
            start_offset,
            end_offset,
            kind,
            keyword: false,
            offsets_approximate: false,
        }
    }

    /// The token's span as a `(start, end)` byte pair.
    pub fn span(&self) -> (u32, u32) {
        (self.start_offset, self.end_offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T024: the model carries term, position, byte offsets and increments.
    #[test]
    fn token_carries_term_position_and_byte_offsets() {
        let token = Token::new("naïve", 3, 10, 16, TokenKind::Word);
        assert_eq!(token.term, "naïve");
        assert_eq!(token.position, 3);
        assert_eq!(token.position_increment, 1);
        assert_eq!(token.position_length, 1);
        assert_eq!(token.start_offset, 10);
        assert_eq!(token.end_offset, 16);
        assert_eq!(token.span(), (10, 16));
        assert!(!token.offsets_approximate);
        assert_eq!(token.kind.as_str(), "<ALPHANUM>");
    }

    /// T024: offsets index bytes of the original text, not characters.
    #[test]
    fn offsets_are_byte_offsets_of_the_original_text() {
        let text = "привет мир";
        // "привет" is 12 UTF-8 bytes; the space is one byte.
        let first = Token::new("привет", 0, 0, 12, TokenKind::Word);
        let second = Token::new("мир", 1, 13, 19, TokenKind::Word);
        assert_eq!(&text[first.start_offset as usize..first.end_offset as usize], "привет");
        assert_eq!(&text[second.start_offset as usize..second.end_offset as usize], "мир");
        assert_eq!(text.len(), 19);
    }

    #[test]
    fn classification_covers_the_inc1_kinds() {
        assert_eq!(TokenKind::classify("hello"), TokenKind::Word);
        assert_eq!(TokenKind::classify("42"), TokenKind::Number);
        assert_eq!(TokenKind::classify("3.14"), TokenKind::Symbol);
        assert_eq!(TokenKind::classify("東京"), TokenKind::Ideographic);
        assert_eq!(TokenKind::classify("🙂"), TokenKind::Emoji);
        assert_eq!(TokenKind::classify("—"), TokenKind::Symbol);
        assert_eq!(TokenKind::classify(""), TokenKind::Symbol);
    }
}
