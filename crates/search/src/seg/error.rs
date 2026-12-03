//! Named refusals from the segment layer (`contracts/segment-format-v1.md` §8).
//!
//! Every condition in the contract table has exactly one variant here and one
//! stable `code()` (the wire error type). A reader that meets a value outside
//! the contract refuses; it never guesses, reinterprets or partially applies.

use std::fmt;

use crate::error::SearchError;

/// A segment-format refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentError {
    /// The four trailing bytes do not name an `SGF1` footer.
    NotASegment { found: [u8; 4] },
    /// A footer version this release does not read. Never reinterpreted.
    SegmentVersionRefused { found: u16, supported: u16 },
    /// A truncated or structurally invalid section/footer.
    CorruptSegment { section: String, detail: String },
    /// The footer checksum disagrees with its bytes.
    FooterChecksum { stored: u32, computed: u32 },
    /// `crc32_offset + 8 != footer_len`, or the footer runs past the file.
    FooterLength { declared: u32, actual: usize },
    /// A section id outside `1..=14`.
    UnknownSection { id: u16 },
    /// A section referenced a field id that the footer does not declare.
    SectionFieldMismatch { section: u16, field: u16 },
    /// A field flag contradicts the section set (`DOC_VALUES` with no `DV_*`).
    FlagSectionMismatch { field: String, flag: &'static str },
    /// A postings section whose streams disagree with its flags.
    PostingsShape { field: String, detail: String },
    /// The same `(value, doc_id)` appeared twice in `DV_SORTED`.
    SortedDuplicate {
        field: String,
        value: String,
        doc: u32,
    },
    /// A `NORMS` count that is not `max_doc`.
    NormCount {
        field: String,
        expected: u32,
        found: u32,
    },
    /// A `LIVE` bitmap that names a doc id outside `0..max_doc`.
    LiveShape { max_doc: u32, breach: u32 },
    /// A `FIELD_STATS` entry for a field with no `TERMS`.
    FieldStatsShape { field: String },
    /// The input ended before the declared structure did.
    Truncated {
        section: String,
        need: usize,
        have: usize,
    },
    /// A writer-side input the format cannot represent (term too long, doc id
    /// outside `0..max_doc`, an unindexed field with a section).
    InvalidInput { detail: String },
    /// A filesystem failure from the blocking seam.
    Io { path: String, detail: String },
}

impl SegmentError {
    /// The stable wire error name (§8).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotASegment { .. } => "not_a_segment",
            Self::SegmentVersionRefused { .. } => "unsupported_segment_version",
            Self::CorruptSegment { .. } | Self::Truncated { .. } => "truncated_segment",
            Self::FooterChecksum { .. } => "footer_checksum_failed",
            Self::FooterLength { .. } => "footer_length_invalid",
            Self::UnknownSection { .. } => "unknown_section",
            Self::SectionFieldMismatch { .. } => "section_field_mismatch",
            Self::FlagSectionMismatch { .. } => "flag_section_mismatch",
            Self::PostingsShape { .. } => "postings_shape_invalid",
            Self::SortedDuplicate { .. } => "sorted_duplicate",
            Self::NormCount { .. } => "norm_count_invalid",
            Self::LiveShape { .. } => "live_shape_invalid",
            Self::FieldStatsShape { .. } => "field_stats_shape_invalid",
            Self::InvalidInput { .. } => "invalid_segment_input",
            Self::Io { .. } => "segment_io_failed",
        }
    }

    /// The section a refusal names, for the `CorruptSegment` collapse.
    pub fn section_name(&self) -> String {
        match self {
            Self::NotASegment { .. } => "FOOTER".into(),
            Self::SegmentVersionRefused { .. } => "FOOTER".into(),
            Self::CorruptSegment { section, .. } => section.clone(),
            Self::FooterChecksum { .. } | Self::FooterLength { .. } => "FOOTER".into(),
            Self::UnknownSection { id } => format!("SECTION {id}"),
            Self::SectionFieldMismatch { section, .. } => format!("SECTION {section}"),
            Self::FlagSectionMismatch { field, .. }
            | Self::PostingsShape { field, .. }
            | Self::SortedDuplicate { field, .. }
            | Self::NormCount { field, .. }
            | Self::FieldStatsShape { field } => field.clone(),
            Self::LiveShape { .. } => "LIVE".into(),
            Self::Truncated { section, .. } => section.clone(),
            Self::InvalidInput { .. } => "WRITER".into(),
            Self::Io { .. } => "IO".into(),
        }
    }

    /// True for every variant: there is no success constructor.
    pub fn is_refusal(&self) -> bool {
        true
    }

    pub(crate) fn corrupt(section: &str, detail: impl Into<String>) -> Self {
        Self::CorruptSegment {
            section: section.to_string(),
            detail: detail.into(),
        }
    }

    pub(crate) fn invalid(detail: impl Into<String>) -> Self {
        Self::InvalidInput {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for SegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NotASegment { found } => format!(
                "not a segment: magic={}",
                String::from_utf8_lossy(found)
            ),
            Self::SegmentVersionRefused { found, supported } => format!(
                "segment version [{found}] is not supported (supported: [{supported}]); \
                 reindex from a reachable source"
            ),
            Self::CorruptSegment { section, detail } => {
                format!("section [{section}] is corrupt: {detail}")
            }
            Self::FooterChecksum { stored, computed } => {
                format!("footer checksum mismatch: stored={stored:#010x} computed={computed:#010x}")
            }
            Self::FooterLength { declared, actual } => {
                format!("footer length {declared} is inconsistent with the {actual}-byte file")
            }
            Self::UnknownSection { id } => format!("unknown section id [{id}]"),
            Self::SectionFieldMismatch { section, field } => {
                format!("section [{section}] references undeclared field [{field}]")
            }
            Self::FlagSectionMismatch { field, flag } => {
                format!("field [{field}] sets [{flag}] but carries no matching section")
            }
            Self::PostingsShape { field, detail } => {
                format!("postings of field [{field}] disagree with its flags: {detail}")
            }
            Self::SortedDuplicate { field, value, doc } => {
                format!("duplicate sorted value [{value}] for doc [{doc}] in field [{field}]")
            }
            Self::NormCount {
                field,
                expected,
                found,
            } => format!("norm count {found} != max_doc {expected} for field [{field}]"),
            Self::LiveShape { max_doc, breach } => {
                format!("live bitmap names doc [{breach}] outside max_doc [{max_doc}]")
            }
            Self::FieldStatsShape { field } => {
                format!("field stats entry for [{field}] has no term dictionary")
            }
            Self::Truncated {
                section,
                need,
                have,
            } => format!("section [{section}] is truncated: need {need} bytes, have {have}"),
            Self::InvalidInput { detail } => format!("segment input refused: {detail}"),
            Self::Io { path, detail } => format!("segment io on [{path}]: {detail}"),
        };
        write!(f, "{}: {text}", self.code())
    }
}

