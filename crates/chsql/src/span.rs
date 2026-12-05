//! Byte spans shared by the lexer, the AST and the refusal table.
//!
//! Offsets are **byte** offsets into the original UTF-8 statement
//! (`contracts/chsql-ast.md` §2.1). `Span` lives in its own module so
//! [`crate::refusal::ClickHouseError`] can carry one without depending on the
//! parser; `token` and `ast` re-export it, so the public surface stays exactly
//! the one the contract names.

/// A half-open byte range `[start, end)` in the original statement text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            end: u32::try_from(end).unwrap_or(u32::MAX),
        }
    }

    /// Smallest span covering both inputs.
    pub fn join(self, other: Span) -> Span {
        Span {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    pub fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_join_covers_both_sides() {
        let a = Span::new(2, 5);
        let b = Span::new(9, 12);
        assert_eq!(a.join(b), Span::new(2, 12));
        assert_eq!(b.join(a), Span::new(2, 12));
    }
}