impl std::error::Error for SegmentError {}

impl From<crate::store::blocking::BlockingError> for SegmentError {
    fn from(error: crate::store::blocking::BlockingError) -> Self {
        Self::Io {
            path: error.site.to_string(),
            detail: error.detail,
        }
    }
}

impl From<SegmentError> for SearchError {
    fn from(error: SegmentError) -> Self {
        match error {
            SegmentError::SegmentVersionRefused { found, supported } => {
                SearchError::SegmentVersionRefused { found, supported }
            }
            other => SearchError::CorruptSegment {
                section: other.section_name(),
                detail: other.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_names_its_code_and_the_offender() {
        let cases = [
            (
                SegmentError::NotASegment { found: *b"NOPE" },
                "not_a_segment",
                "NOPE",
            ),
            (
                SegmentError::SegmentVersionRefused {
                    found: 2,
                    supported: 1,
                },
                "unsupported_segment_version",
                "2",
            ),
            (
                SegmentError::CorruptSegment {
                    section: "TERMS".into(),
                    detail: "bad block".into(),
                },
                "truncated_segment",
                "TERMS",
            ),
            (
                SegmentError::FooterChecksum {
                    stored: 1,
                    computed: 2,
                },
                "footer_checksum_failed",
                "checksum",
            ),
            (
                SegmentError::FooterLength {
                    declared: 10,
                    actual: 4,
                },
                "footer_length_invalid",
                "10",
            ),
            (
                SegmentError::UnknownSection { id: 99 },
                "unknown_section",
                "99",
            ),
            (
                SegmentError::PostingsShape {
                    field: "title".into(),
                    detail: "freqs".into(),
                },
                "postings_shape_invalid",
                "title",
            ),
            (
                SegmentError::SortedDuplicate {
                    field: "n".into(),
                    value: "1".into(),
                    doc: 3,
                },
                "sorted_duplicate",
                "n",
            ),
            (
                SegmentError::NormCount {
                    field: "body".into(),
                    expected: 2,
                    found: 1,
                },
                "norm_count_invalid",
                "body",
            ),
            (
                SegmentError::LiveShape {
                    max_doc: 1,
                    breach: 5,
                },
                "live_shape_invalid",
                "5",
            ),
        ];
        for (error, code, needle) in cases {
            let rendered = error.to_string();
            assert_eq!(error.code(), code);
            assert!(error.is_refusal());
            assert!(rendered.starts_with(code), "{rendered}");
            assert!(rendered.contains(needle), "{rendered} must name {needle}");
        }
    }

    #[test]
    fn a_version_refusal_collapses_to_the_search_error_api() {
        let error: SearchError = SegmentError::SegmentVersionRefused {
            found: 2,
            supported: 1,
        }
        .into();
        assert_eq!(error.code(), "unsupported_segment_version");
        let corrupt: SearchError = SegmentError::UnknownSection { id: 42 }.into();
        assert_eq!(corrupt.code(), "corrupt_segment_exception");
    }
}
